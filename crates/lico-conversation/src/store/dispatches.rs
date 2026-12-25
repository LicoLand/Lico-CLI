//! Membership-scoped dispatch repository boundary.

use super::{ConversationStore, StoreResult, new_id, now_ms, validate_identifier};
use crate::{
    CoalescedDispatchWake, ConversationDispatch, DispatchDeliveryKind, DispatchDeliveryRecord,
    DispatchDeliveryState, DispatchState, SubagentDispatchClaim, SubagentDispatchClaimState,
    SubagentMeshEdge, WaitSourceKind, WaitSourceRecord,
};
use anyhow::anyhow;
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Row, TransactionBehavior, params, params_from_iter};

/// The bounded multi-hop contract counts the direct edge as depth one.
pub const MAX_SUBAGENT_INVOCATION_DEPTH: u8 = 4;

/// Durable dispatch reads used to rebuild runtime state after host loss.
pub trait DispatchRepository {
    fn dispatch(&self, dispatch_id: &str) -> StoreResult<Option<ConversationDispatch>>;
    fn latest_resumable(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<ConversationDispatch>>;
    fn subagent_claim(&self, dispatch_id: &str) -> StoreResult<Option<SubagentDispatchClaim>>;
}

impl DispatchRepository for ConversationStore {
    fn dispatch(&self, dispatch_id: &str) -> StoreResult<Option<ConversationDispatch>> {
        self.dispatch_record(dispatch_id)
    }

    fn latest_resumable(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<ConversationDispatch>> {
        self.latest_resumable_dispatch(conversation_id, membership_id)
    }

    fn subagent_claim(&self, dispatch_id: &str) -> StoreResult<Option<SubagentDispatchClaim>> {
        ConversationStore::subagent_claim(self, dispatch_id)
    }
}

impl ConversationStore {
    /// Atomically validate both active Agent Memberships, server-owned lineage,
    /// depth and duplicate-edge admission before any adapter effect can start.
    pub fn claim_subagent_dispatch(
        &self,
        conversation_id: &str,
        caller_membership_id: &str,
        target_membership_id: &str,
        parent_dispatch_id: Option<&str>,
    ) -> StoreResult<SubagentDispatchClaim> {
        let _arrival = self.admit_arrival()?;
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(caller_membership_id, "caller_membership_id")?;
        validate_identifier(target_membership_id, "target_membership_id")?;
        if caller_membership_id == target_membership_id {
            return Err(anyhow!("subagent_self_call_rejected"));
        }
        if let Some(parent) = parent_dispatch_id {
            validate_identifier(parent, "parent_dispatch_id")?;
        }

        let dispatch_id = new_id("subagent");
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

            for membership_id in [caller_membership_id, target_membership_id] {
                let admitted: Option<i64> = transaction
                    .query_row(
                        "SELECT 1 FROM memberships m JOIN principals p ON p.id=m.principal_id
                         WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active'
                           AND p.kind='agent' AND p.agent_id IS NOT NULL",
                        params![membership_id, conversation_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if admitted.is_none() {
                    return Err(anyhow!(if membership_id == caller_membership_id {
                        "subagent_caller_membership_inactive"
                    } else {
                        "subagent_target_membership_inactive"
                    }));
                }
            }

            reconcile_subagent_claims(&transaction, conversation_id)?;

            let duplicate: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM subagent_dispatch_claims
                 WHERE conversation_id=?1 AND caller_membership_id=?2
                   AND target_membership_id=?3 AND state IN (
                     'claimed','running','cancel-requested','reconciliation-required'
                   ))",
                params![conversation_id, caller_membership_id, target_membership_id],
                |row| row.get(0),
            )?;
            if duplicate {
                return Err(anyhow!("subagent_duplicate_active_edge"));
            }

            let mut depth = 1_u8;
            if let Some(parent_dispatch_id) = parent_dispatch_id {
                let mut cursor = Some(parent_dispatch_id.to_owned());
                let mut first = true;
                let mut observed = std::collections::BTreeSet::new();
                while let Some(parent_id) = cursor.take() {
                    if !observed.insert(parent_id.clone()) {
                        return Err(anyhow!("subagent_lineage_cycle"));
                    }
                    let parent: Option<(String, String, String, Option<String>, i64)> = transaction
                        .query_row(
                            "SELECT conversation_id, caller_membership_id,
                                    target_membership_id, parent_dispatch_id, depth
                             FROM subagent_dispatch_claims WHERE id=?1",
                            params![parent_id],
                            |row| {
                                Ok((
                                    row.get(0)?,
                                    row.get(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                ))
                            },
                        )
                        .optional()?;
                    let Some((
                        parent_conversation,
                        ancestor_caller,
                        ancestor_target,
                        next,
                        parent_depth,
                    )) = parent
                    else {
                        return Err(anyhow!("subagent_parent_dispatch_unavailable"));
                    };
                    if parent_conversation != conversation_id {
                        return Err(anyhow!("subagent_cross_conversation_rejected"));
                    }
                    if first && ancestor_target != caller_membership_id {
                        return Err(anyhow!("subagent_lineage_caller_mismatch"));
                    }
                    if ancestor_caller == target_membership_id
                        || ancestor_target == target_membership_id
                    {
                        return Err(anyhow!("subagent_repeated_ancestor"));
                    }
                    if first {
                        let next_depth = parent_depth
                            .checked_add(1)
                            .ok_or_else(|| anyhow!("subagent_depth_exceeded"))?;
                        depth = u8::try_from(next_depth)
                            .map_err(|_| anyhow!("subagent_depth_exceeded"))?;
                    }
                    first = false;
                    cursor = next;
                }
            }
            if depth > MAX_SUBAGENT_INVOCATION_DEPTH {
                return Err(anyhow!("subagent_depth_exceeded"));
            }

            transaction.execute(
                "INSERT INTO subagent_dispatch_claims(
                   id, conversation_id, caller_membership_id, target_membership_id,
                   parent_dispatch_id, depth, state, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    dispatch_id,
                    conversation_id,
                    caller_membership_id,
                    target_membership_id,
                    parent_dispatch_id,
                    i64::from(depth),
                    super::lifecycle::initial_claim().as_str(),
                    now,
                ],
            )?;
            transaction.commit()?;
            Ok(SubagentDispatchClaim {
                id: dispatch_id,
                conversation_id: conversation_id.to_owned(),
                caller_membership_id: caller_membership_id.to_owned(),
                target_membership_id: target_membership_id.to_owned(),
                parent_dispatch_id: parent_dispatch_id.map(str::to_owned),
                depth,
                state: SubagentDispatchClaimState::Claimed,
                created_at_unix_ms: now,
                updated_at_unix_ms: now,
            })
        })
    }

    pub fn subagent_claim(&self, dispatch_id: &str) -> StoreResult<Option<SubagentDispatchClaim>> {
        validate_identifier(dispatch_id, "dispatch_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT id, conversation_id, caller_membership_id,
                            target_membership_id, parent_dispatch_id, depth, state,
                            created_at, updated_at
                     FROM subagent_dispatch_claims WHERE id=?1",
                    params![dispatch_id],
                    claim_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn active_subagent_claim(
        &self,
        conversation_id: &str,
        caller_membership_id: &str,
        target_membership_id: &str,
    ) -> StoreResult<Option<SubagentDispatchClaim>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(caller_membership_id, "caller_membership_id")?;
        validate_identifier(target_membership_id, "target_membership_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            reconcile_subagent_claims(&transaction, conversation_id)?;
            let claim = transaction
                .query_row(
                    "SELECT id, conversation_id, caller_membership_id,
                            target_membership_id, parent_dispatch_id, depth, state,
                            created_at, updated_at
                     FROM subagent_dispatch_claims
                     WHERE conversation_id=?1 AND caller_membership_id=?2
                       AND target_membership_id=?3 AND state IN (
                         'claimed','running','cancel-requested','reconciliation-required'
                       )
                     ORDER BY updated_at DESC, id DESC LIMIT 1",
                    params![conversation_id, caller_membership_id, target_membership_id],
                    claim_from_row,
                )
                .optional()?;
            transaction.commit()?;
            Ok(claim)
        })
    }

    pub fn update_subagent_claim_state(
        &self,
        dispatch_id: &str,
        next: SubagentDispatchClaimState,
    ) -> StoreResult<()> {
        validate_identifier(dispatch_id, "dispatch_id")?;
        self.with_connection(|connection| {
            let current: Option<String> = connection
                .query_row(
                    "SELECT state FROM subagent_dispatch_claims WHERE id=?1",
                    params![dispatch_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current) = current else {
                return Err(anyhow!("subagent_dispatch_not_found"));
            };
            if !super::lifecycle::valid_claim_transition(&current, next) {
                return Err(anyhow!("subagent_dispatch_transition_invalid"));
            }
            connection.execute(
                "UPDATE subagent_dispatch_claims SET state=?2, updated_at=?3 WHERE id=?1",
                params![dispatch_id, next.as_str(), now_ms()],
            )?;
            if matches!(
                next,
                SubagentDispatchClaimState::Completed
                    | SubagentDispatchClaimState::Failed
                    | SubagentDispatchClaimState::Cancelled
            ) {
                connection.execute(
                    "UPDATE subagent_dispatch_claims
                     SET watchdog_deadline_unix_ms=NULL, updated_at=?2
                     WHERE id=?1",
                    params![dispatch_id, now_ms()],
                )?;
            }
            Ok(())
        })
    }

    pub fn set_subagent_watchdog_deadline(
        &self,
        dispatch_id: &str,
        deadline_unix_ms: i64,
    ) -> StoreResult<()> {
        validate_identifier(dispatch_id, "dispatch_id")?;
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE subagent_dispatch_claims
                 SET watchdog_deadline_unix_ms=?2, updated_at=?3
                 WHERE id=?1 AND state IN (
                   'claimed','running','cancel-requested','reconciliation-required'
                 )",
                params![dispatch_id, deadline_unix_ms, now_ms()],
            )?;
            if changed == 0 {
                return Err(anyhow!("subagent_dispatch_not_found"));
            }
            Ok(())
        })
    }

    pub fn clear_subagent_watchdog_deadline(&self, dispatch_id: &str) -> StoreResult<()> {
        validate_identifier(dispatch_id, "dispatch_id")?;
        self.with_connection(|connection| {
            connection.execute(
                "UPDATE subagent_dispatch_claims
                 SET watchdog_deadline_unix_ms=NULL, updated_at=?2
                 WHERE id=?1",
                params![dispatch_id, now_ms()],
            )?;
            Ok(())
        })
    }

    /// Non-terminal claims that still own a durable watchdog deadline.
    /// Host boot re-arms these so a restart cannot drop timeout callbacks.
    pub fn pending_subagent_watchdogs(&self) -> StoreResult<Vec<(String, i64)>> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, watchdog_deadline_unix_ms FROM subagent_dispatch_claims
                 WHERE watchdog_deadline_unix_ms IS NOT NULL
                   AND state IN (
                     'claimed','running','cancel-requested','reconciliation-required'
                   )
                 ORDER BY watchdog_deadline_unix_ms ASC, id ASC",
            )?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    pub fn record_subagent_mcp_inbound(
        &self,
        conversation_id: &str,
        caller_membership_id: Option<&str>,
        target_membership_id: Option<&str>,
        tool: &str,
        outcome: &str,
    ) -> StoreResult<()> {
        validate_identifier(conversation_id, "conversation_id")?;
        if !matches!(
            tool,
            "lico_subagent_delegate" | "lico_subagent_continue" | "lico_subagent_cancel"
        ) {
            return Err(anyhow!("subagent_mcp_inbound_tool_unsupported"));
        }
        if outcome.trim().is_empty() || outcome.len() > 128 {
            return Err(anyhow!("subagent_mcp_inbound_outcome_invalid"));
        }
        if let Some(caller) = caller_membership_id {
            validate_identifier(caller, "caller_membership_id")?;
        }
        if let Some(target) = target_membership_id {
            validate_identifier(target, "target_membership_id")?;
        }
        let id = new_id("mcp-in");
        let now = now_ms();
        self.with_connection(|connection| {
            connection.execute(
                "INSERT INTO subagent_mcp_inbound(
                   id, conversation_id, caller_membership_id, target_membership_id,
                   tool, outcome, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    conversation_id,
                    caller_membership_id,
                    target_membership_id,
                    tool,
                    outcome,
                    now
                ],
            )?;
            Ok(())
        })
    }

    pub fn subagent_mesh_edge(
        &self,
        conversation_id: &str,
        caller_membership_id: &str,
        target_membership_id: &str,
    ) -> StoreResult<SubagentMeshEdge> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(caller_membership_id, "caller_membership_id")?;
        validate_identifier(target_membership_id, "target_membership_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            reconcile_subagent_claims(&transaction, conversation_id)?;
            let mut inbound = SubagentMeshEdge::default();
            {
                let mut statement = transaction.prepare(
                    "SELECT tool, outcome FROM subagent_mcp_inbound
                     WHERE conversation_id=?1 AND caller_membership_id=?2
                       AND target_membership_id=?3
                     ORDER BY created_at ASC, id ASC",
                )?;
                let rows = statement.query_map(
                    params![conversation_id, caller_membership_id, target_membership_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?;
                for row in rows {
                    let (tool, outcome) = row?;
                    match tool.as_str() {
                        "lico_subagent_delegate" => {
                            inbound.inbound_delegate = true;
                            inbound.delegate_outcome = Some(outcome);
                        }
                        "lico_subagent_continue" => {
                            inbound.inbound_continue = true;
                            inbound.continue_outcome = Some(outcome);
                        }
                        "lico_subagent_cancel" => {
                            inbound.inbound_cancel = true;
                            inbound.cancel_outcome = Some(outcome);
                        }
                        _ => {}
                    }
                }
            }
            inbound.claim_state = transaction
                .query_row(
                    "SELECT state FROM subagent_dispatch_claims
                     WHERE conversation_id=?1 AND caller_membership_id=?2
                       AND target_membership_id=?3
                     ORDER BY updated_at DESC, id DESC LIMIT 1",
                    params![conversation_id, caller_membership_id, target_membership_id],
                    |row| row.get(0),
                )
                .optional()?;
            inbound.dispatch_state = transaction
                .query_row(
                    "SELECT d.state FROM conversation_dispatches d
                     JOIN subagent_dispatch_claims c ON d.id=c.id
                     WHERE c.conversation_id=?1 AND c.caller_membership_id=?2
                       AND c.target_membership_id=?3
                     ORDER BY c.updated_at DESC, c.id DESC LIMIT 1",
                    params![conversation_id, caller_membership_id, target_membership_id],
                    |row| row.get(0),
                )
                .optional()?;
            transaction.commit()?;
            Ok(inbound)
        })
    }

    /// Record an observation feedback delivery (e.g. timeout / watchdog deadline)
    /// for a subagent claim. Observation feedback uses a mark distinct from the
    /// terminal state mark; they never share a single fired flag.
    pub fn record_subagent_observation_delivery(
        &self,
        claim_id: &str,
        payload: Option<&str>,
    ) -> StoreResult<bool> {
        validate_identifier(claim_id, "claim_id")?;
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let claim_info: Option<(String, String)> = transaction
                .query_row(
                    "SELECT conversation_id, caller_membership_id FROM subagent_dispatch_claims WHERE id=?1",
                    params![claim_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((conversation_id, caller_membership_id)) = claim_info else {
                return Err(anyhow!("subagent_dispatch_not_found"));
            };
            let inserted = record_pending_delivery_in_tx(
                &transaction,
                claim_id,
                DispatchDeliveryKind::Observation,
                &conversation_id,
                &caller_membership_id,
                None,
                payload,
                now,
            )?;
            transaction.commit()?;
            Ok(inserted)
        })
    }

    /// Read the separate observation and terminal delivery marks for a claim.
    pub fn subagent_delivery_status(
        &self,
        claim_id: &str,
    ) -> StoreResult<(
        Option<DispatchDeliveryRecord>,
        Option<DispatchDeliveryRecord>,
    )> {
        validate_identifier(claim_id, "claim_id")?;
        self.with_connection(|connection| {
            let mut observation = None;
            let mut terminal = None;
            let mut statement = connection.prepare(
                "SELECT claim_id, kind, conversation_id, recipient_membership_id, state,
                        terminal_state, payload, attempt_count, created_at, updated_at,
                        delivered_at, admitted_turn_id
                 FROM subagent_dispatch_deliveries WHERE claim_id=?1",
            )?;
            let rows = statement.query_map(params![claim_id], delivery_record_from_row)?;
            for row in rows {
                let record = row?;
                match record.kind {
                    DispatchDeliveryKind::Observation => observation = Some(record),
                    DispatchDeliveryKind::Terminal => terminal = Some(record),
                }
            }
            Ok((observation, terminal))
        })
    }

    /// Read all pending dispatch deliveries across one conversation.
    pub fn pending_dispatch_deliveries(
        &self,
        conversation_id: &str,
    ) -> StoreResult<Vec<DispatchDeliveryRecord>> {
        validate_identifier(conversation_id, "conversation_id")?;
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT claim_id, kind, conversation_id, recipient_membership_id, state,
                        terminal_state, payload, attempt_count, created_at, updated_at,
                        delivered_at, admitted_turn_id
                 FROM subagent_dispatch_deliveries
                 WHERE conversation_id=?1 AND state='pending'
                 ORDER BY updated_at ASC, claim_id ASC",
            )?;
            let rows = statement.query_map(params![conversation_id], delivery_record_from_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    /// Read pending dispatch deliveries for a specific recipient membership.
    pub fn pending_dispatch_deliveries_for_recipient(
        &self,
        conversation_id: &str,
        recipient_membership_id: &str,
    ) -> StoreResult<Vec<DispatchDeliveryRecord>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(recipient_membership_id, "recipient_membership_id")?;
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT claim_id, kind, conversation_id, recipient_membership_id, state,
                        terminal_state, payload, attempt_count, created_at, updated_at,
                        delivered_at, admitted_turn_id
                 FROM subagent_dispatch_deliveries
                 WHERE conversation_id=?1 AND recipient_membership_id=?2 AND state='pending'
                 ORDER BY updated_at ASC, claim_id ASC",
            )?;
            let rows = statement.query_map(
                params![conversation_id, recipient_membership_id],
                delivery_record_from_row,
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }

    /// Coalesce multiple pending notifications for one recipient membership into
    /// a single logical wake without merging away original events.
    pub fn coalesce_pending_deliveries_for_recipient(
        &self,
        conversation_id: &str,
        recipient_membership_id: &str,
    ) -> StoreResult<Option<CoalescedDispatchWake>> {
        let pending = self
            .pending_dispatch_deliveries_for_recipient(conversation_id, recipient_membership_id)?;
        if pending.is_empty() {
            return Ok(None);
        }
        let mut claim_ids = Vec::new();
        let mut has_terminal = false;
        let mut has_observation = false;
        for record in &pending {
            if !claim_ids.contains(&record.claim_id) {
                claim_ids.push(record.claim_id.clone());
            }
            match record.kind {
                DispatchDeliveryKind::Terminal => has_terminal = true,
                DispatchDeliveryKind::Observation => has_observation = true,
            }
        }
        Ok(Some(CoalescedDispatchWake {
            conversation_id: conversation_id.to_owned(),
            recipient_membership_id: recipient_membership_id.to_owned(),
            claim_ids,
            has_terminal,
            has_observation,
            deliveries: pending,
        }))
    }

    /// Mark a dispatch delivery as in-flight delivering. Increments attempt_count.
    pub fn mark_dispatch_delivery_delivering(
        &self,
        claim_id: &str,
        kind: DispatchDeliveryKind,
    ) -> StoreResult<bool> {
        validate_identifier(claim_id, "claim_id")?;
        let now = now_ms();
        let next = super::lifecycle::begin_delivery();
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE subagent_dispatch_deliveries
                 SET state=?3, attempt_count=attempt_count+1, updated_at=?4
                 WHERE claim_id=?1 AND kind=?2 AND state=?5",
                params![
                    claim_id,
                    kind.as_str(),
                    next.as_str(),
                    now,
                    DispatchDeliveryState::Pending.as_str()
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// Start failure, busy, or error reverts delivery state back to pending
    /// so the delivery is not lost.
    pub fn revert_dispatch_delivery_to_pending(
        &self,
        claim_id: &str,
        kind: DispatchDeliveryKind,
    ) -> StoreResult<bool> {
        validate_identifier(claim_id, "claim_id")?;
        let now = now_ms();
        let next = super::lifecycle::retry_delivery();
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE subagent_dispatch_deliveries
                 SET state=?3, updated_at=?4
                 WHERE claim_id=?1 AND kind=?2 AND state=?5",
                params![
                    claim_id,
                    kind.as_str(),
                    next.as_str(),
                    now,
                    DispatchDeliveryState::Delivering.as_str()
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// Assistant turn is associated with delivery success only after durable
    /// admission. Process-create success is not confirmation.
    pub fn admit_dispatch_delivery(
        &self,
        claim_id: &str,
        kind: DispatchDeliveryKind,
        admitted_turn_id: &str,
    ) -> StoreResult<bool> {
        validate_identifier(claim_id, "claim_id")?;
        validate_identifier(admitted_turn_id, "admitted_turn_id")?;
        let now = now_ms();
        let pending_next = super::lifecycle::admit_delivery(DispatchDeliveryState::Pending)
            .expect("configured pending delivery can be admitted");
        let delivering_next = super::lifecycle::admit_delivery(DispatchDeliveryState::Delivering)
            .expect("configured in-flight delivery can be admitted");
        debug_assert_eq!(pending_next, delivering_next);
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE subagent_dispatch_deliveries
                 SET state=?3, delivered_at=?4, admitted_turn_id=?5, updated_at=?4
                 WHERE claim_id=?1 AND kind=?2 AND state IN (?6,?7)",
                params![
                    claim_id,
                    kind.as_str(),
                    pending_next.as_str(),
                    now,
                    admitted_turn_id,
                    DispatchDeliveryState::Pending.as_str(),
                    DispatchDeliveryState::Delivering.as_str()
                ],
            )?;
            Ok(changed > 0)
        })
    }

    /// Active wait sources (subagent claims and direct turns) in this conversation.
    pub fn active_wait_sources(&self, conversation_id: &str) -> StoreResult<Vec<WaitSourceRecord>> {
        validate_identifier(conversation_id, "conversation_id")?;
        self.with_connection(|connection| {
            let mut sources = Vec::new();

            // 1. Subagent claims
            {
                let mut statement = connection.prepare(
                    "SELECT id, conversation_id, caller_membership_id, target_membership_id,
                            state, created_at, updated_at
                     FROM subagent_dispatch_claims
                     WHERE conversation_id=?1
                       AND state IN ('claimed','running','cancel-requested','reconciliation-required')
                     ORDER BY created_at ASC, id ASC",
                )?;
                let rows = statement.query_map(params![conversation_id], |row| {
                    Ok(WaitSourceRecord {
                        wait_source_id: row.get(0)?,
                        kind: WaitSourceKind::SubagentClaim,
                        conversation_id: row.get(1)?,
                        waiting_membership_id: row.get(2)?,
                        target_membership_id: Some(row.get(3)?),
                        state: row.get(4)?,
                        created_at_unix_ms: Some(row.get(5)?),
                        updated_at_unix_ms: Some(row.get(6)?),
                        is_terminal: false,
                    })
                })?;
                for row in rows {
                    sources.push(row?);
                }
            }

            // 2. Direct turns (the table records no timestamps; leave them
            // absent rather than fabricating zero values)
            {
                let mut statement = connection.prepare(
                    "SELECT id, conversation_id, membership_id, state, ordinal
                     FROM direct_turns
                     WHERE conversation_id=?1 AND state IN ('pending','claimed','running')
                     ORDER BY ordinal ASC, id ASC",
                )?;
                let rows = statement.query_map(params![conversation_id], |row| {
                    Ok(WaitSourceRecord {
                        wait_source_id: row.get(0)?,
                        kind: WaitSourceKind::DirectTurn,
                        conversation_id: row.get(1)?,
                        waiting_membership_id: row.get(2)?,
                        target_membership_id: None,
                        state: row.get(3)?,
                        created_at_unix_ms: None,
                        updated_at_unix_ms: None,
                        is_terminal: false,
                    })
                })?;
                for row in rows {
                    sources.push(row?);
                }
            }

            Ok(sources)
        })
    }

    /// Active wait sources where the given membership is the waiting party.
    pub fn active_wait_sources_for_membership(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Vec<WaitSourceRecord>> {
        let all = self.active_wait_sources(conversation_id)?;
        Ok(all
            .into_iter()
            .filter(|s| s.waiting_membership_id == membership_id)
            .collect())
    }
}

#[cfg(test)]
#[path = "dispatches_tests.rs"]
mod tests;

#[path = "dispatches_queries.rs"]
mod queries;
use queries::{
    claim_from_row, delivery_record_from_row, reconcile_subagent_claims,
    record_pending_delivery_in_tx,
};
pub(super) use queries::{reconcile_terminal_subagent_claims, writeback_subagent_claim_terminal};
