use super::*;

pub(super) fn delivery_record_from_row(row: &Row<'_>) -> rusqlite::Result<DispatchDeliveryRecord> {
    let claim_id: String = row.get(0)?;
    let kind_str: String = row.get(1)?;
    let conversation_id: String = row.get(2)?;
    let recipient_membership_id: String = row.get(3)?;
    let state_str: String = row.get(4)?;
    let terminal_state: Option<String> = row.get(5)?;
    let payload: Option<String> = row.get(6)?;
    let attempt_count: u32 = row.get(7)?;
    let created_at_unix_ms: i64 = row.get(8)?;
    let updated_at_unix_ms: i64 = row.get(9)?;
    let delivered_at_unix_ms: Option<i64> = row.get(10)?;
    let admitted_turn_id: Option<String> = row.get(11)?;

    let kind = DispatchDeliveryKind::from_wire(&kind_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid delivery kind",
            )),
        )
    })?;
    let state = DispatchDeliveryState::from_wire(&state_str).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid delivery state",
            )),
        )
    })?;

    Ok(DispatchDeliveryRecord {
        claim_id,
        kind,
        conversation_id,
        recipient_membership_id,
        state,
        terminal_state,
        payload,
        attempt_count,
        created_at_unix_ms,
        updated_at_unix_ms,
        delivered_at_unix_ms,
        admitted_turn_id,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_pending_delivery_in_tx(
    transaction: &impl super::super::CountedSqlite,
    claim_id: &str,
    kind: DispatchDeliveryKind,
    conversation_id: &str,
    recipient_membership_id: &str,
    terminal_state: Option<&str>,
    payload: Option<&str>,
    now: i64,
) -> StoreResult<bool> {
    let existing_state: Option<String> = transaction
        .query_row(
            "SELECT state FROM subagent_dispatch_deliveries WHERE claim_id=?1 AND kind=?2",
            params![claim_id, kind.as_str()],
            |row| row.get(0),
        )
        .optional()?;

    if existing_state.is_some() {
        return Ok(false);
    }

    transaction.execute(
        "INSERT INTO subagent_dispatch_deliveries
         (claim_id, kind, conversation_id, recipient_membership_id, state, terminal_state, payload, attempt_count, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?8)",
        params![
            claim_id,
            kind.as_str(),
            conversation_id,
            recipient_membership_id,
            super::super::lifecycle::initial_delivery().as_str(),
            terminal_state,
            payload,
            now,
        ],
    )?;
    Ok(true)
}

/// Project terminal PersistentTurn state back into the private lineage claim.
/// This is reconciliation, not a second terminal authority: the canonical
/// `conversation_dispatches` row is the source and this claim only controls
/// admission of the next edge.
pub(super) fn reconcile_subagent_claims(
    transaction: &super::super::CountedTransaction<'_>,
    conversation_id: &str,
) -> StoreResult<()> {
    let transitions = super::super::lifecycle::claim_reconciliation_transitions(false);
    reconcile_claim_set(transaction, &transitions, Some(conversation_id), now_ms())
}

/// Host-open writeback: a crash can fail the canonical dispatch while the
/// lineage claim is still `running`. `subagent_claim` never reconciles, so
/// this pass must settle every open claim whose dispatch is already terminal.
pub(in super::super) fn reconcile_terminal_subagent_claims(
    transaction: &impl super::super::CountedSqlite,
) -> StoreResult<()> {
    let now = now_ms();
    let transitions = super::super::lifecycle::claim_reconciliation_transitions(true);
    reconcile_claim_set(transaction, &transitions, None, now)?;
    // Ensure every terminal claim has a recorded pending delivery if not already recorded.
    transaction.execute(
        "INSERT OR IGNORE INTO subagent_dispatch_deliveries
         (claim_id, kind, conversation_id, recipient_membership_id, state, terminal_state, payload, attempt_count, created_at, updated_at)
         SELECT c.id, 'terminal', c.conversation_id, c.caller_membership_id, ?1, c.state, NULL, 0, ?2, ?2
         FROM subagent_dispatch_claims c
         WHERE c.state IN ('completed', 'failed', 'cancelled')",
        params![
            super::super::lifecycle::initial_delivery().as_str(),
            now
        ],
    )?;
    // Host recovery resets any interrupted 'delivering' status back to 'pending'.
    let pending = super::super::lifecycle::retry_delivery();
    transaction.execute(
        "UPDATE subagent_dispatch_deliveries
         SET state=?1, updated_at=?2
         WHERE state=?3",
        params![
            pending.as_str(),
            now,
            DispatchDeliveryState::Delivering.as_str()
        ],
    )?;
    Ok(())
}

/// Update every eligible claim in one statement. The CTE is a small bounded
/// projection of generated machine transitions; claim rows are never
/// materialized into Rust or updated one at a time.
pub(super) fn reconcile_claim_set(
    transaction: &impl super::super::CountedSqlite,
    transitions: &[(&str, &str, &str)],
    conversation_id: Option<&str>,
    now: i64,
) -> StoreResult<()> {
    if transitions.is_empty() {
        return Ok(());
    }

    let values_clause = (0..transitions.len())
        .map(|index| {
            let first = index * 3 + 1;
            format!("(?{first}, ?{}, ?{})", first + 1, first + 2)
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut values = Vec::with_capacity(transitions.len() * 3 + 2);
    for (claim_state, dispatch_state, next_state) in transitions {
        values.push(Value::Text((*claim_state).to_owned()));
        values.push(Value::Text((*dispatch_state).to_owned()));
        values.push(Value::Text((*next_state).to_owned()));
    }
    let now_parameter = values.len() + 1;
    values.push(Value::Integer(now));
    let conversation_filter = if let Some(conversation_id) = conversation_id {
        let parameter = values.len() + 1;
        values.push(Value::Text(conversation_id.to_owned()));
        format!(" AND conversation_id=?{parameter}")
    } else {
        String::new()
    };
    let sql = format!(
        "WITH transitions(claim_state, dispatch_state, next_state) AS (VALUES {values_clause})
         UPDATE subagent_dispatch_claims
         SET state=(
               SELECT transitions.next_state
               FROM transitions
               JOIN conversation_dispatches d
                 ON d.id=subagent_dispatch_claims.id
               WHERE transitions.claim_state=subagent_dispatch_claims.state
                 AND transitions.dispatch_state=d.state
             ),
             updated_at=?{now_parameter}
         WHERE EXISTS (
               SELECT 1
               FROM transitions
               JOIN conversation_dispatches d
                 ON d.id=subagent_dispatch_claims.id
               WHERE transitions.claim_state=subagent_dispatch_claims.state
                 AND transitions.dispatch_state=d.state
             ){conversation_filter}"
    );
    transaction.execute(&sql, params_from_iter(values))?;
    Ok(())
}

/// Eager terminal writeback for one settled dispatch. When the canonical
/// `conversation_dispatches` row reaches a terminal state, the lineage claim
/// sharing the dispatch id moves to the matching claim state inside the same
/// transaction. A missing claim or a transition that
/// the configured operational lifecycle forbids is left to the reconciler instead
/// of failing the settlement.
pub(in super::super) fn writeback_subagent_claim_terminal(
    transaction: &super::super::CountedTransaction<'_>,
    dispatch_id: &str,
    state: DispatchState,
) -> StoreResult<()> {
    let claim_info: Option<(String, String, String)> = transaction
        .query_row(
            "SELECT state, conversation_id, caller_membership_id FROM subagent_dispatch_claims WHERE id=?1",
            params![dispatch_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((current, conversation_id, caller_membership_id)) = claim_info else {
        return Ok(());
    };
    let Some(next) = super::super::lifecycle::settle_claim(&current, state) else {
        return Ok(());
    };
    let now = now_ms();
    transaction.execute(
        "UPDATE subagent_dispatch_claims SET state=?2, updated_at=?3 WHERE id=?1",
        params![dispatch_id, next.as_str(), now],
    )?;
    record_pending_delivery_in_tx(
        transaction,
        dispatch_id,
        DispatchDeliveryKind::Terminal,
        &conversation_id,
        &caller_membership_id,
        Some(next.as_str()),
        None,
        now,
    )?;
    Ok(())
}

pub(super) fn claim_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SubagentDispatchClaim> {
    let state: String = row.get(6)?;
    let state =
        SubagentDispatchClaimState::from_name(&state).ok_or(rusqlite::Error::InvalidQuery)?;
    let depth: i64 = row.get(5)?;
    let depth =
        u8::try_from(depth).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(5, depth))?;
    Ok(SubagentDispatchClaim {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        caller_membership_id: row.get(2)?,
        target_membership_id: row.get(3)?,
        parent_dispatch_id: row.get(4)?,
        depth,
        state,
        created_at_unix_ms: row.get(7)?,
        updated_at_unix_ms: row.get(8)?,
    })
}
