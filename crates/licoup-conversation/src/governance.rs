//! Durable `<Origin S0, Working St, Telos S*>` state custody (`telostate`),
//! outer workflow / `workcard` boundary gates (`aor` + `aor-*`), and the
//! read-only `(S0 -> S*, outcome_truth)` trajectory projection interface.
//!
//! All enforcement here operates **strictly at workflow node and Prism
//! `workcard` boundaries** — never intercepting an Agent's native internal
//! parallel tool calls or arbitrary-depth subagent meshes.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use licoup_foundation::platform::file_security::ensure_private_dir;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use aor::{
    ArtifactSink, Enforcement, Event as AorEvent, EventKind as AorEventKind, EvidenceRef,
    Finding as AorFinding, Gate as AorGate, GateContext as AorGateContext,
    GateDescriptor as AorGateDescriptor, MemoryEntry as AorMemoryEntry, Profile as AorProfile,
    ProfileState as AorProfileState, Record as AorRecord, Severity as AorSeverity,
    Store as AorStore, Threshold as AorThreshold, Todo as AorTodo, Verdict as AorVerdict,
    VerificationEvidence, now_ms as aor_now_ms,
};
pub use telostate::TelostateError;
pub use telostate::custodian::{
    AdvanceEpochRequest, ConditionInput, CreateTriadRequest, Custodian as TelosCustodian,
    PatchWorkingRequest, RecordEvidenceRequest, RewindRequest, TryCloseRequest,
};
pub use telostate::model::{
    AnchorProjection, ArchivedEpoch, ClosureCondition, DEFAULT_MAX_WORKING_SLOTS, OriginState,
    TelosSpec, TriadRecord, TriadStatus, WorkingSlot, WorkingState,
};

/// Stable boundary gate codes emitted by host workflow / `workcard` loop breakers.
pub mod codes {
    pub const IDLE_SPIN_EXCEEDED: &str = "loop.idle_spin_exceeded";
    pub const RETRY_CIRCUIT_OPEN: &str = "loop.retry_circuit_open";
    pub const BASELINE_REGRESSION: &str = "telos.baseline_regression";
    pub const UNSATISFIED_CONDITIONS: &str = "telos.unsatisfied_conditions";
}

const AOR_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS aor_records (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms       INTEGER NOT NULL,
    gate        TEXT NOT NULL,
    channel     TEXT,
    severity    TEXT NOT NULL,
    summary     TEXT NOT NULL,
    artifact    TEXT,
    trace_id    TEXT
);
CREATE INDEX IF NOT EXISTS idx_aor_records_trace
    ON aor_records(trace_id, ts_ms DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_aor_records_gate
    ON aor_records(gate, ts_ms DESC, id DESC);

CREATE TABLE IF NOT EXISTS aor_observations (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms       INTEGER NOT NULL,
    kind        TEXT NOT NULL,
    detail_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS aor_counters (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    counter_key TEXT NOT NULL,
    ts_ms       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_aor_counters_key_ts
    ON aor_counters(counter_key, ts_ms);

CREATE TABLE IF NOT EXISTS aor_todos (
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    state       TEXT NOT NULL,
    owner       TEXT,
    updated_ms  INTEGER NOT NULL,
    detail_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS aor_memory (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    tags_json   TEXT NOT NULL,
    source      TEXT,
    created_ms  INTEGER NOT NULL,
    updated_ms  INTEGER NOT NULL
);
";

/// SQLite WAL implementation of [`aor::Store`] over the workspace's canonical
/// `rusqlite` version so `telostate`, `licoup-conversation`, and `aor-*` gates
/// share one linked SQLite engine with zero duplicate native linkage.
pub struct SqliteAorStore {
    conn: Mutex<Connection>,
}

impl fmt::Debug for SqliteAorStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteAorStore").finish_non_exhaustive()
    }
}

impl SqliteAorStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_private_dir(parent)?;
        }
        let conn = Connection::open(path).map_err(|e| anyhow!("aor_sqlite_open_failed: {e}"))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| anyhow!("aor_sqlite_open_in_memory_failed: {e}"))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| anyhow!("aor_sqlite_pragma_failed: {e}"))?;
        conn.execute_batch(AOR_SCHEMA_SQL)
            .map_err(|e| anyhow!("aor_sqlite_schema_failed: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Clear accumulated pre-trip streak hits for `counter_key` when a
    /// boundary turn achieves genuine state/evidence progress, without erasing
    /// an already-tripped `:__fired` cooldown window.
    pub fn reset_streak_counter(&self, counter_key: &str) -> aor::Result<()> {
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        guard
            .execute(
                "DELETE FROM aor_counters WHERE counter_key = ?1",
                params![counter_key],
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(())
    }

    fn parse_record_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AorRecord> {
        let channel_raw: Option<String> = row.get(3)?;
        let channel = channel_raw
            .as_deref()
            .and_then(|s| serde_json::from_value(Value::String(s.to_owned())).ok());
        let sev_raw: String = row.get(4)?;
        let severity = serde_json::from_value(Value::String(sev_raw)).unwrap_or(AorSeverity::Info);
        let ts_i64: i64 = row.get(1)?;
        Ok(AorRecord {
            id: row.get(0)?,
            ts_ms: u64::try_from(ts_i64).unwrap_or(0),
            gate: row.get(2)?,
            channel,
            severity,
            summary: row.get(5)?,
            artifact: row.get(6)?,
            trace_id: row.get(7)?,
        })
    }
}

impl AorStore for SqliteAorStore {
    fn append_record(&self, r: &AorRecord) -> aor::Result<i64> {
        let channel = r
            .channel
            .and_then(|c| serde_json::to_value(c).ok())
            .and_then(|v| v.as_str().map(str::to_owned));
        let severity = serde_json::to_value(r.severity)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "info".to_owned());
        let ts_i64 = i64::try_from(r.ts_ms).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        guard
            .execute(
                "INSERT INTO aor_records(ts_ms, gate, channel, severity, summary, artifact, trace_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    ts_i64,
                    r.gate,
                    channel,
                    severity,
                    r.summary,
                    r.artifact,
                    r.trace_id
                ],
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(guard.last_insert_rowid())
    }

    fn records(&self, gate: Option<&str>, limit: usize) -> aor::Result<Vec<AorRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let mut out = Vec::new();
        if let Some(gate_name) = gate {
            let mut stmt = guard
                .prepare(
                    "SELECT id, ts_ms, gate, channel, severity, summary, artifact, trace_id
                     FROM aor_records
                     WHERE gate = ?1
                     ORDER BY ts_ms DESC, id DESC
                     LIMIT ?2",
                )
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            let rows = stmt
                .query_map(params![gate_name, limit_i64], Self::parse_record_row)
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| aor::Error::msg(e.to_string()))?);
            }
        } else {
            let mut stmt = guard
                .prepare(
                    "SELECT id, ts_ms, gate, channel, severity, summary, artifact, trace_id
                     FROM aor_records
                     ORDER BY ts_ms DESC, id DESC
                     LIMIT ?1",
                )
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit_i64], Self::parse_record_row)
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            for row in rows {
                out.push(row.map_err(|e| aor::Error::msg(e.to_string()))?);
            }
        }
        Ok(out)
    }

    fn records_by_trace(&self, trace_id: &str, limit: usize) -> aor::Result<Vec<AorRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let mut stmt = guard
            .prepare(
                "SELECT id, ts_ms, gate, channel, severity, summary, artifact, trace_id
                 FROM aor_records
                 WHERE trace_id = ?1
                 ORDER BY ts_ms DESC, id DESC
                 LIMIT ?2",
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let rows = stmt
            .query_map(params![trace_id, limit_i64], Self::parse_record_row)
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| aor::Error::msg(e.to_string()))?);
        }
        Ok(out)
    }

    fn append_observation(&self, kind: &str, detail: &Value, ts_ms: u64) -> aor::Result<i64> {
        let detail_json =
            serde_json::to_string(detail).map_err(|e| aor::Error::msg(e.to_string()))?;
        let ts_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        guard
            .execute(
                "INSERT INTO aor_observations(ts_ms, kind, detail_json) VALUES (?1, ?2, ?3)",
                params![ts_i64, kind, detail_json],
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(guard.last_insert_rowid())
    }

    fn counter_hit(&self, key: &str, ts_ms: u64) -> aor::Result<()> {
        let ts_i64 = i64::try_from(ts_ms).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        guard
            .execute(
                "INSERT INTO aor_counters(counter_key, ts_ms) VALUES (?1, ?2)",
                params![key, ts_i64],
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(())
    }

    fn counter_count(&self, key: &str, since_ms: u64) -> aor::Result<u64> {
        let since_i64 = i64::try_from(since_ms).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let count: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM aor_counters WHERE counter_key = ?1 AND ts_ms >= ?2",
                params![key, since_i64],
                |row| row.get(0),
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn upsert_todo(&self, t: &AorTodo) -> aor::Result<()> {
        let detail_json =
            serde_json::to_string(&t.detail).map_err(|e| aor::Error::msg(e.to_string()))?;
        let updated_i64 = i64::try_from(t.updated_ms).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        guard
            .execute(
                "INSERT INTO aor_todos(id, title, state, owner, updated_ms, detail_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                    title = excluded.title,
                    state = excluded.state,
                    owner = excluded.owner,
                    updated_ms = excluded.updated_ms,
                    detail_json = excluded.detail_json",
                params![t.id, t.title, t.state, t.owner, updated_i64, detail_json],
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(())
    }

    fn todos(&self, state: Option<&str>) -> aor::Result<Vec<AorTodo>> {
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let parse_todo = |row: &rusqlite::Row<'_>| -> rusqlite::Result<AorTodo> {
            let updated_i64: i64 = row.get(4)?;
            let detail_raw: String = row.get(5)?;
            Ok(AorTodo {
                id: row.get(0)?,
                title: row.get(1)?,
                state: row.get(2)?,
                owner: row.get(3)?,
                updated_ms: u64::try_from(updated_i64).unwrap_or(0),
                detail: serde_json::from_str(&detail_raw).unwrap_or(Value::Null),
            })
        };
        let mut out = Vec::new();
        if let Some(st) = state {
            let mut stmt = guard
                .prepare(
                    "SELECT id, title, state, owner, updated_ms, detail_json
                     FROM aor_todos WHERE state = ?1 ORDER BY updated_ms DESC",
                )
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            let rows = stmt
                .query_map(params![st], parse_todo)
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| aor::Error::msg(e.to_string()))?);
            }
        } else {
            let mut stmt = guard
                .prepare(
                    "SELECT id, title, state, owner, updated_ms, detail_json
                     FROM aor_todos ORDER BY updated_ms DESC",
                )
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            let rows = stmt
                .query_map([], parse_todo)
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| aor::Error::msg(e.to_string()))?);
            }
        }
        Ok(out)
    }

    fn append_memory(&self, m: &AorMemoryEntry) -> aor::Result<i64> {
        let tags_json =
            serde_json::to_string(&m.tags).map_err(|e| aor::Error::msg(e.to_string()))?;
        let created_i64 = i64::try_from(m.created_ms).unwrap_or(i64::MAX);
        let updated_i64 = i64::try_from(m.updated_ms).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        guard
            .execute(
                "INSERT INTO aor_memory(kind, title, body, tags_json, source, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    m.kind,
                    m.title,
                    m.body,
                    tags_json,
                    m.source,
                    created_i64,
                    updated_i64
                ],
            )
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        Ok(guard.last_insert_rowid())
    }

    fn memory(&self, kind: Option<&str>, limit: usize) -> aor::Result<Vec<AorMemoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .map_err(|e| aor::Error::msg(e.to_string()))?;
        let parse_mem = |row: &rusqlite::Row<'_>| -> rusqlite::Result<AorMemoryEntry> {
            let tags_raw: String = row.get(4)?;
            let created_i64: i64 = row.get(6)?;
            let updated_i64: i64 = row.get(7)?;
            Ok(AorMemoryEntry {
                id: row.get(0)?,
                kind: row.get(1)?,
                title: row.get(2)?,
                body: row.get(3)?,
                tags: serde_json::from_str(&tags_raw).unwrap_or_default(),
                source: row.get(5)?,
                created_ms: u64::try_from(created_i64).unwrap_or(0),
                updated_ms: u64::try_from(updated_i64).unwrap_or(0),
            })
        };
        let mut out = Vec::new();
        if let Some(k) = kind {
            let mut stmt = guard
                .prepare(
                    "SELECT id, kind, title, body, tags_json, source, created_ms, updated_ms
                     FROM aor_memory WHERE kind = ?1 ORDER BY updated_ms DESC, id DESC LIMIT ?2",
                )
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            let rows = stmt
                .query_map(params![k, limit_i64], parse_mem)
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| aor::Error::msg(e.to_string()))?);
            }
        } else {
            let mut stmt = guard
                .prepare(
                    "SELECT id, kind, title, body, tags_json, source, created_ms, updated_ms
                     FROM aor_memory ORDER BY updated_ms DESC, id DESC LIMIT ?1",
                )
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit_i64], parse_mem)
                .map_err(|e| aor::Error::msg(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| aor::Error::msg(e.to_string()))?);
            }
        }
        Ok(out)
    }
}

/// Threshold parameters governing outer workflow / `workcard` loop protection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryLoopPolicy {
    /// Consecutive no-progress boundary turns before `loop.idle_spin_exceeded` trips.
    pub idle_spin_limit: u64,
    /// Consecutive identical failing boundary attempts before `loop.retry_circuit_open` trips.
    pub retry_circuit_limit: u64,
    /// Sliding window in milliseconds over which boundary counters accumulate.
    pub window_ms: u64,
    /// Cooldown in milliseconds while a tripped circuit remains fail-closed.
    pub cooldown_ms: u64,
}

impl Default for BoundaryLoopPolicy {
    fn default() -> Self {
        Self {
            idle_spin_limit: 3,
            retry_circuit_limit: 3,
            window_ms: 10 * 60_000,
            cooldown_ms: 15 * 60_000,
        }
    }
}

/// Execution surface where outer boundary governance applies.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryKind {
    Workcard,
    WorkflowNode,
}

impl BoundaryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workcard => "workcard",
            Self::WorkflowNode => "workflow_node",
        }
    }
}

/// Outcome report emitted at the outer settlement boundary of one `workcard`
/// turn or one workflow graph node execution.
#[derive(Clone, Debug)]
pub struct BoundaryStepReport {
    pub boundary: BoundaryKind,
    pub scope_id: String,
    pub target_id: String,
    pub task_fingerprint: String,
    pub succeeded: bool,
    pub made_progress: bool,
    pub failure_code: Option<String>,
    pub trace_id: Option<String>,
    pub ts_ms: u64,
}

/// Aggregated gate decision returned to the host boundary caller.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundaryEvaluation {
    pub verdict: AorVerdict,
    pub findings: Vec<AorFinding>,
}

impl BoundaryEvaluation {
    pub fn refused(&self) -> bool {
        self.verdict.refused()
    }

    pub fn primary_rejection_code(&self) -> Option<&str> {
        self.findings
            .iter()
            .find(|f| f.severity == AorSeverity::High)
            .and_then(|f| f.code.as_deref())
    }
}

/// Durable verification evidence binding returned by [`GovernanceHub::record_verification`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationOutcome {
    pub verdict: AorVerdict,
    pub findings: Vec<AorFinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub head_sha: String,
    pub passed: bool,
}

struct GateRuntimeCtx<'a> {
    store: &'a dyn AorStore,
    artifacts: &'a dyn ArtifactSink,
    emitted: Vec<AorRecord>,
}

impl AorGateContext for GateRuntimeCtx<'_> {
    fn store(&self) -> &dyn AorStore {
        self.store
    }

    fn artifacts(&self) -> &dyn ArtifactSink {
        self.artifacts
    }

    fn emit(&mut self, record: AorRecord) {
        self.emitted.push(record);
    }
}

/// Assembled `AgentOps-Runtime` gate runner over `SqliteAorStore` and a host
/// `ArtifactSink`, executing all upstream `aor-*` gates at outer host boundaries.
pub struct AgentOpsBoundaryEngine {
    store: Arc<SqliteAorStore>,
    artifacts: Arc<dyn ArtifactSink>,
    gates: Vec<Box<dyn AorGate + Send + Sync>>,
}

impl fmt::Debug for AgentOpsBoundaryEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentOpsBoundaryEngine")
            .field("gate_count", &self.gates.len())
            .finish()
    }
}

impl AgentOpsBoundaryEngine {
    pub fn new(store: Arc<SqliteAorStore>, artifacts: Arc<dyn ArtifactSink>) -> Self {
        let gates: Vec<Box<dyn AorGate + Send + Sync>> = vec![
            Box::new(aor_close::CloseGate),
            Box::new(aor_decision::DecisionGate),
            Box::new(aor_dispatch::DispatchGate),
            Box::new(aor_handoff::HandoffGate),
            Box::new(aor_payload::PayloadGate),
            Box::new(aor_resource::ResourceGate),
            Box::new(aor_verify::VerifyGate),
            Box::new(aor_wait::WaitGate),
        ];
        Self {
            store,
            artifacts,
            gates,
        }
    }

    pub fn dispatch(&self, event: &AorEvent) -> Result<BoundaryEvaluation> {
        let kind = serde_json::to_value(event.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", event.kind));
        self.store
            .append_observation(&kind, &event.detail, event.ts_ms)
            .map_err(|e| anyhow!("aor_observation_failed: {e}"))?;
        let trace_id = aor::trace_id_from_detail(&event.detail);
        let mut findings = Vec::new();
        for gate in &self.gates {
            let mut ctx = GateRuntimeCtx {
                store: self.store.as_ref(),
                artifacts: self.artifacts.as_ref(),
                emitted: Vec::new(),
            };
            match gate.observe(event, &mut ctx) {
                Ok(mut gate_findings) => {
                    for mut rec in ctx.emitted {
                        if rec.trace_id.is_none() {
                            rec.trace_id = trace_id.clone();
                        }
                        if rec.channel.is_none() {
                            rec.channel = Some(Enforcement::ManagedDispatch);
                        }
                        let _ = self.store.append_record(&rec);
                    }
                    findings.append(&mut gate_findings);
                }
                Err(err) => {
                    let _ = self.store.append_observation(
                        "gate_error",
                        &json!({
                            "gate": gate.descriptor().name,
                            "error": err.to_string(),
                            "traceId": trace_id,
                        }),
                        event.ts_ms,
                    );
                    findings.push(AorFinding::new(
                        gate.descriptor().name,
                        AorSeverity::Warn,
                        format!("gate error: {err}"),
                    ));
                }
            }
        }
        let verdict = AorVerdict::of(&findings);
        Ok(BoundaryEvaluation { verdict, findings })
    }
}

/// Truthful terminal or active outcome classification of a `<S0, St, S*>`
/// trajectory for read-only trajectory projections.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeTruth {
    VerifiedClosed,
    ActiveInProgress,
    BlockedWaiting,
    RefusedUnverified,
    RefusedLoopBreaker,
    BaselineRegressed,
    Abandoned,
}

/// Immutable `(S0 -> S*, outcome_truth)` trajectory snapshot projected across
/// `Telostate` and `AgentOps-Runtime` SQLite ledgers without mutating state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelosTrajectoryProjection {
    pub telos_id: String,
    pub trace_id: String,
    pub origin: OriginState,
    pub telos: TelosSpec,
    pub anchor: AnchorProjection,
    pub working_rewind_count: u32,
    pub outcome_truth: OutcomeTruth,
    pub verification_artifacts: Vec<EvidenceRef>,
    pub gate_records: Vec<AorRecord>,
    pub archived_epochs: Vec<ArchivedEpoch>,
}

/// Read-only trajectory projection interface over `Telostate` and `AOR` ledgers.
///
/// Implementations MUST remain strictly side-effect-free over both `Telostate`
/// and `AOR` ledgers.
pub trait TelosTrajectoryObservationSource: Send + Sync {
    fn project_telos_trajectory(
        &self,
        telos_id: &str,
        trace_id: Option<&str>,
        record_limit: usize,
    ) -> Result<Option<TelosTrajectoryProjection>>;
}

/// Unified durable governance authority pairing `Telostate` `<S0, St, S*>`
/// custody with `AgentOps-Runtime` (`AOR`) boundary gates and read-only
/// trajectory projection.
pub struct GovernanceHub {
    custodian: Mutex<TelosCustodian>,
    aor_store: Arc<SqliteAorStore>,
    aor_artifacts: Arc<dyn ArtifactSink>,
    aor_engine: AgentOpsBoundaryEngine,
    policy: Mutex<BoundaryLoopPolicy>,
    root_dir: Option<PathBuf>,
}

impl fmt::Debug for GovernanceHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GovernanceHub")
            .field("root_dir", &self.root_dir)
            .finish_non_exhaustive()
    }
}

impl GovernanceHub {
    /// Open or initialize the SQLite WAL governance stores under
    /// `<portable_root>/client-state/governance/` with `0700` directory permissions.
    pub fn open_for_portable_root(portable_root: &Path) -> Result<Arc<Self>> {
        let client_state = portable_root.join("client-state");
        ensure_private_dir(&client_state)?;
        let gov_dir = client_state.join("governance");
        ensure_private_dir(&gov_dir)?;
        let artifacts_dir = gov_dir.join("artifacts");
        ensure_private_dir(&artifacts_dir)?;

        let telos_store = telostate::store::Store::open(gov_dir.join("telostate.sqlite3"))
            .map_err(|e| anyhow!("telostate_open_failed: {e}"))?;
        let aor_store = Arc::new(SqliteAorStore::open(&gov_dir.join("agentops.sqlite3"))?);
        let aor_artifacts: Arc<dyn ArtifactSink> =
            Arc::new(aor::fs::FsArtifacts::new(artifacts_dir));
        let aor_engine =
            AgentOpsBoundaryEngine::new(Arc::clone(&aor_store), Arc::clone(&aor_artifacts));

        Ok(Arc::new(Self {
            custodian: Mutex::new(TelosCustodian::new(telos_store)),
            aor_store,
            aor_artifacts,
            aor_engine,
            policy: Mutex::new(BoundaryLoopPolicy::default()),
            root_dir: Some(gov_dir),
        }))
    }

    /// Open an isolated in-memory governance hub for hermetic unit tests.
    pub fn open_in_memory() -> Result<Arc<Self>> {
        let telos_store = telostate::store::Store::open_in_memory()
            .map_err(|e| anyhow!("telostate_open_in_memory_failed: {e}"))?;
        let aor_store = Arc::new(SqliteAorStore::open_in_memory()?);
        let aor_artifacts: Arc<dyn ArtifactSink> = Arc::new(aor::mem::MemArtifacts::new());
        let aor_engine =
            AgentOpsBoundaryEngine::new(Arc::clone(&aor_store), Arc::clone(&aor_artifacts));

        Ok(Arc::new(Self {
            custodian: Mutex::new(TelosCustodian::new(telos_store)),
            aor_store,
            aor_artifacts,
            aor_engine,
            policy: Mutex::new(BoundaryLoopPolicy::default()),
            root_dir: None,
        }))
    }

    pub fn policy(&self) -> BoundaryLoopPolicy {
        *self.policy.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_policy(&self, policy: BoundaryLoopPolicy) {
        *self.policy.lock().unwrap_or_else(|p| p.into_inner()) = policy;
    }

    pub fn aor_store(&self) -> &Arc<SqliteAorStore> {
        &self.aor_store
    }

    pub fn aor_artifacts(&self) -> &Arc<dyn ArtifactSink> {
        &self.aor_artifacts
    }

    pub fn dispatch_aor_event(&self, event: &AorEvent) -> Result<BoundaryEvaluation> {
        self.aor_engine.dispatch(event)
    }

    // -------------------------------------------------------------------------
    // Telostate `<Origin S0, Working St, Telos S*>` Custody Operations
    // -------------------------------------------------------------------------

    pub fn create_triad(&self, req: CreateTriadRequest) -> Result<TriadRecord> {
        let telos_id = req.telos_id.clone();
        let objective = req.objective.clone();
        let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        let rec = guard.create_triad(req).map_err(map_telostate_error)?;
        drop(guard);
        let _ = self.aor_store.upsert_todo(&AorTodo {
            id: telos_id,
            title: objective,
            state: "in_progress".to_owned(),
            owner: None,
            updated_ms: aor::now_ms(),
            detail: json!({ "epoch": rec.origin.epoch }),
        });
        Ok(rec)
    }

    pub fn get_triad(&self, telos_id: &str) -> Result<Option<TriadRecord>> {
        let guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        match guard.store.get_triad(telos_id) {
            Ok(rec) => Ok(Some(rec)),
            Err(TelostateError::NotFound(_)) => Ok(None),
            Err(other) => Err(map_telostate_error(other)),
        }
    }

    pub fn list_archived_epochs(&self, telos_id: &str) -> Result<Vec<ArchivedEpoch>> {
        let guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .store
            .list_archives(telos_id)
            .map_err(map_telostate_error)
    }

    pub fn patch_working(&self, req: PatchWorkingRequest) -> Result<TriadRecord> {
        let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        let rec = guard.patch_working(req).map_err(map_telostate_error)?;
        drop(guard);
        let todo_state = match rec.status {
            TriadStatus::Waiting => "blocked",
            TriadStatus::Closed => "done",
            TriadStatus::Abandoned => "abandoned",
            TriadStatus::Active => "in_progress",
        };
        let existing_detail = self
            .aor_store
            .todos(None)
            .ok()
            .and_then(|todos| todos.into_iter().find(|t| t.id == rec.telos_id))
            .map(|t| t.detail)
            .unwrap_or_else(|| json!({}));
        let _ = self.aor_store.upsert_todo(&AorTodo {
            id: rec.telos_id.clone(),
            title: rec.telos.objective.clone(),
            state: todo_state.to_owned(),
            owner: None,
            updated_ms: aor::now_ms(),
            detail: existing_detail,
        });
        Ok(rec)
    }

    pub fn record_evidence(&self, req: RecordEvidenceRequest) -> Result<TriadRecord> {
        let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        guard.record_evidence(req).map_err(map_telostate_error)
    }

    pub fn rewind_to_origin(&self, req: RewindRequest) -> Result<TriadRecord> {
        let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        guard.rewind_to_origin(req).map_err(map_telostate_error)
    }

    pub fn advance_epoch(&self, req: AdvanceEpochRequest) -> Result<TriadRecord> {
        let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        guard.advance_epoch(req).map_err(map_telostate_error)
    }

    pub fn export_anchor(&self, telos_id: &str) -> Result<Option<AnchorProjection>> {
        let guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        match guard.export_anchor(telos_id) {
            Ok(anchor) => Ok(Some(anchor)),
            Err(TelostateError::NotFound(_)) => Ok(None),
            Err(other) => Err(map_telostate_error(other)),
        }
    }

    /// Format a compact, deterministic `<Origin S0, Working St, Telos S*>`
    /// anchor header for Prism `workcard` context packets when a triad is
    /// registered for `telos_id`. Returns `Ok(None)` when no triad is registered
    /// so ungoverned rooms retain byte-identical prompt packets.
    pub fn format_anchor_context(&self, telos_id: &str) -> Result<Option<String>> {
        let Some(anchor) = self.export_anchor(telos_id)? else {
            return Ok(None);
        };
        let baseline = anchor.baseline_ref.as_deref().unwrap_or("none");
        let pending = if anchor.unsatisfied_conditions.is_empty() {
            "none".to_owned()
        } else {
            anchor.unsatisfied_conditions.join(", ")
        };
        Ok(Some(format!(
            "[Room Telos Anchor — epoch {} | status {}]\nOrigin (S0): {} (baseline: {baseline})\nWorking (St): {}\nTelos (S*): {} (unsatisfied: {pending})\n[End Room Telos Anchor]",
            anchor.epoch,
            anchor.status.as_str(),
            anchor.origin_hint,
            anchor.working_summary,
            anchor.goal_hint,
        )))
    }

    // -------------------------------------------------------------------------
    // AgentOps-Runtime Boundary Gates (Idle-Spin, Retry Circuit, Verify/Close)
    // -------------------------------------------------------------------------

    fn idle_spin_key(
        boundary: BoundaryKind,
        scope_id: &str,
        target_id: &str,
        task_fingerprint: &str,
    ) -> String {
        format!(
            "idle_spin.{}.{}.{}.{}",
            boundary.as_str(),
            sanitize_key(scope_id),
            sanitize_key(target_id),
            sanitize_key(task_fingerprint)
        )
    }

    fn retry_circuit_prefix(boundary: BoundaryKind, scope_id: &str, target_id: &str) -> String {
        format!(
            "retry_circuit.{}.{}.{}",
            boundary.as_str(),
            sanitize_key(scope_id),
            sanitize_key(target_id)
        )
    }

    fn retry_circuit_key(
        boundary: BoundaryKind,
        scope_id: &str,
        target_id: &str,
        failure_code: &str,
    ) -> String {
        format!(
            "{}.{}",
            Self::retry_circuit_prefix(boundary, scope_id, target_id),
            sanitize_key(failure_code)
        )
    }

    /// Check before starting a `workcard` or workflow node turn whether an
    /// outer idle-spin or retry-loop circuit breaker is currently open.
    pub fn check_boundary_admission(
        &self,
        boundary: BoundaryKind,
        scope_id: &str,
        target_id: &str,
        task_fingerprint: &str,
        trace_id: Option<&str>,
    ) -> Result<BoundaryEvaluation> {
        self.check_boundary_admission_at(
            boundary,
            scope_id,
            target_id,
            task_fingerprint,
            trace_id,
            aor::now_ms(),
        )
    }

    /// Deterministic timestamp variant of [`Self::check_boundary_admission`].
    pub fn check_boundary_admission_at(
        &self,
        boundary: BoundaryKind,
        scope_id: &str,
        target_id: &str,
        task_fingerprint: &str,
        trace_id: Option<&str>,
        now: u64,
    ) -> Result<BoundaryEvaluation> {
        let policy = self.policy();
        let cooldown_start = now.saturating_sub(policy.cooldown_ms);
        let trace = trace_id.unwrap_or(scope_id);

        let spin_fired = format!(
            "{}:__fired",
            Self::idle_spin_key(boundary, scope_id, target_id, task_fingerprint)
        );
        if self
            .aor_store
            .counter_count(&spin_fired, cooldown_start)
            .map_err(|e| anyhow!("aor_counter_failed: {e}"))?
            > 0
        {
            let msg = format!(
                "{} boundary refused for {}: idle-spin circuit active ({} consecutive no-progress turns)",
                boundary.as_str(),
                target_id,
                policy.idle_spin_limit
            );
            let finding = AorFinding::coded(
                "idle-spin",
                AorSeverity::High,
                codes::IDLE_SPIN_EXCEEDED,
                msg.clone(),
            );
            let _ = self.aor_store.append_record(&AorRecord {
                id: 0,
                ts_ms: now,
                gate: "idle-spin".to_owned(),
                channel: Some(Enforcement::ManagedDispatch),
                severity: AorSeverity::High,
                summary: msg,
                artifact: None,
                trace_id: Some(trace.to_owned()),
            });
            return Ok(BoundaryEvaluation {
                verdict: AorVerdict::Refuse,
                findings: vec![finding],
            });
        }

        let retry_active_marker = format!(
            "{}:__circuit_open",
            Self::retry_circuit_prefix(boundary, scope_id, target_id)
        );
        if self
            .aor_store
            .counter_count(&retry_active_marker, cooldown_start)
            .map_err(|e| anyhow!("aor_counter_failed: {e}"))?
            > 0
        {
            let msg = format!(
                "{} boundary refused for {}: retry-loop circuit breaker open",
                boundary.as_str(),
                target_id
            );
            let finding = AorFinding::coded(
                "retry-circuit",
                AorSeverity::High,
                codes::RETRY_CIRCUIT_OPEN,
                msg.clone(),
            );
            let _ = self.aor_store.append_record(&AorRecord {
                id: 0,
                ts_ms: now,
                gate: "retry-circuit".to_owned(),
                channel: Some(Enforcement::ManagedDispatch),
                severity: AorSeverity::High,
                summary: msg,
                artifact: None,
                trace_id: Some(trace.to_owned()),
            });
            return Ok(BoundaryEvaluation {
                verdict: AorVerdict::Refuse,
                findings: vec![finding],
            });
        }

        Ok(BoundaryEvaluation {
            verdict: AorVerdict::Allow,
            findings: Vec::new(),
        })
    }

    /// Observe one completed outer `workcard` or workflow node step and apply
    /// `AgentOps-Runtime` idle-spin and retry-loop circuit breakers.
    pub fn observe_boundary_step(&self, step: &BoundaryStepReport) -> Result<BoundaryEvaluation> {
        let policy = self.policy();
        let trace = step
            .trace_id
            .as_deref()
            .unwrap_or(step.scope_id.as_str())
            .to_owned();
        let event = AorEvent {
            kind: AorEventKind::ToolCall,
            detail: json!({
                "tool": format!("boundary.{}", step.boundary.as_str()),
                "args": {
                    "scopeId": step.scope_id,
                    "targetId": step.target_id,
                    "taskFingerprint": step.task_fingerprint,
                },
                "succeeded": step.succeeded,
                "madeProgress": step.made_progress,
                "failureCode": step.failure_code,
                "traceId": trace,
            }),
            ts_ms: step.ts_ms,
        };
        let mut eval = self.aor_engine.dispatch(&event)?;

        let spin_key = Self::idle_spin_key(
            step.boundary,
            &step.scope_id,
            &step.target_id,
            &step.task_fingerprint,
        );

        if !step.succeeded {
            let code = step.failure_code.as_deref().unwrap_or("turn_failed");
            let retry_key =
                Self::retry_circuit_key(step.boundary, &step.scope_id, &step.target_id, code);
            let threshold = AorThreshold::new(
                policy.retry_circuit_limit,
                policy.window_ms,
                policy.cooldown_ms,
            );
            let tripped = threshold
                .hit(self.aor_store.as_ref(), &retry_key, step.ts_ms)
                .map_err(|e| anyhow!("aor_threshold_failed: {e}"))?;
            let circuit_open_marker = format!(
                "{}:__circuit_open",
                Self::retry_circuit_prefix(step.boundary, &step.scope_id, &step.target_id)
            );
            let already_open = self
                .aor_store
                .counter_count(
                    &circuit_open_marker,
                    step.ts_ms.saturating_sub(policy.cooldown_ms),
                )
                .map_err(|e| anyhow!("aor_counter_failed: {e}"))?
                > 0;
            if tripped || already_open {
                if tripped {
                    let _ = self.aor_store.counter_hit(&circuit_open_marker, step.ts_ms);
                }
                let msg = format!(
                    "retry-loop circuit breaker tripped on {} boundary for {} (failure `{code}`, limit {})",
                    step.boundary.as_str(),
                    step.target_id,
                    policy.retry_circuit_limit
                );
                let _ = self.aor_store.append_record(&AorRecord {
                    id: 0,
                    ts_ms: step.ts_ms,
                    gate: "retry-circuit".to_owned(),
                    channel: Some(Enforcement::ManagedDispatch),
                    severity: AorSeverity::High,
                    summary: msg.clone(),
                    artifact: None,
                    trace_id: Some(trace),
                });
                eval.findings.push(AorFinding::coded(
                    "retry-circuit",
                    AorSeverity::High,
                    codes::RETRY_CIRCUIT_OPEN,
                    msg,
                ));
                eval.verdict = AorVerdict::of(&eval.findings);
            }
            return Ok(eval);
        }

        if !step.made_progress {
            let threshold =
                AorThreshold::new(policy.idle_spin_limit, policy.window_ms, policy.cooldown_ms);
            let tripped = threshold
                .hit(self.aor_store.as_ref(), &spin_key, step.ts_ms)
                .map_err(|e| anyhow!("aor_threshold_failed: {e}"))?;
            let already_open = self
                .aor_store
                .counter_count(
                    &format!("{spin_key}:__fired"),
                    step.ts_ms.saturating_sub(policy.cooldown_ms),
                )
                .map_err(|e| anyhow!("aor_counter_failed: {e}"))?
                > 0;
            if tripped || already_open {
                let msg = format!(
                    "continuous no-progress idle-spin detected on {} boundary for {} (limit {})",
                    step.boundary.as_str(),
                    step.target_id,
                    policy.idle_spin_limit
                );
                let _ = self.aor_store.append_record(&AorRecord {
                    id: 0,
                    ts_ms: step.ts_ms,
                    gate: "idle-spin".to_owned(),
                    channel: Some(Enforcement::ManagedDispatch),
                    severity: AorSeverity::High,
                    summary: msg.clone(),
                    artifact: None,
                    trace_id: Some(trace),
                });
                eval.findings.push(AorFinding::coded(
                    "idle-spin",
                    AorSeverity::High,
                    codes::IDLE_SPIN_EXCEEDED,
                    msg,
                ));
                eval.verdict = AorVerdict::of(&eval.findings);
            }
            return Ok(eval);
        }

        // Genuine progress resets pre-trip idle-spin accumulation for this task.
        let _ = self.aor_store.reset_streak_counter(&spin_key);
        Ok(eval)
    }

    /// Record a verification run through [`aor_verify::VerifyGate`], persisting
    /// `VerificationEvidence` in the `ArtifactSink` and returning its digest.
    pub fn record_verification(
        &self,
        task_id: &str,
        command: &str,
        head_sha: &str,
        result: &str,
        trace_id: Option<&str>,
    ) -> Result<VerificationOutcome> {
        let trace = trace_id.unwrap_or(task_id);
        let event = AorEvent::new(
            AorEventKind::Verify,
            json!({
                "task": task_id,
                "command": command,
                "head_sha": head_sha,
                "result": result,
                "traceId": trace,
            }),
        );
        let eval = self.aor_engine.dispatch(&event)?;
        let artifact = eval
            .findings
            .iter()
            .find(|f| f.code.as_deref() == Some(aor_verify::codes::EVIDENCE_BOUND))
            .and_then(|f| f.artifact.clone());
        let sha256 = artifact
            .as_deref()
            .and_then(|id| self.aor_artifacts.read(id).ok())
            .map(|bytes| aor::sha256_hex(&bytes));
        let passed = aor::verification_passed(result) && !eval.refused() && sha256.is_some();

        if let (Some(art), Some(digest)) = (&artifact, &sha256) {
            let existing = self
                .aor_store
                .todos(None)
                .ok()
                .and_then(|todos| todos.into_iter().find(|t| t.id == task_id));
            let title = existing
                .as_ref()
                .map(|t| t.title.clone())
                .unwrap_or_else(|| task_id.to_owned());
            let state = existing
                .as_ref()
                .map(|t| t.state.clone())
                .unwrap_or_else(|| "in_progress".to_owned());
            let mut detail = existing
                .map(|t| t.detail)
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            detail["latestVerification"] = json!({
                "artifact": art,
                "sha256": digest,
                "headSha": head_sha,
                "passed": passed,
            });
            let _ = self.aor_store.upsert_todo(&AorTodo {
                id: task_id.to_owned(),
                title,
                state,
                owner: None,
                updated_ms: event.ts_ms,
                detail,
            });
        }

        Ok(VerificationOutcome {
            verdict: eval.verdict,
            findings: eval.findings,
            artifact,
            sha256,
            head_sha: head_sha.to_owned(),
            passed,
        })
    }

    fn latest_verification_ref(&self, task_id: &str) -> Option<EvidenceRef> {
        let todos = self.aor_store.todos(None).ok()?;
        let todo = todos.into_iter().find(|t| t.id == task_id)?;
        EvidenceRef::from_value(todo.detail.get("latestVerification")?)
    }

    /// Evaluate [`aor_close::CloseGate`] on an outer completion claim.
    pub fn evaluate_close(
        &self,
        todo_id: &str,
        evidence: Option<&EvidenceRef>,
        head_sha: Option<&str>,
        trace_id: Option<&str>,
    ) -> Result<BoundaryEvaluation> {
        let trace = trace_id.unwrap_or(todo_id);
        let mut detail = json!({
            "todo_id": todo_id,
            "traceId": trace,
        });
        if let Some(ev) = evidence {
            detail["verify_artifact"] = json!(ev.artifact);
            if let Some(sha) = &ev.sha256 {
                detail["verify_sha256"] = json!(sha);
            }
        }
        if let Some(head) = head_sha {
            detail["head_sha"] = json!(head);
        }
        let event = AorEvent::new(AorEventKind::Close, detail);
        self.aor_engine.dispatch(&event)
    }

    /// Attempt to close a governed `<Origin S0, Working St, Telos S*>` triad,
    /// enforcing **both**:
    /// 1. `Telostate` non-regression of `S0` (`baseline_regressed == false`) and
    ///    observable evidence satisfaction across every `S*` `ClosureCondition`,
    /// 2. `AgentOps-Runtime` `CloseGate` verification evidence integrity
    ///    (`VerificationEvidence` present in `ArtifactSink`, sha256 verified,
    ///    task/HEAD matched, and `is_passing() == true`).
    pub fn try_close_governed_triad(
        &self,
        telos_id: &str,
        verify_evidence: Option<&EvidenceRef>,
        head_sha: Option<&str>,
        baseline_regressed: bool,
        trace_id: Option<&str>,
    ) -> Result<TriadRecord> {
        let trace = trace_id.unwrap_or(telos_id);
        let triad = self
            .get_triad(telos_id)?
            .ok_or_else(|| anyhow!("telostate_not_found:{telos_id}"))?;

        if baseline_regressed {
            let _ = self.aor_store.append_record(&AorRecord {
                id: 0,
                ts_ms: aor::now_ms(),
                gate: "telos".to_owned(),
                channel: Some(Enforcement::ManagedDispatch),
                severity: AorSeverity::High,
                summary: format!(
                    "baseline regression against epoch {} S0",
                    triad.origin.epoch
                ),
                artifact: triad.origin.baseline_ref.clone(),
                trace_id: Some(trace.to_owned()),
            });
            let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
            return guard
                .try_close(TryCloseRequest {
                    telos_id: telos_id.to_owned(),
                    baseline_regressed: true,
                })
                .map_err(map_telostate_error);
        }

        // First validate that every Telos S* closure condition carries observable evidence,
        // so missing condition evidence surfaces deterministically before or alongside AOR CloseGate.
        let missing_conditions: Vec<String> = triad
            .telos
            .conditions
            .iter()
            .filter(|c| {
                !c.satisfied
                    || c.evidence_ref
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty())
            })
            .map(|c| c.condition_id.clone())
            .collect();
        if !missing_conditions.is_empty() {
            let _ = self.aor_store.append_record(&AorRecord {
                id: 0,
                ts_ms: aor::now_ms(),
                gate: "telos".to_owned(),
                channel: Some(Enforcement::ManagedDispatch),
                severity: AorSeverity::High,
                summary: format!(
                    "unsatisfied closure conditions for {telos_id}: {}",
                    missing_conditions.join(", ")
                ),
                artifact: None,
                trace_id: Some(trace.to_owned()),
            });
            return Err(anyhow!(
                "telostate_unsatisfied_conditions:{}",
                missing_conditions.join(",")
            ));
        }

        // Resolve verification evidence for AOR CloseGate: explicit caller ref ->
        // condition carrying a `verify/...` artifact + digest -> latest recorded run.
        let inferred_from_condition = triad.telos.conditions.iter().find_map(|c| {
            let art = c.evidence_ref.as_deref()?.trim();
            art.starts_with("verify/")
                .then(|| EvidenceRef::new(art.to_owned(), c.evidence_digest.clone()))
        });
        let latest = self.latest_verification_ref(telos_id);
        let effective_evidence = verify_evidence
            .cloned()
            .or(inferred_from_condition)
            .or(latest);

        let close_eval =
            self.evaluate_close(telos_id, effective_evidence.as_ref(), head_sha, Some(trace))?;
        if close_eval.refused() {
            let code = close_eval
                .primary_rejection_code()
                .unwrap_or(aor_close::codes::VERIFICATION_MISSING);
            let _ = self.aor_store.append_record(&AorRecord {
                id: 0,
                ts_ms: aor::now_ms(),
                gate: "close".to_owned(),
                channel: Some(Enforcement::ManagedDispatch),
                severity: AorSeverity::High,
                summary: format!("close refused for {telos_id}: {code}"),
                artifact: effective_evidence.as_ref().map(|e| e.artifact.clone()),
                trace_id: Some(trace.to_owned()),
            });
            return Err(anyhow!("aor_close_refused:{code}"));
        }

        let mut guard = self.custodian.lock().unwrap_or_else(|p| p.into_inner());
        let closed = guard
            .try_close(TryCloseRequest {
                telos_id: telos_id.to_owned(),
                baseline_regressed: false,
            })
            .map_err(map_telostate_error)?;
        drop(guard);

        let _ = self.aor_store.upsert_todo(&AorTodo {
            id: telos_id.to_owned(),
            title: closed.telos.objective.clone(),
            state: "done".to_owned(),
            owner: None,
            updated_ms: aor::now_ms(),
            detail: json!({
                "epoch": closed.origin.epoch,
                "verifiedArtifact": effective_evidence.map(|e| e.artifact),
            }),
        });
        Ok(closed)
    }
}

impl TelosTrajectoryObservationSource for GovernanceHub {
    fn project_telos_trajectory(
        &self,
        telos_id: &str,
        trace_id: Option<&str>,
        record_limit: usize,
    ) -> Result<Option<TelosTrajectoryProjection>> {
        let Some(triad) = self.get_triad(telos_id)? else {
            return Ok(None);
        };
        let Some(anchor) = self.export_anchor(telos_id)? else {
            return Ok(None);
        };
        let archived_epochs = self.list_archived_epochs(telos_id)?;
        let effective_trace = trace_id.unwrap_or(telos_id);
        let gate_records = self
            .aor_store
            .records_by_trace(effective_trace, record_limit.max(1))
            .map_err(|e| anyhow!("aor_records_by_trace_failed: {e}"))?;

        let mut verification_artifacts = Vec::new();
        for cond in &triad.telos.conditions {
            if let Some(art) = cond
                .evidence_ref
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let candidate = EvidenceRef::new(art.to_owned(), cond.evidence_digest.clone());
                if !verification_artifacts.contains(&candidate) {
                    verification_artifacts.push(candidate);
                }
            }
        }
        for rec in &gate_records {
            if rec.gate == "verify"
                && let Some(art) = rec.artifact.as_deref()
            {
                let sha256 = self
                    .aor_artifacts
                    .read(art)
                    .ok()
                    .map(|bytes| aor::sha256_hex(&bytes));
                let candidate = EvidenceRef::new(art.to_owned(), sha256);
                if !verification_artifacts
                    .iter()
                    .any(|existing| existing.artifact == candidate.artifact)
                {
                    verification_artifacts.push(candidate);
                }
            }
        }

        let outcome_truth = match triad.status {
            TriadStatus::Closed => OutcomeTruth::VerifiedClosed,
            TriadStatus::Abandoned => OutcomeTruth::Abandoned,
            TriadStatus::Waiting => OutcomeTruth::BlockedWaiting,
            TriadStatus::Active => {
                if let Some(high) = gate_records
                    .iter()
                    .find(|r| r.severity == AorSeverity::High)
                {
                    if high.gate == "telos" && high.summary.contains("baseline regression") {
                        OutcomeTruth::BaselineRegressed
                    } else if matches!(high.gate.as_str(), "idle-spin" | "retry-circuit") {
                        OutcomeTruth::RefusedLoopBreaker
                    } else {
                        OutcomeTruth::RefusedUnverified
                    }
                } else {
                    OutcomeTruth::ActiveInProgress
                }
            }
        };

        Ok(Some(TelosTrajectoryProjection {
            telos_id: triad.telos_id,
            trace_id: effective_trace.to_owned(),
            origin: triad.origin,
            telos: triad.telos,
            anchor,
            working_rewind_count: triad.working.rewind_count,
            outcome_truth,
            verification_artifacts,
            gate_records,
            archived_epochs,
        }))
    }
}

fn sanitize_key(raw: &str) -> String {
    let out: String = raw
        .chars()
        .take(96)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "default".to_owned()
    } else {
        out
    }
}

pub fn map_telostate_error(err: TelostateError) -> anyhow::Error {
    match err {
        TelostateError::OriginImmutable(id) => anyhow!("telostate_origin_immutable:{id}"),
        TelostateError::UnsatisfiedConditions(ids) => {
            anyhow!("telostate_unsatisfied_conditions:{}", ids.join(","))
        }
        TelostateError::EvidenceRequired(id) => anyhow!("telostate_evidence_required:{id}"),
        TelostateError::BaselineRegression(id) => anyhow!("telostate_baseline_regression:{id}"),
        TelostateError::NotFound(what) => anyhow!("telostate_not_found:{what}"),
        TelostateError::TerminalState { id, status } => {
            anyhow!("telostate_terminal_state:{id}:{status}")
        }
        TelostateError::InvalidArgument(msg) => anyhow!("telostate_invalid_argument:{msg}"),
        TelostateError::Storage(e) => anyhow!("telostate_sqlite_error:{e}"),
        TelostateError::Serialization(e) => anyhow!("telostate_json_error:{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn telostate_triad_enforces_lru_working_slots_rewind_evidence_closure_and_telos_trajectory_projection()
     {
        let dir = tempfile::tempdir().unwrap();
        ensure_private_dir(dir.path()).unwrap();
        let hub = GovernanceHub::open_for_portable_root(dir.path()).unwrap();

        let created = hub
            .create_triad(CreateTriadRequest {
                telos_id: "room:prism-alpha".into(),
                origin_summary: "Workspace clean at baseline commit 0123456abcdef".into(),
                baseline_ref: Some("0123456abcdef".into()),
                invariants: vec!["CLI-JSONRPC-CONTRACT unchanged".into()],
                objective: "Deliver governed workcard patch with passing tests".into(),
                conditions: vec![
                    ConditionInput {
                        condition_id: "unit-tests".into(),
                        description: "Targeted unit suite passes".into(),
                    },
                    ConditionInput {
                        condition_id: "diff-scoped".into(),
                        description: "Changes remain inside allowedPaths".into(),
                    },
                ],
                initial_focus: Some("Inspect target module".into()),
                max_working_slots: Some(2),
            })
            .unwrap();
        assert_eq!(created.origin.epoch, 1);
        assert_eq!(created.status, TriadStatus::Active);

        // Duplicate create within epoch is refused (`OriginImmutable`).
        let dup = hub
            .create_triad(CreateTriadRequest {
                telos_id: "room:prism-alpha".into(),
                origin_summary: "overwrite attempt".into(),
                baseline_ref: None,
                invariants: vec![],
                objective: "other".into(),
                conditions: vec![ConditionInput {
                    condition_id: "c".into(),
                    description: "d".into(),
                }],
                initial_focus: None,
                max_working_slots: None,
            })
            .unwrap_err();
        assert!(dup.to_string().starts_with("telostate_origin_immutable:"));

        // Bounded LRU working slots (`max_slots = 2`) evict oldest slot deterministically.
        for (k, v) in [("s1", "v1"), ("s2", "v2"), ("s3", "v3")] {
            let mut put_slots = BTreeMap::new();
            put_slots.insert(k.to_owned(), v.to_owned());
            hub.patch_working(PatchWorkingRequest {
                telos_id: "room:prism-alpha".into(),
                focus: Some(format!("step {k}")),
                set_blocker: None,
                put_slots,
                drop_slots: vec![],
            })
            .unwrap();
        }
        let after_lru = hub.get_triad("room:prism-alpha").unwrap().unwrap();
        assert_eq!(after_lru.working.slots.len(), 2);
        assert!(!after_lru.working.slots.contains_key("s1"));
        assert!(after_lru.working.slots.contains_key("s2"));
        assert!(after_lru.working.slots.contains_key("s3"));

        // Closing without condition evidence is refused (`telostate_unsatisfied_conditions`).
        let err = hub
            .try_close_governed_triad("room:prism-alpha", None, Some("0123456abcdef"), false, None)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("telostate_unsatisfied_conditions:unit-tests,diff-scoped"),
            "unexpected: {err}"
        );

        // Rewind to origin clears drifted working slots while preserving immutable S0.
        let rewound = hub
            .rewind_to_origin(RewindRequest {
                telos_id: "room:prism-alpha".into(),
                reason: "discard speculative working drift".into(),
                clear_condition_evidence: false,
            })
            .unwrap();
        assert!(rewound.working.slots.is_empty());
        assert_eq!(rewound.working.rewind_count, 1);
        assert_eq!(
            rewound.origin.summary,
            "Workspace clean at baseline commit 0123456abcdef"
        );

        // Satisfy Telos conditions without AOR verification evidence -> CloseGate refuses!
        hub.record_evidence(RecordEvidenceRequest {
            telos_id: "room:prism-alpha".into(),
            condition_id: "diff-scoped".into(),
            evidence_ref: "sandbox:diff/in-scope".into(),
            evidence_digest: None,
        })
        .unwrap();
        hub.record_evidence(RecordEvidenceRequest {
            telos_id: "room:prism-alpha".into(),
            condition_id: "unit-tests".into(),
            evidence_ref: "pending:unverified".into(),
            evidence_digest: None,
        })
        .unwrap();

        let unverified = hub
            .try_close_governed_triad("room:prism-alpha", None, Some("0123456abcdef"), false, None)
            .unwrap_err();
        assert_eq!(
            unverified.to_string(),
            "aor_close_refused:close.verification_missing"
        );

        // Projection before verification reports `RefusedUnverified` without mutating state.
        let snap_refused = hub
            .project_telos_trajectory("room:prism-alpha", None, 32)
            .unwrap()
            .unwrap();
        assert_eq!(snap_refused.outcome_truth, OutcomeTruth::RefusedUnverified);

        // Record real AOR verification evidence (`EventKind::Verify`) and bind to `unit-tests`.
        let verify_out = hub
            .record_verification(
                "room:prism-alpha",
                "cargo test -p licoup-conversation",
                "0123456abcdef",
                "pass",
                None,
            )
            .unwrap();
        assert!(verify_out.passed);
        let art = verify_out.artifact.clone().unwrap();
        let digest = verify_out.sha256.clone().unwrap();

        hub.record_evidence(RecordEvidenceRequest {
            telos_id: "room:prism-alpha".into(),
            condition_id: "unit-tests".into(),
            evidence_ref: art.clone(),
            evidence_digest: Some(digest.clone()),
        })
        .unwrap();

        // Baseline regression still refuses closure even when evidence exists.
        let regressed = hub
            .try_close_governed_triad("room:prism-alpha", None, Some("0123456abcdef"), true, None)
            .unwrap_err();
        assert!(
            regressed
                .to_string()
                .starts_with("telostate_baseline_regression:")
        );

        // Non-regressed close with digest-verified AOR evidence + satisfied S* conditions succeeds!
        let closed = hub
            .try_close_governed_triad("room:prism-alpha", None, Some("0123456abcdef"), false, None)
            .unwrap();
        assert_eq!(closed.status, TriadStatus::Closed);

        // Reopen from disk to prove SQLite WAL persistence across process restarts,
        // advance epoch to archive epoch 1, and inspect the read-only trajectory projection.
        let reopened = GovernanceHub::open_for_portable_root(dir.path()).unwrap();
        let closed_proj = reopened
            .project_telos_trajectory("room:prism-alpha", None, 64)
            .unwrap()
            .unwrap();
        assert_eq!(closed_proj.outcome_truth, OutcomeTruth::VerifiedClosed);
        assert_eq!(closed_proj.working_rewind_count, 1);
        assert!(
            closed_proj
                .verification_artifacts
                .iter()
                .any(|e| e.artifact == art && e.sha256.as_deref() == Some(digest.as_str()))
        );
        assert!(
            closed_proj
                .gate_records
                .iter()
                .any(|r| r.gate == "close" && r.summary.contains("verified"))
        );

        let epoch2 = reopened
            .advance_epoch(AdvanceEpochRequest {
                telos_id: "room:prism-alpha".into(),
                new_origin_summary: "Epoch 2 baseline after wave 1".into(),
                new_baseline_ref: Some("89abcdef0123".into()),
                new_invariants: None,
                updated_objective: Some("Follow-up hardening".into()),
                replace_conditions: Some(vec![ConditionInput {
                    condition_id: "smoke".into(),
                    description: "Smoke check passes".into(),
                }]),
                carry_slot_keys: vec![],
            })
            .unwrap();
        assert_eq!(epoch2.origin.epoch, 2);
        let proj_epoch2 = reopened
            .project_telos_trajectory("room:prism-alpha", None, 64)
            .unwrap()
            .unwrap();
        assert_eq!(proj_epoch2.archived_epochs.len(), 1);
        assert_eq!(proj_epoch2.archived_epochs[0].epoch, 1);
    }

    #[test]
    fn aor_boundary_idle_spin_and_retry_circuit_breakers_trip_and_persist_trace_records() {
        let hub = GovernanceHub::open_in_memory().unwrap();
        hub.set_policy(BoundaryLoopPolicy {
            idle_spin_limit: 3,
            retry_circuit_limit: 3,
            window_ms: 60_000,
            cooldown_ms: 120_000,
        });

        // 2 no-progress steps stay allowed, then 1 genuine progress step resets the streak!
        for t in [1_000u64, 2_000] {
            let eval = hub
                .observe_boundary_step(&BoundaryStepReport {
                    boundary: BoundaryKind::Workcard,
                    scope_id: "room-1".into(),
                    target_id: "codex".into(),
                    task_fingerprint: "task-fp-1".into(),
                    succeeded: true,
                    made_progress: false,
                    failure_code: None,
                    trace_id: Some("trace-spin".into()),
                    ts_ms: t,
                })
                .unwrap();
            assert!(!eval.refused());
        }
        let reset = hub
            .observe_boundary_step(&BoundaryStepReport {
                boundary: BoundaryKind::Workcard,
                scope_id: "room-1".into(),
                target_id: "codex".into(),
                task_fingerprint: "task-fp-1".into(),
                succeeded: true,
                made_progress: true,
                failure_code: None,
                trace_id: Some("trace-spin".into()),
                ts_ms: 3_000,
            })
            .unwrap();
        assert!(!reset.refused());

        // Now 3 consecutive no-progress steps trip `loop.idle_spin_exceeded` and block admission.
        for (idx, t) in [4_000u64, 5_000, 6_000].into_iter().enumerate() {
            let eval = hub
                .observe_boundary_step(&BoundaryStepReport {
                    boundary: BoundaryKind::Workcard,
                    scope_id: "room-1".into(),
                    target_id: "codex".into(),
                    task_fingerprint: "task-fp-1".into(),
                    succeeded: true,
                    made_progress: false,
                    failure_code: None,
                    trace_id: Some("trace-spin".into()),
                    ts_ms: t,
                })
                .unwrap();
            assert_eq!(eval.refused(), idx == 2);
            if idx == 2 {
                assert_eq!(
                    eval.primary_rejection_code(),
                    Some(codes::IDLE_SPIN_EXCEEDED)
                );
            }
        }
        let admit = hub
            .check_boundary_admission_at(
                BoundaryKind::Workcard,
                "room-1",
                "codex",
                "task-fp-1",
                Some("trace-spin"),
                6_500,
            )
            .unwrap();
        assert!(admit.refused());
        assert_eq!(
            admit.primary_rejection_code(),
            Some(codes::IDLE_SPIN_EXCEEDED)
        );

        // Retry circuit breaker trips on 3 identical failing workflow node steps.
        for (idx, t) in [10_000u64, 11_000, 12_000].into_iter().enumerate() {
            let eval = hub
                .observe_boundary_step(&BoundaryStepReport {
                    boundary: BoundaryKind::WorkflowNode,
                    scope_id: "run-99".into(),
                    target_id: "node-build".into(),
                    task_fingerprint: "cmd-fp".into(),
                    succeeded: false,
                    made_progress: false,
                    failure_code: Some("compile_failed".into()),
                    trace_id: Some("run-99".into()),
                    ts_ms: t,
                })
                .unwrap();
            assert_eq!(eval.refused(), idx == 2);
            if idx == 2 {
                assert_eq!(
                    eval.primary_rejection_code(),
                    Some(codes::RETRY_CIRCUIT_OPEN)
                );
            }
        }
        let retry_admit = hub
            .check_boundary_admission_at(
                BoundaryKind::WorkflowNode,
                "run-99",
                "node-build",
                "cmd-fp",
                Some("run-99"),
                12_500,
            )
            .unwrap();
        assert!(retry_admit.refused());
        assert_eq!(
            retry_admit.primary_rejection_code(),
            Some(codes::RETRY_CIRCUIT_OPEN)
        );
    }
}
