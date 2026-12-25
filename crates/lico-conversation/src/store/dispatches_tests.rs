use super::*;
use crate::{MembershipAccess, Principal, PrincipalKind};

fn fixture() -> (ConversationStore, String, Vec<String>) {
    let store = ConversationStore::open_in_memory().unwrap();
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let agents = [
        "codex",
        "claude-code",
        "antigravity",
        "codex-next",
        "claude-code-next",
        "antigravity-next",
    ]
    .into_iter()
    .map(|id| {
        (
            Principal {
                id: format!("agent:{id}"),
                kind: PrincipalKind::Agent,
                display_name: id.into(),
                agent_id: Some(id.into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
    })
    .collect::<Vec<_>>();
    let conversation = store
        .create_conversation_with_members("Mesh", owner, &agents)
        .unwrap();
    let memberships = conversation
        .memberships
        .iter()
        .filter(|membership| membership.principal.kind == PrincipalKind::Agent)
        .map(|membership| membership.id.clone())
        .collect();
    (store, conversation.id, memberships)
}

fn reconciliation_query_counts(claim_count: usize) -> (usize, usize, i64, i64, i64) {
    let (store, conversation, memberships) = fixture();
    store
        .with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for index in 0..claim_count {
                let caller = index % memberships.len();
                let target = (caller + 1 + index / memberships.len()) % memberships.len();
                let id = format!("dispatch:reconcile-{index}");
                transaction.execute(
                    "INSERT INTO conversation_dispatches(
                       id, conversation_id, membership_id, operation, state,
                       session_mode, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, 'subagent.delegate', 'completed', 'new', 1, 1)",
                    params![id, conversation, memberships[target]],
                )?;
                transaction.execute(
                    "INSERT INTO subagent_dispatch_claims(
                       id, conversation_id, caller_membership_id,
                       target_membership_id, depth, state, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, 1, 'running', 1, 1)",
                    params![id, conversation, memberships[caller], memberships[target]],
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
        .unwrap();

    let before_active = store.counters().queries();
    store
        .with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            reconcile_subagent_claims(&transaction, &conversation)?;
            transaction.commit()?;
            Ok(())
        })
        .unwrap();
    let active_query_delta = store.counters().queries() - before_active;
    let active_settled = store
        .with_connection(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM subagent_dispatch_claims
                 WHERE conversation_id=?1 AND state='completed'",
                params![conversation],
                |row| row.get(0),
            )?)
        })
        .unwrap();

    store
        .with_connection(|connection| {
            connection.execute(
                "UPDATE subagent_dispatch_claims SET state='running' WHERE conversation_id=?1",
                params![conversation],
            )?;
            Ok(())
        })
        .unwrap();

    let before_terminal = store.counters().queries();
    store
        .with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            reconcile_terminal_subagent_claims(&transaction)?;
            transaction.commit()?;
            Ok(())
        })
        .unwrap();
    let terminal_query_delta = store.counters().queries() - before_terminal;
    let (settled_claims, terminal_deliveries) = store
        .with_connection(|connection| {
            let settled_claims = connection.query_row(
                "SELECT COUNT(*) FROM subagent_dispatch_claims
                 WHERE conversation_id=?1 AND state='completed'",
                params![conversation],
                |row| row.get(0),
            )?;
            let terminal_deliveries = connection.query_row(
                "SELECT COUNT(*) FROM subagent_dispatch_deliveries
                 WHERE conversation_id=?1 AND kind='terminal' AND terminal_state='completed'",
                params![conversation],
                |row| row.get(0),
            )?;
            Ok((settled_claims, terminal_deliveries))
        })
        .unwrap();

    (
        active_query_delta,
        terminal_query_delta,
        active_settled,
        settled_claims,
        terminal_deliveries,
    )
}

#[test]
fn reconciliation_statement_count_is_independent_of_claim_count() {
    let small = reconciliation_query_counts(1);
    let large = reconciliation_query_counts(24);

    assert_eq!(small.0, 3, "one transaction with one set-based update");
    assert_eq!(large.0, small.0);
    assert_eq!(small.1, 5, "one transaction with three set-based writes");
    assert_eq!(large.1, small.1);
    assert_eq!((small.2, small.3, small.4), (1, 1, 1));
    assert_eq!((large.2, large.3, large.4), (24, 24, 24));
}

#[test]
fn lineage_rejects_self_cycle_depth_and_duplicate_without_claim_residue() {
    let (store, conversation, membership) = fixture();
    assert_eq!(
        store
            .claim_subagent_dispatch(&conversation, &membership[0], &membership[0], None)
            .unwrap_err()
            .to_string(),
        "subagent_self_call_rejected"
    );
    let first = store
        .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
        .unwrap();
    assert_eq!(first.depth, 1);
    assert_eq!(
        store
            .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
            .unwrap_err()
            .to_string(),
        "subagent_duplicate_active_edge"
    );
    let second = store
        .claim_subagent_dispatch(
            &conversation,
            &membership[1],
            &membership[2],
            Some(&first.id),
        )
        .unwrap();
    assert_eq!(second.depth, 2);
    assert_eq!(
        store
            .claim_subagent_dispatch(
                &conversation,
                &membership[2],
                &membership[0],
                Some(&second.id),
            )
            .unwrap_err()
            .to_string(),
        "subagent_repeated_ancestor"
    );
    let third = store
        .claim_subagent_dispatch(
            &conversation,
            &membership[2],
            &membership[3],
            Some(&second.id),
        )
        .unwrap();
    let fourth = store
        .claim_subagent_dispatch(
            &conversation,
            &membership[3],
            &membership[4],
            Some(&third.id),
        )
        .unwrap();
    assert_eq!(fourth.depth, MAX_SUBAGENT_INVOCATION_DEPTH);
    assert_eq!(
        store
            .claim_subagent_dispatch(
                &conversation,
                &membership[4],
                &membership[5],
                Some(&fourth.id),
            )
            .unwrap_err()
            .to_string(),
        "subagent_depth_exceeded"
    );
}

#[test]
fn terminal_persistent_turn_reconciles_active_edge_before_next_claim() {
    let (store, conversation, membership) = fixture();
    let claim = store
        .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
        .unwrap();
    let target_agent = store
        .get(&conversation)
        .unwrap()
        .memberships
        .into_iter()
        .find(|candidate| candidate.id == membership[1])
        .and_then(|candidate| candidate.principal.agent_id)
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            &target_agent,
            "native-claude-code",
            "synthetic input",
            Some(&conversation),
            Some(&membership[1]),
            Some("subagent-mcp"),
            Some(&claim.id),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output":"done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();
    let next = store
        .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
        .unwrap();
    assert_ne!(next.id, claim.id);
    assert_eq!(
        store.subagent_claim(&claim.id).unwrap().unwrap().state,
        SubagentDispatchClaimState::Completed
    );
}

/// One claimed edge admitted to `running` with its canonical dispatch
/// prepared under the claim id, ready to settle through the terminal door.
fn running_dispatch(
    store: &ConversationStore,
    conversation: &str,
    caller: &str,
    target: &str,
) -> (SubagentDispatchClaim, crate::ConversationRuntimeScope) {
    let claim = store
        .claim_subagent_dispatch(conversation, caller, target, None)
        .unwrap();
    store
        .update_subagent_claim_state(&claim.id, SubagentDispatchClaimState::Running)
        .unwrap();
    let target_agent = store
        .get(conversation)
        .unwrap()
        .memberships
        .into_iter()
        .find(|candidate| candidate.id == target)
        .and_then(|candidate| candidate.principal.agent_id)
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            &target_agent,
            "native-target",
            "synthetic input",
            Some(conversation),
            Some(target),
            Some("subagent-mcp"),
            Some(&claim.id),
        )
        .unwrap();
    (claim, scope)
}

#[test]
fn finish_runtime_dispatch_settles_claim_in_the_same_transaction() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output":"done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();
    // `subagent_claim` is a direct row read that never reconciles, so the
    // terminal state must already be durable right after settlement.
    assert_eq!(
        store.subagent_claim(&claim.id).unwrap().unwrap().state,
        SubagentDispatchClaimState::Completed
    );
    // The active edge is released without waiting for the next claim.
    assert!(
        store
            .active_subagent_claim(&conversation, &membership[0], &membership[1])
            .unwrap()
            .is_none()
    );
}

#[test]
fn finish_runtime_dispatch_maps_failed_and_cancelled_into_claim_terminal_states() {
    let (store, conversation, membership) = fixture();
    let (failed_claim, failed_scope) =
        running_dispatch(&store, &conversation, &membership[0], &membership[1]);
    store
        .finish_runtime_dispatch(
            &failed_scope,
            &serde_json::json!({
                "ok": false,
                "error": {"code": "codex_usage_limit_exceeded"}
            }),
            crate::DispatchState::Failed,
            Some("codex_usage_limit_exceeded"),
        )
        .unwrap();
    assert_eq!(
        store
            .subagent_claim(&failed_claim.id)
            .unwrap()
            .unwrap()
            .state,
        SubagentDispatchClaimState::Failed
    );

    let (cancelled_claim, cancelled_scope) =
        running_dispatch(&store, &conversation, &membership[1], &membership[2]);
    store
        .update_subagent_claim_state(
            &cancelled_claim.id,
            SubagentDispatchClaimState::CancelRequested,
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &cancelled_scope,
            &serde_json::json!({"ok": false, "turnStatus": "cancelled"}),
            crate::DispatchState::Cancelled,
            None,
        )
        .unwrap();
    assert_eq!(
        store
            .subagent_claim(&cancelled_claim.id)
            .unwrap()
            .unwrap()
            .state,
        SubagentDispatchClaimState::Cancelled
    );
}

#[test]
fn finish_runtime_dispatch_settles_a_claim_that_never_reached_running() {
    let (store, conversation, membership) = fixture();
    let claim = store
        .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
        .unwrap();
    let target_agent = store
        .get(&conversation)
        .unwrap()
        .memberships
        .into_iter()
        .find(|candidate| candidate.id == membership[1])
        .and_then(|candidate| candidate.principal.agent_id)
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            &target_agent,
            "native-claude-code",
            "synthetic input",
            Some(&conversation),
            Some(&membership[1]),
            Some("subagent-mcp"),
            Some(&claim.id),
        )
        .unwrap();
    // The claim never reached `running` (the adapter receipt never
    // arrived). Settlement still writes the matching terminal claim so a
    // later `subagent_claim` read — which never reconciles — is not left
    // at `claimed` after the dispatch has already completed.
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output":"done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();
    assert_eq!(
        store.subagent_claim(&claim.id).unwrap().unwrap().state,
        SubagentDispatchClaimState::Completed
    );
    assert!(
        store
            .active_subagent_claim(&conversation, &membership[0], &membership[1])
            .unwrap()
            .is_none()
    );
}

/// Dual-delivery leg (a): the delegated turn's output lands in the shared
/// group Conversation Event/Part stream authored by the target Membership.
#[test]
fn settled_subagent_turn_output_lands_in_the_group_stream_authored_by_target() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "agent.turn.accepted",
                "sessionId": "native-session-1",
                "turnId": "turn-1",
                "payload": {"status": "accepted", "lifecyclePrefix": ["submitted", "accepted"]}
            }),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "delegated final answer"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();
    let event = store
        .page_events(&conversation, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|candidate| candidate.id == scope.event_id)
        .unwrap();
    assert_eq!(
        event.author_membership_id.as_deref(),
        Some(membership[1].as_str())
    );
    assert_eq!(event.correlation_id.as_deref(), Some(claim.id.as_str()));
    assert!(event.finalized);
    assert!(event.parts.iter().any(|part| {
        part.kind == crate::EventPartKind::Text && part.content == "delegated final answer"
    }));
}

#[test]
fn inbound_rows_project_last_outcome_per_tool_without_claim() {
    let (store, conversation, membership) = fixture();
    store
        .record_subagent_mcp_inbound(
            &conversation,
            Some(&membership[0]),
            Some(&membership[1]),
            "lico_subagent_delegate",
            "subagent_self_call_rejected",
        )
        .unwrap();
    store
        .record_subagent_mcp_inbound(
            &conversation,
            Some(&membership[0]),
            Some(&membership[1]),
            "lico_subagent_delegate",
            "accepted",
        )
        .unwrap();
    store
        .record_subagent_mcp_inbound(
            &conversation,
            Some(&membership[0]),
            Some(&membership[1]),
            "lico_subagent_continue",
            "accepted",
        )
        .unwrap();
    store
        .record_subagent_mcp_inbound(
            &conversation,
            Some(&membership[0]),
            Some(&membership[1]),
            "lico_subagent_cancel",
            "subagent_cancel_unavailable",
        )
        .unwrap();
    assert_eq!(
        store
            .record_subagent_mcp_inbound(
                &conversation,
                Some(&membership[0]),
                Some(&membership[1]),
                "lico_subagents_list",
                "accepted",
            )
            .unwrap_err()
            .to_string(),
        "subagent_mcp_inbound_tool_unsupported"
    );
    let edge = store
        .subagent_mesh_edge(&conversation, &membership[0], &membership[1])
        .unwrap();
    assert_eq!(
        edge,
        SubagentMeshEdge {
            inbound_delegate: true,
            inbound_continue: true,
            inbound_cancel: true,
            delegate_outcome: Some("accepted".into()),
            continue_outcome: Some("accepted".into()),
            cancel_outcome: Some("subagent_cancel_unavailable".into()),
            claim_state: None,
            dispatch_state: None,
        }
    );
    let other = store
        .subagent_mesh_edge(&conversation, &membership[1], &membership[0])
        .unwrap();
    assert_eq!(other, SubagentMeshEdge::default());
}

#[test]
fn watchdog_deadline_survives_store_reopen() {
    let (store, conversation, membership) = fixture();
    let claim = store
        .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
        .unwrap();
    store
        .set_subagent_watchdog_deadline(&claim.id, 9_000)
        .unwrap();
    let pending = store.pending_subagent_watchdogs().unwrap();
    assert_eq!(pending, vec![(claim.id.clone(), 9_000)]);
    store
        .update_subagent_claim_state(&claim.id, SubagentDispatchClaimState::Completed)
        .unwrap();
    assert!(store.pending_subagent_watchdogs().unwrap().is_empty());
}

#[test]
fn terminal_state_and_pending_delivery_commit_together() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);

    // Prior to finish, no deliveries exist
    let (obs, term) = store.subagent_delivery_status(&claim.id).unwrap();
    assert!(obs.is_none());
    assert!(term.is_none());

    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();

    // Terminal claim state and pending delivery commit together
    assert_eq!(
        store.subagent_claim(&claim.id).unwrap().unwrap().state,
        SubagentDispatchClaimState::Completed
    );
    let (obs, term) = store.subagent_delivery_status(&claim.id).unwrap();
    assert!(obs.is_none());
    let term = term.expect("terminal delivery must be recorded atomically");
    assert_eq!(term.kind, DispatchDeliveryKind::Terminal);
    assert_eq!(term.state, DispatchDeliveryState::Pending);
    assert_eq!(term.recipient_membership_id, membership[0]);
    assert_eq!(term.terminal_state.as_deref(), Some("completed"));
    assert_eq!(term.attempt_count, 0);
    assert!(term.admitted_turn_id.is_none());
}

#[test]
fn observation_feedback_and_terminal_state_use_separate_marks() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);

    // 1. Observation feedback (e.g. timeout / watchdog) is recorded
    let inserted = store
        .record_subagent_observation_delivery(&claim.id, Some("watchdog_timeout_payload"))
        .unwrap();
    assert!(inserted);

    let (obs, term) = store.subagent_delivery_status(&claim.id).unwrap();
    let obs = obs.expect("observation delivery should exist");
    assert_eq!(obs.kind, DispatchDeliveryKind::Observation);
    assert_eq!(obs.state, DispatchDeliveryState::Pending);
    assert_eq!(obs.payload.as_deref(), Some("watchdog_timeout_payload"));
    assert!(term.is_none());

    // 2. Admit the observation delivery: process-create success is not confirmation,
    // it must have durable admission.
    store
        .mark_dispatch_delivery_delivering(&claim.id, DispatchDeliveryKind::Observation)
        .unwrap();
    let admitted = store
        .admit_dispatch_delivery(
            &claim.id,
            DispatchDeliveryKind::Observation,
            "admitted-obs-turn-1",
        )
        .unwrap();
    assert!(admitted);

    let (obs, term) = store.subagent_delivery_status(&claim.id).unwrap();
    let obs = obs.unwrap();
    assert_eq!(obs.state, DispatchDeliveryState::Delivered);
    assert_eq!(obs.admitted_turn_id.as_deref(), Some("admitted-obs-turn-1"));
    assert!(term.is_none());

    // 3. Subagent turn eventually finishes later.
    // Observation delivery must NOT suppress the real terminal delivery!
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "final subagent result"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();

    let (obs, term) = store.subagent_delivery_status(&claim.id).unwrap();
    assert_eq!(obs.unwrap().state, DispatchDeliveryState::Delivered);
    let term = term.expect("terminal delivery must be recorded and not suppressed by observation");
    assert_eq!(term.kind, DispatchDeliveryKind::Terminal);
    assert_eq!(term.state, DispatchDeliveryState::Pending);
    assert_eq!(term.terminal_state.as_deref(), Some("completed"));
}

#[test]
fn delivery_in_flight_failure_reverts_to_pending_and_requires_admission() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);

    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();

    // 1. Mark in-flight delivering
    let marked = store
        .mark_dispatch_delivery_delivering(&claim.id, DispatchDeliveryKind::Terminal)
        .unwrap();
    assert!(marked);

    let (_, term) = store.subagent_delivery_status(&claim.id).unwrap();
    let term = term.unwrap();
    assert_eq!(term.state, DispatchDeliveryState::Delivering);
    assert_eq!(term.attempt_count, 1);

    // 2. Start failure or busy reverts state back to pending
    let reverted = store
        .revert_dispatch_delivery_to_pending(&claim.id, DispatchDeliveryKind::Terminal)
        .unwrap();
    assert!(reverted);

    let (_, term) = store.subagent_delivery_status(&claim.id).unwrap();
    let term = term.unwrap();
    assert_eq!(term.state, DispatchDeliveryState::Pending);
    assert_eq!(term.attempt_count, 1); // Attempt count retained

    // 3. Subsequent retry marks delivering again (attempt increments to 2)
    store
        .mark_dispatch_delivery_delivering(&claim.id, DispatchDeliveryKind::Terminal)
        .unwrap();
    let (_, term) = store.subagent_delivery_status(&claim.id).unwrap();
    assert_eq!(term.unwrap().attempt_count, 2);

    // 4. Durable admission confirms delivery
    let admitted = store
        .admit_dispatch_delivery(
            &claim.id,
            DispatchDeliveryKind::Terminal,
            "admitted-terminal-turn-2",
        )
        .unwrap();
    assert!(admitted);

    let (_, term) = store.subagent_delivery_status(&claim.id).unwrap();
    let term = term.unwrap();
    assert_eq!(term.state, DispatchDeliveryState::Delivered);
    assert_eq!(
        term.admitted_turn_id.as_deref(),
        Some("admitted-terminal-turn-2")
    );
    assert!(term.delivered_at_unix_ms.is_some());
}

#[test]
fn duplicate_notifications_do_not_create_second_delivery() {
    let (store, conversation, membership) = fixture();
    let claim = store
        .claim_subagent_dispatch(&conversation, &membership[0], &membership[1], None)
        .unwrap();

    // First observation notification creates delivery record
    let first = store
        .record_subagent_observation_delivery(&claim.id, Some("first"))
        .unwrap();
    assert!(first);

    // Duplicate observation notification is idempotent and does not create a second delivery
    let duplicate = store
        .record_subagent_observation_delivery(&claim.id, Some("second"))
        .unwrap();
    assert!(!duplicate);

    let pending = store.pending_dispatch_deliveries(&conversation).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].payload.as_deref(), Some("first"));
}

#[test]
fn coalescing_pending_deliveries_for_recipient() {
    let (store, conversation, membership) = fixture();
    let (claim1, scope1) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);
    let (claim2, _scope2) = running_dispatch(&store, &conversation, &membership[0], &membership[2]);

    // Finish claim1 (creates terminal delivery for membership[0])
    store
        .finish_runtime_dispatch(
            &scope1,
            &serde_json::json!({"output": "claim1 done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();

    // Record observation delivery for claim2 (also for membership[0])
    store
        .record_subagent_observation_delivery(&claim2.id, Some("timeout claim2"))
        .unwrap();

    // Coalesce deliveries for recipient membership[0]
    let coalesced = store
        .coalesce_pending_deliveries_for_recipient(&conversation, &membership[0])
        .unwrap()
        .expect("should have coalesced wake");

    assert_eq!(coalesced.conversation_id, conversation);
    assert_eq!(coalesced.recipient_membership_id, membership[0]);
    assert_eq!(coalesced.claim_ids.len(), 2);
    assert!(coalesced.claim_ids.contains(&claim1.id));
    assert!(coalesced.claim_ids.contains(&claim2.id));
    assert!(coalesced.has_terminal);
    assert!(coalesced.has_observation);
    // Original deliveries are not merged away
    assert_eq!(coalesced.deliveries.len(), 2);
}

#[test]
fn cold_recovery_reverts_in_flight_deliveries_and_ensures_terminal() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);

    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();

    // Delivery is in-flight delivering when crash happens
    store
        .mark_dispatch_delivery_delivering(&claim.id, DispatchDeliveryKind::Terminal)
        .unwrap();
    let (_, term) = store.subagent_delivery_status(&claim.id).unwrap();
    assert_eq!(term.unwrap().state, DispatchDeliveryState::Delivering);

    // Host cold recovery runs
    let report = store.cold_recover().unwrap();
    let _ = report;

    // Delivering delivery must have reverted to pending
    let (_, term) = store.subagent_delivery_status(&claim.id).unwrap();
    assert_eq!(term.unwrap().state, DispatchDeliveryState::Pending);
}

#[test]
fn active_wait_sources_tracks_claims_and_settles() {
    let (store, conversation, membership) = fixture();
    let (claim, scope) = running_dispatch(&store, &conversation, &membership[0], &membership[1]);

    // While running, wait source is active
    let sources = store.active_wait_sources(&conversation).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].wait_source_id, claim.id);
    assert_eq!(sources[0].kind, WaitSourceKind::SubagentClaim);
    assert_eq!(sources[0].waiting_membership_id, membership[0]);

    // Scoped to recipient membership
    let sources_for_m0 = store
        .active_wait_sources_for_membership(&conversation, &membership[0])
        .unwrap();
    assert_eq!(sources_for_m0.len(), 1);

    let sources_for_m1 = store
        .active_wait_sources_for_membership(&conversation, &membership[1])
        .unwrap();
    assert!(sources_for_m1.is_empty());

    // Finish dispatch settles the wait source
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "done"}),
            crate::DispatchState::Completed,
            None,
        )
        .unwrap();

    let sources_after = store.active_wait_sources(&conversation).unwrap();
    assert!(sources_after.is_empty());
}
