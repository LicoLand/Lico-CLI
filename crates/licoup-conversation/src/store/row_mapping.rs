use super::*;

pub(super) fn bump_revision(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    now: i64,
) -> StoreResult<()> {
    let changed = connection.execute(
        "UPDATE conversations SET revision=revision+1, updated_at=?2 WHERE id=?1",
        params![conversation_id, now],
    )?;
    if changed == 0 {
        return Err(anyhow!("conversation_not_found"));
    }
    Ok(())
}

/// Ensure one active Agent Membership has a bounded default Profile intent
/// row. Idempotent: an existing row is never overwritten.
pub(super) fn ensure_membership_profile_default(
    connection: &impl CountedSqlite,
    membership_id: &str,
    now: i64,
) -> StoreResult<()> {
    connection.execute(
        "INSERT OR IGNORE INTO membership_profiles(
           membership_id, revision, responsibility, required_capabilities,
           preferred_capabilities, skill_references, preferred_model,
           preferred_reasoning_effort, preferred_environment,
           preferred_permission_mode, preferred_instructions,
           preferred_context_window, preferred_source_id, updated_at
         ) VALUES (?1, 0, 'member', '[]', '[]', '[]', NULL, NULL, NULL, NULL, NULL, NULL, NULL, ?2)",
        params![membership_id, now],
    )?;
    Ok(())
}

pub(super) fn profile_intent_from_row(row: &Row<'_>) -> rusqlite::Result<ProfileIntent> {
    Ok(ProfileIntent {
        revision: row.get(0)?,
        responsibility: parse_profile_responsibility(&row.get::<_, String>(1)?)?,
        required_capabilities: serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or_default(),
        preferred_capabilities: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
        skill_references: serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default(),
        preferred_model: row.get(5)?,
        preferred_reasoning_effort: row.get(6)?,
        preferred_environment: row.get(7)?,
        preferred_permission_mode: row.get(9)?,
        preferred_instructions: row.get(10)?,
        preferred_context_window: row
            .get::<_, Option<i64>>(11)?
            .and_then(|value| u64::try_from(value).ok()),
        preferred_source_id: row.get(12)?,
        updated_at_unix_ms: row.get(8)?,
    })
}

pub(super) fn parse_profile_responsibility(value: &str) -> rusqlite::Result<ProfileResponsibility> {
    match value {
        "assistant" => Ok(ProfileResponsibility::Assistant),
        "member" => Ok(ProfileResponsibility::Member),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

pub(super) fn ensure_local_owner(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    membership_id: &str,
) -> StoreResult<()> {
    let valid: bool = connection.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM memberships m
           JOIN principals p ON p.id=m.principal_id
           WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active'
             AND m.access='owner' AND p.kind='human'
         )",
        params![membership_id, conversation_id],
        |row| row.get(0),
    )?;
    if !valid {
        return Err(anyhow!("local_owner_required"));
    }
    Ok(())
}

pub(super) fn normalized_skill_references(
    references: &[String],
    responsibility: ProfileResponsibility,
) -> Vec<String> {
    let mut normalized = references
        .iter()
        .filter(|reference| reference.as_str() != LICOUP_GUIDE_SKILL_ID)
        .cloned()
        .collect::<Vec<_>>();
    if responsibility == ProfileResponsibility::Assistant {
        normalized.push(LICOUP_GUIDE_SKILL_ID.to_owned());
    }
    normalized.sort();
    normalized.dedup();
    normalized
}

pub(super) fn set_profile_responsibility(
    connection: &impl CountedSqlite,
    membership_id: &str,
    responsibility: ProfileResponsibility,
    now: i64,
) -> StoreResult<()> {
    let current = connection.query_row(
        "SELECT revision, responsibility, required_capabilities,
         preferred_capabilities, skill_references, preferred_model,
         preferred_reasoning_effort, preferred_environment, updated_at,
         preferred_permission_mode, preferred_instructions,
         preferred_context_window, preferred_source_id
         FROM membership_profiles WHERE membership_id=?1",
        params![membership_id],
        profile_intent_from_row,
    )?;
    let skill_references = normalized_skill_references(&current.skill_references, responsibility);
    if current.responsibility == responsibility && current.skill_references == skill_references {
        return Ok(());
    }
    connection.execute(
        "UPDATE membership_profiles
         SET revision=revision+1, responsibility=?2, skill_references=?3, updated_at=?4
         WHERE membership_id=?1",
        params![
            membership_id,
            match responsibility {
                ProfileResponsibility::Assistant => "assistant",
                ProfileResponsibility::Member => "member",
            },
            serde_json::to_string(&skill_references)?,
            now,
        ],
    )?;
    Ok(())
}

pub(super) fn validate_identifier(value: &str, label: &str) -> StoreResult<()> {
    if value.is_empty()
        || value.len() > 160
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(anyhow!("{label}_invalid"));
    }
    Ok(())
}

pub(super) fn validate_text(value: &str, label: &str) -> StoreResult<()> {
    if value.len() > 1_048_576 || value.chars().any(|character| character == '\0') {
        return Err(anyhow!("{label}_invalid"));
    }
    Ok(())
}

pub(super) fn validate_required_text(value: &str, label: &str) -> StoreResult<()> {
    validate_text(value, label)?;
    if value.trim().is_empty() {
        return Err(anyhow!("{label}_invalid"));
    }
    Ok(())
}

pub(super) fn new_id(prefix: &str) -> String {
    format!("{prefix}:{}", Uuid::new_v4())
}

pub(super) fn runtime_source_identity(
    agent_id: &str,
    session_id: &str,
    dispatch_id: &str,
) -> StoreResult<String> {
    let identity = if session_id.trim().is_empty() {
        format!("pending:{dispatch_id}")
    } else {
        format!("{}:{agent_id}:{session_id}", agent_id.len())
    };
    validate_identifier(&identity, "runtime_source_identity")?;
    Ok(identity)
}

pub(super) fn runtime_frame_is_user_speech(frame: &Value) -> bool {
    frame.get("event").and_then(Value::as_str) == Some(crate::projection::USER_MESSAGE_EVENT_KIND)
}

pub(super) fn load_trusted_response_mode(
    connection: &impl CountedSqlite,
    event_id: &str,
) -> StoreResult<Option<String>> {
    let mut statement = connection.prepare(
        "SELECT content FROM event_parts WHERE event_id=?1 AND kind='metadata' AND runtime_cursor IS NULL ORDER BY ordinal",
    )?;
    let rows = statement.query_map(params![event_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        let content = row?;
        if let Some(mode) = crate::continuity::trusted_response_mode_from_metadata(&content) {
            return Ok(Some(mode));
        }
    }
    Ok(None)
}

pub(super) fn runtime_frame_parts(encoded: &str) -> Vec<NewEventPart> {
    const CHUNK_BYTES: usize = 512 * 1024;
    if encoded.is_empty() {
        return vec![NewEventPart {
            id: String::new(),
            kind: EventPartKind::Metadata,
            content: String::new(),
        }];
    }
    let mut parts = Vec::with_capacity(encoded.len().div_ceil(CHUNK_BYTES));
    let mut start = 0;
    while start < encoded.len() {
        let mut end = (start + CHUNK_BYTES).min(encoded.len());
        while end > start && !encoded.is_char_boundary(end) {
            end -= 1;
        }
        parts.push(NewEventPart {
            id: String::new(),
            kind: EventPartKind::Metadata,
            content: encoded[start..end].to_owned(),
        });
        start = end;
    }
    parts
}

pub(super) fn runtime_semantic_parts(
    frame: &Value,
    trusted_mode: Option<&str>,
) -> Vec<NewEventPart> {
    let event = frame
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let payload = frame.get("payload").unwrap_or(&Value::Null);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let mut parts = payload
        .get("lifecyclePrefix")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|stage| {
            matches!(
                *stage,
                "submitted" | "accepted" | "processing" | "responding" | "completed"
            )
        })
        .map(|stage| {
            (
                EventPartKind::Metadata,
                serde_json::json!({"lifecycle": stage}).to_string(),
            )
        })
        .collect::<Vec<_>>();
    let semantic_parts = match event {
        "agent.turn.accepted" => Vec::new(),
        "agent.message.chunk" | "agent.message.completed" => {
            let mut parts = Vec::new();
            if let Some(value) = text {
                if crate::continuity::is_assistant_turn_response_mode(trusted_mode) {
                    if event == "agent.message.completed"
                        && let Some((reply, proposal)) =
                            crate::continuity::published_terminal_envelope(value)
                    {
                        parts.push((EventPartKind::Text, reply));
                        parts.push((EventPartKind::Metadata, proposal));
                    }
                } else {
                    parts.push((EventPartKind::Text, value.to_owned()));
                }
            }
            parts
        }
        "agent.turn.processing" => {
            let evidence = payload
                .get("evidenceKind")
                .and_then(Value::as_str)
                .unwrap_or("activity");
            match evidence {
                "reasoning" | "plan" => vec![(
                    EventPartKind::Reasoning,
                    text.unwrap_or(evidence).to_owned(),
                )],
                "tool" => vec![(
                    EventPartKind::ToolCall,
                    payload
                        .get("toolName")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .or(text)
                        .unwrap_or("tool")
                        .to_owned(),
                )],
                _ => Vec::new(),
            }
        }
        "dispatch.turn.failed" | "agent.turn.failed" => Vec::new(),
        "permission.denied" => vec![(
            EventPartKind::Diagnostic,
            serde_json::json!({
                "code": "permission_denied",
                "stage": "permission",
            })
            .to_string(),
        )],
        "agent.tool.result" => vec![(
            EventPartKind::ToolResult,
            text.unwrap_or("tool result").to_owned(),
        )],
        _ if event.contains("tool") && event.contains("result") => vec![(
            EventPartKind::ToolResult,
            text.unwrap_or("tool result").to_owned(),
        )],
        _ if event.contains("tool") => vec![(
            EventPartKind::ToolCall,
            payload
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .or(text)
                .unwrap_or("tool")
                .to_owned(),
        )],
        _ if event.contains("artifact") => vec![(
            EventPartKind::Artifact,
            text.unwrap_or("artifact").to_owned(),
        )],
        _ if event.contains("diagnostic") || event.contains("failed") => vec![(
            EventPartKind::Diagnostic,
            runtime_terminal_diagnostic(payload, Some("runtime_failed")),
        )],
        _ => Vec::new(),
    };
    if matches!(event, "agent.message.chunk" | "agent.message.completed")
        && let Some(message_unit) = payload
            .get("messageUnit")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    {
        parts.push((
            EventPartKind::Metadata,
            serde_json::json!({"messageUnit": message_unit}).to_string(),
        ));
    }
    parts.extend(semantic_parts);
    parts
        .into_iter()
        .map(|(kind, content)| NewEventPart {
            id: String::new(),
            kind,
            content,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_runtime_event_part(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    event_id: &str,
    ordinal: i64,
    part: &NewEventPart,
    runtime_cursor: Option<i64>,
    now: i64,
) -> StoreResult<()> {
    if runtime_cursor == Some(0) {
        return Err(anyhow!("runtime_cursor_invalid"));
    }
    if part.kind != EventPartKind::Text {
        validate_text(&part.content, "event_part_content")?;
    }
    let part_id = if part.id.trim().is_empty() {
        new_id("part")
    } else {
        part.id.clone()
    };
    connection.execute(
        "INSERT INTO event_parts(
           id, event_id, ordinal, kind, content, runtime_cursor, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            part_id,
            event_id,
            ordinal,
            enum_wire(part.kind)?,
            part.content,
            runtime_cursor,
            now,
        ],
    )?;
    if matches!(part.kind, EventPartKind::Text | EventPartKind::Reasoning) {
        connection.execute(
            "INSERT INTO event_search(event_id, conversation_id, content) VALUES (?1, ?2, ?3)",
            params![event_id, conversation_id, part.content],
        )?;
    }
    Ok(())
}

pub(super) fn runtime_terminal_diagnostic(terminal: &Value, error_code: Option<&str>) -> String {
    let nested = terminal.get("error").unwrap_or(terminal);
    let code = error_code
        .or_else(|| nested.get("code").and_then(Value::as_str))
        .unwrap_or("agent_conversation_dispatch_failed");
    let stage = nested
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("conversation/dispatch");
    let turn_status = nested
        .get("turnStatus")
        .or_else(|| terminal.get("turnStatus"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut diagnostic = serde_json::Map::new();
    diagnostic.insert("code".into(), serde_json::Value::String(code.to_owned()));
    diagnostic.insert("stage".into(), serde_json::Value::String(stage.to_owned()));
    if let Some(turn_status) = turn_status {
        diagnostic.insert(
            "turnStatus".into(),
            serde_json::Value::String(turn_status.to_owned()),
        );
    }
    if let Some(component) = nested
        .get("component")
        .and_then(Value::as_str)
        .filter(|value| {
            matches!(
                *value,
                "conversation_runtime"
                    | "native_cli"
                    | "runtime_adapter"
                    | "runtime_process"
                    | "stdio_rpc"
            )
        })
    {
        diagnostic.insert(
            "component".into(),
            serde_json::Value::String(component.to_owned()),
        );
    }
    if let Some(retryable) = nested.get("retryable").and_then(Value::as_bool) {
        diagnostic.insert("retryable".into(), serde_json::Value::Bool(retryable));
    }
    if let Some(root_cause) = nested
        .get("rootCause")
        .and_then(Value::as_str)
        .filter(|value| {
            matches!(
                *value,
                "auth" | "network_unreachable" | "env_mismatch" | "quota" | "unknown"
            )
        })
    {
        diagnostic.insert(
            "rootCause".into(),
            serde_json::Value::String(root_cause.to_owned()),
        );
    }
    if let Some(recovery) = nested
        .get("recovery")
        .and_then(Value::as_str)
        .filter(|value| {
            matches!(
                *value,
                "review_terminal_result"
                    | "preserve_draft_and_retry"
                    | "select_available_model_or_wait_for_quota_reset"
                    | "reauthenticate_provider_and_retry"
                    | "restore_network_reachability_and_retry"
                    | "subagent_env_mismatch: LicoUp-launched CLI environment differs from user terminal"
            )
        })
    {
        diagnostic.insert(
            "recovery".into(),
            serde_json::Value::String(recovery.to_owned()),
        );
    }
    serde_json::Value::Object(diagnostic).to_string()
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(super) fn enum_wire<T: Serialize>(value: T) -> StoreResult<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

pub(super) fn decode<T: DeserializeOwned>(value: String) -> rusqlite::Result<T> {
    serde_json::from_str(&format!("\"{value}\"")).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

pub(super) fn summary_from_row(row: &Row<'_>) -> rusqlite::Result<ConversationSummary> {
    Ok(ConversationSummary {
        id: row.get(0)?,
        title: row.get(1)?,
        archived: row.get::<_, i64>(2)? != 0,
        pinned: row.get::<_, i64>(3)? != 0,
        is_group: row.get::<_, i64>(4)? != 0,
        prism_session_id: row.get(11).ok().flatten(),
        revision: row.get(5)?,
        updated_at_unix_ms: row.get(6)?,
        membership_count: row.get(7)?,
        event_count: row.get(8)?,
        member_agent_ids: row
            .get::<_, Option<String>>(9)?
            .map(|joined| {
                joined
                    .split('\u{1f}')
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        has_local_owner: row.get::<_, i64>(10)? != 0,
    })
}

pub(super) fn principal_from_row(row: &Row<'_>, offset: usize) -> rusqlite::Result<Principal> {
    Ok(Principal {
        id: row.get(offset)?,
        kind: decode(row.get(offset + 1)?)?,
        display_name: row.get(offset + 2)?,
        agent_id: row.get(offset + 3)?,
        created_at_unix_ms: row.get(offset + 4)?,
    })
}

pub(super) fn membership_from_row(row: &Row<'_>) -> rusqlite::Result<Membership> {
    Ok(Membership {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        principal: principal_from_row(row, 2)?,
        access: decode(row.get(7)?)?,
        status: decode(row.get(8)?)?,
        joined_at_unix_ms: row.get(9)?,
        left_at_unix_ms: row.get(10)?,
    })
}

pub(super) fn event_from_row(row: &Row<'_>) -> rusqlite::Result<ConversationEvent> {
    Ok(ConversationEvent {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        sequence: row.get(2)?,
        author_membership_id: row.get(3)?,
        kind: decode(row.get(4)?)?,
        causation_id: row.get(5)?,
        correlation_id: row.get(6)?,
        created_at_unix_ms: row.get(7)?,
        finalized: row.get::<_, i64>(8)? != 0,
        runtime_model: None,
        runtime_reasoning_effort: None,
        runtime_permission_mode: None,
        parts: Vec::new(),
    })
}

pub(super) fn direct_turn_from_row(row: &Row<'_>) -> rusqlite::Result<DirectTurn> {
    Ok(DirectTurn {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        source_event_id: row.get(2)?,
        membership_id: row.get(3)?,
        state: decode(row.get(4)?)?,
        ordinal: row.get(5)?,
    })
}

pub(super) fn part_from_row(row: &Row<'_>) -> rusqlite::Result<EventPart> {
    Ok(EventPart {
        id: row.get(0)?,
        event_id: row.get(1)?,
        ordinal: row.get(2)?,
        kind: decode(row.get(3)?)?,
        content: row.get(4)?,
        created_at_unix_ms: row.get(5)?,
    })
}

pub(super) fn source_link_from_row(row: &Row<'_>) -> rusqlite::Result<SourceLink> {
    Ok(SourceLink {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        source_kind: row.get(2)?,
        native_identity: row.get(3)?,
    })
}

pub(super) fn dispatch_by_id(
    connection: &impl CountedSqlite,
    dispatch_id: &str,
) -> StoreResult<ConversationDispatch> {
    connection
        .query_row(
            "SELECT id, conversation_id, membership_id, operation, state, session_mode,
               runtime_conversation_path, error_code, created_at, updated_at
             FROM conversation_dispatches WHERE id=?1",
            params![dispatch_id],
            dispatch_from_row,
        )
        .map_err(Into::into)
}

pub(super) fn dispatch_from_row(row: &Row<'_>) -> rusqlite::Result<ConversationDispatch> {
    Ok(ConversationDispatch {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        membership_id: row.get(2)?,
        operation: row.get(3)?,
        state: decode(row.get(4)?)?,
        session_mode: decode(row.get(5)?)?,
        runtime_conversation_path: row.get(6)?,
        error_code: row.get(7)?,
        created_at_unix_ms: row.get(8)?,
        updated_at_unix_ms: row.get(9)?,
    })
}

pub(super) fn append_domain_event(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    kind: EventKind,
    metadata: serde_json::Value,
    now: i64,
) -> StoreResult<()> {
    let sequence: i64 = connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0)+1 FROM events WHERE conversation_id=?1",
        params![conversation_id],
        |row| row.get(0),
    )?;
    let event_id = new_id("event");
    connection.execute(
        "INSERT INTO events(id, conversation_id, sequence, kind, created_at, finalized)
         VALUES (?1, ?2, ?3, ?4, ?5, 1)",
        params![event_id, conversation_id, sequence, enum_wire(kind)?, now],
    )?;
    connection.execute(
        "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
         VALUES (?1, ?2, 0, ?3, ?4, ?5)",
        params![
            new_id("part"),
            event_id,
            enum_wire(EventPartKind::Metadata)?,
            serde_json::to_string(&metadata)?,
            now,
        ],
    )?;
    Ok(())
}
