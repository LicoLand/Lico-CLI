use super::*;

pub(super) fn get_inner(connection: &impl CountedSqlite, id: &str) -> StoreResult<Conversation> {
    let base = connection
        .query_row(
            "SELECT id, title, archived, pinned, is_group, strategy_revision,
             assistant_membership_id, revision, created_at, updated_at,
             (SELECT COUNT(*) FROM events WHERE conversation_id=c.id)
             FROM conversations c WHERE id=?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, i64>(4)? != 0,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, i64>(10)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        title,
        archived,
        pinned,
        is_group,
        strategy_revision,
        assistant_membership_id,
        revision,
        created,
        updated,
        event_count,
    )) = base
    else {
        return Err(anyhow!("conversation_not_found"));
    };
    let memberships = memberships(connection, &id)?;
    let prism_session_id = if is_group {
        if let Some(existing) = prism::read_prism_session_id_in(connection, &id)? {
            Some(existing)
        } else {
            Some(prism::ensure_room_session_in(connection, &id, now_ms())?)
        }
    } else {
        None
    };
    Ok(Conversation {
        id,
        title,
        archived,
        pinned,
        is_group,
        prism_session_id,
        strategy_revision,
        assistant_membership_id,
        revision,
        created_at_unix_ms: created,
        updated_at_unix_ms: updated,
        memberships,
        event_count,
    })
}

pub(super) fn page_events_inner(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    after_sequence: Option<i64>,
    limit: usize,
) -> StoreResult<EventPage> {
    page_events_window_inner(
        connection,
        conversation_id,
        EventPagePosition::After(after_sequence.unwrap_or(0)),
        limit,
    )
}

pub(super) fn page_events_window_inner(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    position: EventPagePosition,
    limit: usize,
) -> StoreResult<EventPage> {
    ensure_conversation(connection, conversation_id)?;
    let (operator, order, cursor) = match position {
        EventPagePosition::After(sequence) => (">", "ASC", sequence),
        EventPagePosition::Before(sequence) => ("<", "DESC", sequence),
        EventPagePosition::Latest => ("<=", "DESC", i64::MAX),
    };
    let mut statement = connection.prepare(&format!(
        "SELECT id, conversation_id, sequence, author_membership_id, kind,
         causation_id, correlation_id, created_at, finalized
         FROM events WHERE conversation_id=?1 AND sequence {operator} ?2
         ORDER BY sequence {order} LIMIT ?3"
    ))?;
    let rows = statement.query_map(
        params![conversation_id, cursor, limit as i64],
        event_from_row,
    )?;
    let mut events = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if !matches!(position, EventPagePosition::After(_)) {
        events.reverse();
    }
    let event_ids = events
        .iter()
        .map(|event| event.id.clone())
        .collect::<Vec<_>>();
    let parts_by_event = parts_batch(connection, &event_ids)?;
    let dispatch_meta = dispatch_runtime_profiles_batch(connection, &events)?;
    let prism_meta = prism_run_runtime_profiles_batch(connection, &event_ids)?;
    for event in &mut events {
        if let Some(parts) = parts_by_event.get(&event.id) {
            event.parts.clone_from(parts);
        }
        if let Some(corr) = event.correlation_id.as_deref()
            && let Some((m, e, p)) = dispatch_meta.get(corr)
        {
            event.runtime_model.clone_from(m);
            event.runtime_reasoning_effort.clone_from(e);
            event.runtime_permission_mode.clone_from(p);
        }
        if let Some((m, e, p)) = prism_meta.get(&event.id) {
            if event.runtime_model.is_none() {
                event.runtime_model.clone_from(m);
            }
            if event.runtime_reasoning_effort.is_none() {
                event.runtime_reasoning_effort.clone_from(e);
            }
            if event.runtime_permission_mode.is_none() {
                event.runtime_permission_mode.clone_from(p);
            }
        }
    }
    let first_sequence = events.first().map(|event| event.sequence);
    let (total_count, has_earlier): (i64, bool) = connection.query_row(
        "SELECT COUNT(*), EXISTS(
           SELECT 1 FROM events WHERE conversation_id=?1 AND sequence<?2
         ) FROM events WHERE conversation_id=?1",
        params![conversation_id, first_sequence],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let next_cursor = events.last().map(|event| event.sequence.to_string());
    Ok(EventPage {
        events,
        next_cursor,
        total_count,
        has_earlier,
        next_before_sequence: first_sequence.filter(|_| has_earlier),
    })
}

pub(super) fn search_inner(
    connection: &impl CountedSqlite,
    fts_query: &str,
    limit: usize,
) -> StoreResult<Vec<ConversationEvent>> {
    let mut statement = connection.prepare(
        "SELECT e.id, e.conversation_id, e.sequence, e.author_membership_id,
         e.kind, e.causation_id, e.correlation_id, e.created_at, e.finalized
         FROM event_search s JOIN events e ON e.id=s.event_id
         WHERE s.content MATCH ?1 ORDER BY e.created_at DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![fts_query, limit as i64], event_from_row)?;
    let mut events = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    let event_ids = events
        .iter()
        .map(|event| event.id.clone())
        .collect::<Vec<_>>();
    let parts_by_event = parts_batch(connection, &event_ids)?;
    let dispatch_meta = dispatch_runtime_profiles_batch(connection, &events)?;
    let prism_meta = prism_run_runtime_profiles_batch(connection, &event_ids)?;
    for event in &mut events {
        if let Some(parts) = parts_by_event.get(&event.id) {
            event.parts.clone_from(parts);
        }
        if let Some(corr) = event.correlation_id.as_deref()
            && let Some((m, e, p)) = dispatch_meta.get(corr)
        {
            event.runtime_model.clone_from(m);
            event.runtime_reasoning_effort.clone_from(e);
            event.runtime_permission_mode.clone_from(p);
        }
        if let Some((m, e, p)) = prism_meta.get(&event.id) {
            if event.runtime_model.is_none() {
                event.runtime_model.clone_from(m);
            }
            if event.runtime_reasoning_effort.is_none() {
                event.runtime_reasoning_effort.clone_from(e);
            }
            if event.runtime_permission_mode.is_none() {
                event.runtime_permission_mode.clone_from(p);
            }
        }
    }
    Ok(events)
}

pub(super) fn event_by_id(
    connection: &impl CountedSqlite,
    event_id: &str,
) -> StoreResult<ConversationEvent> {
    let mut event = connection.query_row(
        "SELECT id, conversation_id, sequence, author_membership_id, kind,
         causation_id, correlation_id, created_at, finalized
         FROM events WHERE id=?1",
        params![event_id],
        event_from_row,
    )?;
    if let Some(parts) = parts_batch(connection, &[event_id.to_owned()])?.remove(event_id) {
        event.parts = parts;
    }
    Ok(event)
}

/// Load all event parts for one bounded event set with a single indexed
/// query, folded by stable event identity and part ordinal.
pub(super) fn parts_batch(
    connection: &impl CountedSqlite,
    event_ids: &[String],
) -> StoreResult<HashMap<String, Vec<EventPart>>> {
    let mut parts_by_event = HashMap::with_capacity(event_ids.len());
    if event_ids.is_empty() {
        return Ok(parts_by_event);
    }
    let placeholders = vec!["?"; event_ids.len()].join(",");
    let sql = format!(
        "SELECT id, event_id, ordinal, kind, content, created_at
         FROM event_parts WHERE event_id IN ({placeholders})
           AND runtime_cursor IS NULL
         ORDER BY event_id ASC, ordinal ASC"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(
        params_from_iter(event_ids.iter().map(String::as_str)),
        part_from_row,
    )?;
    for part in rows {
        let part = part?;
        parts_by_event
            .entry(part.event_id.clone())
            .or_default()
            .push(part);
    }
    recover_completed_reply_parts(connection, event_ids, &mut parts_by_event)?;
    Ok(parts_by_event)
}

/// Historical turns recorded before terminal replies were persisted as plain
/// text parts carry the final assistant answer only inside an
/// `agent.message.completed` runtime-replay metadata row, which the canonical
/// read path skips. Re-projection appends the recovered reply as a read-time
/// text part — behind a message-unit marker when commentary text already
/// exists — unless an identical text part is already stored.
pub(super) fn recover_completed_reply_parts(
    connection: &impl CountedSqlite,
    event_ids: &[String],
    parts_by_event: &mut HashMap<String, Vec<EventPart>>,
) -> StoreResult<()> {
    let placeholders = vec!["?"; event_ids.len()].join(",");
    let sql = format!(
        "SELECT event_id, ordinal, content, created_at
         FROM event_parts WHERE event_id IN ({placeholders})
           AND runtime_cursor IS NOT NULL
           AND kind = 'metadata'
           AND content LIKE '%\"agent.message.completed\"%\'
         ORDER BY event_id ASC, ordinal ASC"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(
        params_from_iter(event_ids.iter().map(String::as_str)),
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    let mut recovered_by_event: HashMap<String, (String, i64)> = HashMap::new();
    for row in rows {
        let (event_id, _ordinal, content, created_at) = row?;
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        if frame.get("event").and_then(|v| v.as_str()) != Some("agent.message.completed") {
            continue;
        }
        let raw = frame
            .get("payload")
            .and_then(|payload| payload.get("text"))
            .and_then(|text| text.as_str())
            .unwrap_or_default();
        if raw.trim().is_empty() {
            continue;
        }
        let recovered = if raw.trim_start().starts_with('{') {
            match crate::continuity::published_terminal_envelope(raw) {
                Some((reply, _)) if !reply.trim().is_empty() => reply,
                _ => continue,
            }
        } else {
            raw.to_owned()
        };
        // The last completed frame wins: later runtime rows supersede earlier
        // drafts of the same terminal reply.
        recovered_by_event.insert(event_id, (recovered, created_at));
    }
    for (event_id, (recovered, created_at)) in recovered_by_event {
        let recovered_trim = recovered.trim().to_owned();
        if recovered_trim.is_empty() {
            continue;
        }
        let parts = parts_by_event.entry(event_id.clone()).or_default();
        let text_contents: Vec<String> = parts
            .iter()
            .filter(|part| part.kind == EventPartKind::Text)
            .map(|part| part.content.trim().to_owned())
            .collect();
        let joined = text_contents.concat();
        let already_present = text_contents
            .iter()
            .any(|text| text == &recovered_trim || text.contains(&recovered_trim))
            || joined.contains(&recovered_trim);
        if already_present {
            continue;
        }
        let next_ordinal = parts.iter().map(|part| part.ordinal).max().unwrap_or(-1) + 1;
        if !text_contents.is_empty() {
            parts.push(EventPart {
                id: format!("{event_id}:completed-unit"),
                event_id: event_id.clone(),
                ordinal: next_ordinal,
                kind: EventPartKind::Metadata,
                content: serde_json::json!({
                    "messageUnit": format!("completed-reply:{next_ordinal}")
                })
                .to_string(),
                created_at_unix_ms: created_at,
            });
        }
        parts.push(EventPart {
            id: format!("{event_id}:completed-reply"),
            event_id: event_id.clone(),
            ordinal: next_ordinal + 1,
            kind: EventPartKind::Text,
            content: recovered,
            created_at_unix_ms: created_at,
        });
    }
    Ok(())
}

pub(super) fn ensure_conversation(connection: &impl CountedSqlite, id: &str) -> StoreResult<()> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM conversations WHERE id=?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(anyhow!("conversation_not_found"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_event(
    connection: &impl CountedSqlite,
    event_id: &str,
    conversation_id: &str,
    author_membership_id: Option<&str>,
    kind: EventKind,
    parts: &[NewEventPart],
    causation_id: Option<&str>,
    correlation_id: Option<&str>,
    finalized: bool,
    require_active_author: bool,
    now: i64,
) -> StoreResult<ConversationEvent> {
    ensure_conversation(connection, conversation_id)?;
    if let Some(author) = author_membership_id {
        let author_status: Option<String> = connection
            .query_row(
                "SELECT status FROM memberships WHERE id=?1 AND conversation_id=?2",
                params![author, conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        match author_status.as_deref() {
            None => return Err(anyhow!("event_author_not_found")),
            Some("active") => {}
            Some(_) if require_active_author => return Err(anyhow!("event_author_not_active")),
            Some(_) => {}
        }
    }
    let sequence: i64 = connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0)+1 FROM events WHERE conversation_id=?1",
        params![conversation_id],
        |row| row.get(0),
    )?;
    connection.execute(
        "INSERT INTO events(id, conversation_id, sequence, author_membership_id, kind,
         causation_id, correlation_id, created_at, finalized)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            event_id,
            conversation_id,
            sequence,
            author_membership_id,
            enum_wire(kind)?,
            causation_id,
            correlation_id,
            now,
            finalized as i64,
        ],
    )?;
    let mut stored_parts = Vec::with_capacity(parts.len());
    for (ordinal, part) in parts.iter().enumerate() {
        if require_active_author || part.kind != EventPartKind::Text {
            validate_text(&part.content, "event_part_content")?;
        }
        let part_id = if part.id.trim().is_empty() {
            new_id("part")
        } else {
            part.id.clone()
        };
        connection.execute(
            "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                part_id,
                event_id,
                ordinal as i64,
                enum_wire(part.kind)?,
                part.content,
                now,
            ],
        )?;
        if matches!(part.kind, EventPartKind::Text | EventPartKind::Reasoning) {
            connection.execute(
                "INSERT INTO event_search(event_id, conversation_id, content) VALUES (?1, ?2, ?3)",
                params![event_id, conversation_id, part.content],
            )?;
        }
        stored_parts.push(EventPart {
            id: part_id,
            event_id: event_id.to_owned(),
            ordinal: ordinal as i64,
            kind: part.kind,
            content: part.content.clone(),
            created_at_unix_ms: now,
        });
    }
    bump_revision(connection, conversation_id, now)?;
    Ok(ConversationEvent {
        id: event_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        sequence,
        author_membership_id: author_membership_id.map(str::to_owned),
        kind,
        causation_id: causation_id.map(str::to_owned),
        correlation_id: correlation_id.map(str::to_owned),
        created_at_unix_ms: now,
        finalized,
        runtime_model: None,
        runtime_reasoning_effort: None,
        runtime_permission_mode: None,
        parts: stored_parts,
    })
}

type DispatchRuntimeTriple = (Option<String>, Option<String>, Option<String>);

fn prism_run_runtime_profiles_batch(
    connection: &impl CountedSqlite,
    event_ids: &[String],
) -> StoreResult<HashMap<String, DispatchRuntimeTriple>> {
    if event_ids.is_empty() || !table_exists(connection, "prism_runs")? {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", event_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT notice_event_id, result_event_id, contract_json
         FROM prism_runs
         WHERE notice_event_id IN ({placeholders}) OR result_event_id IN ({placeholders})"
    );
    let mut stmt = connection.prepare(&sql)?;
    let doubled = event_ids
        .iter()
        .map(String::as_str)
        .chain(event_ids.iter().map(String::as_str));
    let rows = stmt.query_map(params_from_iter(doubled), |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (notice_id, result_id, contract_raw) = row?;
        let Some(val) = contract_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            continue;
        };
        let pick = |key: &str| {
            val.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let triple = (
            pick("model"),
            pick("reasoningEffort"),
            pick("permissionMode"),
        );
        if triple.0.is_some() || triple.1.is_some() || triple.2.is_some() {
            if let Some(id) = notice_id.filter(|s| !s.is_empty()) {
                map.insert(id, triple.clone());
            }
            if let Some(id) = result_id.filter(|s| !s.is_empty()) {
                map.insert(id, triple);
            }
        }
    }
    Ok(map)
}

fn dispatch_runtime_profiles_batch(
    connection: &impl CountedSqlite,
    events: &[ConversationEvent],
) -> StoreResult<HashMap<String, DispatchRuntimeTriple>> {
    let mut ids: Vec<&str> = events
        .iter()
        .filter_map(|e| e.correlation_id.as_deref())
        .filter(|id| !id.trim().is_empty())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() || !table_exists(connection, "conversation_dispatches")? {
        return Ok(HashMap::new());
    }
    let placeholders = std::iter::repeat_n("?", ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT id, request_payload, terminal_payload
         FROM conversation_dispatches WHERE id IN ({placeholders})"
    );
    let mut stmt = connection.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(ids), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (id, req_raw, term_raw) = row?;
        let req_val = req_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let term_val = term_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let pick = |keys: &[&str]| -> Option<String> {
            for val in [&term_val, &req_val].into_iter().flatten() {
                for k in keys {
                    if let Some(s) = val
                        .get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(s.to_owned());
                    }
                }
            }
            None
        };
        let model = pick(&["model", "preferredModel"]);
        let effort = pick(&["reasoningEffort", "effort", "preferredReasoningEffort"]);
        let perm = pick(&["permissionMode", "preferredPermissionMode"]);
        if model.is_some() || effort.is_some() || perm.is_some() {
            map.insert(id, (model, effort, perm));
        }
    }
    Ok(map)
}

pub(super) fn enqueue_mention_turns_in_transaction(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    source_event_id: &str,
    membership_ids: &[String],
) -> StoreResult<Vec<DirectTurn>> {
    let event_conversation: String = connection.query_row(
        "SELECT conversation_id FROM events WHERE id=?1",
        params![source_event_id],
        |row| row.get(0),
    )?;
    if event_conversation != conversation_id {
        return Err(anyhow!("mention_event_mismatch"));
    }
    let mut seen = std::collections::HashSet::with_capacity(membership_ids.len());
    let mut turns = Vec::new();
    for membership_id in membership_ids {
        if !seen.insert(membership_id.as_str()) {
            continue;
        }
        let runnable: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM memberships m
                 JOIN principals p ON p.id=m.principal_id
                 WHERE m.id=?1 AND m.conversation_id=?2
                   AND m.status='active' AND p.kind='agent'
                   AND p.agent_id IS NOT NULL AND p.agent_id<>''",
                params![membership_id, conversation_id],
                |row| row.get(0),
            )
            .optional()?;
        if runnable.is_none() {
            continue;
        }
        let turn = DirectTurn {
            id: new_id("turn"),
            conversation_id: conversation_id.to_owned(),
            source_event_id: source_event_id.to_owned(),
            membership_id: membership_id.to_owned(),
            state: TurnState::Pending,
            ordinal: turns.len() as i64,
        };
        connection.execute(
            "INSERT INTO direct_turns(
               id, conversation_id, source_event_id, membership_id, state, ordinal
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                turn.id,
                turn.conversation_id,
                turn.source_event_id,
                turn.membership_id,
                enum_wire(turn.state)?,
                turn.ordinal,
            ],
        )?;
        turns.push(turn);
    }
    Ok(turns)
}

pub(super) fn direct_turn_execution_context(
    connection: &impl CountedSqlite,
    turn_id: &str,
) -> StoreResult<DirectTurnExecutionContext> {
    let (mut context, wake) = connection.query_row(
        "SELECT t.id, t.conversation_id, t.source_event_id, t.membership_id,
                t.state, t.ordinal, p.agent_id,
                CASE WHEN w.turn_id IS NULL THEN (SELECT ep.content FROM event_parts ep
                 WHERE ep.event_id=t.source_event_id AND ep.kind='text'
                 ORDER BY ep.ordinal ASC LIMIT 1) END,
                rb.runtime_session_id, rb.runtime_conversation_path,
                rb.working_directory, fp.preferred_model,
                fp.preferred_reasoning_effort,
                EXISTS(SELECT 1 FROM conversations c
                       WHERE c.id=t.conversation_id
                         AND c.assistant_membership_id=t.membership_id),
                fp.preferred_permission_mode, fp.preferred_instructions,
                fp.preferred_context_window, fp.preferred_source_id,
                w.turn_id IS NOT NULL
         FROM direct_turns t
         LEFT JOIN prism_wakes w ON w.turn_id=t.id
         JOIN memberships m ON m.id=t.membership_id
            AND m.conversation_id=t.conversation_id AND m.status='active'
         JOIN principals p ON p.id=m.principal_id
            AND p.kind='agent' AND p.agent_id IS NOT NULL AND p.agent_id<>''
         LEFT JOIN runtime_bindings rb
            ON rb.conversation_id=t.conversation_id
            AND rb.membership_id=t.membership_id AND rb.lane='conversation'
         LEFT JOIN membership_profiles fp ON fp.membership_id=t.membership_id
         WHERE t.id=?1",
        params![turn_id],
        |row| {
            Ok((
                DirectTurnExecutionContext {
                    turn: DirectTurn {
                        id: row.get(0)?,
                        conversation_id: row.get(1)?,
                        source_event_id: row.get(2)?,
                        membership_id: row.get(3)?,
                        state: decode(row.get(4)?)?,
                        ordinal: row.get(5)?,
                    },
                    agent_id: row.get(6)?,
                    // An image-only source Event has no text part: the subquery
                    // yields NULL and the turn dispatches on its attachments.
                    source_content: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    source_attachments: Vec::new(),
                    is_assistant: row.get(13)?,
                    runtime_session_id: row.get(8)?,
                    runtime_conversation_path: row.get(9)?,
                    working_directory: row.get(10)?,
                    preferred_model: row.get(11)?,
                    preferred_reasoning_effort: row.get(12)?,
                    preferred_source_id: row.get(17)?,
                    preferred_permission_mode: row.get(14)?,
                    preferred_instructions: row.get(15)?,
                    preferred_context_window: row
                        .get::<_, Option<i64>>(16)?
                        .and_then(|value| u64::try_from(value).ok()),
                },
                row.get::<_, bool>(18)?,
            ))
        },
    )?;
    if wake {
        return Ok(context);
    }
    context.source_attachments =
        image_attachments_for_event(connection, &context.turn.source_event_id)?;
    // Immediate dispatch and boundary continuations claim the same immutable
    // choices. An omitted one-off effort leaves the native session untouched.
    if let Some(mention) = ConversationStore::posted_specialists_in(
        connection,
        &context.turn.conversation_id,
        &context.turn.source_event_id,
    )?
    .into_iter()
    .find(|item| {
        item["membershipId"] == context.turn.membership_id && item["agentId"] == context.agent_id
    }) {
        let selected = |field: &str| {
            mention[field]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if let Some(model) = selected("model") {
            context.preferred_model = Some(model);
        }
        context.preferred_reasoning_effort = selected("reasoningEffort");
        // The summon's own runtime-source choice outranks the profile's.
        if selected("sourceId").is_some() {
            context.preferred_source_id = selected("sourceId");
        }
    }
    Ok(context)
}

/// Load the posted image attachment references of one source Event in part
/// order. Malformed part content is skipped so one unreadable part can never
/// block a member turn from dispatching.
pub(super) fn image_attachments_for_event(
    connection: &impl CountedSqlite,
    event_id: &str,
) -> StoreResult<Vec<ImageAttachmentReference>> {
    let mut statement = connection.prepare(
        "SELECT id, content FROM event_parts
         WHERE event_id=?1 AND kind='image' AND runtime_cursor IS NULL
         ORDER BY ordinal ASC",
    )?;
    let rows = statement.query_map(params![event_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut references = Vec::new();
    for row in rows {
        let (part_id, content) = row?;
        if let Some(attachment) = ImageAttachment::from_part_content(&content) {
            references.push(ImageAttachmentReference {
                part_id,
                attachment,
            });
        }
    }
    Ok(references)
}

pub(super) fn image_attachment_for_part(
    connection: &impl CountedSqlite,
    event_id: &str,
    part_id: &str,
) -> StoreResult<Option<ImageAttachmentReference>> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT id, content FROM event_parts
             WHERE event_id=?1 AND id=?2 AND kind='image' AND runtime_cursor IS NULL",
            params![event_id, part_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((part_id, content)) = row else {
        return Ok(None);
    };
    Ok(
        ImageAttachment::from_part_content(&content).map(|attachment| ImageAttachmentReference {
            part_id,
            attachment,
        }),
    )
}

pub(super) fn upsert_principal(
    connection: &impl CountedSqlite,
    principal: &Principal,
) -> StoreResult<()> {
    let kind = enum_wire(principal.kind)?;
    let existing_kind: Option<String> = connection
        .query_row(
            "SELECT kind FROM principals WHERE id=?1",
            params![principal.id],
            |row| row.get(0),
        )
        .optional()?;
    if existing_kind
        .as_deref()
        .is_some_and(|existing| existing != kind)
    {
        return Err(anyhow!("principal_kind_immutable"));
    }
    connection.execute(
        "INSERT INTO principals(id, kind, display_name, agent_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET display_name=excluded.display_name,
           agent_id=excluded.agent_id",
        params![
            principal.id,
            kind,
            principal.display_name,
            principal.agent_id,
            principal.created_at_unix_ms,
        ],
    )?;
    Ok(())
}

pub(super) fn validate_import_entry(
    conversation: &Conversation,
    events: &[ConversationEvent],
) -> StoreResult<()> {
    validate_identifier(&conversation.id, "conversation_id")?;
    validate_text(&conversation.title, "conversation_title")?;
    if conversation.event_count != events.len() as i64 {
        return Err(anyhow!("conversation_import_count_mismatch"));
    }
    let mut membership_ids = std::collections::HashSet::new();
    let mut active_owners = 0usize;
    for membership in &conversation.memberships {
        if membership.conversation_id != conversation.id
            || !membership_ids.insert(membership.id.as_str())
        {
            return Err(anyhow!("conversation_import_membership_invalid"));
        }
        validate_identifier(&membership.id, "membership_id")?;
        validate_identifier(&membership.principal.id, "principal_id")?;
        validate_text(&membership.principal.display_name, "principal_display_name")?;
        if membership.status == super::super::MembershipStatus::Active
            && membership.access == MembershipAccess::Owner
        {
            active_owners += 1;
        }
    }
    if active_owners == 0 {
        return Err(anyhow!("conversation_import_owner_missing"));
    }
    let mut event_ids = std::collections::HashSet::new();
    let mut last_sequence = 0;
    for event in events {
        if event.conversation_id != conversation.id
            || event.sequence <= last_sequence
            || !event_ids.insert(event.id.as_str())
            || event
                .author_membership_id
                .as_deref()
                .is_some_and(|id| !membership_ids.contains(id))
        {
            return Err(anyhow!("conversation_import_event_invalid"));
        }
        last_sequence = event.sequence;
        for (ordinal, part) in event.parts.iter().enumerate() {
            if part.event_id != event.id || part.ordinal != ordinal as i64 {
                return Err(anyhow!("conversation_import_part_invalid"));
            }
            validate_text(&part.content, "event_part_content")?;
        }
    }
    Ok(())
}
