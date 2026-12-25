use super::*;

pub(super) fn insert_import_entry(
    connection: &impl CountedSqlite,
    conversation: &Conversation,
    events: &[ConversationEvent],
) -> StoreResult<()> {
    for membership in &conversation.memberships {
        let principal = &membership.principal;
        let existing: Option<(String, String, Option<String>, i64)> = connection
            .query_row(
                "SELECT kind, display_name, agent_id, created_at FROM principals WHERE id=?1",
                params![principal.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let expected = (
            enum_wire(principal.kind)?,
            principal.display_name.clone(),
            principal.agent_id.clone(),
            principal.created_at_unix_ms,
        );
        if existing.as_ref().is_some_and(|value| value != &expected) {
            return Err(anyhow!("conversation_import_principal_conflict"));
        }
        connection.execute(
            "INSERT INTO principals(id, kind, display_name, agent_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(id) DO NOTHING",
            params![
                principal.id,
                expected.0,
                principal.display_name,
                principal.agent_id,
                principal.created_at_unix_ms,
            ],
        )?;
    }
    connection.execute(
        "INSERT INTO conversations(
           id, title, archived, pinned, is_group, strategy_revision,
           revision, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            conversation.id,
            conversation.title,
            conversation.archived as i64,
            conversation.pinned as i64,
            conversation.is_group as i64,
            conversation.strategy_revision,
            conversation.revision,
            conversation.created_at_unix_ms,
            conversation.updated_at_unix_ms,
        ],
    )?;
    for membership in &conversation.memberships {
        connection.execute(
            "INSERT INTO memberships(
               id, conversation_id, principal_id, access, status, joined_at, left_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                membership.id,
                conversation.id,
                membership.principal.id,
                enum_wire(membership.access)?,
                enum_wire(membership.status)?,
                membership.joined_at_unix_ms,
                membership.left_at_unix_ms,
            ],
        )?;
    }
    for event in events {
        connection.execute(
            "INSERT INTO events(
               id, conversation_id, sequence, author_membership_id, kind,
               causation_id, correlation_id, created_at, finalized
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event.id,
                conversation.id,
                event.sequence,
                event.author_membership_id,
                enum_wire(event.kind)?,
                event.causation_id,
                event.correlation_id,
                event.created_at_unix_ms,
                event.finalized as i64,
            ],
        )?;
        for part in &event.parts {
            connection.execute(
                "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    part.id,
                    event.id,
                    part.ordinal,
                    enum_wire(part.kind)?,
                    part.content,
                    part.created_at_unix_ms,
                ],
            )?;
            if matches!(part.kind, EventPartKind::Text | EventPartKind::Reasoning) {
                connection.execute(
                    "INSERT INTO event_search(event_id, conversation_id, content)
                     VALUES (?1, ?2, ?3)",
                    params![event.id, conversation.id, part.content],
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn table_exists(connection: &impl CountedSqlite, name: &str) -> StoreResult<bool> {
    let found: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        params![name],
        |row| row.get(0),
    )?;
    Ok(found)
}

pub(super) fn archive_continuity_children(
    connection: &impl CountedSqlite,
    parent_id: &str,
    now: i64,
) -> StoreResult<Vec<String>> {
    if !table_exists(connection, "continuity_task_relations")? {
        return Ok(Vec::new());
    }
    // Descend the whole subtree: a group's involved conversations include
    // grandchildren, not just the direct children.
    let mut archived = Vec::new();
    let mut frontier = vec![parent_id.to_owned()];
    let mut seen = std::collections::HashSet::from([parent_id.to_owned()]);
    let mut statement = connection.prepare(
        "SELECT child_conversation_id FROM continuity_task_relations
         WHERE parent_conversation_id=?1
         ORDER BY card_sequence ASC, goal_id ASC",
    )?;
    while let Some(current) = frontier.pop() {
        let child_ids = statement
            .query_map(params![current], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for child_id in child_ids {
            if !seen.insert(child_id.clone()) {
                continue;
            }
            prism::refuse_active(connection, &child_id)?;
            let changed = connection.execute(
                "UPDATE conversations
                 SET archived=1, revision=revision+1, updated_at=?2
                 WHERE id=?1 AND archived=0",
                params![child_id, now],
            )?;
            if changed > 0 {
                archived.push(child_id.clone());
            }
            frontier.push(child_id);
        }
    }
    Ok(archived)
}

/// Mark every native session the given Conversations used as archived, keyed
/// by (agent, native session). Marks are idempotent and attribute the archive
/// to the conversation that owns the session, so restoring one conversation
/// resurfaces exactly its own sessions again.
pub(super) fn mark_native_sessions_archived(
    connection: &impl CountedSqlite,
    conversation_ids: &[String],
    now: i64,
) -> StoreResult<Vec<NativeSessionReference>> {
    let mut statement = connection.prepare(
        "SELECT s.membership_id, p.agent_id, s.native_session_id
         FROM conversation_native_sessions s
         JOIN memberships m ON m.id=s.membership_id AND m.conversation_id=s.conversation_id
         JOIN principals p ON p.id=m.principal_id
         WHERE s.conversation_id=?1 AND p.kind='agent'",
    )?;
    let mut marked = Vec::new();
    for conversation_id in conversation_ids {
        let references = statement
            .query_map(params![conversation_id], |row| {
                Ok(NativeSessionReference {
                    membership_id: row.get(0)?,
                    agent_id: row.get(1)?,
                    native_session_id: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for reference in references {
            connection.execute(
                "INSERT INTO archived_native_sessions(agent_id, native_session_id, conversation_id, archived_at)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
                params![
                    reference.agent_id,
                    reference.native_session_id,
                    conversation_id,
                    now
                ],
            )?;
            marked.push(reference);
        }
    }
    Ok(marked)
}

/// Restore is the inverse of archive for browse visibility: the archived
/// marks owned by this conversation come back out.
pub(super) fn clear_native_sessions_archived(
    connection: &impl CountedSqlite,
    conversation_id: &str,
) -> StoreResult<()> {
    connection.execute(
        "DELETE FROM archived_native_sessions WHERE conversation_id=?1",
        params![conversation_id],
    )?;
    Ok(())
}

/// Refuse a destructive group write while any work is still in flight:
/// unfinalized Events, active Direct Turns, running dispatches, or claimed
/// subagent dispatches would lose their settlement records.
///
/// The states are [`admission`]'s shared vocabulary, so this per-group refusal
/// and the host-wide unfinished-work read cannot disagree about what "in
/// flight" means.
pub(super) fn refuse_in_flight_group_work(
    connection: &impl CountedSqlite,
    conversation_id: &str,
) -> StoreResult<()> {
    prism::refuse_active(connection, conversation_id)?;
    let blocked: bool = connection.query_row(
        &format!(
            "SELECT EXISTS(
               SELECT 1 FROM events
               WHERE conversation_id=?1 AND {event_predicate}
             ) OR EXISTS(
               SELECT 1 FROM direct_turns
               WHERE conversation_id=?1
                 AND state IN ({turn_states})
             ) OR EXISTS(
               SELECT 1 FROM conversation_dispatches
               WHERE conversation_id=?1
                 AND state IN ({dispatch_states})
             )",
            event_predicate = admission::UNFINISHED_EVENT_SQL,
            turn_states = admission::UNFINISHED_DIRECT_TURN_STATES,
            dispatch_states = admission::UNFINISHED_DISPATCH_STATES,
        ),
        params![conversation_id],
        |row| row.get(0),
    )?;
    if blocked {
        return Err(anyhow!("conversation_clear_blocked"));
    }
    if table_exists(connection, "subagent_dispatch_claims")? {
        let subagent_active: bool = connection.query_row(
            &format!(
                "SELECT EXISTS(
                   SELECT 1 FROM subagent_dispatch_claims
                   WHERE conversation_id=?1
                     AND state IN ({claim_states})
                 )",
                claim_states = admission::UNFINISHED_CLAIM_STATES,
            ),
            params![conversation_id],
            |row| row.get(0),
        )?;
        if subagent_active {
            return Err(anyhow!("conversation_clear_blocked"));
        }
    }
    Ok(())
}

/// Reset the reserved default local group in place: its continuity children
/// and member native sessions are archived exactly like a group archive, the
/// visible Event history is deleted, the Assistant membership rotates with
/// its Profile preserved, and one `conversation-reset` notice reopens the
/// same Conversation — still active, pinned, and grouped. The reserved group
/// can never stay archived, so this replaces both archive and reopen for it;
/// a successor copy would survive as a permanent duplicate.
pub(super) fn reset_reserved_default_group(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    now: i64,
) -> StoreResult<(Vec<String>, Vec<NativeSessionReference>)> {
    refuse_in_flight_group_work(connection, conversation_id)?;
    let archived_child_ids = archive_continuity_children(connection, conversation_id, now)?;
    let mut conversation_ids = vec![conversation_id.to_owned()];
    conversation_ids.extend(archived_child_ids.iter().cloned());
    let archived_native_sessions =
        mark_native_sessions_archived(connection, &conversation_ids, now)?;
    delete_conversation_events(connection, conversation_id)?;
    connection.execute(
        "DELETE FROM room_blackboards WHERE conversation_id=?1",
        [conversation_id],
    )?;
    rotate_assistant_membership(connection, conversation_id, now)?;
    prism::rotate_room_session_in(connection, conversation_id, now)?;
    connection.execute(
        "UPDATE conversations
         SET archived=0, pinned=1, is_group=1,
             title=?2
         WHERE id=?1",
        params![conversation_id, DEFAULT_LOCAL_AGENT_GROUP_TITLE],
    )?;
    append_domain_event(
        connection,
        conversation_id,
        EventKind::ConversationReset,
        serde_json::json!({"resetInPlace": true}),
        now,
    )?;
    bump_revision(connection, conversation_id, now)?;
    Ok((archived_child_ids, archived_native_sessions))
}

/// Create the fresh successor of an archived group: same title and strategy,
/// every active membership copied with its profile, and the assistant pointer
/// preserved. Member copies emit no events — a reopened conversation is not
/// news — and a single `conversation-reset` notice opens the successor.
pub(super) fn reopen_group_conversation(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    now: i64,
) -> StoreResult<String> {
    let source: Option<(String, Option<String>, Option<String>)> = connection
        .query_row(
            "SELECT title, strategy_revision, assistant_membership_id
             FROM conversations WHERE id=?1 AND is_group=1",
            params![conversation_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((title, strategy_revision, assistant_membership_id)) = source else {
        return Err(anyhow!("invalid_request"));
    };
    let successor_id = new_id("conversation");
    connection.execute(
        "INSERT INTO conversations(
           id, title, archived, pinned, is_group, strategy_revision, revision, created_at, updated_at
         ) VALUES (?1, ?2, 0, 0, 1, ?3, 0, ?4, ?4)",
        params![successor_id, title, strategy_revision, now],
    )?;
    prism::rotate_room_session_in(connection, &successor_id, now)?;
    let mut membership_statement = connection.prepare(
        "SELECT id, principal_id, access FROM memberships
         WHERE conversation_id=?1 AND status='active'
         ORDER BY joined_at ASC, id ASC",
    )?;
    let memberships = membership_statement
        .query_map(params![conversation_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut successor_assistant = None;
    for (membership_id, principal_id, access) in memberships {
        let next_id = new_id("membership");
        connection.execute(
            "INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
             VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
            params![next_id, successor_id, principal_id, access, now],
        )?;
        connection.execute(
            "INSERT INTO membership_profiles(
               membership_id, revision, responsibility, required_capabilities,
               preferred_capabilities, skill_references, preferred_model,
               preferred_reasoning_effort, preferred_environment,
               preferred_permission_mode, preferred_instructions,
               preferred_context_window, updated_at
             )
             SELECT ?2, 0, responsibility, required_capabilities,
                    preferred_capabilities, skill_references, preferred_model,
                    preferred_reasoning_effort, preferred_environment,
                    preferred_permission_mode, preferred_instructions,
                    preferred_context_window, ?3
             FROM membership_profiles WHERE membership_id=?1",
            params![membership_id, next_id, now],
        )?;
        if assistant_membership_id.as_deref() == Some(membership_id.as_str()) {
            successor_assistant = Some(next_id);
        }
    }
    if let Some(assistant) = successor_assistant {
        connection.execute(
            "UPDATE conversations SET assistant_membership_id=?2 WHERE id=?1",
            params![successor_id, assistant],
        )?;
    }
    append_domain_event(
        connection,
        &successor_id,
        EventKind::ConversationReset,
        serde_json::json!({"reopenedFromConversationId": conversation_id}),
        now,
    )?;
    bump_revision(connection, &successor_id, now)?;
    Ok(successor_id)
}

#[allow(clippy::type_complexity)]
pub(super) fn rotate_assistant_membership(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    now: i64,
) -> StoreResult<Option<String>> {
    let current: Option<String> = connection.query_row(
        "SELECT assistant_membership_id FROM conversations WHERE id=?1",
        params![conversation_id],
        |row| row.get(0),
    )?;
    let Some(current_id) = current.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let principal: (String, String, String, Option<String>, String) = connection.query_row(
        "SELECT p.id, p.display_name, p.kind, p.agent_id, m.access
         FROM memberships m
         JOIN principals p ON p.id=m.principal_id
         WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active'",
        params![current_id, conversation_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    if principal.2 != "agent" {
        return Ok(Some(current_id));
    }
    let profile: Option<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    )> = connection
        .query_row(
            "SELECT required_capabilities, preferred_capabilities, skill_references,
                    preferred_model, preferred_reasoning_effort, preferred_environment,
                    preferred_permission_mode, preferred_instructions,
                    preferred_context_window
             FROM membership_profiles WHERE membership_id=?1",
            params![current_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()?;
    connection.execute(
        "UPDATE conversations SET assistant_membership_id=NULL WHERE id=?1",
        params![conversation_id],
    )?;
    connection.execute(
        "DELETE FROM memberships WHERE id=?1 AND conversation_id=?2",
        params![current_id, conversation_id],
    )?;
    let next_id = new_id("membership");
    connection.execute(
        "INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
         VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
        params![next_id, conversation_id, principal.0, principal.4, now],
    )?;
    if let Some(profile) = profile {
        connection.execute(
            "INSERT INTO membership_profiles(
               membership_id, revision, responsibility, required_capabilities,
               preferred_capabilities, skill_references, preferred_model,
               preferred_reasoning_effort, preferred_environment,
               preferred_permission_mode, preferred_instructions,
               preferred_context_window, updated_at
             ) VALUES (?1, 0, 'assistant', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                next_id, profile.0, profile.1, profile.2, profile.3, profile.4, profile.5,
                profile.6, profile.7, profile.8, now
            ],
        )?;
    } else {
        ensure_membership_profile_default(connection, &next_id, now)?;
        set_profile_responsibility(connection, &next_id, ProfileResponsibility::Assistant, now)?;
    }
    connection.execute(
        "UPDATE conversations SET assistant_membership_id=?2 WHERE id=?1",
        params![conversation_id, next_id],
    )?;
    Ok(Some(next_id))
}

pub(super) fn delete_conversation_events(
    connection: &impl CountedSqlite,
    conversation_id: &str,
) -> StoreResult<()> {
    if table_exists(connection, "prism_runs")? {
        connection.execute(
            "DELETE FROM prism_runs WHERE conversation_id=?1",
            [conversation_id],
        )?;
    }
    connection.execute(
        "DELETE FROM event_search WHERE conversation_id=?1",
        params![conversation_id],
    )?;
    connection.execute(
        "DELETE FROM conversation_dispatches WHERE conversation_id=?1",
        params![conversation_id],
    )?;
    connection.execute(
        "DELETE FROM direct_turns WHERE conversation_id=?1",
        params![conversation_id],
    )?;
    if table_exists(connection, "subagent_dispatch_deliveries")? {
        connection.execute(
            "DELETE FROM subagent_dispatch_deliveries WHERE conversation_id=?1",
            params![conversation_id],
        )?;
    }
    if table_exists(connection, "subagent_dispatch_claims")? {
        connection.execute(
            "DELETE FROM subagent_dispatch_claims WHERE conversation_id=?1",
            params![conversation_id],
        )?;
    }
    if table_exists(connection, "subagent_mcp_inbound")? {
        connection.execute(
            "DELETE FROM subagent_mcp_inbound WHERE conversation_id=?1",
            params![conversation_id],
        )?;
    }
    // An admission key names the Event it authorized, so it goes with that
    // Event: a cleared Conversation does not keep a record that would refuse a
    // later admission and name a row that no longer exists.
    if table_exists(connection, "event_admission_keys")? {
        connection.execute(
            "DELETE FROM event_admission_keys WHERE conversation_id=?1",
            params![conversation_id],
        )?;
    }
    connection.execute(
        "DELETE FROM event_parts WHERE event_id IN
         (SELECT id FROM events WHERE conversation_id=?1)",
        params![conversation_id],
    )?;
    connection.execute(
        "DELETE FROM events WHERE conversation_id=?1",
        params![conversation_id],
    )?;
    if table_exists(connection, "continuity_source_cursors")? {
        connection.execute(
            "DELETE FROM continuity_source_cursors WHERE conversation_id=?1",
            params![conversation_id],
        )?;
    }
    if table_exists(connection, "continuity_matter_associations")? {
        connection.execute(
            "DELETE FROM continuity_matter_associations WHERE conversation_id=?1",
            params![conversation_id],
        )?;
    }
    Ok(())
}
