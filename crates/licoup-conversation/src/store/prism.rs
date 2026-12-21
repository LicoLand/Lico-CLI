use super::*;
use anyhow::ensure;
use serde_json::json;

pub(super) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS prism_runs (
  id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
  root_id TEXT NOT NULL, parent_id TEXT, actor_id TEXT NOT NULL,
  assistant_id TEXT NOT NULL, designation_epoch INTEGER NOT NULL,
  seat_id TEXT NOT NULL REFERENCES memberships(id), agent_id TEXT NOT NULL,
  session_handle TEXT NOT NULL UNIQUE, native_session_id TEXT, native_turn_id TEXT,
  request_id TEXT, request_hash TEXT NOT NULL, posture TEXT NOT NULL,
  mode TEXT NOT NULL CHECK(mode IN ('async','await')),
  state TEXT NOT NULL CHECK(state IN ('queued','running','waiting-approval','verifying',
      'completed','failed','escalated','cancelled','interrupted')),
  remaining_calls INTEGER CHECK(remaining_calls>=0), resume_key TEXT, sandbox_id TEXT,
  notice_event_id TEXT NOT NULL, result_event_id TEXT UNIQUE, failure_code TEXT,
  private_result TEXT, context_window TEXT, contract_json TEXT, capability_json TEXT,
  hook_name TEXT, cleanup_pending INTEGER NOT NULL DEFAULT 0 CHECK(cleanup_pending IN (0,1)),
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, settled_at INTEGER,
  lineage_digest TEXT UNIQUE, dry_run INTEGER NOT NULL DEFAULT 0,
  UNIQUE(conversation_id,actor_id,request_id)
);
CREATE INDEX IF NOT EXISTS prism_room_state ON prism_runs(conversation_id,state,updated_at);
CREATE INDEX IF NOT EXISTS prism_parent ON prism_runs(parent_id);
CREATE UNIQUE INDEX IF NOT EXISTS prism_resume ON prism_runs(conversation_id,seat_id,resume_key)
  WHERE settled_at IS NULL AND resume_key IS NOT NULL;
CREATE TABLE IF NOT EXISTS prism_wakes (
  run_id TEXT PRIMARY KEY REFERENCES prism_runs(id) ON DELETE CASCADE,
  conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
  assistant_id TEXT NOT NULL, designation_epoch INTEGER NOT NULL,
  source_event_id TEXT NOT NULL UNIQUE REFERENCES events(id) ON DELETE CASCADE,
  turn_id TEXT UNIQUE REFERENCES direct_turns(id) ON DELETE SET NULL,
  status TEXT NOT NULL CHECK(status IN ('pending','assigned','delivered','obsolete','unknown')),
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS prism_wake_queue ON prism_wakes(conversation_id,assistant_id,status,created_at);
CREATE TABLE IF NOT EXISTS prism_room_sessions (
  conversation_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
  prism_session_id TEXT NOT NULL UNIQUE,
  handoff_mode TEXT,
  handoff_agent_id TEXT,
  handoff_session_id TEXT,
  handoff_source_path TEXT,
  handoff_cwd TEXT,
  handoff_seq INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrismHandoffState {
    pub prism_session_id: String,
    pub mode: Option<String>,
    pub agent_id: Option<String>,
    pub session_id: Option<String>,
    pub source_path: Option<String>,
    pub working_directory: Option<String>,
    pub seq: i64,
}

pub fn new_prism_session_id() -> String {
    format!("prism-{}", Uuid::new_v4().simple())
}

pub(super) fn read_prism_session_id_in(
    db: &impl CountedSqlite,
    room: &str,
) -> StoreResult<Option<String>> {
    if !table_exists(db, "prism_room_sessions")? {
        return Ok(None);
    }
    db.query_row(
        "SELECT prism_session_id FROM prism_room_sessions WHERE conversation_id=?1",
        [room],
        |r| r.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub(super) fn ensure_room_session_in(
    db: &impl CountedSqlite,
    room: &str,
    now: i64,
) -> StoreResult<String> {
    if !table_exists(db, "prism_room_sessions")? {
        return Ok(new_prism_session_id());
    }
    if let Some(existing) = read_prism_session_id_in(db, room)?
        && existing.starts_with("prism-")
        && existing.len() > 10
    {
        return Ok(existing);
    }
    let generated = new_prism_session_id();
    db.execute(
        "INSERT INTO prism_room_sessions(conversation_id, prism_session_id, handoff_seq, updated_at)
         VALUES(?1, ?2, 0, ?3)
         ON CONFLICT(conversation_id) DO UPDATE SET prism_session_id=excluded.prism_session_id, updated_at=excluded.updated_at",
        params![room, generated, now],
    )?;
    Ok(generated)
}

pub(super) fn rotate_room_session_in(
    db: &impl CountedSqlite,
    room: &str,
    now: i64,
) -> StoreResult<String> {
    let generated = new_prism_session_id();
    if !table_exists(db, "prism_room_sessions")? {
        return Ok(generated);
    }
    db.execute(
        "INSERT INTO prism_room_sessions(
           conversation_id, prism_session_id, handoff_mode, handoff_agent_id,
           handoff_session_id, handoff_source_path, handoff_cwd, handoff_seq, updated_at
         ) VALUES(?1, ?2, NULL, NULL, NULL, NULL, NULL, 0, ?3)
         ON CONFLICT(conversation_id) DO UPDATE SET
           prism_session_id=excluded.prism_session_id,
           handoff_mode=NULL,
           handoff_agent_id=NULL,
           handoff_session_id=NULL,
           handoff_source_path=NULL,
           handoff_cwd=NULL,
           handoff_seq=0,
           updated_at=excluded.updated_at",
        params![room, generated, now],
    )?;
    Ok(generated)
}

pub(super) fn backfill_room_sessions(db: &Connection) -> StoreResult<()> {
    if table_exists(db, "prism_room_sessions")? {
        let mut stmt = db.prepare(
            "SELECT c.id FROM conversations c
             LEFT JOIN prism_room_sessions prs ON prs.conversation_id=c.id
             WHERE c.is_group=1 AND (prs.prism_session_id IS NULL OR prs.prism_session_id NOT GLOB 'prism-*')",
        )?;
        let missing: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let now = now_ms();
        for room in missing {
            let _ = ensure_room_session_in(db, &room, now)?;
        }
    }
    if table_exists(db, "prism_wakes")? && table_exists(db, "prism_runs")? {
        db.execute(
            "UPDATE prism_wakes SET status='obsolete'
             WHERE status='pending' AND EXISTS (
               SELECT 1 FROM prism_runs r
               WHERE r.id=prism_wakes.run_id
                 AND COALESCE(CASE WHEN json_valid(r.contract_json) THEN json_extract(r.contract_json,'$.notifyAssistant') END, 1) = 0
             )",
            [],
        )?;
    }
    Ok(())
}

pub(super) fn inherit_prism_assistant_profile_in(
    db: &impl CountedSqlite,
    conversation_id: &str,
    membership_id: &str,
    now: i64,
) -> StoreResult<()> {
    let Some(agent_id): Option<String> = db
        .query_row(
            "SELECT p.agent_id FROM memberships m
             JOIN principals p ON p.id=m.principal_id
             WHERE m.id=?1 AND m.conversation_id=?2 AND p.kind='agent'",
            params![membership_id, conversation_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
    else {
        return Ok(());
    };
    let current: Option<(Option<String>, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT preferred_model, preferred_reasoning_effort, preferred_permission_mode
             FROM membership_profiles WHERE membership_id=?1",
            [membership_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((cur_model, cur_effort, cur_perm)) = current else {
        return Ok(());
    };
    if cur_model.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return Ok(());
    }
    // 1. Check most recent explicit membership_profile for the same agent in any group/Prism room, then any conversation.
    let mut inherited: Option<(Option<String>, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT mp.preferred_model, mp.preferred_reasoning_effort, mp.preferred_permission_mode
             FROM membership_profiles mp
             JOIN memberships m ON m.id=mp.membership_id
             JOIN principals p ON p.id=m.principal_id
             JOIN conversations c ON c.id=m.conversation_id
             WHERE p.agent_id=?1 AND mp.membership_id<>?2
               AND mp.preferred_model IS NOT NULL AND trim(mp.preferred_model)<>''
             ORDER BY c.is_group DESC, (mp.responsibility='assistant') DESC, mp.updated_at DESC
             LIMIT 1",
            params![agent_id, membership_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    // 2. Fallback to most recent conversation_dispatches request_payload for this agent.
    if inherited.is_none()
        && let Some(raw_req) = db
            .query_row(
                "SELECT cd.request_payload
                 FROM conversation_dispatches cd
                 JOIN memberships m ON m.id=cd.membership_id
                 JOIN principals p ON p.id=m.principal_id
                 WHERE p.agent_id=?1 AND cd.request_payload IS NOT NULL AND json_valid(cd.request_payload)
                   AND COALESCE(trim(json_extract(cd.request_payload,'$.model')),'')<>''
                 ORDER BY cd.updated_at DESC LIMIT 1",
                [&agent_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        && let Ok(val) = serde_json::from_str::<Value>(&raw_req)
    {
        let m = val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let e = val
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let p = val
            .get("permissionMode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if m.is_some() {
            inherited = Some((m, e, p));
        }
    }
    // 3. Fallback to most recent prism_runs contract_json for this agent.
    if inherited.is_none()
        && table_exists(db, "prism_runs")?
        && let Some(raw_contract) = db
            .query_row(
                "SELECT contract_json FROM prism_runs
                 WHERE agent_id=?1 AND contract_json IS NOT NULL AND json_valid(contract_json)
                   AND COALESCE(trim(json_extract(contract_json,'$.model')),'')<>''
                 ORDER BY updated_at DESC LIMIT 1",
                [&agent_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        && let Ok(val) = serde_json::from_str::<Value>(&raw_contract)
    {
        let m = val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let e = val
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if m.is_some() {
            inherited = Some((m, e, None));
        }
    }
    if let Some((inh_model, inh_effort, inh_perm)) = inherited {
        let next_effort = cur_effort
            .filter(|s| !s.trim().is_empty())
            .or(inh_effort);
        let next_perm = cur_perm
            .filter(|s| !s.trim().is_empty())
            .or(inh_perm);
        db.execute(
            "UPDATE membership_profiles
             SET preferred_model=?2,
                 preferred_reasoning_effort=COALESCE(?3, preferred_reasoning_effort),
                 preferred_permission_mode=COALESCE(?4, preferred_permission_mode),
                 revision=revision+1,
                 updated_at=?5
             WHERE membership_id=?1",
            params![membership_id, inh_model, next_effort, next_perm, now],
        )?;
    }
    Ok(())
}

pub(super) fn refuse_active(db: &impl CountedSqlite, room: &str) -> StoreResult<()> {
    if table_exists(db, "prism_runs")? {
        let busy:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM prism_runs WHERE conversation_id=?1 AND (settled_at IS NULL OR cleanup_pending=1)) OR EXISTS(SELECT 1 FROM prism_wakes WHERE conversation_id=?1 AND status IN ('pending','assigned'))",[room],|r|r.get(0))?;
        ensure!(!busy, "conversation_clear_blocked");
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrismReceipt {
    pub run_id: String,
    pub seat_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrismBinding {
    pub session: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Clone, Default)]
pub enum PrismActor {
    #[default]
    Owner,
    Member {
        membership: String,
        provider: String,
        lineage_digest: Option<String>,
    },
}

pub struct PrismAdmission<'a> {
    pub room: &'a str,
    pub actor: &'a PrismActor,
    pub principal: Principal,
    pub request_id: Option<&'a str>,
    pub request_hash: &'a str,
    pub mode: &'a str,
    pub dry_run: bool,
    pub posture: &'a str,
    pub sandbox: Option<&'a str>,
    pub source_ids: &'a [String],
    pub budget: u32,
    pub reserve_binding: bool,
    pub lineage_digest: &'a str,
    pub notice: Value,
    pub invitation: Option<String>,
    pub contract: Value,
    pub capabilities: Value,
}

#[derive(Clone)]
pub struct PrismStart {
    pub receipt: PrismReceipt,
    pub prior: PrismBinding,
    pub reused: bool,
    pub assistant_id: String,
    pub designation_epoch: i64,
}

pub struct PrismTerminal<'a> {
    pub run_id: &'a str,
    pub state: &'a str,
    pub failure_code: Option<&'a str>,
    pub parts: &'a [NewEventPart],
    pub private_result: Option<&'a str>,
    pub session: Option<&'a str>,
    pub turn: Option<&'a str>,
    pub context_window: Option<&'a str>,
    pub rotate: Option<(&'a PrismBinding, Option<&'a str>)>,
}

pub struct PrismRun {
    pub agent_id: String,
    pub receipt: PrismReceipt,
    pub status: Value,
    pub can_read_private: bool,
    pub actor_id: String,
    pub parent_id: Option<String>,
    pub native_session: Option<String>,
    pub native_turn: Option<String>,
    pub context_window: Option<String>,
}

struct Authority {
    id: String,
    assistant: String,
    epoch: i64,
    parent: Option<String>,
}

fn binding(tx: &Connection, room: &str, seat: &str) -> StoreResult<PrismBinding> {
    Ok(tx.query_row("SELECT runtime_session_id,working_directory FROM runtime_bindings WHERE conversation_id=?1 AND membership_id=?2 AND lane='conversation'",params![room,seat],|r|Ok(PrismBinding{session:r.get(0)?,cwd:r.get(1)?})).optional()?.unwrap_or_default())
}

fn authority(tx: &Connection, room: &str, actor: &PrismActor) -> StoreResult<Authority> {
    let sql = "SELECT assistant_membership_id,designation_epoch FROM conversations WHERE id=?1 AND archived=0";
    let (assistant, epoch): (Option<String>, i64) = tx
        .query_row(sql, [room], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or_else(|| anyhow!("prism_scope_denied"))?;
    let assistant = assistant.unwrap_or_default();
    if !assistant.is_empty() {
        let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM memberships m JOIN principals p ON m.principal_id=p.id WHERE m.id=?1 AND m.conversation_id=?2 AND m.status='active' AND p.kind='agent')",params![assistant,room],|r|r.get(0))?;
        ensure!(active, "prism_scope_denied");
    }
    let mut parent = None;
    let id=match actor{
        PrismActor::Owner=>tx.query_row("SELECT m.id FROM memberships m JOIN principals p ON p.id=m.principal_id WHERE m.conversation_id=?1 AND m.status='active' AND m.access='owner' AND p.kind='human' ORDER BY p.id='human:local' DESC, m.joined_at,m.id LIMIT 1",[room],|r|r.get(0)).optional()?.ok_or_else(||anyhow!("prism_scope_denied"))?,
        PrismActor::Member{membership,provider,lineage_digest}=>{
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM memberships m JOIN principals p ON p.id=m.principal_id WHERE m.conversation_id=?1 AND m.id=?2 AND m.status='active' AND p.kind='agent' AND p.agent_id=?3)",params![room,membership,provider],|r|r.get(0))?;
            ensure!(valid,"prism_scope_denied");
            if let Some(digest)=lineage_digest{
                parent=tx.query_row("SELECT id FROM prism_runs WHERE conversation_id=?1 AND seat_id=?2 AND agent_id=?3 AND lineage_digest=?4 AND assistant_id=?5 AND designation_epoch=?6 AND state='running' AND settled_at IS NULL",params![room,membership,provider,digest,assistant,epoch],|r|r.get(0)).optional()?;
                ensure!(parent.is_some(),"prism_scope_denied");
            }else{
                ensure!(*membership==assistant,"prism_scope_denied");
            }
            membership.clone()
        }
    };
    Ok(Authority {
        id,
        assistant,
        epoch,
        parent,
    })
}

fn charge_root(
    tx: &Connection,
    room: &str,
    parent: &str,
    agent: &str,
    seat: &str,
) -> StoreResult<String> {
    let mut visited = BTreeSet::new();
    let mut cursor = parent.to_owned();
    let mut root = None;
    loop {
        ensure!(visited.insert(cursor.clone()), "prism_lineage_cycle");
        let (ancestor,next,cycle):(String,Option<String>,bool)=tx.query_row(
            "SELECT root_id,parent_id,seat_id=?3 OR agent_id=?4 COLLATE NOCASE FROM prism_runs WHERE conversation_id=?1 AND id=?2",
            params![room,cursor,seat,agent],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?.ok_or_else(||anyhow!("prism_scope_denied"))?;
        ensure!(!cycle, "prism_lineage_cycle");
        ensure!(
            root.get_or_insert(ancestor.clone()) == &ancestor,
            "prism_scope_denied"
        );
        let Some(next) = next else {
            ensure!(ancestor == cursor, "prism_scope_denied");
            break;
        };
        cursor = next;
    }
    ensure!(tx.execute("UPDATE prism_runs SET remaining_calls=remaining_calls-1 WHERE id=?1 AND conversation_id=?2 AND remaining_calls>0",params![cursor,room])?==1,"prism_budget_exhausted");
    Ok(cursor)
}

fn existing(
    tx: &Connection,
    room: &str,
    auth: &Authority,
    key: &str,
    hash: &str,
) -> StoreResult<Option<PrismStart>> {
    let found=tx.query_row("SELECT id,seat_id,session_handle,request_hash,parent_id FROM prism_runs WHERE conversation_id=?1 AND actor_id=?2 AND request_id=?3",params![room,auth.id,key],|r|Ok((PrismReceipt{run_id:r.get(0)?,seat_id:r.get(1)?,session_id:r.get(2)?},r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?))).optional()?;
    let Some((receipt, stored, parent)) = found else {
        return Ok(None);
    };
    ensure!(
        stored == hash && parent == auth.parent,
        "prism_request_conflict"
    );
    Ok(Some(PrismStart {
        receipt,
        prior: PrismBinding::default(),
        reused: true,
        assistant_id: auth.assistant.clone(),
        designation_epoch: auth.epoch,
    }))
}

impl ConversationStore {
    pub fn resolve_conversation_id(&self, id: &str) -> StoreResult<String> {
        let trimmed = id.trim();
        if !trimmed.starts_with("prism-") {
            return Ok(trimmed.to_owned());
        }
        self.with_connection(|db| {
            let direct: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=?1)",
                [trimmed],
                |r| r.get(0),
            )?;
            if direct || !table_exists(db, "prism_room_sessions")? {
                return Ok(trimmed.to_owned());
            }
            let mapped: Option<String> = db
                .query_row(
                    "SELECT conversation_id FROM prism_room_sessions WHERE prism_session_id=?1",
                    [trimmed],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(mapped.unwrap_or_else(|| trimmed.to_owned()))
        })
    }

    pub fn prism_handoff_state(&self, room: &str) -> StoreResult<Option<PrismHandoffState>> {
        self.with_connection(|db| {
            if !table_exists(db, "prism_room_sessions")? {
                return Ok(None);
            }
            db.query_row(
                "SELECT prism_session_id, handoff_mode, handoff_agent_id, handoff_session_id,
                        handoff_source_path, handoff_cwd, handoff_seq
                 FROM prism_room_sessions WHERE conversation_id=?1",
                [room],
                |r| {
                    Ok(PrismHandoffState {
                        prism_session_id: r.get(0)?,
                        mode: r.get(1)?,
                        agent_id: r.get(2)?,
                        session_id: r.get(3)?,
                        source_path: r.get(4)?,
                        working_directory: r.get(5)?,
                        seq: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_prism_external_caller(
        &self,
        room: &str,
        caller_agent: Option<(&str, &str)>,
        caller_session_id: Option<&str>,
        source_path: Option<&str>,
        working_directory: Option<&str>,
        probed_model: Option<&str>,
        probed_effort: Option<&str>,
        probed_permission: Option<&str>,
        resumable: bool,
    ) -> StoreResult<Value> {
        let now = now_ms();
        self.with_connection(|db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_conversation(&tx, room)?;
            let prism_id = ensure_room_session_in(&tx, room, now)?;
            let latest_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE conversation_id=?1",
                [room],
                |r| r.get(0),
            )?;
            let current_assistant: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT c.assistant_membership_id, p.agent_id
                     FROM conversations c
                     LEFT JOIN memberships m ON m.id=c.assistant_membership_id AND m.status='active'
                     LEFT JOIN principals p ON p.id=m.principal_id
                     WHERE c.id=?1",
                    [room],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                            r.get::<_, Option<String>>(1)?,
                        ))
                    },
                )
                .optional()?
                .filter(|(mid, _)| !mid.is_empty());

            if resumable
                && let (Some((agent_id, display_name)), Some(session_id)) = (
                    caller_agent,
                    caller_session_id.map(str::trim).filter(|s| !s.is_empty()),
                )
            {
                let principal = Principal {
                    id: format!("agent:{agent_id}"),
                    kind: PrincipalKind::Agent,
                    display_name: display_name.to_owned(),
                    agent_id: Some(agent_id.to_owned()),
                    created_at_unix_ms: now,
                };
                let seat = Self::admit_specialist_in(
                    &tx,
                    room,
                    None,
                    &principal,
                    &ProfileIntentUpdate::default(),
                    working_directory,
                )?;
                ensure_membership_profile_default(&tx, &seat, now)?;
                let adopt_as_assistant = match &current_assistant {
                    None => true,
                    Some((_, Some(cur_agent))) if cur_agent.eq_ignore_ascii_case(agent_id) => true,
                    Some(_) => true,
                };
                if adopt_as_assistant {
                    if let Some((prev_id, _)) = &current_assistant
                        && prev_id != &seat
                    {
                        set_profile_responsibility(&tx, prev_id, ProfileResponsibility::Member, now)?;
                    }
                    set_profile_responsibility(&tx, &seat, ProfileResponsibility::Assistant, now)?;
                    tx.execute(
                        "UPDATE conversations SET assistant_membership_id=?2, revision=revision+1, updated_at=?3 WHERE id=?1",
                        params![room, seat, now],
                    )?;
                }
                if probed_model.is_some() || probed_effort.is_some() || probed_permission.is_some() {
                    tx.execute(
                        "UPDATE membership_profiles
                         SET preferred_model=COALESCE(?2, preferred_model),
                             preferred_reasoning_effort=COALESCE(?3, preferred_reasoning_effort),
                             preferred_permission_mode=COALESCE(?4, preferred_permission_mode),
                             revision=revision+1,
                             updated_at=?5
                         WHERE membership_id=?1",
                        params![seat, probed_model, probed_effort, probed_permission, now],
                    )?;
                }
                inherit_prism_assistant_profile_in(&tx, room, &seat, now)?;
                native_sessions::record_native_session(&tx, room, &seat, session_id)?;
                tx.execute(
                    "INSERT INTO runtime_bindings(
                       id, conversation_id, membership_id, lane, availability, safe_reason,
                       runtime_session_id, runtime_conversation_path, working_directory
                     ) VALUES (?1, ?2, ?3, 'conversation', 'available', NULL, ?4, ?5, ?6)
                     ON CONFLICT(conversation_id, membership_id, lane) DO UPDATE SET
                       availability='available', safe_reason=NULL,
                       runtime_session_id=excluded.runtime_session_id,
                       runtime_conversation_path=COALESCE(excluded.runtime_conversation_path, runtime_bindings.runtime_conversation_path),
                       working_directory=COALESCE(excluded.working_directory, runtime_bindings.working_directory)",
                    params![new_id("runtime"), room, seat, session_id, source_path, working_directory],
                )?;
                tx.execute(
                    "UPDATE prism_room_sessions
                     SET handoff_mode='bound',
                         handoff_agent_id=?2,
                         handoff_session_id=?3,
                         handoff_source_path=?4,
                         handoff_cwd=?5,
                         handoff_seq=?6,
                         updated_at=?7
                     WHERE conversation_id=?1",
                    params![room, agent_id, session_id, source_path, working_directory, latest_seq, now],
                )?;
                tx.commit()?;
                return Ok(json!({
                    "prismSessionId": prism_id,
                    "mode": "bound",
                    "agentId": agent_id,
                    "membershipId": seat,
                }));
            }

            // Anonymous caller or unresumable external caller: allow the operation,
            // retire any stale Assistant native session binding so the next GUI turn
            // opens a clean fresh conversation carrying prior room context forward.
            if let Some((assistant_seat, _)) = &current_assistant {
                tx.execute(
                    "DELETE FROM runtime_bindings WHERE conversation_id=?1 AND membership_id=?2 AND lane='conversation'",
                    params![room, assistant_seat],
                )?;
                inherit_prism_assistant_profile_in(&tx, room, assistant_seat, now)?;
            }
            let current_mode: Option<(Option<String>, i64)> = tx
                .query_row(
                    "SELECT handoff_mode, handoff_seq FROM prism_room_sessions WHERE conversation_id=?1",
                    [room],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let watermark = match current_mode {
                Some((Some(ref m), seq)) if m == "anonymous" => seq,
                _ => latest_seq,
            };
            tx.execute(
                "UPDATE prism_room_sessions
                 SET handoff_mode='anonymous',
                     handoff_agent_id=?2,
                     handoff_session_id=NULL,
                     handoff_source_path=NULL,
                     handoff_cwd=NULL,
                     handoff_seq=?3,
                     updated_at=?4
                 WHERE conversation_id=?1",
                params![
                    room,
                    caller_agent.map(|(id, _)| id),
                    watermark,
                    now,
                ],
            )?;
            tx.commit()?;
            Ok(json!({
                "prismSessionId": prism_id,
                "mode": "anonymous",
            }))
        })
    }

    pub fn clear_prism_assistant_binding(&self, room: &str, membership_id: &str) -> StoreResult<()> {
        let now = now_ms();
        self.with_connection(|db| {
            db.execute(
                "DELETE FROM runtime_bindings WHERE conversation_id=?1 AND membership_id=?2 AND lane='conversation'",
                params![room, membership_id],
            )?;
            if table_exists(db, "prism_room_sessions")? {
                db.execute(
                    "UPDATE prism_room_sessions
                     SET handoff_mode='anonymous', handoff_session_id=NULL, updated_at=?2
                     WHERE conversation_id=?1",
                    params![room, now],
                )?;
            }
            Ok(())
        })
    }

    pub fn mark_prism_handoff_bridged(&self, room: &str) -> StoreResult<()> {
        let now = now_ms();
        self.with_connection(|db| {
            if !table_exists(db, "prism_room_sessions")? {
                return Ok(());
            }
            let latest_seq: i64 = db.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE conversation_id=?1",
                [room],
                |r| r.get(0),
            )?;
            db.execute(
                "UPDATE prism_room_sessions
                 SET handoff_mode=CASE WHEN handoff_mode='anonymous' THEN NULL ELSE handoff_mode END,
                     handoff_seq=?2,
                     updated_at=?3
                 WHERE conversation_id=?1",
                params![room, latest_seq, now],
            )?;
            Ok(())
        })
    }

    pub fn ensure_prism_assistant_inherited(&self, room: &str) -> StoreResult<()> {
        let now = now_ms();
        self.with_connection(|db| {
            let assistant: Option<String> = db
                .query_row(
                    "SELECT assistant_membership_id FROM conversations WHERE id=?1 AND is_group=1",
                    [room],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if let Some(seat) = assistant {
                ensure_membership_profile_default(db, &seat, now)?;
                inherit_prism_assistant_profile_in(db, room, &seat, now)?;
            }
            Ok(())
        })
    }

    pub fn prism_actor_scope(
        &self,
        room: &str,
        actor: &PrismActor,
    ) -> StoreResult<(String, Option<String>)> {
        self.with_connection(|db| {
            let auth = authority(db, room, actor)?;
            Ok((auth.id, auth.parent))
        })
    }

    pub fn prism_request(
        &self,
        room: &str,
        actor: &PrismActor,
        key: &str,
        hash: &str,
    ) -> StoreResult<Option<PrismStart>> {
        self.with_connection(|db| existing(db, room, &authority(db, room, actor)?, key, hash))
    }

    pub fn admit_prism_run(&self, input: &PrismAdmission<'_>) -> StoreResult<PrismStart> {
        let _arrival = self.admit_arrival()?;
        self.ensure_continuity_migrated()?;
        self.with_connection(|db|{
            let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let room=input.room;
            let auth=authority(&tx,room,input.actor)?;
            if let Some(key)=input.request_id && let Some(start)=existing(&tx,room,&auth,key,input.request_hash)? {return Ok(start)}
            ensure!(input.mode=="await"||!auth.assistant.is_empty(),"prism_scope_denied");
            let agent=input.principal.agent_id.as_deref().ok_or_else(||anyhow!("subagent_target_invalid"))?;
            for id in input.source_ids {
                let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE conversation_id=?1 AND id=?2 AND finalized=1)",params![room,id],|r|r.get(0))?;
                ensure!(valid,"conversation_event_not_found");
            }
            let seat=Self::admit_specialist_in(&tx,room,None,&input.principal,&ProfileIntentUpdate::default(),None)?;
            if input.mode=="async"||!matches!(input.actor,PrismActor::Owner){
                let same:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM memberships m JOIN principals p ON p.id=m.principal_id WHERE m.id=?1 AND (m.id=?2 OR p.agent_id=?3 COLLATE NOCASE))",params![auth.assistant,seat,agent],|r|r.get(0))?;
                ensure!(!same,"prism_lineage_cycle");
            }
            let run_id=format!("summon:{}",Uuid::new_v4().simple());
            let session_id=format!("prism:{}",Uuid::new_v4().simple());
            let (root,budget)=if let Some(parent)=auth.parent.as_deref(){
                ensure!(input.mode=="async"&&!input.reserve_binding&&input.sandbox.is_none()&&input.source_ids.is_empty(),"prism_scope_denied");
                (charge_root(&tx,room,parent,agent,&seat)?,None)
            }else{
                (run_id.clone(),Some(input.budget.checked_sub(1).ok_or_else(||anyhow!("prism_budget_exhausted"))?))
            };
            let prior=binding(&tx,room,&seat)?;
            if input.reserve_binding {
                let busy:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM prism_runs WHERE conversation_id=?1 AND seat_id=?2 AND resume_key='binding' AND settled_at IS NULL)",params![room,seat],|r|r.get(0))?;
                ensure!(!busy,"prism_session_busy");
            }
            let now=now_ms();
            let notice_id=new_id("event");
            let mut meta=input.notice.clone();
            meta["runId"]=json!(run_id);
            meta["summonId"]=json!(run_id);
            meta["membershipId"]=json!(seat);
            let mut parts=vec![NewEventPart{id:String::new(),kind:EventPartKind::Metadata,content:meta.to_string()}];
            if let Some(text)=&input.invitation{parts.push(NewEventPart{id:String::new(),kind:EventPartKind::Text,content:text.clone()})}
            insert_event(&tx,&notice_id,room,None,EventKind::Availability,&parts,Some("dynamic-room.summon"),Some(&run_id),true,true,now)?;
            tx.execute("INSERT INTO prism_runs(id,conversation_id,root_id,parent_id,actor_id,assistant_id,designation_epoch,seat_id,agent_id,session_handle,request_id,request_hash,posture,mode,state,remaining_calls,resume_key,sandbox_id,notice_event_id,created_at,updated_at,lineage_digest,dry_run,contract_json,capability_json)
                VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,'queued',?15,?16,?17,?18,?19,?19,?20,?21,?22,?23)",
                params![run_id,room,root,auth.parent,auth.id,auth.assistant,auth.epoch,seat,agent,session_id,input.request_id,input.request_hash,input.posture,input.mode,budget,input.reserve_binding.then_some("binding"),input.sandbox,notice_id,now,input.lineage_digest,input.dry_run,input.contract.to_string(),input.capabilities.to_string()])?;
            tx.commit()?;
            Ok(PrismStart{receipt:PrismReceipt{run_id,seat_id:seat,session_id},prior,reused:false,assistant_id:auth.assistant,designation_epoch:auth.epoch})
        })
    }

    pub fn transition_prism(&self, id: &str, from: &str, to: &str) -> StoreResult<bool> {
        ensure!(
            matches!(
                (from, to),
                ("queued", "running")
                    | ("running", "waiting-approval" | "verifying")
                    | ("waiting-approval", "running")
            ),
            "invalid_request"
        );
        self.with_connection(|db|Ok(db.execute("UPDATE prism_runs SET state=?3,updated_at=?4 WHERE id=?1 AND state=?2 AND settled_at IS NULL",params![id,from,to,now_ms()])?==1))
    }

    pub fn settle_prism_run(&self, end: &PrismTerminal<'_>) -> StoreResult<Option<String>> {
        ensure!(
            matches!(
                end.state,
                "completed" | "failed" | "escalated" | "cancelled" | "interrupted"
            ),
            "invalid_request"
        );
        self.with_connection(|db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let event = settle(&tx, end)?;
            tx.commit()?;
            Ok(event)
        })
    }

    pub fn prism_run(
        &self,
        room: &str,
        id: &str,
        actor: &PrismActor,
    ) -> StoreResult<Option<PrismRun>> {
        self.with_connection(|db|{
            let tx=db.unchecked_transaction()?;
            let auth=authority(&tx,room,actor)?;
            let Some(mut run)=tx.query_row(
                "SELECT id,seat_id,session_handle,state,posture,created_at,updated_at,result_event_id,failure_code,private_result,capability_json,parent_id,native_session_id,native_turn_id,context_window,assistant_id,designation_epoch,agent_id FROM prism_runs WHERE conversation_id=?1 AND id=?2",params![room,id],|r|{
                    let receipt=PrismReceipt{run_id:r.get(0)?,seat_id:r.get(1)?,session_id:r.get(2)?};
                    let mut status=json!({"runId":receipt.run_id,"seatId":receipt.seat_id,"sessionId":receipt.session_id,"state":r.get::<_,String>(3)?,"posture":r.get::<_,String>(4)?,"createdAtUnixMs":r.get::<_,i64>(5)?,"updatedAtUnixMs":r.get::<_,i64>(6)?});
                    for (index,key) in [(7,"eventId"),(8,"failureCode")] {
                        if let Some(value)=r.get::<_,Option<String>>(index)? {status[key]=json!(value)}
                    }
                    if let Some(cap)=r.get::<_,Option<String>>(10)? {status["capabilities"]=serde_json::from_str(&cap).unwrap_or(Value::Null);}
                    let reader=matches!(actor,PrismActor::Owner)||(auth.parent.is_none()&&auth.id==r.get::<_,String>(15)?&&auth.epoch==r.get::<_,i64>(16)?);
                    if reader&&let Some(value)=r.get::<_,Option<String>>(9)? {status["output"]=json!(value)}
                    Ok(PrismRun{agent_id:r.get(17)?,receipt,status,can_read_private:reader,actor_id:auth.id.clone(),parent_id:r.get(11)?,native_session:r.get(12)?,native_turn:r.get(13)?,context_window:r.get(14)?})
                }).optional()? else{
                    ensure!(matches!(actor,PrismActor::Owner),"prism_scope_denied");
                    return Ok(None)
                };
            if let Some(parent)=&auth.parent{ensure!(parent==id||run.parent_id.as_ref()==Some(parent),"prism_scope_denied");}
            if let Some(event)=run.status["eventId"].as_str(){
                let meta:Option<String>=tx.query_row("SELECT content FROM event_parts WHERE event_id=?1 AND ordinal=0 AND kind='metadata'",[event],|r|r.get(0)).optional()?;
                if let Some(escalation)=meta.and_then(|s|serde_json::from_str::<Value>(&s).ok()).and_then(|v|v.get("escalation").filter(|v|v.is_object()).cloned()){run.status["escalation"]=escalation;}
            }
            Ok(Some(run))
        })
    }

    pub fn latest_event_sequence(&self, conversation_id: &str) -> StoreResult<i64> {
        self.with_connection(|db| {
            Ok(db.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM events WHERE conversation_id = ?1",
                [conversation_id],
                |r| r.get(0),
            )?)
        })
    }

    pub fn list_prism_runs(
        &self,
        room: &str,
        state_filter: Option<&str>,
        actor: &PrismActor,
    ) -> StoreResult<Vec<Value>> {
        self.with_connection(|db| {
            let tx = db.unchecked_transaction()?;
            let auth = authority(&tx, room, actor)?;
            let state_filter = state_filter.map(str::trim).filter(|s| !s.is_empty());
            let mut stmt = tx.prepare(
                "SELECT id,seat_id,session_handle,agent_id,state,posture,mode,dry_run,sandbox_id,parent_id,result_event_id,failure_code,contract_json,capability_json,created_at,updated_at,settled_at
                 FROM prism_runs
                 WHERE conversation_id=?1
                   AND (?2 IS NULL OR state=?2)
                   AND (?3 IS NULL OR id=?3 OR parent_id=?3)
                 ORDER BY created_at DESC, id DESC
                 LIMIT 200",
            )?;
            let rows = stmt
                .query_map(
                    params![room, state_filter, auth.parent.as_deref()],
                    |r| {
                        let contract: Option<Value> = r
                            .get::<_, Option<String>>(12)?
                            .and_then(|s| serde_json::from_str(&s).ok());
                        let capabilities: Value = r
                            .get::<_, Option<String>>(13)?
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or(Value::Null);
                        let mut item = json!({
                            "runId": r.get::<_, String>(0)?,
                            "seatId": r.get::<_, String>(1)?,
                            "sessionId": r.get::<_, String>(2)?,
                            "agentId": r.get::<_, String>(3)?,
                            "state": r.get::<_, String>(4)?,
                            "posture": r.get::<_, String>(5)?,
                            "mode": r.get::<_, String>(6)?,
                            "dryRun": r.get::<_, i64>(7)? != 0,
                            "capabilities": capabilities,
                            "createdAtUnixMs": r.get::<_, i64>(14)?,
                            "updatedAtUnixMs": r.get::<_, i64>(15)?,
                        });
                        if let Some(ref c) = contract {
                            if let Some(model) = c.get("model").filter(|v| !v.is_null()) {
                                item["model"] = model.clone();
                            }
                            if let Some(effort) = c.get("reasoningEffort").filter(|v| !v.is_null()) {
                                item["reasoningEffort"] = effort.clone();
                            }
                        }
                        if let Some(sandbox_id) = r.get::<_, Option<String>>(8)? {
                            item["sandboxId"] = json!(sandbox_id);
                        }
                        if let Some(parent_id) = r.get::<_, Option<String>>(9)? {
                            item["parentId"] = json!(parent_id);
                        }
                        if let Some(event_id) = r.get::<_, Option<String>>(10)? {
                            item["eventId"] = json!(event_id);
                        }
                        if let Some(failure_code) = r.get::<_, Option<String>>(11)? {
                            item["failureCode"] = json!(failure_code);
                        }
                        if let Some(settled_at) = r.get::<_, Option<i64>>(16)? {
                            item["settledAtUnixMs"] = json!(settled_at);
                        }
                        Ok(item)
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    pub fn cancel_prism_run(
        &self,
        room: &str,
        id: &str,
        actor: &PrismActor,
        reason: Option<&str>,
    ) -> StoreResult<Value> {
        self.with_connection(|db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let auth = authority(&tx, room, actor)?;
            ensure!(auth.parent.is_none(), "prism_scope_denied");
            let row: Option<(String, String, String, Option<i64>)> = tx
                .query_row(
                    "SELECT seat_id,agent_id,posture,settled_at FROM prism_runs WHERE conversation_id=?1 AND id=?2",
                    params![room, id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((seat_id, agent_id, posture, settled_at)) = row else {
                return Err(anyhow!("prism_run_not_found"));
            };
            ensure!(settled_at.is_none(), "prism_run_already_settled");
            let safe_reason = reason
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    let truncated = &s[..s.floor_char_boundary(256)];
                    truncated.to_owned()
                });
            let mut meta = json!({
                "kind": "dynamic-room.specialist-turn",
                "summonId": id,
                "runId": id,
                "membershipId": seat_id,
                "agentId": agent_id,
                "posture": posture,
                "ok": false,
                "cancelled": true,
                "failure": {
                    "code": "prism_run_cancelled",
                    "message": safe_reason.as_deref().unwrap_or("The specialist run was cancelled."),
                },
            });
            if let Some(ref r) = safe_reason {
                meta["reason"] = json!(r);
            }
            let mut parts = vec![NewEventPart {
                id: String::new(),
                kind: EventPartKind::Metadata,
                content: meta.to_string(),
            }];
            if posture != "backstage" {
                let text = match safe_reason.as_deref() {
                    Some(r) => format!("{agent_id} run was cancelled: {r}"),
                    None => format!("{agent_id} run was cancelled."),
                };
                parts.push(NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: text,
                });
            }
            let event_id = settle(
                &tx,
                &PrismTerminal {
                    run_id: id,
                    state: "cancelled",
                    failure_code: Some("prism_run_cancelled"),
                    parts: &parts,
                    private_result: None,
                    session: None,
                    turn: None,
                    context_window: None,
                    rotate: None,
                },
            )?
            .ok_or_else(|| anyhow!("prism_run_already_settled"))?;
            tx.commit()?;
            Ok(json!({
                "ok": true,
                "conversationId": room,
                "runId": id,
                "agentId": agent_id,
                "seatId": seat_id,
                "state": "cancelled",
                "failureCode": "prism_run_cancelled",
                "eventId": event_id,
                "reason": safe_reason,
            }))
        })
    }
}

impl ConversationStore {
    pub fn fail_prism_run(&self, id: &str, code: &str) -> StoreResult<()> {
        self.with_connection(|db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            terminate(&tx, id, "failed", code)?;
            tx.commit()?;
            Ok(())
        })
    }
}

pub(super) fn recover(tx: &Connection) -> StoreResult<usize> {
    let ids = tx
        .prepare("SELECT id FROM prism_runs WHERE settled_at IS NULL ORDER BY created_at,id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    for id in &ids {
        terminate(tx, id, "interrupted", "host_lifecycle_interrupted")?;
    }
    Ok(ids.len())
}

fn terminate(tx: &Connection, id: &str, state: &str, code: &str) -> StoreResult<()> {
    let Some(meta)=tx.query_row("SELECT seat_id,agent_id,posture FROM prism_runs WHERE id=?1 AND settled_at IS NULL",[id],|r|Ok(json!({
        "kind":"dynamic-room.specialist-turn","summonId":id,"runId":id,"membershipId":r.get::<_,String>(0)?,"agentId":r.get::<_,String>(1)?,
        "posture":r.get::<_,String>(2)?,"ok":false,"failure":{"code":code}
    }))).optional()? else{return Ok(())};
    let parts = [NewEventPart {
        id: String::new(),
        kind: EventPartKind::Metadata,
        content: meta.to_string(),
    }];
    settle(
        tx,
        &PrismTerminal {
            run_id: id,
            state,
            failure_code: Some(code),
            parts: &parts,
            private_result: None,
            session: None,
            turn: None,
            context_window: None,
            rotate: None,
        },
    )?;
    Ok(())
}

fn settle(tx: &Connection, end: &PrismTerminal<'_>) -> StoreResult<Option<String>> {
    let now = now_ms();
    let event = new_id("event");
    let id = end.run_id;
    if tx.execute("UPDATE prism_runs SET state=?2,failure_code=?3,private_result=?4,native_session_id=?5,native_turn_id=?6,context_window=COALESCE(?9,context_window),result_event_id=?7,updated_at=?8,settled_at=?8,lineage_digest=NULL WHERE id=?1 AND settled_at IS NULL",params![id,end.state,end.failure_code,end.private_result,end.session,end.turn,event,now,end.context_window])?==0{return Ok(None)}
    let (room, seat, posture): (String, String, String) = tx.query_row(
        "SELECT conversation_id,seat_id,posture FROM prism_runs WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if end.state == "completed"
        && let Some((prior, cwd)) = end.rotate
        && end.session.is_some()
        && binding(tx, &room, &seat)? == *prior
    {
        let eligible:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM memberships WHERE id=?1 AND status='active') AND NOT EXISTS(SELECT 1 FROM prism_runs WHERE conversation_id=?2 AND seat_id=?1 AND settled_at IS NULL AND resume_key IS NOT NULL)",params![seat,room],|r|r.get(0))?;
        if eligible {
            specialists::update_binding(tx, &room, &seat, end.session, cwd)?;
        }
    }
    let (kind, cause) = if posture == "backstage" {
        (EventKind::Availability, "dynamic-room.backstage")
    } else {
        (EventKind::Message, "dynamic-room.turn")
    };
    insert_event(
        tx,
        &event,
        &room,
        Some(&seat),
        kind,
        end.parts,
        Some(cause),
        Some(id),
        true,
        false,
        now,
    )?;
    tx.execute("INSERT INTO prism_wakes(run_id,conversation_id,assistant_id,designation_epoch,source_event_id,status,created_at) SELECT id,conversation_id,assistant_id,designation_epoch,result_event_id,'pending',?2 FROM prism_runs WHERE id=?1 AND mode='async' AND dry_run=0 AND COALESCE(CASE WHEN json_valid(contract_json) THEN json_extract(contract_json,'$.notifyAssistant') END, 1) != 0",params![id,now])?;
    Ok(Some(event))
}
#[cfg(test)]
mod tests {
    use super::*;

    fn principal(name: &str) -> Principal {
        Principal {
            id: format!("agent:{name}"),
            kind: PrincipalKind::Agent,
            display_name: name.into(),
            agent_id: Some(name.into()),
            created_at_unix_ms: 0,
        }
    }

    fn fixture() -> (ConversationStore, String) {
        let store = ConversationStore::open_in_memory().unwrap();
        let room = store.ensure_default_local_group().unwrap();
        let owner = room
            .memberships
            .iter()
            .find(|m| m.access == MembershipAccess::Owner)
            .unwrap();
        let assistant = store
            .admit_specialist(
                &room.id,
                None,
                principal("assistant"),
                &Default::default(),
                None,
            )
            .unwrap();
        store
            .set_conversation_assistant(
                &room.id,
                &owner.id,
                store.get(&room.id).unwrap().revision,
                Some(&assistant),
            )
            .unwrap();
        (store, room.id)
    }

    fn start(
        store: &ConversationStore,
        room: &str,
        actor: &PrismActor,
        agent: &str,
        budget: u32,
    ) -> StoreResult<PrismStart> {
        store.admit_prism_run(&PrismAdmission {
            room,
            actor,
            principal: principal(agent),
            request_id: Some(agent),
            request_hash: agent,
            mode: "async",
            dry_run: false,
            posture: "speech",
            sandbox: None,
            source_ids: &[],
            budget,
            reserve_binding: false,
            lineage_digest: agent,
            notice: json!({"kind":"dynamic-room.summon"}),
            invitation: None,
            contract: json!({}),
            capabilities: json!({}),
        })
    }
    fn child(store: &ConversationStore, start: &PrismStart, name: &str) -> PrismActor {
        assert!(
            store
                .transition_prism(&start.receipt.run_id, "queued", "running")
                .unwrap()
        );
        PrismActor::Member {
            membership: start.receipt.seat_id.clone(),
            provider: name.into(),
            lineage_digest: Some(name.into()),
        }
    }

    #[test]
    fn long_lineage_rechecks_ancestors_and_charges_one_atomic_root_allowance() {
        let (store, room) = fixture();
        let root = start(&store, &room, &PrismActor::Owner, "root", 18).unwrap();
        let mut actor = child(&store, &root, "root");
        for i in 1..17 {
            let name = format!("child{i}");
            let next = start(&store, &room, &actor, &name, 1000).unwrap();
            assert!(start(&store, &room, &actor, &name, 1000).unwrap().reused);
            actor = child(&store, &next, &name);
        }
        store
            .fail_prism_run(&root.receipt.run_id, "test_failure")
            .unwrap();
        for name in ["root", "child1", "CHILD7", "assistant"] {
            assert_eq!(
                start(&store, &room, &actor, name, 999)
                    .err()
                    .unwrap()
                    .to_string(),
                "prism_lineage_cycle"
            );
        }
        let mut outcomes = std::thread::scope(|scope| {
            let call = |name| {
                start(&store, &room, &actor, name, 999)
                    .map_or_else(|err| err.to_string(), |_| "ok".into())
            };
            let a = scope.spawn(move || call("leaf-a"));
            let b = scope.spawn(move || call("leaf-b"));
            [a.join().unwrap(), b.join().unwrap()]
        });
        outcomes.sort();
        assert_eq!(outcomes, ["ok", "prism_budget_exhausted"]);
        assert!(!store.unfinished_local_work().unwrap().is_idle());
        assert!(store.archive_conversation_tree(&room, true, false).is_err());
        assert_eq!(store.recover_prism_runs().unwrap(), 17);
        assert_eq!(store.recover_prism_runs().unwrap(), 0);
        assert_eq!(
            store
                .prism_actor_scope(&room, &actor)
                .unwrap_err()
                .to_string(),
            "prism_scope_denied"
        );
    }

    #[test]
    fn competing_terminals_publish_one_event_and_one_wake() {
        let (store, room) = fixture();
        let start = start(&store, &room, &PrismActor::Owner, "worker", 1).unwrap();
        let run = &start.receipt.run_id;
        let before = store.page_events(&room, None, 100).unwrap().events.len();
        let parts = [NewEventPart {
            id: String::new(),
            kind: EventPartKind::Metadata,
            content: json!({"kind":"dynamic-room.specialist-turn","runId":run}).to_string(),
        }];
        let finish = |state| {
            store
                .settle_prism_run(&PrismTerminal {
                    run_id: run,
                    state,
                    failure_code: None,
                    parts: &parts,
                    private_result: None,
                    session: None,
                    turn: None,
                    context_window: None,
                    rotate: None,
                })
                .unwrap()
        };
        let ids = std::thread::scope(|scope| {
            let a = scope.spawn(|| finish("completed"));
            let b = scope.spawn(|| finish("failed"));
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(ids.iter().flatten().count(), 1);
        let event = ids.into_iter().flatten().next().unwrap();
        assert_eq!(
            store.page_events(&room, None, 100).unwrap().events.len(),
            before + 1
        );
        assert_eq!(
            store
                .with_connection(|db| Ok(db.query_row(
                    "SELECT source_event_id FROM prism_wakes WHERE run_id=?1",
                    [run],
                    |r| r.get::<_, String>(0)
                )?))
                .unwrap(),
            event
        );
    }

    #[test]
    fn resolve_portable_root_handles_versioned_and_legacy_db_paths() {
        let root = Path::new("/tmp/licoup-home");
        assert_eq!(
            resolve_portable_root_from_db_path(
                &root
                    .join("stores")
                    .join("conversation")
                    .join("v21")
                    .join("conversations.sqlite3")
            ),
            Some(root.to_path_buf())
        );
        assert_eq!(
            resolve_portable_root_from_db_path(
                &root
                    .join("stores")
                    .join("conversation")
                    .join("v22")
                    .join("conversations.sqlite3")
            ),
            Some(root.to_path_buf())
        );
        assert_eq!(
            resolve_portable_root_from_db_path(
                &root
                    .join("client-state")
                    .join("conversations")
                    .join("conversations.sqlite3")
            ),
            Some(root.to_path_buf())
        );
        assert_eq!(
            resolve_portable_root_from_db_path(&root.join("other").join("conversations.sqlite3")),
            None
        );
    }

    #[test]
    fn list_and_cancel_prism_runs_enforce_scope_and_release_seat() {
        let (store, room) = fixture();
        let started = start(&store, &room, &PrismActor::Owner, "worker", 4).unwrap();
        let run_id = &started.receipt.run_id;
        assert!(store.transition_prism(run_id, "queued", "running").unwrap());
        let listed = store
            .list_prism_runs(&room, Some("running"), &PrismActor::Owner)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["runId"], *run_id);
        assert_eq!(listed[0]["agentId"], "worker");

        let cancelled = store
            .cancel_prism_run(&room, run_id, &PrismActor::Owner, Some("operator stop"))
            .unwrap();
        assert_eq!(cancelled["state"], "cancelled");
        assert_eq!(cancelled["failureCode"], "prism_run_cancelled");

        assert_eq!(
            store
                .cancel_prism_run(&room, run_id, &PrismActor::Owner, None)
                .unwrap_err()
                .to_string(),
            "prism_run_already_settled"
        );
        // Settling after cancel is a safe no-op.
        let late = store
            .settle_prism_run(&PrismTerminal {
                run_id,
                state: "completed",
                failure_code: None,
                parts: &[],
                private_result: None,
                session: None,
                turn: None,
                context_window: None,
                rotate: None,
            })
            .unwrap();
        assert!(late.is_none());
        assert!(store.latest_event_sequence(&room).unwrap() >= 2);
    }
}
