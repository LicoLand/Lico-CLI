use super::*;

impl ConversationStore {
    /// Bind the native session discovered after dispatch to the same canonical
    /// Conversation without exposing it through public projections.
    pub fn bind_runtime_session(
        &self,
        scope: &ConversationRuntimeScope,
        agent_id: &str,
        session_id: &str,
        runtime_conversation_path: Option<&str>,
        working_directory: Option<&str>,
    ) -> StoreResult<()> {
        if session_id.trim().is_empty() {
            return Ok(());
        }
        let source_identity = runtime_source_identity(agent_id, session_id, &scope.dispatch_id)?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            native_sessions::record_native_session(&transaction, &scope.conversation_id, &scope.membership_id, session_id)?;
            transaction.execute(
                "INSERT INTO migration_provenance(source_kind, source_identity, conversation_id)
                 VALUES ('projection', ?1, ?2)
                 ON CONFLICT(source_kind, source_identity) DO NOTHING",
                params![source_identity, scope.conversation_id],
            )?;
            transaction.execute(
                "INSERT INTO source_links(id, conversation_id, source_kind, native_identity)
                 VALUES (?1, ?2, 'agent-runtime', ?3)
                 ON CONFLICT(source_kind, native_identity) DO NOTHING",
                params![new_id("source"), scope.conversation_id, source_identity],
            )?;
            transaction.execute(
                "INSERT INTO runtime_bindings(
                   id, conversation_id, membership_id, lane, availability, safe_reason,
                   runtime_session_id, runtime_conversation_path, working_directory
                 ) VALUES (?1, ?2, ?3, 'conversation', 'available', NULL, ?4, ?5, ?6)
                 ON CONFLICT(conversation_id, membership_id, lane) DO UPDATE SET
                   availability='available', safe_reason=NULL,
                   runtime_session_id=excluded.runtime_session_id,
                   runtime_conversation_path=COALESCE(excluded.runtime_conversation_path, runtime_bindings.runtime_conversation_path),
                   working_directory=COALESCE(excluded.working_directory, runtime_bindings.working_directory)",
                params![
                    new_id("runtime"),
                    scope.conversation_id,
                    scope.membership_id,
                    session_id,
                    runtime_conversation_path,
                    working_directory,
                ],
            )?;
            transaction.commit()?;
            Ok(())
        })
    }

    /// Read the exact private native binding for one active Membership. No
    /// generic path heuristic or completed-turn scan participates.
    pub fn private_runtime_binding(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<PrivateRuntimeBinding>> {
        self.read_runtime_binding(conversation_id, membership_id, false)
    }

    pub(super) fn read_runtime_binding(
        &self,
        conversation_id: &str,
        membership_id: &str,
        include_directory_only: bool,
    ) -> StoreResult<Option<PrivateRuntimeBinding>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT rb.conversation_id, rb.membership_id,
                            COALESCE(rb.runtime_session_id,''), rb.runtime_conversation_path,
                            rb.working_directory
                     FROM runtime_bindings rb
                     JOIN memberships m ON m.id=rb.membership_id
                       AND m.conversation_id=rb.conversation_id
                       AND m.status='active'
                     WHERE rb.conversation_id=?1 AND rb.membership_id=?2
                       AND rb.lane='conversation' AND rb.availability='available'
                       AND (rb.runtime_session_id IS NOT NULL OR (?3 AND rb.working_directory IS NOT NULL))
                     LIMIT 1",
                    params![conversation_id, membership_id, include_directory_only],
                    |row| {
                        Ok(PrivateRuntimeBinding {
                            conversation_id: row.get(0)?,
                            membership_id: row.get(1)?,
                            runtime_session_id: row.get(2)?,
                            runtime_conversation_path: row.get(3)?,
                            working_directory: row.get(4)?,
                        })
                    },
                )
                .optional()
                .map_err(Into::into)
        })
    }

    pub fn create_conversation(&self, title: &str, owner: Principal) -> StoreResult<Conversation> {
        self.create_conversation_record(title, owner, &[], false)
    }

    /// Create one Conversation and its initial peer Memberships in one writer
    /// transaction. The client uses this for a user-confirmed group so a
    /// failed member insert can never leave a hidden partial direct chat.
    pub fn create_conversation_with_members(
        &self,
        title: &str,
        owner: Principal,
        members: &[(Principal, MembershipAccess)],
    ) -> StoreResult<Conversation> {
        self.create_conversation_record(title, owner, members, true)
    }

    /// Create a non-group Conversation: the same membership and profile
    /// machinery without group semantics (no required Agent member, no
    /// group-only affordances). Member Agent principals still receive their
    /// default Profile Intent so direct dispatch can apply their preferences.
    pub fn create_direct_conversation_with_members(
        &self,
        title: &str,
        owner: Principal,
        members: &[(Principal, MembershipAccess)],
    ) -> StoreResult<Conversation> {
        self.create_conversation_record(title, owner, members, false)
    }

    pub(super) fn create_conversation_record(
        &self,
        title: &str,
        owner: Principal,
        members: &[(Principal, MembershipAccess)],
        is_group: bool,
    ) -> StoreResult<Conversation> {
        let id = new_id("conversation");
        validate_required_text(title, "conversation_title")?;
        validate_identifier(&owner.id, "principal_id")?;
        if is_group
            && !members
                .iter()
                .any(|(principal, _)| principal.kind == PrincipalKind::Agent)
        {
            return Err(anyhow!("invalid_request"));
        }
        let mut principal_ids = std::collections::HashSet::new();
        principal_ids.insert(owner.id.as_str());
        for (principal, _) in members {
            validate_identifier(&principal.id, "principal_id")?;
            validate_required_text(&principal.display_name, "principal_display_name")?;
            if !principal_ids.insert(principal.id.as_str()) {
                return Err(anyhow!("membership_principal_duplicate"));
            }
        }
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_principal(&transaction, &owner)?;
            transaction.execute(
                "INSERT INTO conversations(
                   id, title, archived, pinned, is_group, revision, created_at, updated_at
                 ) VALUES (?1, ?2, 0, 0, ?3, 0, ?4, ?4)",
                params![id, title, is_group as i64, now],
            )?;
            transaction.execute(
                "INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
                 VALUES (?1, ?2, ?3, 'owner', 'active', ?4)",
                params![new_id("membership"), id, owner.id, now],
            )?;
            for (principal, access) in members {
                upsert_principal(&transaction, principal)?;
                let membership_id = new_id("membership");
                transaction.execute(
                    "INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
                     VALUES (?1, ?2, ?3, ?4, 'active', ?5)",
                    params![membership_id, id, principal.id, enum_wire(*access)?, now],
                )?;
                if principal.kind == PrincipalKind::Agent {
                    ensure_membership_profile_default(&transaction, &membership_id, now)?;
                }
                append_domain_event(
                    &transaction,
                    &id,
                    EventKind::MembershipChanged,
                    serde_json::json!({
                        "membershipId": membership_id,
                        "principalId": principal.id,
                        "change": "joined",
                    }),
                    now,
                )?;
            }
            if is_group {
                prism::ensure_room_session_in(&transaction, &id, now)?;
            }
            if !members.is_empty() {
                bump_revision(&transaction, &id, now)?;
            }
            transaction.commit()?;
            self.get(&id)
        })
    }

    /// Create a Conversation with a caller-supplied stable identity. This is
    /// reserved for one-time migration/source adoption; normal product calls
    /// should use `create_conversation`.
    pub fn create_conversation_with_id(
        &self,
        id: &str,
        title: &str,
        owner: Principal,
    ) -> StoreResult<Conversation> {
        self.create_conversation_with_id_and_group(id, title, owner, false)
    }

    #[doc(hidden)]
    pub fn create_group_with_id(
        &self,
        id: &str,
        title: &str,
        owner: Principal,
    ) -> StoreResult<Conversation> {
        self.create_conversation_with_id_and_group(id, title, owner, true)
    }

    pub(super) fn create_conversation_with_id_and_group(
        &self,
        id: &str,
        title: &str,
        owner: Principal,
        is_group: bool,
    ) -> StoreResult<Conversation> {
        validate_required_text(title, "conversation_title")?;
        validate_identifier(id, "conversation_id")?;
        validate_identifier(&owner.id, "principal_id")?;
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_principal(&transaction, &owner)?;
            transaction.execute(
                "INSERT INTO conversations(
                   id, title, archived, pinned, is_group, revision, created_at, updated_at
                 ) VALUES (?1, ?2, 0, 0, ?3, 0, ?4, ?4)",
                params![id, title, is_group as i64, now],
            )?;
            let owner_membership_id = new_id("membership");
            transaction.execute(
                "INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
                 VALUES (?1, ?2, ?3, 'owner', 'active', ?4)",
                params![owner_membership_id, id, owner.id, now],
            )?;
            if owner.kind == PrincipalKind::Agent {
                ensure_membership_profile_default(&transaction, &owner_membership_id, now)?;
            }
            if is_group {
                prism::ensure_room_session_in(&transaction, id, now)?;
            }
            transaction.commit()?;
            self.get(id)
        })
    }

    pub fn rename_conversation(&self, id: &str, title: &str) -> StoreResult<()> {
        validate_identifier(id, "conversation_id")?;
        validate_required_text(title, "conversation_title")?;
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE conversations SET title=?2, revision=revision+1, updated_at=?3 WHERE id=?1",
                params![id, title, now_ms()],
            )?;
            if changed == 0 {
                return Err(anyhow!("conversation_not_found"));
            }
            Ok(())
        })
    }

    pub fn archive_conversation(&self, id: &str, archived: bool) -> StoreResult<()> {
        self.archive_conversation_tree(id, archived, false)?;
        Ok(())
    }

    /// Archive one Conversation together with everything it actually involves:
    /// the whole continuity-child subtree is archived recursively, and every
    /// member native session the conversations used is marked archived so
    /// browse catalogs stop surfacing it. The agents' own on-disk history is
    /// never deleted. With `reopen` (groups only) a fresh successor
    /// Conversation is created in the same transaction: memberships and the
    /// assistant profile are copied silently (no member joined/left churn), and
    /// one plain `conversation-reset` notice opens the successor.
    /// The reserved default local group can never stay archived — startup
    /// normalization always restores it — so an archive request resets it in
    /// place instead: children and member native sessions are archived the
    /// same way, the visible Event history is cleared (refusing in-flight work
    /// like `conversation.clear`), the Assistant membership rotates, and one
    /// `conversation-reset` notice reopens the same active, pinned
    /// Conversation. No successor is created, so no duplicate can survive.
    pub fn archive_conversation_tree(
        &self,
        id: &str,
        archived: bool,
        reopen: bool,
    ) -> StoreResult<ConversationArchiveReport> {
        validate_identifier(id, "conversation_id")?;
        if reopen && !archived {
            return Err(anyhow!("invalid_request"));
        }
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_conversation(&transaction, id)?;
            if archived {
                prism::refuse_active(&transaction, id)?;
            }
            if archived && id == DEFAULT_LOCAL_AGENT_GROUP_ID {
                let (archived_child_ids, archived_native_sessions) =
                    reset_reserved_default_group(&transaction, id, now)?;
                transaction.commit()?;
                return Ok(ConversationArchiveReport {
                    conversation_id: id.to_owned(),
                    archived_child_ids,
                    archived_native_sessions,
                    successor_conversation_id: None,
                    reset_in_place: true,
                });
            }
            transaction.execute(
                "UPDATE conversations SET archived=?2, revision=revision+1, updated_at=?3
                 WHERE id=?1 AND archived<>?2",
                params![id, archived as i64, now],
            )?;
            let mut archived_child_ids = Vec::new();
            let mut archived_native_sessions = Vec::new();
            let mut successor_conversation_id = None;
            if archived {
                archived_child_ids = archive_continuity_children(&transaction, id, now)?;
                let mut conversation_ids = vec![id.to_owned()];
                conversation_ids.extend(archived_child_ids.iter().cloned());
                archived_native_sessions =
                    mark_native_sessions_archived(&transaction, &conversation_ids, now)?;
                if reopen {
                    successor_conversation_id =
                        Some(reopen_group_conversation(&transaction, id, now)?);
                }
            } else {
                clear_native_sessions_archived(&transaction, id)?;
            }
            transaction.commit()?;
            Ok(ConversationArchiveReport {
                conversation_id: id.to_owned(),
                archived_child_ids,
                archived_native_sessions,
                successor_conversation_id,
                reset_in_place: false,
            })
        })
    }

    /// Empty one Conversation's visible Event history without touching Agent
    /// native sessions. Continuity children stay intact and are archived.
    /// An in-flight turn or unfinalized Event refuses the write.
    pub fn clear_conversation_history(
        &self,
        conversation_id: &str,
        owner_membership_id: &str,
    ) -> StoreResult<ConversationClearReport> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(owner_membership_id, "membership_id")?;
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_conversation(&transaction, conversation_id)?;
            ensure_local_owner(&transaction, conversation_id, owner_membership_id)?;
            let is_group: bool = transaction.query_row(
                "SELECT is_group FROM conversations WHERE id=?1",
                params![conversation_id],
                |row| row.get::<_, i64>(0).map(|value| value != 0),
            )?;
            if !is_group {
                return Err(anyhow!("invalid_request"));
            }
            refuse_in_flight_group_work(&transaction, conversation_id)?;
            let archived_child_ids =
                archive_continuity_children(&transaction, conversation_id, now)?;
            delete_conversation_events(&transaction, conversation_id)?;
            let assistant_membership_id =
                rotate_assistant_membership(&transaction, conversation_id, now)?;
            bump_revision(&transaction, conversation_id, now)?;
            transaction.commit()?;
            Ok(ConversationClearReport {
                conversation_id: conversation_id.to_owned(),
                archived_child_ids,
                assistant_membership_id,
            })
        })
    }

    #[doc(hidden)]
    pub fn register_continuity_child_link(
        &self,
        parent_id: &str,
        child_id: &str,
        goal_id: &str,
    ) -> StoreResult<()> {
        validate_identifier(parent_id, "conversation_id")?;
        validate_identifier(child_id, "conversation_id")?;
        validate_identifier(goal_id, "goal_id")?;
        self.with_connection(|connection| {
            if !table_exists(connection, "continuity_task_relations")? {
                return Err(anyhow!("unsupported_action"));
            }
            connection.execute(
                "INSERT INTO continuity_task_relations(
                   goal_id, parent_conversation_id, child_conversation_id, card_event_id,
                   card_sequence, card_part_id, listing_kind, follow_through_kind,
                   created_event, completion_transition, revision
                 ) VALUES (?1, ?2, ?3, ?4, 0, NULL, 'child-task', 'durable', '{}', NULL, 1)",
                params![goal_id, parent_id, child_id, child_id],
            )?;
            Ok(())
        })
    }

    pub fn set_conversation_pinned(&self, id: &str, pinned: bool) -> StoreResult<()> {
        validate_identifier(id, "conversation_id")?;
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE conversations
                 SET revision=revision + CASE WHEN pinned=?2 THEN 0 ELSE 1 END,
                     pinned=?2
                 WHERE id=?1",
                params![id, pinned as i64],
            )?;
            if changed == 0 {
                return Err(anyhow!("conversation_not_found"));
            }
            Ok(())
        })
    }

    pub fn set_conversation_strategy_revision(
        &self,
        id: &str,
        strategy_revision: Option<&str>,
    ) -> StoreResult<()> {
        validate_identifier(id, "conversation_id")?;
        let strategy_revision = strategy_revision
            .map(str::trim)
            .filter(|revision| !revision.is_empty());
        if let Some(revision) = strategy_revision {
            validate_identifier(revision, "strategy_revision")?;
        }
        self.with_connection(|connection| {
            let changed = connection.execute(
                "UPDATE conversations
                 SET revision=revision + CASE WHEN strategy_revision IS ?2 THEN 0 ELSE 1 END,
                     updated_at=CASE WHEN strategy_revision IS ?2 THEN updated_at ELSE ?3 END,
                     strategy_revision=?2
                 WHERE id=?1 AND is_group=1",
                params![id, strategy_revision, now_ms()],
            )?;
            if changed == 0 {
                let exists: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=?1)",
                    params![id],
                    |row| row.get(0),
                )?;
                return Err(anyhow!(if exists {
                    "invalid_request"
                } else {
                    "conversation_not_found"
                }));
            }
            Ok(())
        })
    }

    /// Designate (or clear) the one visible long-lived Assistant Membership
    /// of a Conversation. The target must be an active Agent Membership of
    /// the same Conversation. Existing ambiguous groups stay undesignated
    /// until an explicit call; clearing is idempotent.
    pub fn set_conversation_assistant(
        &self,
        conversation_id: &str,
        owner_membership_id: &str,
        expected_revision: i64,
        membership_id: Option<&str>,
    ) -> StoreResult<()> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(owner_membership_id, "membership_id")?;
        let membership_id = membership_id
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(membership_id) = membership_id {
            validate_identifier(membership_id, "membership_id")?;
        }
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_conversation(&transaction, conversation_id)?;
            ensure_local_owner(&transaction, conversation_id, owner_membership_id)?;
            let (current_assistant, current_revision): (Option<String>, i64) = transaction
                .query_row(
                    "SELECT assistant_membership_id, revision FROM conversations WHERE id=?1",
                    params![conversation_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
            if current_assistant.as_deref() == membership_id {
                transaction.commit()?;
                return Ok(());
            }
            if current_revision != expected_revision {
                return Err(anyhow!("conversation_revision_stale"));
            }
            if let Some(membership_id) = membership_id {
                let eligible: bool = transaction.query_row(
                    "SELECT EXISTS(
                       SELECT 1 FROM memberships m
                       JOIN principals p ON p.id=m.principal_id
                       WHERE m.id=?1 AND m.conversation_id=?2
                         AND m.status='active' AND p.kind='agent'
                     )",
                    params![membership_id, conversation_id],
                    |row| row.get(0),
                )?;
                if !eligible {
                    return Err(anyhow!("membership_not_found"));
                }
                ensure_membership_profile_default(&transaction, membership_id, now_ms())?;
            }
            let now = now_ms();
            if let Some(previous) = current_assistant.as_deref() {
                set_profile_responsibility(
                    &transaction,
                    previous,
                    ProfileResponsibility::Member,
                    now,
                )?;
            }
            if let Some(next) = membership_id {
                set_profile_responsibility(
                    &transaction,
                    next,
                    ProfileResponsibility::Assistant,
                    now,
                )?;
                prism::inherit_prism_assistant_profile_in(
                    &transaction,
                    conversation_id,
                    next,
                    now,
                )?;
            }
            let changed = transaction.execute(
                "UPDATE conversations
                 SET assistant_membership_id=?2,
                     revision=revision + 1,
                     updated_at=?3
                 WHERE id=?1 AND revision=?4",
                params![conversation_id, membership_id, now, expected_revision],
            )?;
            if changed == 0 {
                return Err(anyhow!("conversation_not_found"));
            }
            transaction.commit()?;
            Ok(())
        })
    }

    /// Read one Membership's persistent Profile intent. Returns `None` only
    /// when the Membership does not exist or has no profile row.
    pub fn membership_profile(&self, membership_id: &str) -> StoreResult<Option<ProfileIntent>> {
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT revision, responsibility, required_capabilities,
                     preferred_capabilities, skill_references, preferred_model,
                     preferred_reasoning_effort, preferred_environment, updated_at,
                     preferred_permission_mode, preferred_instructions,
                     preferred_context_window, preferred_source_id
                     FROM membership_profiles
                     WHERE membership_id=?1",
                    params![membership_id],
                    profile_intent_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    /// Persist bounded Profile intent for one active Agent Membership.
    /// Revisions must be monotonic: equal revisions are idempotent, older
    /// revisions are rejected with a stable code.
    pub fn set_membership_profile(
        &self,
        conversation_id: &str,
        membership_id: &str,
        owner_membership_id: &str,
        expected_revision: i64,
        update: &ProfileIntentUpdate,
    ) -> StoreResult<ProfileIntent> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        validate_identifier(owner_membership_id, "membership_id")?;
        update.validate().map_err(anyhow::Error::msg)?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_conversation(&transaction, conversation_id)?;
            ensure_local_owner(&transaction, conversation_id, owner_membership_id)?;
            let active: bool = transaction.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM memberships m
                   JOIN principals p ON p.id=m.principal_id
                   WHERE m.id=?1 AND m.conversation_id=?2
                     AND m.status='active' AND p.kind='agent'
                 )",
                params![membership_id, conversation_id],
                |row| row.get(0),
            )?;
            if !active {
                return Err(anyhow!("membership_not_found"));
            }
            ensure_membership_profile_default(&transaction, membership_id, now_ms())?;
            let current: Option<ProfileIntent> = transaction
                .query_row(
                    "SELECT revision, responsibility, required_capabilities,
                     preferred_capabilities, skill_references, preferred_model,
                     preferred_reasoning_effort, preferred_environment, updated_at,
                     preferred_permission_mode, preferred_instructions,
                     preferred_context_window, preferred_source_id
                     FROM membership_profiles WHERE membership_id=?1",
                    params![membership_id],
                    profile_intent_from_row,
                )
                .optional()?;
            let current = current.ok_or_else(|| anyhow!("membership_not_found"))?;
            let same = current.required_capabilities == update.required_capabilities
                && current.preferred_capabilities == update.preferred_capabilities
                && current.preferred_model == update.preferred_model
                && current.preferred_reasoning_effort == update.preferred_reasoning_effort
                && current.preferred_environment == update.preferred_environment
                && current.preferred_permission_mode == update.preferred_permission_mode
                && current.preferred_instructions == update.preferred_instructions
                && current.preferred_context_window == update.preferred_context_window
                && current.preferred_source_id == update.preferred_source_id
                && normalized_skill_references(&update.skill_references, current.responsibility)
                    == current.skill_references;
            if same {
                transaction.commit()?;
                return Ok(current);
            }
            if current.revision != expected_revision {
                return Err(anyhow!("profile_revision_stale"));
            }
            let required_capabilities = serde_json::to_string(&update.required_capabilities)?;
            let preferred_capabilities = serde_json::to_string(&update.preferred_capabilities)?;
            let skill_references =
                normalized_skill_references(&update.skill_references, current.responsibility);
            let encoded_skill_references = serde_json::to_string(&skill_references)?;
            let now = now_ms();
            transaction.execute(
                "UPDATE membership_profiles
                 SET revision=revision+1,
                     required_capabilities=?2,
                     preferred_capabilities=?3,
                     skill_references=?4,
                     preferred_model=?5,
                     preferred_reasoning_effort=?6,
                     preferred_environment=?7,
                     preferred_permission_mode=?8,
                     preferred_instructions=?9,
                     preferred_context_window=?10,
                     preferred_source_id=?11,
                     updated_at=?12
                 WHERE membership_id=?1 AND revision=?13",
                params![
                    membership_id,
                    required_capabilities,
                    preferred_capabilities,
                    encoded_skill_references,
                    update.preferred_model,
                    update.preferred_reasoning_effort,
                    update.preferred_environment,
                    update.preferred_permission_mode,
                    update.preferred_instructions,
                    update.preferred_context_window.map(|value| value as i64),
                    update.preferred_source_id,
                    now,
                    expected_revision,
                ],
            )?;
            transaction.commit()?;
            Ok(ProfileIntent {
                revision: expected_revision + 1,
                responsibility: current.responsibility,
                required_capabilities: update.required_capabilities.clone(),
                preferred_capabilities: update.preferred_capabilities.clone(),
                skill_references,
                preferred_model: update.preferred_model.clone(),
                preferred_reasoning_effort: update.preferred_reasoning_effort.clone(),
                preferred_environment: update.preferred_environment.clone(),
                preferred_permission_mode: update.preferred_permission_mode.clone(),
                preferred_instructions: update.preferred_instructions.clone(),
                preferred_context_window: update.preferred_context_window,
                preferred_source_id: update.preferred_source_id.clone(),
                updated_at_unix_ms: now,
            })
        })
    }

    /// All active Agent Memberships of one Conversation paired with their
    /// persistent Profile intents (a bounded default when no row exists).
    pub fn membership_profiles(
        &self,
        conversation_id: &str,
    ) -> StoreResult<Vec<(Membership, ProfileIntent)>> {
        validate_identifier(conversation_id, "conversation_id")?;
        self.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT m.id, m.conversation_id, p.id, p.kind, p.display_name,
                 p.agent_id, p.created_at, m.access, m.status, m.joined_at, m.left_at,
                 COALESCE(fp.revision, 0),
                 COALESCE(fp.responsibility, 'member'),
                 COALESCE(fp.required_capabilities, '[]'),
                 COALESCE(fp.preferred_capabilities, '[]'),
                 COALESCE(fp.skill_references, '[]'),
                 fp.preferred_model, fp.preferred_reasoning_effort,
                 fp.preferred_environment,
                 COALESCE(fp.updated_at, m.joined_at),
                 fp.preferred_permission_mode, fp.preferred_instructions,
                 fp.preferred_context_window, fp.preferred_source_id
                 FROM memberships m
                 JOIN principals p ON p.id=m.principal_id
                 LEFT JOIN membership_profiles fp ON fp.membership_id=m.id
                 WHERE m.conversation_id=?1 AND m.status='active' AND p.kind='agent'
                 ORDER BY m.joined_at ASC, m.id ASC",
            )?;
            let rows = statement.query_map(params![conversation_id], |row| {
                let membership = membership_from_row(row)?;
                let intent = ProfileIntent {
                    revision: row.get(11)?,
                    responsibility: parse_profile_responsibility(&row.get::<_, String>(12)?)?,
                    required_capabilities: serde_json::from_str(&row.get::<_, String>(13)?)
                        .unwrap_or_default(),
                    preferred_capabilities: serde_json::from_str(&row.get::<_, String>(14)?)
                        .unwrap_or_default(),
                    skill_references: serde_json::from_str(&row.get::<_, String>(15)?)
                        .unwrap_or_default(),
                    preferred_model: row.get(16)?,
                    preferred_reasoning_effort: row.get(17)?,
                    preferred_environment: row.get(18)?,
                    preferred_permission_mode: row.get(20)?,
                    preferred_instructions: row.get(21)?,
                    preferred_context_window: row
                        .get::<_, Option<i64>>(22)?
                        .and_then(|value| u64::try_from(value).ok()),
                    preferred_source_id: row.get(23)?,
                    updated_at_unix_ms: row.get(19)?,
                };
                Ok((membership, intent))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
    }
}
