use super::*;

pub(super) const TABLE: &str = "CREATE TABLE IF NOT EXISTS room_blackboards (
    conversation_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
    content TEXT NOT NULL DEFAULT '',
    revision INTEGER NOT NULL DEFAULT 0,
    updated_by_membership_id TEXT REFERENCES memberships(id),
    updated_at INTEGER NOT NULL DEFAULT 0
);";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomBlackboard {
    pub conversation_id: String,
    pub content: String,
    pub revision: u64,
    pub updated_by_membership_id: Option<String>,
    pub updated_at_unix_ms: Option<i64>,
}

fn validate_content(content: &str) -> StoreResult<()> {
    if content.len() > 32768 {
        return Err(anyhow!("blackboard_too_large"));
    }
    if content.contains('\0') {
        return Err(anyhow!("invalid_request"));
    }
    Ok(())
}

pub(super) fn read(connection: &impl CountedSqlite, id: &str) -> StoreResult<RoomBlackboard> {
    connection.query_row(
        "SELECT c.id,COALESCE(b.content,''),COALESCE(b.revision,0),b.updated_by_membership_id,b.updated_at
         FROM conversations c LEFT JOIN room_blackboards b ON b.conversation_id=c.id WHERE c.id=?1",
        [id],|row|Ok(RoomBlackboard {conversation_id:row.get(0)?,content:row.get(1)?,revision:row.get(2)?,
            updated_by_membership_id:row.get(3)?,updated_at_unix_ms:row.get(4)?}))
        .optional()?.ok_or_else(||anyhow!("conversation_not_found"))
}

pub(super) fn restore(
    connection: &impl CountedSqlite,
    conversation_id: &str,
    board: &RoomBlackboard,
) -> StoreResult<()> {
    validate_content(&board.content)?;
    if board.conversation_id != conversation_id
        || board.revision == 0
        || board.updated_at_unix_ms.is_none()
    {
        return Err(anyhow!("conversation_import_payload_invalid"));
    }
    if let Some(author) = &board.updated_by_membership_id {
        let member: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships WHERE id=?1 AND conversation_id=?2)",
            params![author, conversation_id],
            |row| row.get(0),
        )?;
        if !member {
            return Err(anyhow!("conversation_import_payload_invalid"));
        }
    }
    connection.execute(
        "INSERT INTO room_blackboards(conversation_id,content,revision,updated_by_membership_id,updated_at)
         VALUES (?1,?2,?3,?4,?5)",
        params![conversation_id,board.content,board.revision,board.updated_by_membership_id,board.updated_at_unix_ms])?;
    Ok(())
}

impl ConversationStore {
    pub fn room_blackboard(&self, id: &str) -> StoreResult<RoomBlackboard> {
        validate_identifier(id, "conversation_id")?;
        self.with_connection(|connection| read(connection, id))
    }

    pub fn write_room_blackboard(
        &self,
        id: &str,
        content: &str,
        expected: Option<u64>,
        author: Option<&str>,
    ) -> StoreResult<RoomBlackboard> {
        validate_identifier(id, "conversation_id")?;
        validate_content(content)?;
        self.with_connection(|connection| {
            let tx=connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current=read(&tx,id)?;
            if let Some(author)=author {
                let authorized:bool=tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM memberships m
                     JOIN principals p ON p.id=m.principal_id
                     JOIN conversations c ON c.id=m.conversation_id
                     WHERE c.id=?1 AND m.id=?2 AND m.status='active' AND
                       ((m.access='owner' AND p.kind='human') OR (c.assistant_membership_id=m.id AND p.kind='agent')))",
                    params![id,author],|row|row.get(0))?;
                if !authorized {return Err(anyhow!("blackboard_write_forbidden"));}
            }
            if expected.is_some_and(|revision|revision!=current.revision){
                return Err(anyhow!("blackboard_revision_conflict"));
            }
            let now=now_ms();
            tx.execute("INSERT INTO room_blackboards(conversation_id,content,revision,updated_by_membership_id,updated_at)
                        VALUES(?1,?2,1,?3,?4) ON CONFLICT(conversation_id) DO UPDATE SET
                        content=excluded.content,revision=room_blackboards.revision+1,
                        updated_by_membership_id=excluded.updated_by_membership_id,updated_at=excluded.updated_at",
                       params![id,content,author,now])?;
            bump_revision(&tx,id,now)?;
            let board=read(&tx,id)?;
            tx.commit()?;
            Ok(board)
        })
    }
}
