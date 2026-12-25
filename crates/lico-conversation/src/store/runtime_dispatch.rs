use super::*;

impl ConversationStore {
    /// Prepare one persistent runtime dispatch and commit its owning
    /// Conversation facts before native execution starts. Direct Agent sends
    /// receive (or reuse) a canonical one-Agent Conversation; group sends pass
    /// their existing Conversation and Membership and therefore do not create
    /// a competing transcript.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_runtime_dispatch(
        &self,
        agent_id: &str,
        session_id: &str,
        text: &str,
        conversation_id: Option<&str>,
        membership_id: Option<&str>,
        causation_id: Option<&str>,
        requested_dispatch_id: Option<&str>,
    ) -> StoreResult<ConversationRuntimeScope> {
        let _arrival = self.admit_arrival()?;
        validate_identifier(agent_id, "runtime_agent_id")?;
        validate_required_text(text, "runtime_user_text")?;
        if conversation_id.is_some() != membership_id.is_some() {
            return Err(anyhow!("runtime_scope_incomplete"));
        }
        let dispatch_id = if let Some(requested) = requested_dispatch_id {
            validate_identifier(requested, "dispatch_id")?;
            requested.to_owned()
        } else {
            new_id("dispatch")
        };
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (conversation_id, membership_id, append_user) =
                if let (Some(conversation_id), Some(membership_id)) =
                    (conversation_id, membership_id)
                {
                    validate_identifier(conversation_id, "conversation_id")?;
                    validate_identifier(membership_id, "membership_id")?;
                    let eligible: Option<i64> = transaction
                        .query_row(
                            "SELECT 1 FROM memberships m JOIN principals p ON p.id=m.principal_id
                             WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active'
                               AND p.kind='agent' AND p.agent_id=?3",
                            params![membership_id, conversation_id, agent_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if eligible.is_none() {
                        return Err(anyhow!("runtime_scope_mismatch"));
                    }
                    (
                        conversation_id.to_owned(),
                        membership_id.to_owned(),
                        causation_id.is_none(),
                    )
                } else {
                    let source_identity = runtime_source_identity(agent_id, session_id, &dispatch_id)?;
                    let existing: Option<String> = if session_id.trim().is_empty() {
                        None
                    } else {
                        transaction
                            .query_row(
                                "SELECT conversation_id FROM migration_provenance
                                 WHERE source_kind='projection' AND source_identity=?1
                                 UNION ALL
                                 SELECT conversation_id FROM source_links
                                 WHERE source_kind='agent-runtime' AND native_identity=?1
                                 LIMIT 1",
                                params![source_identity],
                                |row| row.get(0),
                            )
                            .optional()?
                    };
                    let conversation_id = existing.unwrap_or_else(|| new_id("conversation"));
                    let owner_principal = Principal {
                        id: "human:local".to_owned(),
                        kind: PrincipalKind::Human,
                        display_name: "human:local".to_owned(),
                        agent_id: None,
                        created_at_unix_ms: now,
                    };
                    let agent_principal = Principal {
                        id: format!("agent:{agent_id}"),
                        kind: PrincipalKind::Agent,
                        display_name: agent_id.to_owned(),
                        agent_id: Some(agent_id.to_owned()),
                        created_at_unix_ms: now,
                    };
                    upsert_principal(&transaction, &owner_principal)?;
                    upsert_principal(&transaction, &agent_principal)?;
                    let exists: Option<i64> = transaction
                        .query_row(
                            "SELECT 1 FROM conversations WHERE id=?1",
                            params![conversation_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if exists.is_none() {
                        transaction.execute(
                            "INSERT INTO conversations(
                               id, title, archived, pinned, is_group, revision, created_at, updated_at
                             ) VALUES (?1, ?2, 0, 0, 0, 0, ?3, ?3)",
                            params![conversation_id, agent_id, now],
                        )?;
                        transaction.execute(
                            "INSERT INTO memberships(
                               id, conversation_id, principal_id, access, status, joined_at, left_at
                             ) VALUES (?1, ?2, ?3, 'owner', 'active', ?4, NULL)",
                            params![new_id("membership"), conversation_id, owner_principal.id, now],
                        )?;
                    }
                    let membership_id: Option<String> = transaction
                        .query_row(
                            "SELECT m.id FROM memberships m JOIN principals p ON p.id=m.principal_id
                             WHERE m.conversation_id=?1
                               AND p.kind='agent' AND p.agent_id=?2
                             ORDER BY CASE m.status WHEN 'active' THEN 0 ELSE 1 END,
                                      m.joined_at DESC, m.id DESC
                             LIMIT 1",
                            params![conversation_id, agent_id],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let membership_id = if let Some(membership_id) = membership_id {
                        let active = lifecycle::reactivate_membership();
                        transaction.execute(
                            "UPDATE memberships
                             SET status=?2, left_at=NULL
                             WHERE id=?1 AND status=?3",
                            params![
                                membership_id,
                                active.as_str(),
                                super::super::MembershipStatus::Left.as_str()
                            ],
                        )?;
                        membership_id
                    } else {
                        let membership_id = new_id("membership");
                        transaction.execute(
                            "INSERT INTO memberships(
                               id, conversation_id, principal_id, access, status, joined_at, left_at
                             ) VALUES (?1, ?2, ?3, 'member', 'active', ?4, NULL)",
                            params![membership_id, conversation_id, agent_principal.id, now],
                        )?;
                        membership_id
                    };
                    if !session_id.trim().is_empty() {
                        transaction.execute(
                            "INSERT INTO migration_provenance(source_kind, source_identity, conversation_id)
                             VALUES ('projection', ?1, ?2)
                             ON CONFLICT(source_kind, source_identity) DO NOTHING",
                            params![source_identity, conversation_id],
                        )?;
                        transaction.execute(
                            "INSERT INTO source_links(id, conversation_id, source_kind, native_identity)
                             VALUES (?1, ?2, 'agent-runtime', ?3)
                             ON CONFLICT(source_kind, native_identity) DO NOTHING",
                            params![new_id("source"), conversation_id, source_identity],
                        )?;
                    }
                    (conversation_id, membership_id, true)
                };

            transaction.execute(
                "INSERT INTO conversation_dispatches(
                   id, conversation_id, membership_id, operation, state, session_mode,
                   runtime_conversation_path, error_code, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 'send', ?4, ?5, NULL, NULL, ?6, ?6)",
                params![
                    dispatch_id,
                    conversation_id,
                    membership_id,
                    lifecycle::initial_dispatch().as_str(),
                    if session_id.trim().is_empty() { "new" } else { "resume" },
                    now,
                ],
            )?;
            let turn_causation_id = if append_user {
                let owner_membership: Option<String> = transaction
                    .query_row(
                        "SELECT m.id FROM memberships m JOIN principals p ON p.id=m.principal_id
                         WHERE m.conversation_id=?1 AND m.status='active' AND p.kind='human'
                         ORDER BY m.joined_at, m.id LIMIT 1",
                        params![conversation_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let user_event_id = new_id("event");
                insert_event(
                    &transaction,
                    &user_event_id,
                    &conversation_id,
                    owner_membership.as_deref(),
                    EventKind::Message,
                    &[NewEventPart {
                        id: String::new(),
                        kind: EventPartKind::Text,
                        content: text.to_owned(),
                    }],
                    causation_id,
                    Some(&dispatch_id),
                    true,
                    false,
                    now,
                )?;
                Some(user_event_id)
            } else {
                causation_id.map(str::to_owned)
            };
            let event_id = new_id("event");
            insert_event(
                &transaction,
                &event_id,
                &conversation_id,
                Some(&membership_id),
                EventKind::Message,
                &[],
                turn_causation_id.as_deref(),
                Some(&dispatch_id),
                false,
                false,
                now,
            )?;
            transaction.commit()?;
            Ok(ConversationRuntimeScope {
                dispatch_id,
                conversation_id,
                membership_id,
                event_id,
            })
        })
    }

    /// Record the host-admitted response mode for this actual PersistentTurn.
    /// Model JSON and caller flags cannot set this marker.
    pub fn admit_runtime_response_mode(
        &self,
        scope: &ConversationRuntimeScope,
        mode: &str,
    ) -> StoreResult<()> {
        let mode = mode.trim();
        if mode.is_empty() {
            return Err(anyhow!("runtime_response_mode_invalid"));
        }
        let content = crate::continuity::trusted_response_mode_metadata(mode);
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: Option<i64> = transaction
                .query_row(
                    "SELECT 1 FROM events
                     WHERE id=?1 AND conversation_id=?2 AND correlation_id=?3
                       AND author_membership_id=?4 AND finalized=0",
                    params![
                        scope.event_id,
                        scope.conversation_id,
                        scope.dispatch_id,
                        scope.membership_id,
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(anyhow!("runtime_dispatch_not_active"));
            }
            let already = load_trusted_response_mode(&transaction, &scope.event_id)?;
            if already.as_deref() == Some(mode) {
                transaction.commit()?;
                return Ok(());
            }
            if already.is_some() {
                return Err(anyhow!("runtime_response_mode_conflict"));
            }
            let ordinal: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(ordinal), -1)+1 FROM event_parts WHERE event_id=?1",
                params![scope.event_id],
                |row| row.get(0),
            )?;
            insert_runtime_event_part(
                &transaction,
                &scope.conversation_id,
                &scope.event_id,
                ordinal,
                &NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Metadata,
                    content,
                },
                None,
                now,
            )?;
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn runtime_response_mode(
        &self,
        scope: &ConversationRuntimeScope,
    ) -> StoreResult<Option<String>> {
        self.with_connection(|connection| load_trusted_response_mode(connection, &scope.event_id))
    }

    /// Replay cursors are allocated only for frames this store actually
    /// persists. User-speech is already a Canonical Message Event and must
    /// not occupy a runtime cursor.
    pub fn runtime_frame_commits_cursor(frame: &Value) -> bool {
        !runtime_frame_is_user_speech(frame)
    }

    /// Commit one replayable frame before it is published to any observer.
    /// Large frames are split across canonical metadata parts while preserving
    /// one runtime cursor.
    pub fn append_runtime_frame(
        &self,
        scope: &ConversationRuntimeScope,
        cursor: u64,
        frame: &Value,
    ) -> StoreResult<()> {
        if cursor == 0 || cursor > i64::MAX as u64 {
            return Err(anyhow!("runtime_cursor_invalid"));
        }
        // Human speech is already one Canonical Message Event. The live
        // observer may still emit this delta, but it must never become Parts
        // on the agent-authored turn Event.
        if runtime_frame_is_user_speech(frame) {
            return Ok(());
        }
        let encoded = serde_json::to_string(frame)?;
        let parts = runtime_frame_parts(&encoded);
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let state: Option<(String, i64)> = transaction
                .query_row(
                    "SELECT d.state, e.finalized FROM conversation_dispatches d
                     JOIN events e ON e.id=?4 AND e.conversation_id=d.conversation_id
                       AND e.correlation_id=d.id AND e.author_membership_id=d.membership_id
                     WHERE d.id=?1 AND d.conversation_id=?2 AND d.membership_id=?3",
                    params![
                        scope.dispatch_id,
                        scope.conversation_id,
                        scope.membership_id,
                        scope.event_id,
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if !matches!(state.as_ref(), Some((state, 0)) if matches!(state.as_str(), "accepted" | "running")) {
                return Err(anyhow!("runtime_dispatch_not_active"));
            }
            let cursor_exists: Option<i64> = transaction
                .query_row(
                    "SELECT 1 FROM event_parts WHERE event_id=?1 AND runtime_cursor=?2 LIMIT 1",
                    params![scope.event_id, cursor as i64],
                    |row| row.get(0),
                )
                .optional()?;
            if cursor_exists.is_some() {
                return Err(anyhow!("runtime_cursor_duplicate"));
            }
            let mut ordinal: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(ordinal), -1)+1 FROM event_parts WHERE event_id=?1",
                params![scope.event_id],
                |row| row.get(0),
            )?;
            let trusted_mode = load_trusted_response_mode(&transaction, &scope.event_id)?;
            let completed_snapshot = frame.get("event").and_then(Value::as_str)
                == Some("agent.message.completed");
            let message_unit_marker = frame
                .pointer("/payload/messageUnit")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|value| serde_json::json!({"messageUnit": value}).to_string());
            for mut part in runtime_semantic_parts(frame, trusted_mode.as_deref()) {
                if completed_snapshot && part.kind == EventPartKind::Text {
                    let visible_text: String = if let Some(marker) = message_unit_marker.as_deref() {
                        transaction.query_row(
                            "SELECT COALESCE(GROUP_CONCAT(content, ''), '') FROM (
                               SELECT content FROM event_parts
                               WHERE event_id=?1 AND kind='text'
                                 AND ordinal > COALESCE((
                                   SELECT MAX(ordinal) FROM event_parts
                                   WHERE event_id=?1 AND kind='metadata' AND content=?2
                                 ), -1)
                               ORDER BY ordinal
                             )",
                            params![scope.event_id, marker],
                            |row| row.get(0),
                        )?
                    } else {
                        transaction.query_row(
                            "SELECT COALESCE(GROUP_CONCAT(content, ''), '') FROM (
                               SELECT content FROM event_parts
                               WHERE event_id=?1 AND kind='text' ORDER BY ordinal
                             )",
                            params![scope.event_id],
                            |row| row.get(0),
                        )?
                    };
                    if !visible_text.is_empty() {
                        if part.content == visible_text {
                            continue;
                        }
                        if let Some(missing_suffix) = part.content.strip_prefix(&visible_text) {
                            if missing_suffix.is_empty() {
                                continue;
                            }
                            part.content = missing_suffix.to_owned();
                        } else {
                            // Distinct final output (for example the completed
                            // reply after interim commentary): it is a separate
                            // message unit and must render as its own bubble,
                            // never dropped nor merged into the earlier text.
                            let last_is_unit_marker: bool = transaction.query_row(
                                "SELECT COUNT(*) FROM event_parts
                                 WHERE event_id=?1 AND kind='metadata'
                                   AND content LIKE '%\"messageUnit\"%'
                                   AND ordinal = (
                                     SELECT MAX(ordinal) FROM event_parts
                                     WHERE event_id=?1
                                   )",
                                params![scope.event_id],
                                |row| row.get::<_, i64>(0),
                            )? > 0;
                            if !last_is_unit_marker {
                                let separator = serde_json::json!({
                                    "messageUnit": format!("completed:{ordinal}")
                                })
                                .to_string();
                                let separator_exists: Option<i64> = transaction
                                    .query_row(
                                        "SELECT 1 FROM event_parts
                                         WHERE event_id=?1 AND kind='metadata'
                                           AND content=?2 LIMIT 1",
                                        params![scope.event_id, separator],
                                        |row| row.get(0),
                                    )
                                    .optional()?;
                                if separator_exists.is_none() {
                                    insert_runtime_event_part(
                                        &transaction,
                                        &scope.conversation_id,
                                        &scope.event_id,
                                        ordinal,
                                        &NewEventPart {
                                            id: String::new(),
                                            kind: EventPartKind::Metadata,
                                            content: separator,
                                        },
                                        None,
                                        now,
                                    )?;
                                    ordinal += 1;
                                }
                            }
                        }
                    }
                }
                if part.kind == EventPartKind::Metadata
                    && (part.content.contains("\"lifecycle\"")
                        || part.content.contains("\"messageUnit\""))
                    && transaction
                        .query_row(
                            "SELECT 1 FROM event_parts
                             WHERE event_id=?1 AND kind='metadata' AND content=?2 LIMIT 1",
                            params![scope.event_id, part.content],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?
                        .is_some()
                {
                    continue;
                }
                insert_runtime_event_part(
                    &transaction,
                    &scope.conversation_id,
                    &scope.event_id,
                    ordinal,
                    &part,
                    None,
                    now,
                )?;
                ordinal += 1;
            }
            for part in parts {
                insert_runtime_event_part(
                    &transaction,
                    &scope.conversation_id,
                    &scope.event_id,
                    ordinal,
                    &part,
                    Some(cursor as i64),
                    now,
                )?;
                ordinal += 1;
            }
            let running = lifecycle::start_dispatch();
            transaction.execute(
                "UPDATE conversation_dispatches SET state=?2, updated_at=?3
                 WHERE id=?1 AND state=?4",
                params![
                    scope.dispatch_id,
                    running.as_str(),
                    now,
                    DispatchState::Accepted.as_str()
                ],
            )?;
            bump_revision(&transaction, &scope.conversation_id, now)?;
            transaction.commit()?;
            Ok(())
        })
    }

    /// Page committed frames for a single canonical turn. The composite
    /// correlation/cursor index makes fallback proportional to returned data.
    pub fn runtime_frames_after(
        &self,
        scope: &ConversationRuntimeScope,
        after_cursor: u64,
        through_cursor: u64,
        limit: usize,
    ) -> StoreResult<Vec<Value>> {
        self.runtime_raw_frames_after(scope, after_cursor, through_cursor, limit)?
            .into_iter()
            .map(|frame| serde_json::from_str(&frame.raw_text).map_err(Into::into))
            .collect()
    }

    /// Persist the terminal lifecycle and dispatch state in one canonical
    /// transaction. Terminal metadata is not a replay cursor frame.
    pub fn finish_runtime_dispatch(
        &self,
        scope: &ConversationRuntimeScope,
        terminal: &Value,
        state: DispatchState,
        error_code: Option<&str>,
    ) -> StoreResult<DispatchState> {
        if !matches!(
            state,
            DispatchState::Completed | DispatchState::Failed | DispatchState::Cancelled
        ) {
            return Err(anyhow!("runtime_terminal_state_invalid"));
        }
        let now = now_ms();
        let runtime_conversation_path = terminal
            .get("sourcePath")
            .or_else(|| terminal.get("conversationPath"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let finalized: Option<i64> = transaction
                .query_row(
                    "SELECT finalized FROM events
                     WHERE id=?1 AND conversation_id=?2 AND correlation_id=?3
                       AND author_membership_id=?4 AND kind='message'",
                    params![
                        scope.event_id,
                        scope.conversation_id,
                        scope.dispatch_id,
                        scope.membership_id,
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if finalized != Some(0) {
                return Err(anyhow!("runtime_dispatch_not_active"));
            }
            let trusted_mode = load_trusted_response_mode(&transaction, &scope.event_id)?;
            let envelope_mode =
                crate::continuity::is_assistant_turn_response_mode(trusted_mode.as_deref());
            let terminal_output = terminal
                .get("output")
                .and_then(Value::as_str)
                .filter(|output| !output.is_empty());
            let envelope_published = if envelope_mode && state == DispatchState::Completed {
                terminal_output.and_then(crate::continuity::published_terminal_envelope)
            } else {
                None
            };
            let envelope_invalid =
                envelope_mode && state == DispatchState::Completed && envelope_published.is_none();
            let persisted_state = if envelope_invalid {
                DispatchState::Failed
            } else {
                state
            };
            let persisted_error = if envelope_invalid {
                Some(crate::continuity::ASSISTANT_TURN_INVALID_ERROR.to_owned())
            } else {
                error_code.map(str::to_owned)
            };
            let error_code = persisted_error.as_deref();
            let current_dispatch: String = transaction.query_row(
                "SELECT state FROM conversation_dispatches WHERE id=?1",
                params![scope.dispatch_id],
                |row| row.get(0),
            )?;
            let current_dispatch = DispatchState::from_name(&current_dispatch)
                .ok_or_else(|| anyhow!("runtime_dispatch_state_invalid"))?;
            if !lifecycle::dispatch_permits(current_dispatch, persisted_state) {
                return Err(anyhow!("runtime_dispatch_transition_invalid"));
            }
            let changed = transaction.execute(
                "UPDATE conversation_dispatches SET state=?2, error_code=?3, updated_at=?4,
                   runtime_conversation_path=COALESCE(?5, runtime_conversation_path),
                   terminal_payload=?6
                 WHERE id=?1 AND state=?7",
                params![
                    scope.dispatch_id,
                    enum_wire(persisted_state)?,
                    error_code,
                    now,
                    runtime_conversation_path,
                    serde_json::to_string(terminal)?,
                    current_dispatch.as_str(),
                ],
            )?;
            if changed != 1 {
                return Err(anyhow!("runtime_dispatch_not_active"));
            }
            // A dispatch id claimed through the Subagent MCP door is also the
            // lineage claim id; settle that claim in the same transaction so
            // the claims table never lingers `running` past the turn.
            dispatches::writeback_subagent_claim_terminal(
                &transaction,
                &scope.dispatch_id,
                persisted_state,
            )?;
            let direct_turn_state = match persisted_state {
                DispatchState::Completed => TurnState::Succeeded,
                DispatchState::Cancelled => TurnState::Cancelled,
                DispatchState::Failed => TurnState::Failed,
                _ => unreachable!("terminal dispatch state validated above"),
            };
            transaction.execute(
                "UPDATE direct_turns SET state=?2
                 WHERE id=?1 AND conversation_id=?3 AND membership_id=?4 AND state='running'",
                params![
                    scope.dispatch_id,
                    enum_wire(direct_turn_state)?,
                    scope.conversation_id,
                    scope.membership_id,
                ],
            )?;
            let mut ordinal: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(ordinal), -1)+1 FROM event_parts WHERE event_id=?1",
                params![scope.event_id],
                |row| row.get(0),
            )?;
            let visible_text: String = transaction.query_row(
                "SELECT COALESCE(GROUP_CONCAT(content, ''), '') FROM (
                   SELECT content FROM event_parts
                   WHERE event_id=?1 AND kind='text' ORDER BY ordinal
                 )",
                params![scope.event_id],
                |row| row.get(0),
            )?;
            if persisted_state == DispatchState::Completed {
                if let Some((reply, proposal)) = envelope_published.as_ref() {
                    let missing_suffix = if visible_text.is_empty() {
                        Some(reply.as_str())
                    } else {
                        reply
                            .strip_prefix(&visible_text)
                            .filter(|suffix| !suffix.is_empty())
                    };
                    if let Some(text) = missing_suffix {
                        insert_runtime_event_part(
                            &transaction,
                            &scope.conversation_id,
                            &scope.event_id,
                            ordinal,
                            &NewEventPart {
                                id: String::new(),
                                kind: EventPartKind::Text,
                                content: text.to_owned(),
                            },
                            None,
                            now,
                        )?;
                        ordinal += 1;
                    }
                    let proposal_exists: bool = transaction.query_row(
                        "SELECT EXISTS(SELECT 1 FROM event_parts
                         WHERE event_id=?1 AND kind='metadata' AND content=?2)",
                        params![scope.event_id, proposal],
                        |row| row.get(0),
                    )?;
                    if !proposal_exists {
                        insert_runtime_event_part(
                            &transaction,
                            &scope.conversation_id,
                            &scope.event_id,
                            ordinal,
                            &NewEventPart {
                                id: String::new(),
                                kind: EventPartKind::Metadata,
                                content: proposal.clone(),
                            },
                            None,
                            now,
                        )?;
                        ordinal += 1;
                    }
                } else if let Some(output) = terminal_output {
                    let missing_suffix = if visible_text.is_empty() {
                        Some(output)
                    } else {
                        output
                            .strip_prefix(&visible_text)
                            .filter(|suffix| !suffix.is_empty())
                    };
                    if let Some(text) = missing_suffix {
                        insert_runtime_event_part(
                            &transaction,
                            &scope.conversation_id,
                            &scope.event_id,
                            ordinal,
                            &NewEventPart {
                                id: String::new(),
                                kind: EventPartKind::Text,
                                content: text.to_owned(),
                            },
                            None,
                            now,
                        )?;
                        ordinal += 1;
                    }
                }
            } else {
                // A typed MCP tool-result is already the caller-visible
                // failure. A second diagnostic part would be classified as a
                // generic caller runtime failure and hide that code.
                let tool_result_exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event_parts
                     WHERE event_id=?1 AND kind='tool-result')",
                    params![scope.event_id],
                    |row| row.get(0),
                )?;
                if !tool_result_exists {
                    insert_runtime_event_part(
                        &transaction,
                        &scope.conversation_id,
                        &scope.event_id,
                        ordinal,
                        &NewEventPart {
                            id: String::new(),
                            kind: EventPartKind::Diagnostic,
                            content: runtime_terminal_diagnostic(terminal, error_code),
                        },
                        None,
                        now,
                    )?;
                    ordinal += 1;
                }
            }
            if persisted_state == DispatchState::Completed {
                for stage in [
                    "submitted",
                    "accepted",
                    "processing",
                    "responding",
                    "completed",
                ] {
                    let content = serde_json::json!({"lifecycle": stage}).to_string();
                    let exists: bool = transaction.query_row(
                        "SELECT EXISTS(SELECT 1 FROM event_parts
                         WHERE event_id=?1 AND kind='metadata' AND content=?2)",
                        params![scope.event_id, content],
                        |row| row.get(0),
                    )?;
                    if exists {
                        continue;
                    }
                    insert_runtime_event_part(
                        &transaction,
                        &scope.conversation_id,
                        &scope.event_id,
                        ordinal,
                        &NewEventPart {
                            id: String::new(),
                            kind: EventPartKind::Metadata,
                            content,
                        },
                        None,
                        now,
                    )?;
                    ordinal += 1;
                }
            } else {
                let lifecycle =
                    serde_json::json!({"lifecycle": enum_wire(persisted_state)?}).to_string();
                insert_runtime_event_part(
                    &transaction,
                    &scope.conversation_id,
                    &scope.event_id,
                    ordinal,
                    &NewEventPart {
                        id: String::new(),
                        kind: EventPartKind::Metadata,
                        content: lifecycle,
                    },
                    None,
                    now,
                )?;
            }
            transaction.execute(
                "UPDATE events SET finalized=1 WHERE id=?1 AND finalized=0",
                params![scope.event_id],
            )?;
            bump_revision(&transaction, &scope.conversation_id, now)?;
            transaction.commit()?;
            Ok(persisted_state)
        })
    }
}
