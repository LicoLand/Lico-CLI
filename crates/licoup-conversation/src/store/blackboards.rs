use super::*;
use licoup_application::room::MAX_BLACKBOARD_BYTES;

pub(super) const TABLE: &str = "CREATE TABLE IF NOT EXISTS room_blackboards (
    conversation_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
    content TEXT NOT NULL DEFAULT '',
    revision INTEGER NOT NULL DEFAULT 0,
    updated_by_membership_id TEXT REFERENCES memberships(id),
    updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS room_blackboard_sections (
    conversation_id TEXT NOT NULL REFERENCES room_blackboards(conversation_id)
        ON DELETE CASCADE ON UPDATE CASCADE,
    section_key TEXT NOT NULL,
    content TEXT,
    revision INTEGER NOT NULL CHECK(revision>0),
    PRIMARY KEY(conversation_id,section_key)
);";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomBlackboard {
    pub conversation_id: String,
    pub content: String,
    pub revision: u64,
    pub updated_by_membership_id: Option<String>,
    pub updated_at_unix_ms: Option<i64>,
    #[serde(default)]
    pub sections: Vec<RoomSection>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomSection {
    pub key: String,
    // Tombstones carry an explicit null, never a missing field.
    #[serde(deserialize_with = "Option::deserialize")]
    pub content: Option<String>,
    pub revision: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SectionPatch {
    pub conversation_id: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default)]
    pub remove: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_section_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    // These claims must come from the authenticated host, not tool arguments.
    #[serde(skip)]
    pub author_membership_id: Option<String>,
    #[serde(skip)]
    pub delegated_run_id: Option<String>,
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn validate_content(content: &str) -> StoreResult<()> {
    if content.len() > MAX_BLACKBOARD_BYTES {
        return Err(anyhow!("blackboard_too_large"));
    }
    if content.contains('\0') {
        return Err(anyhow!("invalid_request"));
    }
    Ok(())
}

impl RoomBlackboard {
    pub fn rendered_content(&self) -> StoreResult<String> {
        validate_content(&self.content)?;
        let mut body = self.content.clone();
        for section in &self.sections {
            let Some(content) = &section.content else {
                continue;
            };
            validate_content(content)?;
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str("[Section: ");
            body.push_str(&section.key);
            body.push_str("]\n");
            if body.len() + content.len() > MAX_BLACKBOARD_BYTES {
                return Err(anyhow!("blackboard_too_large"));
            }
            body.push_str(content);
        }
        Ok(body)
    }

    pub fn format_blackboard_context(&self) -> StoreResult<Option<String>> {
        let body = self.rendered_content()?;
        Ok((!body.trim().is_empty()).then(|| {
            format!(
                "[Room Shared Blackboard — revision {}]\n{body}\n[End Room Shared Blackboard]",
                self.revision
            )
        }))
    }
}

pub(super) fn read(connection: &impl CountedSqlite, id: &str) -> StoreResult<RoomBlackboard> {
    let mut board = connection.query_row(
        "SELECT c.id, COALESCE(b.content,''), COALESCE(b.revision,0), b.updated_by_membership_id, b.updated_at
         FROM conversations c LEFT JOIN room_blackboards b ON b.conversation_id=c.id WHERE c.id=?1",
        [id],
        |row| Ok(RoomBlackboard {
            conversation_id: row.get(0)?,
            content: row.get(1)?,
            revision: row.get(2)?,
            updated_by_membership_id: row.get(3)?,
            updated_at_unix_ms: row.get(4)?,
            sections: Vec::new(),
        }),
    ).optional()?.ok_or_else(|| anyhow!("conversation_not_found"))?;
    if board.revision > 0 && table_exists(connection, "room_blackboard_sections")? {
        let mut statement = connection.prepare(
            "SELECT section_key, content, revision FROM room_blackboard_sections
             WHERE conversation_id=?1 ORDER BY section_key",
        )?;
        board.sections = statement
            .query_map([id], |row| {
                Ok(RoomSection {
                    key: row.get(0)?,
                    content: row.get(1)?,
                    revision: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(board)
}

pub(super) fn parse_import(
    conversation: &Conversation,
    value: Value,
) -> StoreResult<RoomBlackboard> {
    let invalid = || anyhow!("conversation_import_payload_invalid");
    let mut board: RoomBlackboard = serde_json::from_value(value).map_err(|_| invalid())?;
    if board.conversation_id != conversation.id
        || board.revision == 0
        || board.revision > i64::MAX as u64
        || board.updated_at_unix_ms.is_none()
        || board.updated_by_membership_id.as_ref().is_some_and(|id| {
            !conversation
                .memberships
                .iter()
                .any(|member| &member.id == id)
        })
    {
        return Err(invalid());
    }
    board.sections.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    if board
        .sections
        .iter()
        .any(|s| !valid_key(&s.key) || s.revision == 0 || s.revision > board.revision)
        || board
            .sections
            .windows(2)
            .any(|pair| pair[0].key == pair[1].key)
    {
        return Err(invalid());
    }
    board.rendered_content()?;
    Ok(board)
}

pub(super) fn restore(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    board: &RoomBlackboard,
) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO room_blackboards(conversation_id,content,revision,updated_by_membership_id,updated_at)
         VALUES (?1,?2,?3,?4,?5)",
        params![conversation_id,board.content,board.revision,board.updated_by_membership_id,board.updated_at_unix_ms])?;
    if !board.sections.is_empty() {
        let mut insert = connection.prepare(
            "INSERT INTO room_blackboard_sections(conversation_id,section_key,content,revision)
             VALUES (?1,?2,?3,?4)",
        )?;
        for section in &board.sections {
            insert.execute(params![
                conversation_id,
                section.key,
                section.content,
                section.revision
            ])?;
        }
    }
    Ok(())
}

enum Edit<'a> {
    Replace(&'a str),
    Patch(&'a SectionPatch),
}

fn authorize(
    tx: &impl CountedSqlite,
    id: &str,
    author: Option<&str>,
    edit: &Edit<'_>,
) -> StoreResult<()> {
    if let Edit::Patch(patch) = edit
        && let Some(run_id) = patch.delegated_run_id.as_deref()
    {
        let has_epoch: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('conversations') WHERE name='designation_epoch')",
            [], |row| row.get(0))?;
        let epoch = if has_epoch {
            "c.designation_epoch"
        } else {
            "c.revision"
        };
        let authorized = patch.key.strip_prefix("run:") == Some(run_id)
            && tx.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM prism_runs r
                 JOIN conversations c ON c.id=r.conversation_id AND c.archived=0
                 JOIN memberships m ON m.id=r.seat_id AND m.conversation_id=r.conversation_id
                 JOIN principals p ON p.id=m.principal_id AND p.kind='agent' AND p.agent_id=r.agent_id
                 WHERE r.id=?1 AND r.conversation_id=?2 AND m.id=?3 AND m.status='active'
                   AND r.assistant_id=COALESCE(c.assistant_membership_id,'') AND r.designation_epoch={epoch}
                   AND r.dry_run=0 AND r.lineage_digest IS NOT NULL AND r.settled_at IS NULL AND r.state='running')"),
                params![run_id, id, author], |row| row.get::<_, bool>(0))?;
        if !authorized {
            return Err(anyhow!("prism_scope_denied"));
        }
    } else if let Some(author) = author {
        let authorized: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships m
             JOIN principals p ON p.id=m.principal_id
             JOIN conversations c ON c.id=m.conversation_id
             WHERE c.id=?1 AND m.id=?2 AND m.status='active' AND
               ((m.access='owner' AND p.kind='human') OR (c.assistant_membership_id=m.id AND p.kind='agent')))",
            params![id,author], |row| row.get(0))?;
        if !authorized {
            return Err(anyhow!("blackboard_write_forbidden"));
        }
    }
    Ok(())
}

impl ConversationStore {
    pub fn room_blackboard(&self, id: &str) -> StoreResult<RoomBlackboard> {
        validate_identifier(id, "conversation_id")?;
        self.with_connection(|connection| {
            let snapshot = connection.unchecked_transaction()?;
            let board = read(&snapshot, id)?;
            snapshot.commit()?;
            Ok(board)
        })
    }

    pub fn write_room_blackboard(
        &self,
        id: &str,
        content: &str,
        expected: Option<u64>,
        author: Option<&str>,
    ) -> StoreResult<RoomBlackboard> {
        validate_content(content)?;
        self.edit_room_blackboard(id, Edit::Replace(content), expected, author)
    }

    pub fn patch_room_blackboard(&self, patch: &SectionPatch) -> StoreResult<RoomBlackboard> {
        if !valid_key(&patch.key) || patch.content.is_some() == patch.remove {
            return Err(anyhow!("invalid_request"));
        }
        if let Some(content) = &patch.content {
            validate_content(content)?;
        }
        self.edit_room_blackboard(
            &patch.conversation_id,
            Edit::Patch(patch),
            patch.expected_revision,
            patch.author_membership_id.as_deref(),
        )
    }

    fn edit_room_blackboard(
        &self,
        id: &str,
        edit: Edit<'_>,
        expected: Option<u64>,
        author: Option<&str>,
    ) -> StoreResult<RoomBlackboard> {
        validate_identifier(id, "conversation_id")?;
        self.with_connection(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            authorize(&tx, id, author, &edit)?;
            let current: i64 = tx.query_row(
                "SELECT COALESCE(b.revision,0) FROM conversations c
                 LEFT JOIN room_blackboards b ON b.conversation_id=c.id WHERE c.id=?1",
                [id], |row| row.get(0),
            ).optional()?.ok_or_else(|| anyhow!("conversation_not_found"))?;
            if expected.is_some_and(|rev| rev != current as u64) {
                return Err(anyhow!("blackboard_revision_conflict"));
            }
            let revision = current.checked_add(1).ok_or_else(|| anyhow!("blackboard_revision_conflict"))?;
            let base = match edit {
                Edit::Replace(content) => Some(content),
                Edit::Patch(patch) => {
                    if let Some(expected) = patch.expected_section_revision {
                        let actual: u64 = tx.query_row(
                            "SELECT revision FROM room_blackboard_sections
                             WHERE conversation_id=?1 AND section_key=?2",
                            params![id, patch.key], |row| row.get(0),
                        ).optional()?.unwrap_or(0);
                        if expected != actual {
                            return Err(anyhow!("blackboard_section_conflict"));
                        }
                    }
                    None
                }
            };
            let now = now_ms();
            tx.execute(
                "INSERT INTO room_blackboards(conversation_id,content,revision,updated_by_membership_id,updated_at)
                 VALUES(?1,COALESCE(?2,''),?3,?4,?5) ON CONFLICT(conversation_id) DO UPDATE SET
                 content=COALESCE(?2,room_blackboards.content),revision=excluded.revision,
                 updated_by_membership_id=excluded.updated_by_membership_id,updated_at=excluded.updated_at",
                params![id,base,revision,author,now])?;
            match edit {
                Edit::Replace(_) => tx.execute(
                    "UPDATE room_blackboard_sections SET content=NULL,revision=?2
                     WHERE conversation_id=?1 AND content IS NOT NULL",
                    params![id,revision])?,
                Edit::Patch(patch) => tx.execute(
                    "INSERT INTO room_blackboard_sections(conversation_id,section_key,content,revision)
                     VALUES(?1,?2,?3,?4) ON CONFLICT(conversation_id,section_key) DO UPDATE SET
                     content=excluded.content,revision=excluded.revision",
                    params![id,patch.key,patch.content,revision])?,
            };
            let board = read(&tx, id)?;
            board.rendered_content()?;
            bump_revision(&tx, id, now)?;
            tx.commit()?;
            Ok(board)
        })
    }
}

#[cfg(test)]
#[path = "tests_blackboards.rs"]
mod tests;
