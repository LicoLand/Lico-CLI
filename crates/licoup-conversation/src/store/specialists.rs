use super::*;

impl ConversationStore {
    pub fn posted_specialists(
        &self,
        conversation_id: &str,
        event_id: &str,
    ) -> StoreResult<Vec<Value>> {
        self.with_connection(|connection| {
            Self::posted_specialists_in(connection, conversation_id, event_id)
        })
    }

    pub(super) fn posted_specialists_in(
        connection: &impl CountedSqlite,
        conversation_id: &str,
        event_id: &str,
    ) -> StoreResult<Vec<Value>> {
        let mut statement = connection.prepare(
            "SELECT p.content FROM events e JOIN event_parts p ON p.event_id=e.id
                 WHERE e.id=?1 AND e.conversation_id=?2 AND e.kind='message' AND p.kind='metadata'
                 AND p.runtime_cursor IS NULL ORDER BY p.ordinal",
        )?;
        for item in statement.query_map(params![event_id, conversation_id], |row| {
            row.get::<_, String>(0)
        })? {
            if let Ok(Value::Object(mut value)) = serde_json::from_str::<Value>(&item?)
                && value.get("kind").and_then(Value::as_str) == Some("dynamic-room.user-mentions")
                && let Some(Value::Array(mentions)) = value.remove("mentions")
            {
                return Ok(mentions);
            }
        }
        Ok(Vec::new())
    }

    pub fn admit_specialist(
        &self,
        conversation_id: &str,
        caller: Option<(&str, &str)>,
        principal: Principal,
        preferences: &ProfileIntentUpdate,
        working_directory: Option<&str>,
    ) -> StoreResult<String> {
        self.with_connection(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id = Self::admit_specialist_in(
                &tx,
                conversation_id,
                caller,
                &principal,
                preferences,
                working_directory,
            )?;
            tx.commit()?;
            Ok(id)
        })
    }

    pub(super) fn admit_specialist_in(
        tx: &Connection,
        conversation_id: &str,
        caller: Option<(&str, &str)>,
        principal: &Principal,
        preferences: &ProfileIntentUpdate,
        working_directory: Option<&str>,
    ) -> StoreResult<String> {
        let agent_id = principal
            .agent_id
            .as_deref()
            .ok_or_else(|| anyhow!("subagent_target_invalid"))?;
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(&principal.id, "principal_id")?;
        validate_required_text(&principal.display_name, "principal_display_name")?;
        preferences.validate().map_err(anyhow::Error::msg)?;
        ensure_conversation(tx, conversation_id)?;
        if let Some((id, provider)) = caller {
            let active: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM memberships m JOIN principals p ON m.principal_id=p.id
                 WHERE m.conversation_id=?1 AND m.id=?2 AND m.status='active' AND p.kind='agent' AND p.agent_id=?3)",
                params![conversation_id, id, provider], |row| row.get(0))?;
            if !active {
                return Err(anyhow!("subagent_caller_membership_inactive"));
            }
            if provider == agent_id {
                return Err(anyhow!("subagent_self_call_rejected"));
            }
        }
        let existing: Option<String> = tx
            .query_row(
                "SELECT m.id FROM memberships m JOIN principals p ON m.principal_id=p.id
             WHERE m.conversation_id=?1 AND m.status='active' AND p.kind='agent' AND p.agent_id=?2
             ORDER BY m.joined_at, m.id LIMIT 1",
                params![conversation_id, agent_id],
                |row| row.get(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => id,
            None => Self::insert_member(tx, conversation_id, principal, MembershipAccess::Member)?,
        };
        ensure_membership_profile_default(tx, &id, now_ms())?;
        tx.execute(
            "UPDATE membership_profiles SET revision=revision+1, updated_at=?2,
               preferred_model=COALESCE(?3,preferred_model),
               preferred_reasoning_effort=COALESCE(?4,preferred_reasoning_effort),
               preferred_permission_mode=COALESCE(?5,preferred_permission_mode)
             WHERE membership_id=?1 AND (
               (?3 IS NOT NULL AND preferred_model IS NOT ?3) OR
               (?4 IS NOT NULL AND preferred_reasoning_effort IS NOT ?4) OR
               (?5 IS NOT NULL AND preferred_permission_mode IS NOT ?5))",
            params![
                id,
                now_ms(),
                preferences.preferred_model,
                preferences.preferred_reasoning_effort,
                preferences.preferred_permission_mode
            ],
        )?;
        if working_directory.is_some() {
            update_binding(tx, conversation_id, &id, None, working_directory)?;
        }
        Ok(id)
    }

    pub fn set_subagent_binding(
        &self,
        conversation_id: &str,
        membership_id: &str,
        session_id: Option<&str>,
        working_directory: Option<&str>,
    ) -> StoreResult<()> {
        self.with_connection(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let active: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM memberships m JOIN principals p ON m.principal_id=p.id
                 WHERE m.conversation_id=?1 AND m.id=?2 AND m.status='active' AND p.kind='agent')",
                params![conversation_id, membership_id],
                |row| row.get(0),
            )?;
            if !active {
                return Err(anyhow!("subagent_target_membership_inactive"));
            }
            update_binding(
                &tx,
                conversation_id,
                membership_id,
                session_id,
                working_directory,
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn subagent_binding(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<PrivateRuntimeBinding>> {
        self.read_runtime_binding(conversation_id, membership_id, true)
    }
}

pub(super) fn update_binding(
    tx: &Connection,
    conversation_id: &str,
    membership_id: &str,
    session_id: Option<&str>,
    working_directory: Option<&str>,
) -> StoreResult<()> {
    if working_directory.is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
        return Err(anyhow!("invalid_working_directory"));
    }
    if let Some(session) = session_id {
        native_sessions::record_native_session(tx, conversation_id, membership_id, session)?;
    }
    // Native sessions and their locations belong to exactly one working directory.
    tx.execute(
        "INSERT INTO runtime_bindings(id, conversation_id, membership_id, lane, availability,
           runtime_session_id, working_directory)
         VALUES (?1, ?2, ?3, 'conversation', 'available', ?4, ?5)
         ON CONFLICT(conversation_id,membership_id,lane) DO UPDATE SET
           availability='available', safe_reason=NULL,
           working_directory=COALESCE(?5,working_directory),
           runtime_session_id=CASE WHEN ?5 IS NOT NULL AND working_directory IS NOT ?5 THEN ?4
                                   ELSE COALESCE(?4,runtime_session_id) END,
           runtime_conversation_path=CASE WHEN (?5 IS NOT NULL AND working_directory IS NOT ?5)
             OR (?4 IS NOT NULL AND runtime_session_id IS NOT ?4) THEN NULL ELSE runtime_conversation_path END",
        params![new_id("runtime"), conversation_id, membership_id, session_id, working_directory])?;
    Ok(())
}
