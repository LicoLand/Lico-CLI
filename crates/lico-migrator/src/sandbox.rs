//! Capability-safe `wasmi` 2.0 sandbox for executing signed Wasm migrator modules.
//!
//! Security guarantees:
//! - Zero WASI, zero filesystem, zero network, zero clock/env imports.
//! - Fuel-metered execution (`Config::consume_fuel(true)`).
//! - Source DB opened strictly `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`,
//!   plus SQL statement allowlisting (`SELECT` / `WITH` / `PRAGMA table_info`).
//! - Target DB writes restricted strictly to an allowlist of canonical entity
//!   tables using idempotent `INSERT ... ON CONFLICT DO NOTHING` inside a single
//!   WAL transaction, preserving any conversations created in the current store before migration.

use crate::discovery::{DiscoveredSource, open_strict_readonly};
use crate::verify::now_ms;
use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use lico_conversation::store::{ConversationStore, published_directory};
use rusqlite::types::Value as SqlValue;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as JsonValue};
use std::collections::BTreeMap;
use std::path::Path;
use wasmi::{Caller, Config, Engine, Linker, Memory, Module, Store, TypedFunc};

const DEFAULT_FUEL_LIMIT: u64 = 500_000_000;
const MAX_LOG_ENTRIES: usize = 256;
const MAX_LOG_LINE_BYTES: usize = 512;
const MAX_QUERY_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationRunReport {
    pub domain: String,
    pub source_id: String,
    pub source_schema_version: String,
    pub patch_version: String,
    pub dry_run: bool,
    pub imported_records: i64,
    pub skipped_existing: i64,
    pub table_counts: BTreeMap<String, TableDelta>,
    pub guest_logs: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableDelta {
    pub imported: i64,
    pub skipped: i64,
}

struct TableSpec {
    name: &'static str,
    pk_col: &'static str,
    columns: &'static [&'static str],
    required: &'static [&'static str],
}

const ALLOWED_TABLES: &[TableSpec] = &[
    TableSpec {
        name: "principals",
        pk_col: "id",
        columns: &["id", "kind", "display_name", "agent_id", "created_at"],
        required: &["id", "kind", "display_name", "created_at"],
    },
    TableSpec {
        name: "conversations",
        pk_col: "id",
        columns: &[
            "id",
            "title",
            "archived",
            "pinned",
            "is_group",
            "strategy_revision",
            "assistant_membership_id",
            "revision",
            "created_at",
            "updated_at",
        ],
        required: &["id", "title", "created_at", "updated_at"],
    },
    TableSpec {
        name: "memberships",
        pk_col: "id",
        columns: &[
            "id",
            "conversation_id",
            "principal_id",
            "access",
            "status",
            "joined_at",
            "left_at",
        ],
        required: &[
            "id",
            "conversation_id",
            "principal_id",
            "access",
            "status",
            "joined_at",
        ],
    },
    TableSpec {
        name: "membership_profiles",
        pk_col: "membership_id",
        columns: &[
            "membership_id",
            "revision",
            "responsibility",
            "required_capabilities",
            "preferred_capabilities",
            "skill_references",
            "preferred_model",
            "preferred_reasoning_effort",
            "preferred_environment",
            "preferred_permission_mode",
            "preferred_instructions",
            "preferred_context_window",
            "preferred_source_id",
            "updated_at",
        ],
        required: &["membership_id", "revision", "updated_at"],
    },
    TableSpec {
        name: "events",
        pk_col: "id",
        columns: &[
            "id",
            "conversation_id",
            "sequence",
            "author_membership_id",
            "kind",
            "causation_id",
            "correlation_id",
            "created_at",
            "finalized",
        ],
        required: &["id", "conversation_id", "sequence", "kind", "created_at"],
    },
    TableSpec {
        name: "event_parts",
        pk_col: "id",
        columns: &[
            "id",
            "event_id",
            "ordinal",
            "kind",
            "content",
            "runtime_cursor",
            "execution_kind",
            "created_at",
        ],
        required: &["id", "event_id", "ordinal", "kind", "content", "created_at"],
    },
    TableSpec {
        name: "room_blackboards",
        pk_col: "conversation_id",
        columns: &["conversation_id", "revision", "updated_at"],
        required: &["conversation_id", "revision", "updated_at"],
    },
    TableSpec {
        name: "room_blackboard_sections",
        pk_col: "id",
        columns: &[
            "id",
            "conversation_id",
            "section_key",
            "title",
            "content",
            "updated_by",
            "updated_at",
        ],
        required: &[
            "id",
            "conversation_id",
            "section_key",
            "content",
            "updated_at",
        ],
    },
    TableSpec {
        name: "runtime_bindings",
        pk_col: "id",
        columns: &[
            "id",
            "conversation_id",
            "membership_id",
            "lane",
            "availability",
            "safe_reason",
            "runtime_session_id",
            "runtime_conversation_path",
            "working_directory",
        ],
        required: &[
            "id",
            "conversation_id",
            "membership_id",
            "lane",
            "availability",
        ],
    },
    TableSpec {
        name: "source_links",
        pk_col: "id",
        columns: &["id", "conversation_id", "source_kind", "native_identity"],
        required: &["id", "conversation_id", "source_kind", "native_identity"],
    },
];

fn lookup_table_spec(kind: &str) -> Option<&'static TableSpec> {
    ALLOWED_TABLES.iter().find(|s| s.name == kind)
}

struct HostState {
    source: Connection,
    target: Connection,
    dry_run: bool,
    imported_records: i64,
    skipped_existing: i64,
    table_counts: BTreeMap<String, TableDelta>,
    guest_logs: Vec<String>,
    last_error: Option<String>,
    memory: Option<Memory>,
    alloc: Option<TypedFunc<i32, i32>>,
}

impl HostState {
    fn record_error(&mut self, msg: impl Into<String>) {
        self.last_error = Some(msg.into());
    }
}

/// Ensure the `migration_watermarks` table exists on the target current database.
pub fn ensure_watermarks_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS migration_watermarks (
            domain TEXT NOT NULL,
            source_id TEXT NOT NULL,
            patch_version TEXT NOT NULL,
            imported_records INTEGER NOT NULL DEFAULT 0,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (domain, source_id)
        );",
    )
    .context("create migration_watermarks table")?;
    Ok(())
}

/// Execute one Wasm migrator module against `source` (strictly read-only) into
/// the canonical current conversation store under `portable_root`.
pub fn run_wasm_migration(
    portable_root: &Path,
    source: &DiscoveredSource,
    wasm_bytes: &[u8],
    patch_version: &str,
    dry_run: bool,
) -> Result<MigrationRunReport> {
    let source_conn = open_strict_readonly(&source.path)?;
    source_conn.execute_batch("BEGIN;")?;
    let version: String = source_conn.query_row(
        "SELECT value FROM schema_meta WHERE key='version'",
        [],
        |row| row.get(0),
    )?;
    ensure!(
        version == source.source_schema_version
            && published_directory(&version) == Some(source.from_generation.as_str()),
        "migration source changed or is not a published format"
    );
    let store = ConversationStore::open(portable_root)?;
    let target_path = store.db_path().to_path_buf();
    drop(store);

    let target_conn = Connection::open(&target_path)
        .with_context(|| format!("open target store {}", target_path.display()))?;
    target_conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA busy_timeout = 8000;
         PRAGMA trusted_schema = OFF;",
    )?;
    ensure_watermarks_table(&target_conn)?;

    // Begin one atomic transaction. For dry_run we always roll back.
    target_conn.execute_batch("BEGIN IMMEDIATE; PRAGMA defer_foreign_keys = ON;")?;

    let mut config = Config::default();
    config.consume_fuel(true);
    let engine = Engine::new(&config);
    let module = Module::new(&engine, wasm_bytes).context("compile migrator Wasm module")?;

    let host_state = HostState {
        source: source_conn,
        target: target_conn,
        dry_run,
        imported_records: 0,
        skipped_existing: 0,
        table_counts: BTreeMap::new(),
        guest_logs: Vec::new(),
        last_error: None,
        memory: None,
        alloc: None,
    };

    let mut wasmi_store = Store::new(&engine, host_state);
    wasmi_store
        .set_fuel(DEFAULT_FUEL_LIMIT)
        .context("set wasmi fuel limit")?;

    let mut linker = Linker::<HostState>::new(&engine);
    register_host_abi(&mut linker)?;

    let instance = linker
        .instantiate_and_start(&mut wasmi_store, &module)
        .context("instantiate migrator Wasm module")?;

    let memory = instance
        .get_memory(&wasmi_store, "memory")
        .ok_or_else(|| anyhow!("migrator Wasm module must export memory"))?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&wasmi_store, "licoup_alloc")
        .context("migrator Wasm module must export licoup_alloc(i32)->i32")?;
    let run_fn = instance
        .get_typed_func::<(), i32>(&wasmi_store, "licoup_run")
        .context("migrator Wasm module must export licoup_run()->i32")?;

    wasmi_store.data_mut().memory = Some(memory);
    wasmi_store.data_mut().alloc = Some(alloc);

    let guest_result = run_fn.call(&mut wasmi_store, ());
    let state = wasmi_store.into_data();

    match guest_result {
        Ok(0) => {
            if dry_run {
                let _ = state.target.execute_batch("ROLLBACK;");
            } else {
                state.target.execute(
                    "INSERT INTO migration_watermarks(domain, source_id, patch_version, imported_records, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(domain, source_id) DO UPDATE SET
                       patch_version = excluded.patch_version,
                       imported_records = migration_watermarks.imported_records + excluded.imported_records,
                       updated_at = excluded.updated_at",
                    rusqlite::params![
                        source.domain,
                        source.source_id,
                        patch_version,
                        state.imported_records,
                        now_ms(),
                    ],
                )?;
                state
                    .target
                    .execute_batch("COMMIT;")
                    .context("commit migration transaction")?;
            }
        }
        Ok(rc) => {
            let _ = state.target.execute_batch("ROLLBACK;");
            let detail = state.last_error.unwrap_or_default();
            return Err(anyhow!(
                "migrator Wasm exited with error code {rc}: {detail}"
            ));
        }
        Err(trap) => {
            let _ = state.target.execute_batch("ROLLBACK;");
            let detail = state.last_error.unwrap_or_default();
            return Err(anyhow!("migrator Wasm trapped: {trap} {detail}"));
        }
    }

    Ok(MigrationRunReport {
        domain: source.domain.clone(),
        source_id: source.source_id.clone(),
        source_schema_version: source.source_schema_version.clone(),
        patch_version: patch_version.to_owned(),
        dry_run,
        imported_records: state.imported_records,
        skipped_existing: state.skipped_existing,
        table_counts: state.table_counts,
        guest_logs: state.guest_logs,
    })
}

fn register_host_abi(linker: &mut Linker<HostState>) -> Result<()> {
    linker.func_wrap(
        "licoup",
        "licoup_source_list_tables",
        |mut caller: Caller<'_, HostState>| -> i64 {
            let tables = {
                let conn = &caller.data().source;
                let res = (|| -> Result<Vec<String>> {
                    let mut stmt = conn.prepare(
                        "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name",
                    )?;
                    let rows = stmt
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                })();
                match res {
                    Ok(t) => t,
                    Err(e) => {
                        caller.data_mut().record_error(e.to_string());
                        return 0;
                    }
                }
            };
            let json = match serde_json::to_vec(&tables) {
                Ok(j) => j,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return 0;
                }
            };
            write_guest_bytes(&mut caller, &json)
        },
    )?;

    linker.func_wrap(
        "licoup",
        "licoup_source_query_json",
        |mut caller: Caller<'_, HostState>,
         sql_ptr: i32,
         sql_len: i32,
         params_ptr: i32,
         params_len: i32|
         -> i64 {
            let sql = match read_guest_utf8(&caller, sql_ptr, sql_len) {
                Ok(s) => s,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return 0;
                }
            };
            let params_str = match read_guest_utf8(&caller, params_ptr, params_len) {
                Ok(s) => s,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return 0;
                }
            };
            if let Err(e) = validate_readonly_sql(&sql) {
                caller.data_mut().record_error(e.to_string());
                return 0;
            }
            let sql_params = match parse_json_params(&params_str) {
                Ok(p) => p,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return 0;
                }
            };

            let json = {
                let conn = &caller.data().source;
                match query_source_as_json(conn, &sql, &sql_params) {
                    Ok(j) => j,
                    Err(e) => {
                        caller.data_mut().record_error(e.to_string());
                        return 0;
                    }
                }
            };
            if json.len() > MAX_QUERY_RESPONSE_BYTES {
                caller
                    .data_mut()
                    .record_error("source query JSON response exceeds 32 MiB limit");
                return 0;
            }
            write_guest_bytes(&mut caller, &json)
        },
    )?;

    linker.func_wrap(
        "licoup",
        "licoup_target_upsert_json",
        |mut caller: Caller<'_, HostState>,
         kind_ptr: i32,
         kind_len: i32,
         payload_ptr: i32,
         payload_len: i32|
         -> i32 {
            let kind = match read_guest_utf8(&caller, kind_ptr, kind_len) {
                Ok(s) => s,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return -1;
                }
            };
            let payload_str = match read_guest_utf8(&caller, payload_ptr, payload_len) {
                Ok(s) => s,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return -2;
                }
            };
            let Some(spec) = lookup_table_spec(&kind) else {
                caller
                    .data_mut()
                    .record_error(format!("disallowed target entity kind: {kind}"));
                return -3;
            };
            let payload: JsonValue = match serde_json::from_str(&payload_str) {
                Ok(v) => v,
                Err(e) => {
                    caller.data_mut().record_error(e.to_string());
                    return -4;
                }
            };
            let Some(obj) = payload.as_object() else {
                caller
                    .data_mut()
                    .record_error("target upsert payload must be a JSON object");
                return -5;
            };

            let state = caller.data_mut();
            match upsert_entity_row(&state.target, spec, obj, state.dry_run) {
                Ok(inserted) => {
                    let delta = state.table_counts.entry(kind).or_default();
                    if inserted {
                        state.imported_records += 1;
                        delta.imported += 1;
                        1
                    } else {
                        state.skipped_existing += 1;
                        delta.skipped += 1;
                        0
                    }
                }
                Err(e) => {
                    state.record_error(format!("{kind}: {e}"));
                    -6
                }
            }
        },
    )?;

    linker.func_wrap(
        "licoup",
        "licoup_log",
        |mut caller: Caller<'_, HostState>, level: i32, msg_ptr: i32, msg_len: i32| {
            let Ok(mut msg) = read_guest_utf8(&caller, msg_ptr, msg_len) else {
                return;
            };
            if msg.len() > MAX_LOG_LINE_BYTES {
                msg.truncate(MAX_LOG_LINE_BYTES);
            }
            let logs = &mut caller.data_mut().guest_logs;
            if logs.len() < MAX_LOG_ENTRIES {
                let tag = match level {
                    1 => "warn",
                    2 => "error",
                    _ => "info",
                };
                logs.push(format!("[{tag}] {msg}"));
            }
        },
    )?;

    Ok(())
}

fn read_guest_utf8(caller: &Caller<'_, HostState>, ptr: i32, len: i32) -> Result<String> {
    ensure!(ptr >= 0 && len >= 0, "negative guest pointer or length");
    let memory = caller
        .data()
        .memory
        .ok_or_else(|| anyhow!("guest memory unavailable"))?;
    let start = ptr as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or_else(|| anyhow!("guest slice overflow"))?;
    let data = memory.data(caller);
    ensure!(end <= data.len(), "guest slice out of bounds");
    String::from_utf8(data[start..end].to_vec()).context("guest string is not valid UTF-8")
}

fn write_guest_bytes(caller: &mut Caller<'_, HostState>, bytes: &[u8]) -> i64 {
    let alloc = match caller.data().alloc {
        Some(f) => f,
        None => {
            caller.data_mut().record_error("guest allocator missing");
            return 0;
        }
    };
    let len_i32 = match i32::try_from(bytes.len()) {
        Ok(v) => v,
        Err(_) => {
            caller
                .data_mut()
                .record_error("response exceeds i32 length");
            return 0;
        }
    };
    let ptr = match alloc.call(&mut *caller, len_i32) {
        Ok(p) if p > 0 => p,
        Ok(_) => {
            caller.data_mut().record_error("guest allocator returned 0");
            return 0;
        }
        Err(e) => {
            caller.data_mut().record_error(e.to_string());
            return 0;
        }
    };
    let memory = match caller.data().memory {
        Some(m) => m,
        None => {
            caller.data_mut().record_error("guest memory unavailable");
            return 0;
        }
    };
    let start = ptr as usize;
    let end = match start.checked_add(bytes.len()) {
        Some(v) => v,
        None => {
            caller.data_mut().record_error("guest write overflow");
            return 0;
        }
    };
    let mem = memory.data_mut(&mut *caller);
    if end > mem.len() {
        caller.data_mut().record_error("guest write out of bounds");
        return 0;
    }
    mem[start..end].copy_from_slice(bytes);
    (((ptr as u32) as u64) << 32 | (bytes.len() as u32) as u64) as i64
}

fn validate_readonly_sql(sql: &str) -> Result<()> {
    let trimmed = sql.trim();
    ensure!(!trimmed.is_empty(), "empty SQL query");
    // Reject stacked statements outside single-quoted string literals.
    let mut in_single = false;
    for ch in trimmed.chars() {
        if ch == '\'' {
            in_single = !in_single;
        } else if ch == ';' && !in_single {
            return Err(anyhow!("semicolons / multi-statement SQL are disallowed"));
        }
    }
    let upper = trimmed.to_ascii_uppercase();
    let allowed = upper.starts_with("SELECT ")
        || upper.starts_with("SELECT\n")
        || upper.starts_with("SELECT\t")
        || upper.starts_with("WITH ")
        || upper.starts_with("WITH\n")
        || upper.starts_with("PRAGMA TABLE_INFO(");
    ensure!(
        allowed,
        "only read-only SELECT/WITH/PRAGMA table_info queries are permitted"
    );
    Ok(())
}

fn parse_json_params(params_json: &str) -> Result<Vec<SqlValue>> {
    if params_json.trim().is_empty() {
        return Ok(Vec::new());
    }
    let val: JsonValue = serde_json::from_str(params_json).context("parse query params JSON")?;
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow!("query params must be a JSON array"))?;
    arr.iter().map(json_to_sql_value).collect()
}

fn json_to_sql_value(value: &JsonValue) -> Result<SqlValue> {
    match value {
        JsonValue::Null => Ok(SqlValue::Null),
        JsonValue::Bool(b) => Ok(SqlValue::Integer(i64::from(*b))),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(SqlValue::Integer(i))
            } else if let Some(u) = n.as_u64() {
                Ok(SqlValue::Integer(i64::try_from(u).unwrap_or(i64::MAX)))
            } else if let Some(f) = n.as_f64() {
                Ok(SqlValue::Real(f))
            } else {
                Err(anyhow!("unsupported numeric value"))
            }
        }
        JsonValue::String(s) => Ok(SqlValue::Text(s.clone())),
        JsonValue::Array(_) | JsonValue::Object(_) => Ok(SqlValue::Text(value.to_string())),
    }
}

fn query_source_as_json(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<Vec<u8>> {
    let mut stmt = conn.prepare(sql)?;
    let col_names: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
        let mut obj = Map::with_capacity(col_names.len());
        for (idx, name) in col_names.iter().enumerate() {
            let val = match row.get_ref(idx)? {
                ValueRef::Null => JsonValue::Null,
                ValueRef::Integer(i) => JsonValue::from(i),
                ValueRef::Real(f) => serde_json::Number::from_f64(f)
                    .map(JsonValue::Number)
                    .unwrap_or(JsonValue::Null),
                ValueRef::Text(t) => JsonValue::String(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => JsonValue::String(BASE64.encode(b)),
            };
            obj.insert(name.clone(), val);
        }
        Ok(JsonValue::Object(obj))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    serde_json::to_vec(&out).context("serialize source query rows")
}

fn default_for_missing_column(table: &str, col: &str) -> SqlValue {
    match (table, col) {
        ("conversations", "archived" | "pinned" | "is_group" | "revision") => SqlValue::Integer(0),
        ("membership_profiles", "responsibility") => SqlValue::Text("member".to_owned()),
        (
            "membership_profiles",
            "required_capabilities" | "preferred_capabilities" | "skill_references",
        ) => SqlValue::Text("[]".to_owned()),
        ("events", "finalized") => SqlValue::Integer(1),
        _ => SqlValue::Null,
    }
}

fn upsert_entity_row(
    target: &Connection,
    spec: &TableSpec,
    obj: &Map<String, JsonValue>,
    dry_run: bool,
) -> Result<bool> {
    for &req in spec.required {
        ensure!(
            obj.contains_key(req),
            "missing required field `{req}` for entity `{}`",
            spec.name
        );
    }

    let pk_val = json_to_sql_value(obj.get(spec.pk_col).unwrap_or(&JsonValue::Null))?;
    if dry_run {
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE {} = ?1)",
            spec.name, spec.pk_col
        );
        let exists: bool = target
            .query_row(&sql, [pk_val], |row| row.get(0))
            .unwrap_or(false);
        return Ok(!exists);
    }

    let mut col_names = Vec::with_capacity(spec.columns.len());
    let mut placeholders = Vec::with_capacity(spec.columns.len());
    let mut values = Vec::with_capacity(spec.columns.len());
    for (idx, &col) in spec.columns.iter().enumerate() {
        col_names.push(col);
        placeholders.push(format!("?{}", idx + 1));
        let val = match obj.get(col) {
            Some(v) => json_to_sql_value(v)?,
            None => default_for_missing_column(spec.name, col),
        };
        values.push(val);
    }

    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT DO NOTHING",
        spec.name,
        col_names.join(", "),
        placeholders.join(", ")
    );
    let changes = target.execute(&sql, params_from_iter(values.iter()))?;
    if changes == 0 {
        return Ok(false);
    }

    // Keep FTS index aligned for imported text / reasoning event parts.
    if spec.name == "event_parts" {
        let kind = obj.get("kind").and_then(JsonValue::as_str).unwrap_or("");
        if matches!(kind, "text" | "reasoning")
            && let (Some(event_id), Some(content)) = (
                obj.get("event_id").and_then(JsonValue::as_str),
                obj.get("content").and_then(JsonValue::as_str),
            )
        {
            let conv_id: Option<String> = target
                .query_row(
                    "SELECT conversation_id FROM events WHERE id = ?1",
                    [event_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(conv_id) = conv_id {
                let _ = target.execute(
                    "INSERT INTO event_search(event_id, conversation_id, content) VALUES (?1, ?2, ?3)",
                    rusqlite::params![event_id, conv_id, content],
                );
            }
        }
    }

    Ok(true)
}
