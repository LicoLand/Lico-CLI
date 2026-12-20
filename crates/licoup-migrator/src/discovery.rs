//! Read-only discovery of prior-generation stores and watermark/dismissal tracking.

use crate::verify::{atomic_write_private_file, dismissed_record_path, now_ms};
use anyhow::{Context, Result};
use licoup_conversation::store::{
    CURRENT_SCHEMA_VERSION, DATABASE_FILE, QUARANTINED_DIR, canonical_database_path,
    conversation_store_root, generation_dir_name, legacy_database_path,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DOMAIN_CONVERSATION: &str = "conversation";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredSource {
    pub domain: String,
    pub source_id: String,
    pub from_generation: String,
    pub path: PathBuf,
    pub source_schema_version: String,
    pub item_count: i64,
    pub conversations_count: i64,
    pub events_count: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatermarkRecord {
    pub domain: String,
    pub source_id: String,
    pub patch_version: String,
    pub imported_records: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DismissedState {
    entries: BTreeMap<String, i64>,
}

fn dismissal_key(domain: &str, source_id: &str) -> String {
    format!("{domain}:{source_id}")
}

pub fn load_dismissed(portable_root: &Path) -> Result<BTreeMap<String, i64>> {
    let path = dismissed_record_path(portable_root);
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(&path).context("read dismissed migrations file")?;
    let state: DismissedState =
        serde_json::from_slice(&bytes).context("parse dismissed migrations file")?;
    Ok(state.entries)
}

pub fn dismiss_migration(portable_root: &Path, domain: &str, source_id: &str) -> Result<()> {
    let mut entries = load_dismissed(portable_root)?;
    let normalized = normalize_source_selector(source_id);
    entries.insert(dismissal_key(domain, &normalized), now_ms());
    let state = DismissedState { entries };
    let bytes = serde_json::to_vec_pretty(&state)?;
    atomic_write_private_file(&dismissed_record_path(portable_root), &bytes)
}

pub fn is_dismissed(dismissed: &BTreeMap<String, i64>, src: &DiscoveredSource) -> bool {
    dismissed.contains_key(&dismissal_key(&src.domain, &src.source_id))
        || dismissed.contains_key(&dismissal_key(
            &src.domain,
            &normalize_source_selector(&src.from_generation),
        ))
}

/// Read completed migration watermarks from the current generation store
/// strictly in read-only mode so `status` never creates or mutates `v21`.
pub fn load_watermarks(portable_root: &Path) -> Result<Vec<WatermarkRecord>> {
    let target = canonical_database_path(portable_root);
    if !target.is_file() {
        return Ok(Vec::new());
    }
    let Ok(conn) = open_strict_readonly(&target) else {
        return Ok(Vec::new());
    };
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='migration_watermarks')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT domain, source_id, patch_version, imported_records, updated_at
         FROM migration_watermarks
         ORDER BY domain ASC, source_id ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok(WatermarkRecord {
                domain: row.get(0)?,
                source_id: row.get(1)?,
                patch_version: row.get(2)?,
                imported_records: row.get(3)?,
                updated_at: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Discover all un-current conversation SQLite stores under `portable_root`
/// using strictly read-only connections.
pub fn discover_conversation_sources(portable_root: &Path) -> Vec<DiscoveredSource> {
    let mut sources = Vec::new();
    let current_gen_dir = generation_dir_name(CURRENT_SCHEMA_VERSION);

    // 1. Legacy path: <portable_root>/client-state/conversations/conversations.sqlite3
    let legacy = legacy_database_path(portable_root);
    if is_regular_non_symlink(&legacy)
        && let Some(src) = inspect_source(&legacy, "legacy-client-state")
    {
        sources.push(src);
    }

    // 2. Generation-isolated prior stores: <portable_root>/stores/conversation/v<old>/conversations.sqlite3
    let conv_root = conversation_store_root(portable_root);
    if let Ok(entries) = fs::read_dir(&conv_root) {
        let mut gen_entries: Vec<(String, PathBuf)> = entries
            .filter_map(|res| res.ok())
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.to_owned();
                if name == QUARANTINED_DIR || name == current_gen_dir || !name.starts_with('v') {
                    return None;
                }
                let ver_part = &name[1..];
                if ver_part.is_empty() || !ver_part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let meta = fs::symlink_metadata(entry.path()).ok()?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return None;
                }
                let db_path = entry.path().join(DATABASE_FILE);
                if !is_regular_non_symlink(&db_path) {
                    return None;
                }
                Some((name, db_path))
            })
            .collect();
        gen_entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (gen_name, db_path) in gen_entries {
            let source_id = format!("store-{gen_name}");
            if let Some(src) = inspect_source(&db_path, &source_id) {
                sources.push(src);
            }
        }
    }

    sources
}

pub fn source_matches_filter(source: &DiscoveredSource, filter: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let normalized = normalize_source_selector(f);
    source.source_id == normalized
        || source.source_schema_version == f
        || format!("v{}", source.source_schema_version) == f
        || (normalized == "legacy-client-state" && source.source_id == "legacy-client-state")
}

pub fn normalize_source_selector(selector: &str) -> String {
    let s = selector.trim();
    if matches!(s, "legacy" | "client-state" | "legacy-client-state") {
        return "legacy-client-state".to_owned();
    }
    if let Some(rest) = s.strip_prefix("store-v") {
        return format!("store-v{rest}");
    }
    if let Some(rest) = s.strip_prefix('v')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("store-v{rest}");
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return format!("store-v{s}");
    }
    s.to_owned()
}

pub(crate) fn open_strict_readonly(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open source database read-only: {}", path.display()))?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .context("enforce PRAGMA query_only = ON")?;
    Ok(conn)
}

fn inspect_source(path: &Path, source_id: &str) -> Option<DiscoveredSource> {
    let conn = open_strict_readonly(path).ok()?;
    let version = conn
        .query_row(
            "SELECT value FROM schema_meta WHERE key='version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()??;
    let conversations_count = count_table_if_exists(&conn, "conversations");
    let events_count = count_table_if_exists(&conn, "events");
    let from_generation = format!("v{version}");
    Some(DiscoveredSource {
        domain: DOMAIN_CONVERSATION.to_owned(),
        source_id: source_id.to_owned(),
        from_generation,
        path: path.to_path_buf(),
        source_schema_version: version,
        item_count: conversations_count,
        conversations_count,
        events_count,
    })
}

fn count_table_if_exists(conn: &Connection, table: &str) -> i64 {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return 0;
    }
    let sql = format!("SELECT COUNT(*) FROM {table}");
    conn.query_row(&sql, [], |row| row.get(0)).unwrap_or(0)
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_file() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}
