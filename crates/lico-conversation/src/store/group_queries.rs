use super::*;

pub(super) fn all_events_inner(
    connection: &impl CountedSqlite,
    conversation_id: &str,
) -> StoreResult<Vec<ConversationEvent>> {
    let mut events = Vec::new();
    let mut cursor = None;
    loop {
        let page = page_events_inner(connection, conversation_id, cursor, MAX_EVENT_PAGE_SIZE)?;
        let Some(last) = page.events.last() else {
            break;
        };
        cursor = Some(last.sequence);
        events.extend(page.events);
        if events.len() >= page.total_count as usize {
            break;
        }
    }
    Ok(events)
}

pub(super) fn memberships(
    connection: &impl CountedSqlite,
    conversation_id: &str,
) -> StoreResult<Vec<Membership>> {
    let mut statement = connection.prepare("SELECT m.id, m.conversation_id, p.id, p.kind, p.display_name, p.agent_id, p.created_at, m.access, m.status, m.joined_at, m.left_at FROM memberships m JOIN principals p ON p.id=m.principal_id WHERE m.conversation_id=?1 ORDER BY m.joined_at ASC, m.id ASC")?;
    let rows = statement.query_map(params![conversation_id], membership_from_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

pub(super) fn converge_duplicate_memberships(
    connection: &Connection,
    conversation_id: Option<&str>,
) -> StoreResult<()> {
    let mut groups: Vec<(String, String)> = Vec::new();
    {
        let mut statement = if conversation_id.is_some() {
            connection.prepare(
                "SELECT conversation_id, principal_id FROM memberships
                 WHERE conversation_id=?1
                 GROUP BY conversation_id, principal_id
                 HAVING COUNT(*) > 1",
            )?
        } else {
            connection.prepare(
                "SELECT conversation_id, principal_id FROM memberships
                 GROUP BY conversation_id, principal_id
                 HAVING COUNT(*) > 1",
            )?
        };
        if let Some(conversation_id) = conversation_id {
            let rows = statement.query_map(params![conversation_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                groups.push(row?);
            }
        } else {
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                groups.push(row?);
            }
        }
    }
    for (conversation_id, principal_id) in groups {
        retarget_duplicate_membership_group(connection, &conversation_id, &principal_id)?;
    }
    Ok(())
}

pub(super) fn retarget_duplicate_membership_group(
    connection: &Connection,
    conversation_id: &str,
    principal_id: &str,
) -> StoreResult<()> {
    let mut statement = connection.prepare(
        "SELECT id, status, joined_at FROM memberships
         WHERE conversation_id=?1 AND principal_id=?2
         ORDER BY CASE status WHEN 'active' THEN 0 ELSE 1 END,
                  joined_at DESC, id DESC",
    )?;
    let rows = statement.query_map(params![conversation_id, principal_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut ids = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let Some((survivor, _, _)) = ids.first().cloned() else {
        return Ok(());
    };
    for (discarded, _, _) in ids.drain(1..) {
        retarget_membership_id(connection, &discarded, &survivor)?;
        connection.execute("DELETE FROM memberships WHERE id=?1", params![discarded])?;
    }
    Ok(())
}

pub(super) fn retarget_membership_id(
    connection: &Connection,
    from: &str,
    to: &str,
) -> StoreResult<()> {
    if from == to {
        return Ok(());
    }
    let has_native_sessions: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversation_native_sessions')",
        [], |row|row.get(0),
    )?;
    if has_native_sessions {
        connection.execute(
            "INSERT OR IGNORE INTO conversation_native_sessions
             SELECT conversation_id,?2,native_session_id FROM conversation_native_sessions WHERE membership_id=?1",
            params![from, to],
        )?;
        connection.execute(
            "DELETE FROM conversation_native_sessions WHERE membership_id=?1",
            params![from],
        )?;
    }
    connection.execute(
        "UPDATE events SET author_membership_id=?2 WHERE author_membership_id=?1",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE conversations SET assistant_membership_id=?2 WHERE assistant_membership_id=?1",
        params![from, to],
    )?;
    let survivor_has_profile: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM membership_profiles WHERE membership_id=?1",
            params![to],
            |row| row.get(0),
        )
        .optional()?;
    if survivor_has_profile.is_some() {
        connection.execute(
            "DELETE FROM membership_profiles WHERE membership_id=?1",
            params![from],
        )?;
    } else {
        connection.execute(
            "UPDATE membership_profiles SET membership_id=?2 WHERE membership_id=?1",
            params![from, to],
        )?;
    }
    connection.execute(
        "DELETE FROM runtime_bindings
         WHERE membership_id=?1 AND (conversation_id, lane) IN (
           SELECT conversation_id, lane FROM runtime_bindings WHERE membership_id=?2
         )",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE runtime_bindings SET membership_id=?2 WHERE membership_id=?1",
        params![from, to],
    )?;
    connection.execute(
        "DELETE FROM direct_turns
         WHERE membership_id=?1 AND source_event_id IN (
           SELECT source_event_id FROM direct_turns WHERE membership_id=?2
         )",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE direct_turns SET membership_id=?2 WHERE membership_id=?1",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE conversation_dispatches SET membership_id=?2 WHERE membership_id=?1",
        params![from, to],
    )?;
    const ACTIVE_CLAIM: &str = "'claimed','running','cancel-requested','reconciliation-required'";
    connection.execute(
        &format!(
            "UPDATE subagent_dispatch_claims SET parent_dispatch_id=NULL
             WHERE parent_dispatch_id IN (
               SELECT id FROM subagent_dispatch_claims discarded
               WHERE (discarded.caller_membership_id=?1 OR discarded.target_membership_id=?1)
                 AND discarded.state IN ({ACTIVE_CLAIM})
                 AND EXISTS (
                   SELECT 1 FROM subagent_dispatch_claims kept
                   WHERE kept.conversation_id=discarded.conversation_id
                     AND kept.caller_membership_id=CASE
                       WHEN discarded.caller_membership_id=?1 THEN ?2
                       ELSE discarded.caller_membership_id END
                     AND kept.target_membership_id=CASE
                       WHEN discarded.target_membership_id=?1 THEN ?2
                       ELSE discarded.target_membership_id END
                     AND kept.state IN ({ACTIVE_CLAIM})
                 )
             )"
        ),
        params![from, to],
    )?;
    connection.execute(
        &format!(
            "DELETE FROM subagent_dispatch_claims
             WHERE (caller_membership_id=?1 OR target_membership_id=?1)
               AND state IN ({ACTIVE_CLAIM})
               AND EXISTS (
                 SELECT 1 FROM subagent_dispatch_claims kept
                 WHERE kept.conversation_id=subagent_dispatch_claims.conversation_id
                   AND kept.caller_membership_id=CASE
                     WHEN subagent_dispatch_claims.caller_membership_id=?1 THEN ?2
                     ELSE subagent_dispatch_claims.caller_membership_id END
                   AND kept.target_membership_id=CASE
                     WHEN subagent_dispatch_claims.target_membership_id=?1 THEN ?2
                     ELSE subagent_dispatch_claims.target_membership_id END
                   AND kept.state IN ({ACTIVE_CLAIM})
               )"
        ),
        params![from, to],
    )?;
    connection.execute(
        "UPDATE subagent_dispatch_claims SET caller_membership_id=?2 WHERE caller_membership_id=?1",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE subagent_dispatch_claims SET target_membership_id=?2 WHERE target_membership_id=?1",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE subagent_mcp_inbound SET caller_membership_id=?2 WHERE caller_membership_id=?1",
        params![from, to],
    )?;
    connection.execute(
        "UPDATE subagent_mcp_inbound SET target_membership_id=?2 WHERE target_membership_id=?1",
        params![from, to],
    )?;
    Ok(())
}

pub(super) fn normalize_reserved_group_after_legacy_import(
    connection: &mut Connection,
) -> StoreResult<()> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    normalize_reserved_group(&transaction)?;
    rename_reserved_group(&transaction)?;
    transaction.commit()?;
    Ok(())
}

fn prism_source(connection: &Connection) -> StoreResult<Option<String>> {
    // Never replace a populated or intentionally reset room. The indexed
    // existence check also avoids scanning candidate rooms on ordinary opens.
    let occupied:bool=connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM events e WHERE e.conversation_id=?1 AND (
           e.kind IN ('message','conversation-reset') OR (e.kind='availability' AND EXISTS (
             SELECT 1 FROM event_parts p WHERE p.event_id=e.id AND p.kind='metadata'
               AND CASE WHEN json_valid(p.content) THEN json_extract(p.content,'$.kind') END GLOB 'dynamic-room.*'
           )))) OR EXISTS(SELECT 1 FROM migration_provenance WHERE source_kind='prism-consolidation' AND conversation_id=?1)
           OR EXISTS(SELECT 1 FROM room_blackboards WHERE conversation_id=?1 AND content<>'')
           OR EXISTS(SELECT 1 FROM room_blackboard_sections WHERE conversation_id=?1 AND content IS NOT NULL)",
        [DEFAULT_LOCAL_AGENT_GROUP_ID],|row|row.get(0))?;
    if occupied {
        return Ok(None);
    }
    Ok(connection.query_row(
        "SELECT c.id FROM conversations c WHERE c.id<>?1 AND c.is_group=1 AND c.archived=0 AND (
            (lower(trim(c.title))='prism' AND EXISTS(SELECT 1 FROM events e WHERE e.conversation_id=c.id AND e.kind='message'))
            OR EXISTS(SELECT 1 FROM events e JOIN event_parts p ON p.event_id=e.id
              WHERE e.conversation_id=c.id AND p.kind='metadata'
                AND CASE WHEN json_valid(p.content) THEN json_extract(p.content,'$.kind') END GLOB 'dynamic-room.*')
        ) ORDER BY c.updated_at DESC,c.created_at DESC,c.id DESC LIMIT 1",
        [DEFAULT_LOCAL_AGENT_GROUP_ID],|row|row.get(0)).optional()?)
}

fn move_group_rows(connection: &Connection, source: &str) -> StoreResult<()> {
    let target = DEFAULT_LOCAL_AGENT_GROUP_ID;
    prism::refuse_active(connection, source)?;
    for table in [
        "memberships",
        "events",
        "direct_turns",
        "source_links",
        "runtime_bindings",
        "conversation_dispatches",
        "subagent_dispatch_claims",
        "subagent_mcp_inbound",
        "subagent_dispatch_deliveries",
        "migration_provenance",
        "event_admission_keys",
        "event_search",
        "room_blackboards",
        "prism_runs",
        "prism_wakes",
        "conversation_native_sessions",
        "archived_native_sessions",
    ] {
        connection.execute(
            &format!("UPDATE {table} SET conversation_id=?2 WHERE conversation_id=?1"),
            params![source, target],
        )?;
    }
    if table_exists(connection, "continuity_scope")? {
        connection.execute("INSERT INTO continuity_scope SELECT ?2,revocation_generation,acl_generation
            FROM continuity_scope WHERE conversation_id=?1 ON CONFLICT(conversation_id) DO UPDATE SET
            revocation_generation=max(revocation_generation,excluded.revocation_generation),
            acl_generation=max(acl_generation,excluded.acl_generation)",params![source,target])?;
        connection.execute(
            "DELETE FROM continuity_scope WHERE conversation_id=?1",
            [source],
        )?;
        for table in [
            "continuity_matters",
            "continuity_matter_associations",
            "continuity_agreements",
            "continuity_goals",
            "continuity_source_cursors",
            "continuity_outbox",
            "continuity_idempotency",
            "continuity_effects",
            "continuity_derived",
            "continuity_source_revocations",
            "continuity_work_contexts",
        ] {
            if table_exists(connection, table)? {
                connection.execute(
                    &format!("UPDATE {table} SET conversation_id=?2 WHERE conversation_id=?1"),
                    params![source, target],
                )?;
            }
        }
        for (table, columns) in [
            (
                "continuity_task_relations",
                ["parent_conversation_id", "child_conversation_id"],
            ),
            (
                "continuity_parent_grants",
                ["source_conversation_id", "recipient_conversation_id"],
            ),
        ] {
            if table_exists(connection, table)? {
                for column in columns {
                    connection.execute(
                        &format!("UPDATE {table} SET {column}=?2 WHERE {column}=?1"),
                        params![source, target],
                    )?;
                }
            }
        }
    }
    if table_exists(connection, "prism_room_sessions")? {
        connection.execute(
            "INSERT OR IGNORE INTO prism_room_sessions(
               conversation_id, prism_session_id, handoff_mode, handoff_agent_id,
               handoff_session_id, handoff_source_path, handoff_cwd, handoff_seq, updated_at
             )
             SELECT ?2, prism_session_id, handoff_mode, handoff_agent_id,
                    handoff_session_id, handoff_source_path, handoff_cwd, handoff_seq, updated_at
             FROM prism_room_sessions WHERE conversation_id=?1",
            params![source, target],
        )?;
        connection.execute(
            "DELETE FROM prism_room_sessions WHERE conversation_id=?1",
            [source],
        )?;
    }
    connection.execute("DELETE FROM conversations WHERE id=?1", [source])?;
    Ok(())
}

fn newer_reserved_assistant(connection: &Connection, source: &str) -> StoreResult<Option<String>> {
    let assistant = |room: &str| {
        connection
            .query_row(
                "SELECT m.id, COALESCE(NULLIF(p.updated_at,0),m.joined_at)
                 FROM conversations c JOIN memberships m ON m.id=c.assistant_membership_id
                 LEFT JOIN membership_profiles p ON p.membership_id=m.id
                 WHERE c.id=?1 AND m.conversation_id=c.id AND m.status='active'",
                [room],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
    };
    let Some((target_id, updated)) = assistant(DEFAULT_LOCAL_AGENT_GROUP_ID)? else {
        return Ok(None);
    };
    let Some((source_id, previous)) = assistant(source)? else {
        return Ok(Some(target_id));
    };
    let keep_target = updated > previous;
    let demoted = if keep_target { &source_id } else { &target_id };
    let now = now_ms();
    ensure_membership_profile_default(connection, demoted, now)?;
    set_profile_responsibility(connection, demoted, ProfileResponsibility::Member, now)?;
    Ok(keep_target.then_some(target_id))
}

fn consolidate_prism(connection: &Connection, source: &str) -> StoreResult<()> {
    let target = DEFAULT_LOCAL_AGENT_GROUP_ID;
    prism::refuse_active(connection, target)?;
    prism::refuse_active(connection, source)?;
    let reserved_assistant = newer_reserved_assistant(connection, source)?;
    // Source IDs carry history. Only a newer reserved designation takes
    // precedence when the same principal already has seats in both rooms.
    let duplicates=connection.prepare(
        "SELECT old.id,kept.id FROM memberships old JOIN memberships kept ON kept.principal_id=old.principal_id
         WHERE old.conversation_id=?1 AND kept.conversation_id=?2")?
        .query_map(params![target,source],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (mut old, mut kept) in duplicates {
        if reserved_assistant.as_ref() == Some(&old) {
            std::mem::swap(&mut old, &mut kept);
            connection.execute(
                "UPDATE event_parts AS part SET content=json_set(original.content,mention.fullkey||'.membershipId',?2)
                 FROM event_parts AS original, json_each(
                    CASE WHEN json_valid(original.content) THEN original.content END,'$.mentions') AS mention
                 WHERE part.id=original.id AND original.kind='metadata'
                   AND original.event_id IN (SELECT id FROM events WHERE conversation_id=?3)
                   AND CASE WHEN json_valid(original.content) THEN json_extract(original.content,'$.kind') END='dynamic-room.user-mentions'
                   AND CASE WHEN mention.type='object' THEN json_extract(mention.value,'$.membershipId') END=?1",
                params![old,kept,source])?;
        }
        connection.execute(
            "DELETE FROM runtime_bindings WHERE membership_id=?1 AND lane IN
            (SELECT lane FROM runtime_bindings WHERE membership_id=?2)",
            params![old, kept],
        )?;
        connection.execute("DELETE FROM conversation_native_sessions WHERE membership_id=?1 AND native_session_id IN
            (SELECT native_session_id FROM conversation_native_sessions WHERE membership_id=?2)",params![old,kept])?;
        connection.execute("UPDATE room_blackboards SET updated_by_membership_id=?2 WHERE updated_by_membership_id=?1",params![old,kept])?;
        connection.execute(
            "UPDATE prism_runs SET seat_id=?2 WHERE seat_id=?1",
            params![old, kept],
        )?;
        connection.execute("UPDATE subagent_dispatch_deliveries SET recipient_membership_id=?2 WHERE recipient_membership_id=?1",params![old,kept])?;
        retarget_membership_id(connection, &old, &kept)?;
        connection.execute("DELETE FROM memberships WHERE id=?1", [old])?;
    }
    // Keep any bootstrap notices after the source sequence, without changing
    // the identities or sequence numbers of the populated conversation.
    let max: i64 = connection.query_row(
        "SELECT COALESCE(MAX(sequence),0) FROM events WHERE conversation_id=?1",
        [source],
        |row| row.get(0),
    )?;
    connection.execute(
        "UPDATE events SET sequence=-sequence WHERE conversation_id=?1",
        [target],
    )?;
    connection.execute(
        "UPDATE events SET sequence=?2-sequence WHERE conversation_id=?1",
        params![target, max],
    )?;
    connection.execute(
        "UPDATE event_admission_keys SET sequence=sequence+?2 WHERE conversation_id=?1",
        params![target, max],
    )?;
    connection.execute(
        "DELETE FROM room_blackboards WHERE conversation_id=?1 AND EXISTS(
        SELECT 1 FROM room_blackboards WHERE conversation_id=?2)",
        params![target, source],
    )?;
    connection.execute("UPDATE conversations SET title=?3,archived=0,is_group=1,pinned=1,
        (strategy_revision,assistant_membership_id,revision,created_at,updated_at)=
        (SELECT strategy_revision,COALESCE(?4,assistant_membership_id),revision,created_at,updated_at FROM conversations WHERE id=?1)
        WHERE id=?2",params![source,target,DEFAULT_LOCAL_AGENT_GROUP_TITLE,reserved_assistant])?;
    if reserved_assistant.is_none()
        && connection
            .prepare("PRAGMA table_info(conversations)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|column| column == "designation_epoch")
    {
        connection.execute("UPDATE conversations SET designation_epoch=(SELECT designation_epoch FROM conversations WHERE id=?1) WHERE id=?2",params![source,target])?;
    }
    move_group_rows(connection, source)?;
    connection.execute(
        "INSERT INTO migration_provenance(source_kind,source_identity,conversation_id)
        VALUES('prism-consolidation',?1,?2)",
        params![source, target],
    )?;
    Ok(())
}

impl ConversationStore {
    pub fn consolidated_room_sources(&self) -> StoreResult<Vec<String>> {
        self.with_connection(|connection| {
            let mut statement=connection.prepare("SELECT source_identity FROM migration_provenance WHERE source_kind='prism-consolidation' AND conversation_id=?1")?;
            Ok(statement.query_map([DEFAULT_LOCAL_AGENT_GROUP_ID],|row|row.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

pub(super) fn ensure_default_local_group_inner(
    connection: &mut CountedConnection<'_>,
) -> StoreResult<Conversation> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let canonical_exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=?1)",
        params![DEFAULT_LOCAL_AGENT_GROUP_ID],
        |row| row.get(0),
    )?;

    if canonical_exists {
        if let Some(source) = prism_source(&transaction)? {
            consolidate_prism(&transaction, &source)?;
        }
    } else if let Some(existing_id) = reserved_group_conversation_id(&transaction)? {
        transaction.execute(
                "INSERT INTO conversations(
                   id, title, archived, pinned, is_group, strategy_revision, assistant_membership_id,
                   revision, created_at, updated_at
                 ) SELECT ?2, title, archived, pinned, 1, strategy_revision, assistant_membership_id,
                          revision, created_at, updated_at
                   FROM conversations WHERE id=?1",
                params![existing_id, DEFAULT_LOCAL_AGENT_GROUP_ID],
            )?;
        move_group_rows(&transaction, &existing_id)?;
    } else {
        let now = now_ms();
        transaction.execute(
            "INSERT INTO conversations(
                   id, title, archived, pinned, is_group, revision, created_at, updated_at
                 ) VALUES (?1, ?2, 0, 1, 1, 0, ?3, ?3)",
            params![
                DEFAULT_LOCAL_AGENT_GROUP_ID,
                DEFAULT_LOCAL_AGENT_GROUP_TITLE,
                now
            ],
        )?;
    }

    let now = now_ms();
    let owner = Principal {
        id: "human:local".into(),
        kind: PrincipalKind::Human,
        display_name: "Local User".into(),
        agent_id: None,
        created_at_unix_ms: now,
    };
    upsert_principal(&transaction, &owner)?;
    let active_owner: Option<String> = transaction
        .query_row(
            "SELECT id FROM memberships
             WHERE conversation_id=?1 AND principal_id=?2 AND status='active'
             ORDER BY joined_at ASC, id ASC LIMIT 1",
            params![DEFAULT_LOCAL_AGENT_GROUP_ID, owner.id],
            |row| row.get(0),
        )
        .optional()?;
    let membership_changed = if let Some(membership_id) = active_owner {
        transaction.execute(
            "UPDATE memberships SET access='owner'
             WHERE id=?1 AND access<>'owner'",
            params![membership_id],
        )? > 0
    } else {
        let left_membership: Option<String> = transaction
            .query_row(
                "SELECT id FROM memberships
                 WHERE conversation_id=?1 AND principal_id=?2 AND status='left'
                 ORDER BY joined_at ASC, id ASC LIMIT 1",
                params![DEFAULT_LOCAL_AGENT_GROUP_ID, owner.id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(membership_id) = left_membership {
            let active = lifecycle::reactivate_membership();
            transaction.execute(
                "UPDATE memberships
                 SET access='owner', status=?2, left_at=NULL
                 WHERE id=?1 AND status=?3",
                params![
                    membership_id,
                    active.as_str(),
                    super::super::MembershipStatus::Left.as_str()
                ],
            )?;
        } else {
            transaction.execute(
                "INSERT INTO memberships(
                   id, conversation_id, principal_id, access, status, joined_at
                 ) VALUES (?1, ?2, ?3, 'owner', 'active', ?4)",
                params![
                    new_id("membership"),
                    DEFAULT_LOCAL_AGENT_GROUP_ID,
                    owner.id,
                    now
                ],
            )?;
        }
        true
    };
    let conversation_changed = transaction.execute(
        "UPDATE conversations
         SET title=CASE
               WHEN lower(trim(title)) IN ('', 'lico', 'lico-group-default', 'local')
               THEN ?2 ELSE title END,
             archived=0, pinned=1, is_group=1,
             revision=revision+1, updated_at=?3
         WHERE id=?1 AND (
           lower(trim(title)) IN ('', 'lico', 'lico-group-default', 'local') OR
           archived<>0 OR pinned<>1 OR is_group<>1
         )",
        params![
            DEFAULT_LOCAL_AGENT_GROUP_ID,
            DEFAULT_LOCAL_AGENT_GROUP_TITLE,
            now
        ],
    )? > 0;
    if membership_changed && !conversation_changed {
        bump_revision(&transaction, DEFAULT_LOCAL_AGENT_GROUP_ID, now)?;
    }
    prism::ensure_room_session_in(&transaction, DEFAULT_LOCAL_AGENT_GROUP_ID, now)?;
    transaction.commit()?;
    self::get_inner(connection, DEFAULT_LOCAL_AGENT_GROUP_ID)
}

pub(super) fn reserved_group_conversation_id(
    connection: &Connection,
) -> StoreResult<Option<String>> {
    for query in [
        "SELECT conversation_id FROM migration_provenance
         WHERE source_kind='group' AND source_identity=?1",
        "SELECT conversation_id FROM source_links
         WHERE source_kind='group' AND native_identity=?1",
        "SELECT id FROM conversations WHERE id=?1",
    ] {
        let found: Option<String> = connection
            .query_row(query, params![DEFAULT_LOCAL_AGENT_GROUP_ID], |row| {
                row.get(0)
            })
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

pub(super) fn rename_reserved_group(connection: &Connection) -> StoreResult<()> {
    let Some(conversation_id) = reserved_group_conversation_id(connection)? else {
        return Ok(());
    };
    connection.execute(
        "UPDATE conversations SET title=?2, revision=revision+1
         WHERE id=?1 AND lower(trim(title)) IN ('', 'lico', 'lico-group-default', 'local')",
        params![conversation_id, DEFAULT_LOCAL_AGENT_GROUP_TITLE],
    )?;
    Ok(())
}

/// Deterministic reserved-default-group normalization. Resolves at most one
/// conversation by the historical identity order (migration provenance, then
/// group source link, then the direct default-group id), removes only strictly
/// classified automatic joined/left membership-changed events, retains exactly
/// one active durable membership per historically known Agent principal, and
/// resequences the surviving events contiguously in their original order.
/// A missing reserved group is a successful no-op and never creates anything.
pub(super) fn normalize_reserved_group(connection: &Connection) -> StoreResult<()> {
    let Some(conversation_id) = reserved_group_conversation_id(connection)? else {
        return Ok(());
    };

    let mut membership_events: Vec<(String, String)> = Vec::new();
    {
        let mut statement = connection.prepare(
            "SELECT e.id, p.content FROM events e
             JOIN event_parts p ON p.event_id=e.id AND p.ordinal=0 AND p.kind='metadata'
             WHERE e.conversation_id=?1
               AND e.kind='membership-changed'
               AND e.finalized=1
               AND e.author_membership_id IS NULL
               AND e.causation_id IS NULL
               AND e.correlation_id IS NULL
               AND (SELECT COUNT(*) FROM event_parts ep WHERE ep.event_id=e.id)=1",
        )?;
        let rows = statement.query_map(params![conversation_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            membership_events.push(row?);
        }
    }

    let mut historically_known: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    let mut automatic: Vec<String> = Vec::new();
    for (event_id, content) in &membership_events {
        if let Some((membership_id, principal_id)) = automatic_membership_churn(content) {
            let matches_agent_membership: Option<i64> = connection
                .query_row(
                    "SELECT 1 FROM memberships m
                     JOIN principals p ON p.id=m.principal_id
                     WHERE m.id=?1 AND m.conversation_id=?2
                       AND m.principal_id=?3 AND p.kind='agent'",
                    params![membership_id, conversation_id, principal_id],
                    |row| row.get(0),
                )
                .optional()?;
            if matches_agent_membership.is_some() {
                automatic.push(event_id.clone());
            }
        }
    }
    {
        let mut statement = connection.prepare(
            "SELECT p.id FROM principals p
             JOIN memberships m ON m.principal_id=p.id
             WHERE m.conversation_id=?1 AND p.kind='agent'",
        )?;
        let rows = statement.query_map(params![conversation_id], |row| row.get::<_, String>(0))?;
        for principal in rows {
            historically_known.insert(principal?);
        }
    }

    if !automatic.is_empty() {
        let placeholders = std::iter::repeat_n("?", automatic.len())
            .collect::<Vec<_>>()
            .join(",");
        connection.execute(
            &format!("DELETE FROM event_search WHERE event_id IN ({placeholders})"),
            rusqlite::params_from_iter(automatic.iter()),
        )?;
        connection.execute(
            &format!("DELETE FROM events WHERE id IN ({placeholders})"),
            rusqlite::params_from_iter(automatic.iter()),
        )?;
    }

    for principal_id in historically_known {
        let active: Option<String> = connection
            .query_row(
                "SELECT id FROM memberships
                 WHERE conversation_id=?1 AND principal_id=?2 AND status='active'",
                params![conversation_id, principal_id],
                |row| row.get(0),
            )
            .optional()?;
        if active.is_some() {
            continue;
        }
        let left: Option<String> = connection
            .query_row(
                "SELECT id FROM memberships
                 WHERE conversation_id=?1 AND principal_id=?2 AND status='left'
                 ORDER BY joined_at DESC, id DESC LIMIT 1",
                params![conversation_id, principal_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(membership_id) = left {
            let active = lifecycle::reactivate_membership();
            connection.execute(
                "UPDATE memberships SET status=?3, left_at=NULL
                 WHERE id=?1 AND conversation_id=?2 AND status=?4",
                params![
                    membership_id,
                    conversation_id,
                    active.as_str(),
                    super::super::MembershipStatus::Left.as_str()
                ],
            )?;
            continue;
        }
    }

    converge_duplicate_memberships(connection, Some(&conversation_id))?;

    let mut sequence = 0i64;
    let mut statement = connection
        .prepare("SELECT id FROM events WHERE conversation_id=?1 ORDER BY sequence ASC, id ASC")?;
    let rows = statement.query_map(params![conversation_id], |row| row.get::<_, String>(0))?;
    let event_ids: Vec<String> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    for event_id in event_ids {
        sequence += 1;
        connection.execute(
            "UPDATE events SET sequence=?2 WHERE id=?1 AND conversation_id=?3",
            params![event_id, sequence, conversation_id],
        )?;
    }
    Ok(())
}

/// Parse the exact retired metadata envelope. Event-level system/finalization
/// predicates and the same-group Agent Membership match are checked by the
/// caller; any missing or additional field is preserved.
pub(super) fn automatic_membership_churn(content: &str) -> Option<(String, String)> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return None;
    };
    let object = value.as_object()?;
    if object.len() != 3 {
        return None;
    }
    let membership_id = object
        .get("membershipId")
        .and_then(serde_json::Value::as_str)?;
    let principal_id = object
        .get("principalId")
        .and_then(serde_json::Value::as_str)?;
    let change = object.get("change").and_then(serde_json::Value::as_str)?;
    if membership_id.is_empty()
        || principal_id.is_empty()
        || (change != "joined" && change != "left")
    {
        return None;
    }
    Some((membership_id.to_owned(), principal_id.to_owned()))
}

pub(super) fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> StoreResult<()> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !existing.iter().any(|name| name == column) {
        connection.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
        ))?;
    }
    Ok(())
}

pub(super) fn list_inner(
    connection: &impl CountedSqlite,
    include_archived: bool,
) -> StoreResult<Vec<ConversationSummary>> {
    let has_prism_sessions = table_exists(connection, "prism_room_sessions")?;
    let prism_expr = if has_prism_sessions {
        "(SELECT prs.prism_session_id FROM prism_room_sessions prs WHERE prs.conversation_id=c.id)"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT c.id, c.title, c.archived, c.pinned, c.is_group, c.revision, c.updated_at,
         (SELECT COUNT(*) FROM memberships m WHERE m.conversation_id=c.id AND m.status='active'),
         (SELECT COUNT(*) FROM events e WHERE e.conversation_id=c.id),
         (SELECT group_concat(p.agent_id, char(31) ORDER BY m.joined_at ASC, m.rowid ASC)
           FROM memberships m
           JOIN principals p ON p.id=m.principal_id
           WHERE m.conversation_id=c.id AND m.status='active' AND p.kind='agent'
             AND p.agent_id IS NOT NULL),
         (SELECT EXISTS(SELECT 1 FROM memberships lm
           JOIN principals lp ON lp.id=lm.principal_id
           WHERE lm.conversation_id=c.id AND lm.status='active'
             AND lp.kind='human' AND lm.access='owner')),
         {prism_expr}
         FROM conversations c WHERE (?1=1 OR c.archived=0)
         ORDER BY c.pinned DESC, c.updated_at DESC, c.id DESC"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(params![include_archived as i64], summary_from_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}
