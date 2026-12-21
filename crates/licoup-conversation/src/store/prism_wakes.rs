use super::*;

pub(super) fn member_idle(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    membership_id: &str,
    own_turn: Option<&str>,
) -> StoreResult<bool> {
    Ok(connection.query_row(
        "SELECT NOT EXISTS (
           SELECT 1 FROM direct_turns
           WHERE conversation_id=?1 AND membership_id=?2 AND id IS NOT ?3
             AND state IN ('claimed','running')
         ) AND NOT EXISTS (
           SELECT 1 FROM conversation_dispatches
           WHERE conversation_id=?1 AND membership_id=?2
             AND state IN ('accepted','running','cancel-requested')
         )",
        params![conversation_id, membership_id, own_turn],
        |row| row.get(0),
    )?)
}

fn current_epoch(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    assistant_id: &str,
) -> StoreResult<Option<i64>> {
    Ok(connection
        .query_row(
            "SELECT c.designation_epoch FROM conversations c
         JOIN memberships m ON m.id=c.assistant_membership_id AND m.conversation_id=c.id
         JOIN principals p ON p.id=m.principal_id
         WHERE c.id=?1 AND c.archived=0 AND m.id=?2 AND m.status='active'
           AND p.kind='agent' AND p.agent_id<>''",
            params![conversation_id, assistant_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Runs inside the boundary claim transaction. Stores without any Prism
/// admissions need not have installed the continuity designation trigger yet.
pub(super) fn prepare_in(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    assistant_id: &str,
) -> StoreResult<()> {
    let queued: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM prism_wakes WHERE conversation_id=?1
           AND assistant_id=?2 AND status IN ('pending','assigned'))",
        params![conversation_id, assistant_id],
        |row| row.get(0),
    )?;
    if !queued {
        return Ok(());
    }
    let epoch = current_epoch(connection, conversation_id, assistant_id)?;
    connection.execute(
        "UPDATE prism_wakes SET status='obsolete'
         WHERE conversation_id=?1 AND assistant_id=?2 AND designation_epoch IS NOT ?3
           AND (status='pending' OR (status='assigned' AND turn_id IN (
             SELECT id FROM direct_turns WHERE conversation_id=?1 AND membership_id=?2
               AND state='pending')))",
        params![conversation_id, assistant_id, epoch],
    )?;
    connection.execute(
        "UPDATE direct_turns SET state='cancelled' WHERE state='pending'
         AND id IN (SELECT turn_id FROM prism_wakes
                    WHERE conversation_id=?1 AND assistant_id=?2 AND status='obsolete')",
        params![conversation_id, assistant_id],
    )?;
    let source: Option<String> = connection
        .query_row(
            "SELECT w.source_event_id FROM prism_wakes w
         JOIN events e ON e.id=w.source_event_id AND e.conversation_id=w.conversation_id
         WHERE w.conversation_id=?1 AND w.assistant_id=?2 AND w.status='pending'
           AND w.designation_epoch=?3 AND w.turn_id IS NULL
         ORDER BY e.sequence LIMIT 1",
            params![conversation_id, assistant_id, epoch],
            |row| row.get(0),
        )
        .optional()?;
    let Some(source) = source else {
        return Ok(());
    };
    let mut turns = enqueue_mention_turns_in_transaction(
        connection,
        conversation_id,
        &source,
        &[assistant_id.to_owned()],
    )?;
    let turn = turns
        .pop()
        .ok_or_else(|| anyhow!("prism_wake_target_unavailable"))?;
    if connection.execute(
        "UPDATE prism_wakes SET status='assigned',turn_id=?2
         WHERE source_event_id=?1 AND status='pending' AND turn_id IS NULL",
        params![source, turn.id],
    )? != 1
    {
        return Err(anyhow!("prism_wake_claim_conflict"));
    }
    Ok(())
}

impl ConversationStore {
    #[doc(hidden)]
    pub fn release_unopened_boundary_turn(&self, turn_id: &str) -> StoreResult<bool> {
        self.with_connection(|connection| {
            Ok(connection.execute(
                "UPDATE direct_turns SET state='pending' WHERE id=?1 AND state='running'
                 AND NOT EXISTS (SELECT 1 FROM conversation_dispatches WHERE id=?1)
                 AND NOT EXISTS (SELECT 1 FROM events WHERE correlation_id=?1)",
                [turn_id],
            )? == 1)
        })
    }

    #[doc(hidden)]
    pub fn runtime_member_idle(
        &self,
        conversation_id: &str,
        membership_id: &str,
        own_turn: Option<&str>,
    ) -> StoreResult<bool> {
        self.with_connection(|connection| {
            if let Some(id) = own_turn
                && connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM prism_wakes WHERE turn_id=?1)",
                    [id],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Ok(false);
            }
            member_idle(connection, conversation_id, membership_id, own_turn)
        })
    }

    #[doc(hidden)]
    pub fn prism_wake_notice(&self, turn_id: &str) -> StoreResult<Option<Value>> {
        self.with_connection(|connection| {
            Ok(connection
                .query_row(
                    "SELECT w.run_id,r.state,w.source_event_id FROM prism_wakes w
                 LEFT JOIN prism_runs r ON r.id=w.run_id AND r.conversation_id=w.conversation_id
                   AND r.result_event_id=w.source_event_id AND r.assistant_id=w.assistant_id
                   AND r.designation_epoch=w.designation_epoch
                   AND w.status='assigned' AND r.mode='async' AND r.dry_run=0
                   AND r.settled_at IS NOT NULL
                 WHERE w.turn_id=?1",
                    [turn_id],
                    |row| {
                        Ok(serde_json::json!({
                            "runId": row.get::<_, String>(0)?,
                            "state": row.get::<_, String>(1)?,
                            "eventId": row.get::<_, String>(2)?,
                        }))
                    },
                )
                .optional()?)
        })
    }

    /// Confirm the exact accepted dispatch before any native I/O. A rotation
    /// between the claim and registration must still suppress the launch.
    #[doc(hidden)]
    pub fn accept_prism_wake(&self, turn_id: &str) -> StoreResult<bool> {
        self.with_connection(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.query_row(
                "UPDATE prism_wakes AS w SET status=CASE WHEN EXISTS (
                   SELECT 1 FROM conversations c JOIN memberships m
                     ON m.id=c.assistant_membership_id AND m.conversation_id=c.id
                   WHERE c.id=w.conversation_id AND c.archived=0 AND m.id=w.assistant_id
                     AND m.status='active' AND c.designation_epoch=w.designation_epoch
                 ) THEN 'delivered' ELSE 'obsolete' END
                 WHERE w.turn_id=?1 AND w.status='assigned' AND EXISTS (
                   SELECT 1 FROM conversation_dispatches d JOIN events e ON e.correlation_id=d.id
                   WHERE d.id=w.turn_id AND d.conversation_id=w.conversation_id
                     AND d.membership_id=w.assistant_id AND d.state IN ('accepted','running')
                     AND e.conversation_id=d.conversation_id AND e.author_membership_id=d.membership_id
                     AND e.causation_id=w.source_event_id
                 ) RETURNING status",
                [turn_id],
                |row| row.get::<_, String>(0),
            ).optional()?;
            tx.commit()?;
            Ok(changed.as_deref() == Some("delivered"))
        })
    }

    /// Cold host only. A registered dispatch is durable before native send.
    /// Only a claim with neither a dispatch nor an output event is replayable.
    #[doc(hidden)]
    pub fn reconcile_prism_wakes(&self) -> StoreResult<Vec<(String, String)>> {
        self.with_connection(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE prism_wakes AS w SET status=CASE
                   WHEN EXISTS (
                     SELECT 1 FROM conversation_dispatches d JOIN events e ON e.correlation_id=d.id
                     WHERE d.id=w.turn_id AND d.conversation_id=w.conversation_id
                       AND d.membership_id=w.assistant_id AND e.conversation_id=d.conversation_id
                       AND e.author_membership_id=d.membership_id AND e.causation_id=w.source_event_id
                   ) THEN 'delivered'
                   WHEN EXISTS (SELECT 1 FROM conversation_dispatches WHERE id=w.turn_id)
                     OR EXISTS (SELECT 1 FROM events WHERE correlation_id=w.turn_id)
                     OR NOT EXISTS (
                       SELECT 1 FROM direct_turns t WHERE t.id=w.turn_id
                         AND t.conversation_id=w.conversation_id AND t.membership_id=w.assistant_id
                         AND t.source_event_id=w.source_event_id AND t.state IN ('pending','claimed','running')
                     ) THEN 'unknown'
                   ELSE 'assigned' END
                 WHERE status='assigned'",
                [],
            )?;
            tx.execute(
                "UPDATE direct_turns SET state=CASE WHEN EXISTS (
                   SELECT 1 FROM prism_wakes WHERE turn_id=direct_turns.id AND status='assigned'
                 ) THEN 'pending' ELSE 'interrupted' END
                 WHERE state IN ('pending','claimed','running')
                   AND id IN (SELECT turn_id FROM prism_wakes WHERE status IN ('assigned','unknown','delivered','obsolete'))",
                [],
            )?;
            let targets = tx.prepare(
                "SELECT DISTINCT conversation_id,assistant_id FROM prism_wakes
                 WHERE status IN ('pending','assigned') ORDER BY conversation_id,assistant_id",
            )?.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            tx.commit()?;
            Ok(targets)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Room {
        store: ConversationStore,
        id: String,
        owner: String,
        assistant: String,
    }

    fn principal(name: &str, agent: bool) -> Principal {
        Principal {
            id: name.into(),
            kind: if agent {
                PrincipalKind::Agent
            } else {
                PrincipalKind::Human
            },
            display_name: name.into(),
            agent_id: agent.then(|| name.to_owned()),
            created_at_unix_ms: 1,
        }
    }

    impl Room {
        fn new() -> Self {
            let store = ConversationStore::open_in_memory().unwrap();
            store.ensure_continuity_migrated().unwrap();
            let room = store
                .create_conversation_with_members(
                    "Wake queue",
                    principal("human:local", false),
                    &[(principal("synthetic", true), MembershipAccess::Member)],
                )
                .unwrap();
            let member = |kind| {
                room.memberships
                    .iter()
                    .find(|m| m.principal.kind == kind)
                    .unwrap()
                    .id
                    .clone()
            };
            let owner = member(PrincipalKind::Human);
            let assistant = member(PrincipalKind::Agent);
            store
                .set_conversation_assistant(&room.id, &owner, room.revision, Some(&assistant))
                .unwrap();
            Self {
                store,
                id: room.id,
                owner,
                assistant,
            }
        }

        fn queue(&self, key: &str) -> String {
            let start = self
                .store
                .admit_prism_run(&PrismAdmission {
                    room: &self.id,
                    actor: &PrismActor::Owner,
                    principal: principal("worker", true),
                    request_id: None,
                    request_hash: key,
                    mode: "async",
                    dry_run: false,
                    posture: "speech",
                    sandbox: None,
                    source_ids: &[],
                    budget: 1,
                    reserve_binding: false,
                    lineage_digest: key,
                    notice: json!({}),
                    invitation: None,
                    contract: json!({}),
                    capabilities: json!({}),
                })
                .unwrap();
            let parts = [
                NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: "private content".into(),
                },
                NewEventPart::image(&ImageAttachment {
                    path: "private.png".into(),
                    name: "private.png".into(),
                    media_type: "image/png".into(),
                    byte_size: 1,
                }),
            ];
            let terminal = PrismTerminal {
                run_id: &start.receipt.run_id,
                state: "completed",
                failure_code: None,
                parts: &parts,
                private_result: Some("secret"),
                session: None,
                turn: None,
                context_window: None,
                rotate: None,
            };
            let source = self.store.settle_prism_run(&terminal).unwrap().unwrap();
            assert!(self.store.settle_prism_run(&terminal).unwrap().is_none());
            source
        }

        fn status(&self, event: &str) -> String {
            self.store
                .with_connection(|db| {
                    Ok(db.query_row(
                        "SELECT status FROM prism_wakes WHERE source_event_id=?1",
                        [event],
                        |row| row.get(0),
                    )?)
                })
                .unwrap()
        }

        fn claim(&self) -> Option<DirectTurnExecutionContext> {
            self.store
                .claim_next_pending_direct_turn(&self.id, &self.assistant)
                .unwrap()
        }

        fn register(&self, turn: &DirectTurn) {
            self.store
                .prepare_runtime_dispatch(
                    "synthetic",
                    "",
                    "notice",
                    Some(&self.id),
                    Some(&self.assistant),
                    Some(&turn.source_event_id),
                    Some(&turn.id),
                )
                .unwrap();
        }

        fn rotate(&self) {
            for designation in [None, Some(self.assistant.as_str())] {
                self.store
                    .set_conversation_assistant(
                        &self.id,
                        &self.owner,
                        self.store.get(&self.id).unwrap().revision,
                        designation,
                    )
                    .unwrap();
            }
        }
    }

    #[test]
    fn concurrent_claims_reserve_one_turn_and_recover_only_before_acceptance() {
        let room = Room::new();
        let first = room.queue("first");
        let second = room.queue("second");
        let barrier = std::sync::Barrier::new(2);
        let claim = || {
            barrier.wait();
            room.claim()
        };
        let mut claimed = std::thread::scope(|scope| {
            let other = scope.spawn(claim);
            [claim(), other.join().unwrap()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        });
        assert_eq!(claimed.len(), 1);
        let context = claimed.pop().unwrap();
        assert_eq!(context.turn.source_event_id, first);
        assert!(context.source_content.is_empty() && context.source_attachments.is_empty());
        assert!(!room.store.accept_prism_wake(&context.turn.id).unwrap());
        assert_eq!(room.status(&first), "assigned");
        assert_eq!(room.store.reconcile_prism_wakes().unwrap().len(), 1);
        let recovered = room.claim().unwrap().turn;
        assert_eq!(recovered.id, context.turn.id);
        room.register(&recovered);
        assert!(room.claim().is_none());
        room.store.cold_recover().unwrap();
        assert_eq!(room.store.reconcile_prism_wakes().unwrap().len(), 1);
        assert_eq!(room.status(&first), "delivered");
        let next = room.claim().unwrap().turn;
        assert_eq!(next.source_event_id, second);
        room.register(&next);
        assert!(room.store.accept_prism_wake(&next.id).unwrap());
        assert!(!room.store.accept_prism_wake(&next.id).unwrap());
        room.store.cold_recover().unwrap();
        assert!(room.store.reconcile_prism_wakes().unwrap().is_empty());
        assert!(room.claim().is_none());
    }

    #[test]
    fn rotation_away_and_back_retires_both_assigned_and_unmapped_wakes() {
        let room = Room::new();
        let busy = room
            .store
            .prepare_runtime_dispatch(
                "synthetic",
                "",
                "busy",
                Some(&room.id),
                Some(&room.assistant),
                None,
                None,
            )
            .unwrap();
        let first = room.queue("assigned");
        assert!(room.claim().is_none());
        let turn = room
            .store
            .direct_turn_for_source(&room.id, &first, &room.assistant)
            .unwrap()
            .unwrap();
        assert!(room.store.claim_direct_turn(&turn.id).unwrap().is_none());
        let second = room.queue("unmapped");
        room.rotate();
        room.store
            .finish_runtime_dispatch(
                &busy,
                &json!({"ok":false}),
                DispatchState::Failed,
                Some("test_failure"),
            )
            .unwrap();
        assert!(room.claim().is_none());
        assert_eq!(room.status(&first), "obsolete");
        assert_eq!(room.status(&second), "obsolete");
        assert_eq!(
            room.store.direct_turn(&turn.id).unwrap().state,
            TurnState::Cancelled
        );
        let late = room.queue("late");
        let claimed = room.claim().unwrap().turn;
        room.register(&claimed);
        room.rotate();
        assert!(!room.store.accept_prism_wake(&claimed.id).unwrap());
        assert_eq!(room.status(&late), "obsolete");
    }

    #[test]
    fn ambiguous_dispatch_evidence_is_never_replayed() {
        let room = Room::new();
        let source = room.queue("ambiguous");
        let turn = room.claim().unwrap().turn;
        room.store
            .append_event(
                &room.id,
                Some(&room.assistant),
                EventKind::Message,
                &[],
                Some(&source),
                Some(&turn.id),
                true,
            )
            .unwrap();
        assert!(!room.store.release_unopened_boundary_turn(&turn.id).unwrap());
        assert!(room.store.reconcile_prism_wakes().unwrap().is_empty());
        assert_eq!(room.status(&source), "unknown");
        assert_eq!(
            room.store.direct_turn(&turn.id).unwrap().state,
            TurnState::Interrupted
        );
        assert!(room.claim().is_none());
    }
}
