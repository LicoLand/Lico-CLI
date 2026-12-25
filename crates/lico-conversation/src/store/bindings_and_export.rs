use super::*;

impl ConversationStore {
    #[doc(hidden)]
    pub fn mark_direct_turn_running(&self, turn_id: &str) -> StoreResult<bool> {
        validate_identifier(turn_id, "direct_turn_id")?;
        self.with_connection(|connection| {
            Ok(connection.execute(
                "UPDATE direct_turns SET state='running' WHERE id=?1 AND state='claimed'",
                params![turn_id],
            )? == 1)
        })
    }

    /// Settle a mention turn whose dispatch was never opened. When a dispatch
    /// row with the turn's identity exists, the dispatch completion authority
    /// already owns the terminal write and this call is a no-op.
    pub fn fail_direct_turn_unless_dispatched(
        &self,
        turn_id: &str,
        diagnostic: &str,
    ) -> StoreResult<bool> {
        validate_identifier(turn_id, "direct_turn_id")?;
        validate_required_text(diagnostic, "direct_turn_diagnostic")?;
        let opened = self.with_connection(|connection| {
            Ok(connection
                .query_row(
                    "SELECT 1 FROM conversation_dispatches WHERE id=?1",
                    params![turn_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some())
        })?;
        if opened {
            return Ok(false);
        }
        self.fail_direct_turn(turn_id, diagnostic)?;
        Ok(true)
    }

    pub(in super::super) fn fail_direct_turn(
        &self,
        turn_id: &str,
        diagnostic: &str,
    ) -> StoreResult<ConversationEvent> {
        validate_identifier(turn_id, "direct_turn_id")?;
        validate_required_text(diagnostic, "direct_turn_diagnostic")?;
        let event_id = new_id("event");
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (conversation_id, source_event_id, membership_id, current_state): (
                String,
                String,
                String,
                String,
            ) = transaction.query_row(
                "SELECT conversation_id, source_event_id, membership_id, state
                 FROM direct_turns WHERE id=?1",
                params![turn_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            if current_state == "running" {
                let changed = transaction.execute(
                    "UPDATE direct_turns SET state='failed' WHERE id=?1 AND state='running'",
                    params![turn_id],
                )?;
                if changed != 1 {
                    return Err(anyhow!("direct_turn_not_running"));
                }
            } else if current_state != "failed" {
                return Err(anyhow!("direct_turn_not_running"));
            }
            let runtime_event_id: Option<String> = transaction
                .query_row(
                    "SELECT id FROM events
                     WHERE conversation_id=?1 AND author_membership_id=?2
                       AND causation_id=?3 AND correlation_id=?4
                       AND kind='message' AND finalized=1
                     ORDER BY sequence DESC LIMIT 1",
                    params![conversation_id, membership_id, source_event_id, turn_id],
                    |row| row.get(0),
                )
                .optional()?;
            let event = if let Some(runtime_event_id) = runtime_event_id {
                event_by_id(&transaction, &runtime_event_id)?
            } else {
                insert_event(
                    &transaction,
                    &event_id,
                    &conversation_id,
                    Some(&membership_id),
                    EventKind::Message,
                    &[NewEventPart {
                        id: String::new(),
                        kind: EventPartKind::Diagnostic,
                        content: diagnostic.to_owned(),
                    }],
                    Some(&source_event_id),
                    Some(turn_id),
                    true,
                    false,
                    now,
                )?
            };
            transaction.commit()?;
            Ok(event)
        })
    }

    #[doc(hidden)]
    pub fn direct_turn(&self, turn_id: &str) -> StoreResult<DirectTurn> {
        self.direct_turn_record(turn_id)?
            .ok_or_else(|| anyhow!("direct_turn_not_found"))
    }

    /// The durable record for one direct turn, or `None` when the store holds
    /// none. Callers that must tell "no such turn" apart from a failed read
    /// use this, since the error of [`Self::direct_turn`] cannot.
    pub fn direct_turn_record(&self, turn_id: &str) -> StoreResult<Option<DirectTurn>> {
        validate_identifier(turn_id, "direct_turn_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT id, conversation_id, source_event_id, membership_id, state, ordinal
                     FROM direct_turns WHERE id=?1",
                    params![turn_id],
                    direct_turn_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn finalize_event(&self, event_id: &str) -> StoreResult<()> {
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let conversation_id: String = transaction.query_row(
                "SELECT conversation_id FROM events WHERE id=?1",
                params![event_id],
                |row| row.get(0),
            )?;
            let changed = transaction.execute(
                "UPDATE events SET finalized=1 WHERE id=?1 AND finalized=0",
                params![event_id],
            )?;
            if changed == 0 {
                return Err(anyhow!("event_already_finalized"));
            }
            bump_revision(&transaction, &conversation_id, now_ms())?;
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn source_link(
        &self,
        conversation_id: &str,
        source_kind: &str,
        native_identity: &str,
    ) -> StoreResult<SourceLink> {
        validate_required_text(source_kind, "source_kind")?;
        validate_required_text(native_identity, "native_identity")?;
        let id = new_id("source");
        self.with_connection(|connection| {
            connection.execute(
                "INSERT INTO source_links(id, conversation_id, source_kind, native_identity)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(source_kind, native_identity) DO NOTHING",
                params![id, conversation_id, source_kind, native_identity],
            )?;
            connection
                .query_row(
                    "SELECT id, conversation_id, source_kind, native_identity FROM source_links
                 WHERE source_kind=?1 AND native_identity=?2",
                    params![source_kind, native_identity],
                    source_link_from_row,
                )
                .map_err(Into::into)
        })
    }

    pub fn runtime_binding(&self, binding: RuntimeBinding) -> StoreResult<()> {
        validate_identifier(&binding.conversation_id, "conversation_id")?;
        validate_identifier(&binding.membership_id, "membership_id")?;
        self.with_connection(|connection| {
            connection.execute(
                "INSERT INTO runtime_bindings(id, conversation_id, membership_id, lane, availability, safe_reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(conversation_id, membership_id, lane) DO UPDATE SET
                 availability=excluded.availability, safe_reason=excluded.safe_reason",
                params![binding.id, binding.conversation_id, binding.membership_id, binding.lane,
                    binding.availability, binding.safe_reason],
            )?;
            Ok(())
        })
    }

    #[doc(hidden)]
    pub fn runtime_binding_with_private_location(
        &self,
        binding: RuntimeBinding,
        runtime_session_id: Option<&str>,
        runtime_conversation_path: Option<&str>,
        working_directory: Option<&str>,
    ) -> StoreResult<()> {
        validate_identifier(&binding.conversation_id, "conversation_id")?;
        validate_identifier(&binding.membership_id, "membership_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(session_id) = runtime_session_id {
                native_sessions::record_native_session(
                    &transaction,
                    &binding.conversation_id,
                    &binding.membership_id,
                    session_id,
                )?;
            }
            transaction.execute(
                "INSERT INTO runtime_bindings(
                   id, conversation_id, membership_id, lane, availability, safe_reason,
                   runtime_session_id, runtime_conversation_path, working_directory
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(conversation_id, membership_id, lane) DO UPDATE SET
                   availability=excluded.availability,
                   safe_reason=excluded.safe_reason,
                   runtime_session_id=excluded.runtime_session_id,
                   runtime_conversation_path=excluded.runtime_conversation_path,
                   working_directory=excluded.working_directory",
                params![
                    binding.id,
                    binding.conversation_id,
                    binding.membership_id,
                    binding.lane,
                    binding.availability,
                    binding.safe_reason,
                    runtime_session_id,
                    runtime_conversation_path,
                    working_directory,
                ],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn create_dispatch(
        &self,
        conversation_id: &str,
        membership_id: &str,
        operation: &str,
        session_mode: DispatchSessionMode,
    ) -> StoreResult<ConversationDispatch> {
        let _arrival = self.admit_arrival()?;
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        validate_required_text(operation, "dispatch_operation")?;
        let dispatch_id = new_id("dispatch");
        let now = now_ms();
        self.with_connection(|connection| {
            let eligible: Option<i64> = connection
                .query_row(
                    "SELECT 1 FROM memberships m JOIN principals p ON p.id=m.principal_id
                     WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active' AND p.kind='agent'",
                    params![membership_id, conversation_id],
                    |row| row.get(0),
                )
                .optional()?;
            if eligible.is_none() {
                return Err(anyhow!("dispatch_membership_unavailable"));
            }
            connection.execute(
                "INSERT INTO conversation_dispatches(
                   id, conversation_id, membership_id, operation, state, session_mode,
                   runtime_conversation_path, error_code, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7, ?7)",
                params![
                    dispatch_id,
                    conversation_id,
                    membership_id,
                    operation,
                    lifecycle::initial_dispatch().as_str(),
                    enum_wire(session_mode)?,
                    now,
                ],
            )?;
            dispatch_by_id(connection, &dispatch_id)
        })
    }

    pub fn update_dispatch(
        &self,
        dispatch_id: &str,
        state: DispatchState,
        runtime_conversation_path: Option<&str>,
        error_code: Option<&str>,
    ) -> StoreResult<()> {
        validate_identifier(dispatch_id, "dispatch_id")?;
        if runtime_conversation_path.is_some_and(|value| value.trim().is_empty()) {
            return Err(anyhow!("dispatch_runtime_location_invalid"));
        }
        self.with_connection(|connection| {
            let current: Option<String> = connection
                .query_row(
                    "SELECT state FROM conversation_dispatches WHERE id=?1",
                    params![dispatch_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current) = current else {
                return Err(anyhow!("dispatch_not_found"));
            };
            let current = DispatchState::from_name(&current)
                .ok_or_else(|| anyhow!("dispatch_state_invalid"))?;
            if !lifecycle::dispatch_permits(current, state) {
                return Err(anyhow!("dispatch_transition_invalid"));
            }
            let changed = connection.execute(
                "UPDATE conversation_dispatches SET state=?2,
                   runtime_conversation_path=COALESCE(?3, runtime_conversation_path),
                   error_code=?4, updated_at=?5 WHERE id=?1 AND state=?6",
                params![
                    dispatch_id,
                    enum_wire(state)?,
                    runtime_conversation_path,
                    error_code,
                    now_ms(),
                    current.as_str(),
                ],
            )?;
            if changed == 0 {
                return Err(anyhow!("dispatch_not_found"));
            }
            Ok(())
        })
    }

    pub fn latest_resumable_dispatch(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<ConversationDispatch>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT id, conversation_id, membership_id, operation, state, session_mode,
                       runtime_conversation_path, error_code, created_at, updated_at
                     FROM conversation_dispatches
                     WHERE conversation_id=?1 AND membership_id=?2 AND state='completed'
                       AND runtime_conversation_path IS NOT NULL
                     ORDER BY updated_at DESC, id DESC LIMIT 1",
                    params![conversation_id, membership_id],
                    dispatch_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    /// Read one canonical dispatch record by its durable identity. An unknown
    /// identity returns an absent record rather than an error, so restart
    /// recovery distinguishes a never-opened dispatch from any recorded
    /// state without adding a second bookkeeping row.
    pub fn dispatch_record(&self, dispatch_id: &str) -> StoreResult<Option<ConversationDispatch>> {
        validate_identifier(dispatch_id, "dispatch_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT id, conversation_id, membership_id, operation, state, session_mode,
                       runtime_conversation_path, error_code, created_at, updated_at
                     FROM conversation_dispatches WHERE id=?1",
                    params![dispatch_id],
                    dispatch_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    /// Latest send dispatch for one Membership. Ordinary send bookkeeping only;
    /// child-work recovery uses the persisted operation identity, not this scan.
    pub fn latest_send_dispatch(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<ConversationDispatch>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT id, conversation_id, membership_id, operation, state, session_mode,
                       runtime_conversation_path, error_code, created_at, updated_at
                     FROM conversation_dispatches
                     WHERE conversation_id=?1 AND membership_id=?2 AND operation='send'
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![conversation_id, membership_id],
                    dispatch_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    /// Canonical agent-authored turn Event for one dispatch identity.
    /// Correlation plus author Membership is the existing unit; this does not
    /// invent a second transcript.
    pub fn agent_turn_event_for_dispatch(
        &self,
        conversation_id: &str,
        dispatch_id: &str,
    ) -> StoreResult<Option<ConversationEvent>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(dispatch_id, "dispatch_id")?;
        self.with_connection(|connection| {
            let event_id: Option<String> = connection
                .query_row(
                    "SELECT e.id FROM events e
                     JOIN conversation_dispatches d ON d.id=e.correlation_id
                     WHERE e.conversation_id=?1 AND e.correlation_id=?2
                       AND e.author_membership_id=d.membership_id
                       AND e.kind='message'
                     ORDER BY e.sequence DESC LIMIT 1",
                    params![conversation_id, dispatch_id],
                    |row| row.get(0),
                )
                .optional()?;
            match event_id {
                Some(id) => event_by_id(connection, &id).map(Some),
                None => Ok(None),
            }
        })
    }

    pub fn migration_conversation(
        &self,
        source_kind: &str,
        source_identity: &str,
    ) -> StoreResult<Option<String>> {
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT conversation_id FROM migration_provenance WHERE source_kind=?1 AND source_identity=?2",
                    params![source_kind, source_identity],
                    |row| row.get(0),
                )
                .optional()
                .map_err(Into::into)
        })
    }

    /// Remove a partially written deterministic migration target before the
    /// source is replayed. A completed provenance row always wins and is never
    /// modified here.
    #[doc(hidden)]
    pub fn reset_incomplete_migration_conversation(
        &self,
        source_kind: &str,
        source_identity: &str,
        conversation_id: &str,
    ) -> StoreResult<()> {
        validate_required_text(source_kind, "migration_source_kind")?;
        validate_required_text(source_identity, "migration_source_identity")?;
        validate_identifier(conversation_id, "conversation_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let completed: Option<i64> = transaction
                .query_row(
                    "SELECT 1 FROM migration_provenance
                     WHERE source_kind=?1 AND source_identity=?2",
                    params![source_kind, source_identity],
                    |row| row.get(0),
                )
                .optional()?;
            if completed.is_none() {
                transaction.execute(
                    "DELETE FROM event_search WHERE conversation_id=?1",
                    params![conversation_id],
                )?;
                transaction.execute(
                    "DELETE FROM event_parts WHERE event_id IN
                     (SELECT id FROM events WHERE conversation_id=?1)",
                    params![conversation_id],
                )?;
                transaction.execute(
                    "DELETE FROM direct_turns WHERE conversation_id=?1",
                    params![conversation_id],
                )?;
                transaction.execute(
                    "DELETE FROM events WHERE conversation_id=?1",
                    params![conversation_id],
                )?;
                for table in [
                    "subagent_dispatch_deliveries",
                    "subagent_dispatch_claims",
                    "conversation_dispatches",
                    "runtime_bindings",
                    "source_links",
                    "room_blackboards",
                    "memberships",
                ] {
                    transaction.execute(
                        &format!("DELETE FROM {table} WHERE conversation_id=?1"),
                        params![conversation_id],
                    )?;
                }
                transaction.execute(
                    "DELETE FROM conversations WHERE id=?1",
                    params![conversation_id],
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn record_migration(
        &self,
        source_kind: &str,
        source_identity: &str,
        conversation_id: &str,
    ) -> StoreResult<()> {
        self.with_connection(|connection| {
            connection.execute(
                "INSERT INTO migration_provenance(source_kind, source_identity, conversation_id)
                 VALUES (?1, ?2, ?3) ON CONFLICT(source_kind, source_identity) DO NOTHING",
                params![source_kind, source_identity, conversation_id],
            )?;
            Ok(())
        })
    }

    /// Export public Conversation facts without runtime handles, executor
    /// claims, absolute paths, or migration internals.
    pub fn export_bundle(
        &self,
        destination: &Path,
        conversation_ids: &[String],
    ) -> StoreResult<serde_json::Value> {
        path_security::validate_export_destination(destination)?;
        self.with_connection(|connection| {
            let selected_ids = if conversation_ids.is_empty() {
                list_inner(connection, false)?
                    .into_iter()
                    .map(|summary| summary.id)
                    .collect::<Vec<_>>()
            } else {
                conversation_ids
                    .iter()
                    .map(|id| id.trim().to_owned())
                    .filter(|id| !id.is_empty())
                    .collect::<Vec<_>>()
            };
            if selected_ids.is_empty() {
                return Err(anyhow!("conversation_export_empty"));
            }
            if selected_ids.len() > 500 {
                return Err(anyhow!("conversation_export_entry_limit_exceeded"));
            }
            let mut conversations = Vec::new();
            for id in &selected_ids {
                // Board edits also advance the conversation revision. Export both
                // and the per-key CAS tokens from the same SQLite snapshot.
                let snapshot = connection.unchecked_transaction()?;
                let conversation = get_inner(&snapshot, id)?;
                let mut events = Vec::new();
                let mut cursor = None;
                loop {
                    let page = page_events_inner(&snapshot, id, cursor, MAX_EVENT_PAGE_SIZE)?;
                    let done = page.next_cursor.is_none() || page.events.is_empty();
                    cursor = page.next_cursor.and_then(|value| value.parse::<i64>().ok());
                    events.extend(page.events);
                    if done {
                        break;
                    }
                }
                let mut entry =
                    serde_json::json!({ "conversation": conversation, "events": events });
                let board = blackboards::read(&snapshot, id)?;
                snapshot.commit()?;
                if board.revision > 0 {
                    entry["blackboard"] = serde_json::to_value(board)?;
                }
                conversations.push(entry);
            }
            let bundle = serde_json::json!({
                "kind": "lico-conversation-bundle",
                "schemaVersion": super::super::CONVERSATION_SCHEMA_VERSION,
                "conversations": conversations,
            });
            let text = serde_json::to_string_pretty(&bundle)?;
            path_security::atomic_write_private_text(destination, &text)?;
            Ok(serde_json::json!({ "ok": true, "count": conversations.len() }))
        })
    }

    /// Import one current-schema public bundle. Identity collisions never
    /// overwrite existing local facts.
    pub fn import_bundle(&self, source: &Path) -> StoreResult<serde_json::Value> {
        let bytes = std::fs::read(source)?;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(anyhow!("conversation_import_too_large"));
        }
        let bundle: serde_json::Value = serde_json::from_slice(&bytes)?;
        if bundle.get("kind").and_then(serde_json::Value::as_str)
            != Some("lico-conversation-bundle")
            || bundle
                .get("schemaVersion")
                .and_then(serde_json::Value::as_str)
                != Some(super::super::CONVERSATION_SCHEMA_VERSION)
        {
            return Err(anyhow!("conversation_import_schema_invalid"));
        }
        let entries = bundle
            .get("conversations")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| anyhow!("conversation_import_payload_invalid"))?;
        if entries.len() > 500 {
            return Err(anyhow!("conversation_import_entry_limit_exceeded"));
        }
        let mut parsed = Vec::with_capacity(entries.len());
        let mut already_present = 0usize;
        for entry in entries {
            let conversation: Conversation = serde_json::from_value(
                entry
                    .get("conversation")
                    .cloned()
                    .ok_or_else(|| anyhow!("conversation_import_payload_invalid"))?,
            )?;
            let raw_events = entry
                .get("events")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| anyhow!("conversation_import_payload_invalid"))?;
            if raw_events.len() > 100_000 {
                return Err(anyhow!("conversation_import_event_limit_exceeded"));
            }
            let events = raw_events
                .iter()
                .cloned()
                .map(serde_json::from_value::<ConversationEvent>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            validate_import_entry(&conversation, &events)?;
            let board = entry
                .get("blackboard")
                .cloned()
                .map(|value| blackboards::parse_import(&conversation, value))
                .transpose()?;
            match self.get(&conversation.id) {
                Ok(existing)
                    if {
                        let mut cmp = existing.clone();
                        if conversation.prism_session_id.is_none() {
                            cmp.prism_session_id = None;
                        }
                        cmp == conversation
                    } =>
                {
                    let stored = self.room_blackboard(&conversation.id)?;
                    if self.all_events(&conversation.id)? != events
                        || board.as_ref() != (stored.revision > 0).then_some(&stored)
                    {
                        return Err(anyhow!("conversation_import_identity_conflict"));
                    }
                    already_present += 1;
                }
                Ok(_) => return Err(anyhow!("conversation_import_identity_conflict")),
                Err(error) if error.to_string() == "conversation_not_found" => {
                    parsed.push((conversation, events, board));
                }
                Err(error) => return Err(error),
            }
        }
        let imported = parsed.len();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (conversation, events, board) in &parsed {
                insert_import_entry(&transaction, conversation, events)?;
                if let Some(ref prism_id) = conversation.prism_session_id
                    && table_exists(&transaction, "prism_room_sessions")?
                {
                    transaction.execute(
                        "INSERT INTO prism_room_sessions(conversation_id, prism_session_id, handoff_seq, updated_at)
                         VALUES(?1, ?2, 0, ?3)
                         ON CONFLICT(conversation_id) DO UPDATE SET prism_session_id=excluded.prism_session_id, updated_at=excluded.updated_at",
                        params![conversation.id, prism_id, conversation.updated_at_unix_ms],
                    )?;
                }
                if let Some(board) = board {
                    blackboards::restore(&transaction, &conversation.id, board)?;
                }
            }
            transaction.commit()?;
            Ok(())
        })?;
        Ok(serde_json::json!({
            "ok": true,
            "imported": imported,
            "alreadyPresent": already_present
        }))
    }

    pub(super) fn all_events(&self, conversation_id: &str) -> StoreResult<Vec<ConversationEvent>> {
        self.with_connection(|connection| all_events_inner(connection, conversation_id))
    }

    pub(super) fn membership(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Membership> {
        self.with_connection(|connection| connection.query_row("SELECT m.id, m.conversation_id, p.id, p.kind, p.display_name, p.agent_id, p.created_at, m.access, m.status, m.joined_at, m.left_at FROM memberships m JOIN principals p ON p.id=m.principal_id WHERE m.conversation_id=?1 AND m.id=?2", params![conversation_id, membership_id], membership_from_row).map_err(Into::into))
    }
}
