use super::*;

impl ConversationStore {
    pub fn add_member(
        &self,
        conversation_id: &str,
        principal: Principal,
        access: MembershipAccess,
    ) -> StoreResult<Membership> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(&principal.id, "principal_id")?;
        validate_required_text(&principal.display_name, "principal_display_name")?;
        let membership_id = self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id = Self::insert_member(&transaction, conversation_id, &principal, access)?;
            transaction.commit()?;
            Ok(id)
        })?;
        self.membership(conversation_id, &membership_id)
    }

    pub(super) fn insert_member(
        transaction: &Connection,
        conversation_id: &str,
        principal: &Principal,
        access: MembershipAccess,
    ) -> StoreResult<String> {
        let now = now_ms();
        ensure_conversation(transaction, conversation_id)?;
        upsert_principal(transaction, principal)?;
        let existing_active: Option<String> = transaction
            .query_row(
                "SELECT id FROM memberships WHERE conversation_id=?1 AND principal_id=?2 AND status='active'",
                params![conversation_id, principal.id],
                |row| row.get(0),
            )
            .optional()?;
        if existing_active.is_some() {
            return Err(anyhow!("membership_already_active"));
        }
        let existing_left: Option<String> = transaction
            .query_row(
                "SELECT id FROM memberships
                 WHERE conversation_id=?1 AND principal_id=?2 AND status='left'
                 ORDER BY joined_at DESC, id DESC LIMIT 1",
                params![conversation_id, principal.id],
                |row| row.get(0),
            )
            .optional()?;
        let membership_id = if let Some(membership_id) = existing_left {
            let active = lifecycle::reactivate_membership();
            transaction.execute(
                "UPDATE memberships
                 SET status=?2, left_at=NULL, access=?3
                 WHERE id=?1 AND status=?4",
                params![
                    membership_id,
                    active.as_str(),
                    enum_wire(access)?,
                    super::super::MembershipStatus::Left.as_str()
                ],
            )?;
            membership_id
        } else {
            let membership_id = new_id("membership");
            transaction.execute(
                "INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    membership_id,
                    conversation_id,
                    principal.id,
                    enum_wire(access)?,
                    lifecycle::initial_membership().as_str(),
                    now
                ],
            )?;
            membership_id
        };
        if principal.kind == PrincipalKind::Agent {
            ensure_membership_profile_default(transaction, &membership_id, now)?;
        }
        append_domain_event(
            transaction,
            conversation_id,
            EventKind::MembershipChanged,
            serde_json::json!({
                "membershipId": membership_id,
                "principalId": principal.id,
                "change": "joined",
            }),
            now,
        )?;
        bump_revision(transaction, conversation_id, now)?;
        Ok(membership_id)
    }

    pub fn leave_member(&self, conversation_id: &str, membership_id: &str) -> StoreResult<()> {
        self.with_connection(|connection| {
            let transaction = connection.unchecked_transaction()?;
            let principal_kind: Option<String> = transaction
                .query_row(
                    "SELECT p.kind FROM memberships m JOIN principals p ON p.id=m.principal_id
                     WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active'",
                    params![membership_id, conversation_id],
                    |row| row.get(0),
                )
                .optional()?;
            if principal_kind.is_none() {
                return Err(anyhow!("membership_not_found"));
            }
            let owners: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM memberships WHERE conversation_id=?1 AND access='owner' AND status='active'",
                params![conversation_id], |row| row.get(0))?;
            let access: String = transaction.query_row(
                "SELECT access FROM memberships WHERE id=?1", params![membership_id], |row| row.get(0))?;
            if access == "owner" && owners <= 1 {
                return Err(anyhow!("conversation_requires_owner"));
            }
            let now = now_ms();
            let left = lifecycle::leave_membership();
            let was_assistant: bool = transaction.query_row(
                "SELECT assistant_membership_id IS ?2 FROM conversations WHERE id=?1",
                params![conversation_id, membership_id],
                |row| row.get(0),
            )?;
            if was_assistant {
                set_profile_responsibility(
                    &transaction,
                    membership_id,
                    ProfileResponsibility::Member,
                    now,
                )?;
                transaction.execute(
                    "UPDATE conversations SET assistant_membership_id=NULL WHERE id=?1",
                    params![conversation_id],
                )?;
            }
            transaction.execute(
                "UPDATE memberships SET status=?3, left_at=?4
                 WHERE id=?1 AND conversation_id=?2 AND status=?5",
                params![
                    membership_id,
                    conversation_id,
                    left.as_str(),
                    now,
                    super::super::MembershipStatus::Active.as_str()
                ],
            )?;
            append_domain_event(
                &transaction,
                conversation_id,
                EventKind::MembershipChanged,
                serde_json::json!({
                    "membershipId": membership_id,
                    "change": "left",
                }),
                now,
            )?;
            bump_revision(&transaction, conversation_id, now)?;
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn set_member_access(
        &self,
        conversation_id: &str,
        membership_id: &str,
        access: MembershipAccess,
    ) -> StoreResult<Membership> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: Option<String> = transaction
                .query_row(
                    "SELECT access FROM memberships
                     WHERE id=?1 AND conversation_id=?2 AND status='active'",
                    params![membership_id, conversation_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current) = current else {
                return Err(anyhow!("membership_not_found"));
            };
            let next = enum_wire(access)?;
            if current == next {
                transaction.commit()?;
                return self.membership(conversation_id, membership_id);
            }
            if current == "owner" && next == "member" {
                let owners: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM memberships
                     WHERE conversation_id=?1 AND access='owner' AND status='active'",
                    params![conversation_id],
                    |row| row.get(0),
                )?;
                if owners <= 1 {
                    return Err(anyhow!("conversation_requires_owner"));
                }
            }
            let now = now_ms();
            transaction.execute(
                "UPDATE memberships SET access=?3 WHERE id=?1 AND conversation_id=?2",
                params![membership_id, conversation_id, next],
            )?;
            append_domain_event(
                &transaction,
                conversation_id,
                EventKind::MembershipChanged,
                serde_json::json!({
                    "membershipId": membership_id,
                    "change": "access-set",
                    "access": next,
                }),
                now,
            )?;
            bump_revision(&transaction, conversation_id, now)?;
            transaction.commit()?;
            self.membership(conversation_id, membership_id)
        })
    }

    pub fn list(&self, include_archived: bool) -> StoreResult<Vec<ConversationSummary>> {
        self.with_connection(|connection| list_inner(connection, include_archived))
    }

    pub fn get(&self, id: &str) -> StoreResult<Conversation> {
        validate_identifier(id, "conversation_id")?;
        self.with_connection(|connection| get_inner(connection, id))
    }

    pub fn page_events(
        &self,
        conversation_id: &str,
        after_sequence: Option<i64>,
        requested_limit: usize,
    ) -> StoreResult<EventPage> {
        self.page_events_window(
            conversation_id,
            EventPagePosition::After(after_sequence.unwrap_or(0)),
            requested_limit,
        )
    }

    pub fn page_events_window(
        &self,
        conversation_id: &str,
        position: EventPagePosition,
        requested_limit: usize,
    ) -> StoreResult<EventPage> {
        validate_identifier(conversation_id, "conversation_id")?;
        let limit = requested_limit.clamp(1, MAX_EVENT_PAGE_SIZE);
        self.with_connection(|connection| {
            page_events_window_inner(connection, conversation_id, position, limit)
        })
    }

    pub fn search(&self, query: &str, limit: usize) -> StoreResult<Vec<ConversationEvent>> {
        validate_text(query, "search_query")?;
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, MAX_EVENT_PAGE_SIZE);
        let fts_query = format!("\"{}\"", query.trim().replace('"', "\"\""));
        self.with_connection(|connection| search_inner(connection, &fts_query, limit))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_event(
        &self,
        conversation_id: &str,
        author_membership_id: Option<&str>,
        kind: EventKind,
        parts: &[NewEventPart],
        causation_id: Option<&str>,
        correlation_id: Option<&str>,
        finalized: bool,
    ) -> StoreResult<ConversationEvent> {
        validate_identifier(conversation_id, "conversation_id")?;
        if let Some(author) = author_membership_id {
            validate_identifier(author, "membership_id")?;
        }
        if parts.len() > 4096 {
            return Err(anyhow!("event_parts_limit_exceeded"));
        }
        let event_id = new_id("event");
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let event = insert_event(
                &transaction,
                &event_id,
                conversation_id,
                author_membership_id,
                kind,
                parts,
                causation_id,
                correlation_id,
                finalized,
                true,
                now,
            )?;
            transaction.commit()?;
            Ok(event)
        })
    }

    /// Persist one human Message and its exact structured mention work in one
    /// writer transaction. A committed Message can therefore never point at a
    /// partially created Direct Turn set.
    pub fn post_message_with_mentions(
        &self,
        conversation_id: &str,
        author_membership_id: Option<&str>,
        content: &str,
        correlation_id: Option<&str>,
        membership_ids: &[String],
    ) -> StoreResult<(ConversationEvent, Vec<DirectTurn>)> {
        self.post_message_with_attachments(
            conversation_id,
            author_membership_id,
            content,
            correlation_id,
            membership_ids,
            &[],
        )
    }

    /// Persist one human Message carrying admitted image attachments. Each
    /// attachment becomes one image Event Part after the text part, inside the
    /// same writer transaction as the Event and its Direct Turn set. An
    /// image-only post omits the text part; without attachments the text stays
    /// required.
    pub fn post_message_with_attachments(
        &self,
        conversation_id: &str,
        author_membership_id: Option<&str>,
        content: &str,
        correlation_id: Option<&str>,
        membership_ids: &[String],
        attachments: &[ImageAttachment],
    ) -> StoreResult<(ConversationEvent, Vec<DirectTurn>)> {
        self.post_room_message(
            conversation_id,
            author_membership_id,
            content,
            correlation_id,
            MessageTargets {
                membership_ids,
                specialists: &[],
            },
            attachments,
        )
    }

    pub fn post_room_message(
        &self,
        conversation_id: &str,
        author_membership_id: Option<&str>,
        content: &str,
        correlation_id: Option<&str>,
        targets: MessageTargets<'_>,
        attachments: &[ImageAttachment],
    ) -> StoreResult<(ConversationEvent, Vec<DirectTurn>)> {
        let _arrival = self.admit_arrival()?;
        validate_identifier(conversation_id, "conversation_id")?;
        if attachments.is_empty() {
            validate_required_text(content, "message_content")?;
        } else {
            validate_text(content, "message_content")?;
        }
        if let Some(author) = author_membership_id {
            validate_identifier(author, "membership_id")?;
        }
        if targets.membership_ids.len() + targets.specialists.len() > 100 {
            return Err(anyhow!("mention_limit_exceeded"));
        }
        let event_id = new_id("event");
        let now = now_ms();
        let mut parts = Vec::with_capacity(attachments.len() + 1);
        if !content.trim().is_empty() {
            parts.push(NewEventPart {
                id: String::new(),
                kind: EventPartKind::Text,
                content: content.to_owned(),
            });
        }
        parts.extend(attachments.iter().map(NewEventPart::image));
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !targets.specialists.is_empty() {
                let mut mentions = Vec::new();
                let mut seen = BTreeSet::new();
                for (principal,preferences) in targets.specialists {
                    if !seen.insert(&principal.agent_id) {continue;}
                    preferences.validate().map_err(anyhow::Error::msg)?;
                    // Inline selections belong to the message, not the seat.
                    let id=Self::admit_specialist_in(&transaction,conversation_id,None,principal,&ProfileIntentUpdate::default(),None)?;
                    // The source key appears only when bound: a mention without
                    // a runtime-source choice keeps its exact record shape.
                    let mut mention=serde_json::json!({
                        "membershipId":id,"agentId":principal.agent_id,"displayName":principal.display_name,
                        "model":preferences.preferred_model,"reasoningEffort":preferences.preferred_reasoning_effort,
                        "posture":"speech"
                    });
                    if let Some(source_id)=&preferences.preferred_source_id {
                        mention["sourceId"]=serde_json::json!(source_id);
                    }
                    mentions.push(mention);
                }
                parts.push(NewEventPart {
                    id:String::new(),kind:EventPartKind::Metadata,
                    content:serde_json::json!({"kind":"dynamic-room.user-mentions","mentions":mentions}).to_string()
                });
            }
            let event = insert_event(
                &transaction,
                &event_id,
                conversation_id,
                author_membership_id,
                EventKind::Message,
                &parts,
                None,
                correlation_id,
                true,
                true,
                now,
            )?;
            let turns = enqueue_mention_turns_in_transaction(
                &transaction,
                conversation_id,
                &event.id,
                targets.membership_ids,
            )?;
            transaction.commit()?;
            Ok((event, turns))
        })
    }

    /// The stored text of one posted message Event, validated to belong to
    /// the Conversation. Dispatch addressing reads this instead of trusting
    /// caller-supplied content. An image-only post carries no text part and
    /// reads back as empty text so its attachments still dispatch.
    pub fn posted_event_text(&self, conversation_id: &str, event_id: &str) -> StoreResult<String> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(event_id, "event_id")?;
        self.with_connection(|connection| {
            let row: Option<(String, Option<String>)> = connection
                .query_row(
                    "SELECT e.conversation_id,
                            (SELECT ep.content FROM event_parts ep
                              WHERE ep.event_id=e.id AND ep.kind='text'
                                AND ep.runtime_cursor IS NULL
                              ORDER BY ep.ordinal ASC LIMIT 1)
                     FROM events e WHERE e.id=?1",
                    params![event_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let (owner, text) = row.ok_or_else(|| anyhow!("conversation_event_not_found"))?;
            if owner != conversation_id {
                return Err(anyhow!("mention_event_mismatch"));
            }
            if let Some(text) = text.filter(|content| !content.trim().is_empty()) {
                return Ok(text);
            }
            let has_image = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM event_parts
                  WHERE event_id=?1 AND kind='image' AND runtime_cursor IS NULL)",
                params![event_id],
                |row| row.get::<_, bool>(0),
            )?;
            if has_image {
                Ok(String::new())
            } else {
                Err(anyhow!("conversation_event_not_found"))
            }
        })
    }

    /// The stored text of one posted Event Part, validated to belong to the
    /// Conversation and that Event. Image parts read back as empty text so a
    /// Part-scoped SourceRef cannot widen to another Part's content.
    pub fn posted_event_part_text(
        &self,
        conversation_id: &str,
        event_id: &str,
        part_id: &str,
    ) -> StoreResult<String> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(event_id, "event_id")?;
        validate_identifier(part_id, "part_id")?;
        self.with_connection(|connection| {
            let row: Option<(String, String, String)> = connection
                .query_row(
                    "SELECT e.conversation_id, ep.kind, ep.content
                     FROM events e
                     JOIN event_parts ep ON ep.event_id=e.id
                     WHERE e.id=?1 AND ep.id=?2 AND ep.runtime_cursor IS NULL",
                    params![event_id, part_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let (owner, kind, content) =
                row.ok_or_else(|| anyhow!("conversation_event_not_found"))?;
            if owner != conversation_id {
                return Err(anyhow!("mention_event_mismatch"));
            }
            match kind.as_str() {
                "text" | "reasoning" => Ok(content),
                "image" => Ok(String::new()),
                _ => Err(anyhow!("conversation_event_not_found")),
            }
        })
    }

    /// Load one Event by identity after proving it belongs to the Conversation.
    pub fn event(
        &self,
        conversation_id: &str,
        event_id: &str,
    ) -> StoreResult<Option<ConversationEvent>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(event_id, "event_id")?;
        self.with_connection(|connection| {
            let owner: Option<String> = connection
                .query_row(
                    "SELECT conversation_id FROM events WHERE id=?1",
                    params![event_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(owner) = owner else {
                return Ok(None);
            };
            if owner != conversation_id {
                return Err(anyhow!("mention_event_mismatch"));
            }
            Ok(Some(event_by_id(connection, event_id)?))
        })
    }

    /// Exact image attachment refs for one Event owned by the Conversation.
    pub fn image_attachments_for_event(
        &self,
        conversation_id: &str,
        event_id: &str,
    ) -> StoreResult<Vec<ImageAttachmentReference>> {
        if self.event(conversation_id, event_id)?.is_none() {
            return Ok(Vec::new());
        }
        self.with_connection(|connection| image_attachments_for_event(connection, event_id))
    }

    /// Exact image attachment for one Part on an Event owned by the Conversation.
    pub fn image_attachment_for_part(
        &self,
        conversation_id: &str,
        event_id: &str,
        part_id: &str,
    ) -> StoreResult<Option<ImageAttachmentReference>> {
        if self.event(conversation_id, event_id)?.is_none() {
            return Ok(None);
        }
        self.with_connection(|connection| image_attachment_for_part(connection, event_id, part_id))
    }

    pub fn event_sequence(
        &self,
        conversation_id: &str,
        event_id: &str,
    ) -> StoreResult<Option<i64>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(event_id, "event_id")?;
        self.with_connection(|connection| {
            let row: Option<(String, i64)> = connection
                .query_row(
                    "SELECT conversation_id, sequence FROM events WHERE id=?1",
                    params![event_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            match row {
                Some((owner, sequence)) if owner == conversation_id => Ok(Some(sequence)),
                Some(_) => Err(anyhow!("mention_event_mismatch")),
                None => Ok(None),
            }
        })
    }

    /// Delete one local owner's posted message and its complete derived turn
    /// subtree. Active work is never interrupted by deletion; the caller can
    /// retry or delete only after every addressed turn has settled.
    pub fn delete_posted_message(
        &self,
        conversation_id: &str,
        event_id: &str,
        owner_membership_id: &str,
    ) -> StoreResult<()> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(event_id, "event_id")?;
        validate_identifier(owner_membership_id, "membership_id")?;
        let now = now_ms();
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let eligible: bool = transaction.query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM events e
                   JOIN memberships m ON m.id=e.author_membership_id
                   JOIN principals p ON p.id=m.principal_id
                   WHERE e.id=?1 AND e.conversation_id=?2
                     AND e.author_membership_id=?3 AND e.kind='message'
                     AND m.conversation_id=?2 AND m.access='owner'
                     AND m.status='active' AND p.kind='human'
                 )",
                params![event_id, conversation_id, owner_membership_id],
                |row| row.get(0),
            )?;
            if !eligible {
                return Err(anyhow!("message_delete_forbidden"));
            }
            let active: bool = transaction.query_row(
                "WITH RECURSIVE removed(id) AS (
                   SELECT ?1
                   UNION
                   SELECT e.id FROM events e JOIN removed r ON e.causation_id=r.id
                   WHERE e.conversation_id=?2
                 )
                 SELECT EXISTS(
                   SELECT 1 FROM direct_turns
                   WHERE source_event_id IN (SELECT id FROM removed)
                     AND state IN ('pending','claimed','running','waiting-for-human')
                 )",
                params![event_id, conversation_id],
                |row| row.get(0),
            )?;
            if active {
                return Err(anyhow!("message_turn_active"));
            }
            transaction.execute(
                "WITH RECURSIVE removed(id) AS (
                   SELECT ?1
                   UNION
                   SELECT e.id FROM events e JOIN removed r ON e.causation_id=r.id
                   WHERE e.conversation_id=?2
                 )
                 DELETE FROM conversation_dispatches
                 WHERE id IN (
                   SELECT id FROM direct_turns
                   WHERE source_event_id IN (SELECT id FROM removed)
                 )",
                params![event_id, conversation_id],
            )?;
            transaction.execute(
                "WITH RECURSIVE removed(id) AS (
                   SELECT ?1
                   UNION
                   SELECT e.id FROM events e JOIN removed r ON e.causation_id=r.id
                   WHERE e.conversation_id=?2
                 )
                 DELETE FROM event_search WHERE event_id IN (SELECT id FROM removed)",
                params![event_id, conversation_id],
            )?;
            transaction.execute(
                "WITH RECURSIVE removed(id) AS (
                   SELECT ?1
                   UNION
                   SELECT e.id FROM events e JOIN removed r ON e.causation_id=r.id
                   WHERE e.conversation_id=?2
                 )
                 DELETE FROM events WHERE id IN (SELECT id FROM removed)",
                params![event_id, conversation_id],
            )?;
            bump_revision(&transaction, conversation_id, now)?;
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn append_event_part(&self, event_id: &str, part: NewEventPart) -> StoreResult<EventPart> {
        validate_identifier(event_id, "event_id")?;
        validate_text(&part.content, "event_part_content")?;
        self.with_connection(|connection| {
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (conversation_id, finalized): (String, bool) = transaction.query_row(
                "SELECT conversation_id, finalized FROM events WHERE id=?1",
                params![event_id],
                |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)),
            )?;
            if finalized {
                return Err(anyhow!("event_already_finalized"));
            }
            let ordinal: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(ordinal), -1)+1 FROM event_parts WHERE event_id=?1", params![event_id], |row| row.get(0))?;
            let now = now_ms();
            let id = if part.id.trim().is_empty() { new_id("part") } else { part.id };
            transaction.execute(
                "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, event_id, ordinal, enum_wire(part.kind)?, part.content, now],
            )?;
            if matches!(part.kind, super::super::EventPartKind::Text | super::super::EventPartKind::Reasoning) {
                transaction.execute(
                    "INSERT INTO event_search(event_id, conversation_id, content) VALUES (?1, ?2, ?3)",
                    params![event_id, conversation_id, part.content],
                )?;
            }
            bump_revision(&transaction, &conversation_id, now)?;
            transaction.commit()?;
            Ok(EventPart { id, event_id: event_id.to_owned(), ordinal, kind: part.kind, content: part.content, created_at_unix_ms: now })
        })
    }

    pub fn enqueue_mention_turns(
        &self,
        conversation_id: &str,
        source_event_id: &str,
        membership_ids: &[String],
    ) -> StoreResult<Vec<DirectTurn>> {
        let _arrival = self.admit_arrival()?;
        if membership_ids.len() > 100 {
            return Err(anyhow!("mention_limit_exceeded"));
        }
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM prism_wakes WHERE source_event_id=?1)",
                [source_event_id],
                |row| row.get::<_, bool>(0),
            )? {
                return Err(anyhow!("prism_scope_denied"));
            }
            let turns = enqueue_mention_turns_in_transaction(
                &transaction,
                conversation_id,
                source_event_id,
                membership_ids,
            )?;
            transaction.commit()?;
            Ok(turns)
        })
    }

    pub fn direct_turn_for_source(
        &self,
        conversation_id: &str,
        source_event_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<DirectTurn>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(source_event_id, "event_id")?;
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT id, conversation_id, source_event_id, membership_id, state, ordinal
                     FROM direct_turns
                     WHERE conversation_id=?1 AND source_event_id=?2 AND membership_id=?3",
                    params![conversation_id, source_event_id, membership_id],
                    direct_turn_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }

    /// Claim exactly one pending Direct Turn and load all private execution
    /// context inside the same transaction. A second claimant receives None.
    #[doc(hidden)]
    pub fn claim_direct_turn(
        &self,
        turn_id: &str,
    ) -> StoreResult<Option<DirectTurnExecutionContext>> {
        validate_identifier(turn_id, "direct_turn_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let target = transaction
                .query_row(
                    "SELECT conversation_id,membership_id FROM direct_turns
                 WHERE id=?1 AND state='pending'
                   AND NOT EXISTS (SELECT 1 FROM prism_wakes WHERE turn_id=?1)",
                    [turn_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            let Some((room, member)) = target else {
                return Ok(None);
            };
            if !prism_wakes::member_idle(&transaction, &room, &member, None)? {
                return Ok(None);
            }
            let changed = transaction.execute(
                "UPDATE direct_turns SET state='claimed' WHERE id=?1 AND state='pending'",
                params![turn_id],
            )?;
            if changed == 0 {
                transaction.commit()?;
                return Ok(None);
            }
            let context = direct_turn_execution_context(&transaction, turn_id)?;
            transaction.commit()?;
            Ok(Some(context))
        })
    }

    /// Atomically claim the oldest safe-boundary continuation for one
    /// Conversation Membership and reload its current runtime/Profile facts.
    pub fn claim_next_pending_direct_turn(
        &self,
        conversation_id: &str,
        membership_id: &str,
    ) -> StoreResult<Option<DirectTurnExecutionContext>> {
        validate_identifier(conversation_id, "conversation_id")?;
        validate_identifier(membership_id, "membership_id")?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            prism_wakes::prepare_in(&transaction, conversation_id, membership_id)?;
            if !prism_wakes::member_idle(&transaction, conversation_id, membership_id, None)? {
                transaction.commit()?;
                return Ok(None);
            }
            let turn_id = transaction
                .query_row(
                    "SELECT t.id FROM direct_turns t
                     JOIN events e ON e.id=t.source_event_id
                     JOIN memberships m ON m.id=t.membership_id AND m.status='active'
                     LEFT JOIN prism_wakes w ON w.source_event_id=t.source_event_id
                     WHERE t.conversation_id=?1 AND t.membership_id=?2
                       AND t.state='pending'
                       AND (w.run_id IS NULL OR (w.turn_id=t.id AND w.status='assigned'
                            AND w.assistant_id=t.membership_id AND w.conversation_id=t.conversation_id))
                     ORDER BY e.sequence ASC, t.ordinal ASC, t.id ASC LIMIT 1",
                    params![conversation_id, membership_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let Some(turn_id) = turn_id else {
                transaction.commit()?;
                return Ok(None);
            };
            let changed = transaction.execute(
                "UPDATE direct_turns SET state='running' WHERE id=?1 AND state='pending'",
                params![turn_id],
            )?;
            if changed != 1 {
                transaction.commit()?;
                return Ok(None);
            }
            let context = direct_turn_execution_context(&transaction, &turn_id)?;
            transaction.commit()?;
            Ok(Some(context))
        })
    }
}
