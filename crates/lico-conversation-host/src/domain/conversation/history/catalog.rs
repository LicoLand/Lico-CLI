//! Tiered, metadata-only session catalogs for browse-mode conversation lists.
//!
//! Browse lists never parse conversation content up front. Each adapter contributes
//! native catalog metadata (agent-owned sqlite state, per-session state files, or
//! plain file metadata) without an age or terminal-count window. Only sessions
//! that land in the
//! returned page are hydrated from their content files. Explicit searches
//! (match terms), archive discovery, single-session readback, and root overrides
//! keep the legacy full-scan path in `query.rs`.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::codex::{CodexRuntimeObservation, rollout_session_id_from_filename};
use super::delegated_transcripts::{
    delegated_file_is_transcript, delegated_task_label, delegated_task_prompt_text,
    delegated_transcript_lineage, transcript_conversation_id, transcript_is_delegated,
};
use super::project_workspace::bounded_project_workspace;
use super::projection_cache::{HistoryProjectionCache, ProjectionCacheKey, SourceFingerprint};
use super::query_filter::{epoch_number_to_rfc3339, session_id, system_time, title_from_text};
use super::session_metadata::{
    extract_conversation_title, meaningful_explicit_title, session_from_messages_with_title,
};
use super::sqlite_sessions::codec::{open_read_only_connection, sqlite_table_exists};
use super::sqlite_sessions::{CopilotChatSessionsReadError, copilot_chat_sessions_document};

/// Native sessions the user archived through a Lico conversation are
/// visibility-filtered here; the record lives in the Canonical store and the
/// agent's own files are never touched. Read-only and fail-open by design: a
/// missing or unreadable mark table filters nothing. Unit tests without a
/// portable data directory override never open the developer's store.
fn archived_native_sessions(agent_id: &str) -> std::collections::BTreeSet<String> {
    #[cfg(test)]
    if lico_foundation::platform::paths::portable_data_dir_override_path().is_none() {
        return Default::default();
    }
    let Ok(root) = lico_foundation::platform::paths::portable_data_dir_read_only() else {
        return Default::default();
    };
    lico_conversation::store::ConversationStore::archived_native_session_ids(&root, agent_id)
        .unwrap_or_default()
}
use super::{CONVERSATION_SCHEMA_VERSION, HistoryScanConfig, finalize_history_sessions};
use crate::domain::conversation::adapter_dispatch::parse_history_file;
use crate::domain::conversation::history_discovery::{
    HistoryDiscoveryOptions, HistoryFileCandidate, discover_history_files,
};
use crate::domain::conversation::source_catalog::{HistoryAdapter, HistoryRoot, history_roots};

const MAX_TITLE_PROBE_LINES: usize = 200;
const MAX_TITLE_PROBE_LINE_BYTES: usize = 1024 * 1024;
const MAX_TITLE_PROBE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct CatalogSession {
    pub(crate) native_session_id: String,
    pub(crate) source_path: PathBuf,
    pub(crate) source_kind: String,
    pub(crate) title: Option<String>,
    pub(crate) created_at: Option<SystemTime>,
    pub(crate) updated_at: Option<SystemTime>,
    pub(crate) working_directory: Option<String>,
    pub(crate) message_count: Option<usize>,
    pub(crate) model: Option<String>,
    pub(crate) running: bool,
    pub(crate) hydrate: CatalogHydration,
}

#[derive(Clone, Debug)]
pub(crate) enum CatalogHydration {
    /// Parse this content file when the session lands in the returned page.
    File(PathBuf),
    /// Parse every `agents/*/wire.jsonl` below this session directory.
    KimiWireDirectory(PathBuf),
    /// Parse one conversation transcript together with the delegated task
    /// transcripts recorded for it, so delegated work folds into the
    /// conversation instead of surfacing as separate conversations.
    TranscriptWithDelegatedTasks {
        transcript: PathBuf,
        delegated: Vec<PathBuf>,
    },
    /// Metadata-only entry; the page keeps a stub session.
    None,
}

#[derive(Default)]
pub(crate) struct SessionCatalog {
    pub(crate) sessions: Vec<CatalogSession>,
    pub(crate) files_seen: usize,
    pub(crate) directory_entries_seen: usize,
    pub(crate) skipped: Vec<Value>,
}

impl CatalogSession {
    fn recency(&self) -> SystemTime {
        self.updated_at.or(self.created_at).unwrap_or(UNIX_EPOCH)
    }
}

/// Browse-mode list entry point: complete catalog metadata,
/// sorted by last activity, paginated, with content hydration for the page only.
pub(crate) fn conversation_list_from_catalog(
    adapter: HistoryAdapter,
    agent_id: &str,
    params: &Value,
    scan_config: &HistoryScanConfig,
) -> Result<Value> {
    Ok(conversation_list_from_catalog_inner(adapter, agent_id, params, scan_config).0)
}

/// Browse-mode list with bounded-work diagnostics. Tests assert sharp bounds
/// on cache entries/bytes and tail reads through the returned counters; the
/// public DTO is identical to [`conversation_list_from_catalog`].
pub(crate) fn conversation_list_from_catalog_inner(
    adapter: HistoryAdapter,
    agent_id: &str,
    params: &Value,
    scan_config: &HistoryScanConfig,
) -> (Value, BrowseWorkCounters) {
    let mut catalog = load_session_catalog(adapter, params, SystemTime::now());
    let archived = archived_native_sessions(agent_id);
    if !archived.is_empty() {
        // Lico-archived sessions stay on disk under the agent's own history;
        // they only stop surfacing in browse listings.
        catalog
            .sessions
            .retain(|session| !archived.contains(session.native_session_id.as_str()));
    }
    let total_sessions = catalog.sessions.len();
    let offset = scan_config.page.offset;
    let target_count = scan_config.page.limit;
    let codex_observation =
        (adapter == HistoryAdapter::Codex).then(CodexRuntimeObservation::capture);
    let mut cache = HistoryProjectionCache::open(params);
    let mut counters = BrowseWorkCounters::default();
    let mut hydration_skipped = Vec::new();
    let mut sessions = Vec::new();
    let mut cursor = offset.min(total_sessions);
    let chunk_size = target_count
        .unwrap_or_else(|| total_sessions.saturating_sub(cursor))
        .max(1);
    while cursor < total_sessions {
        let remaining_needed = target_count.map(|limit| limit.saturating_sub(sessions.len()));
        if remaining_needed == Some(0) {
            break;
        }
        let step = remaining_needed.unwrap_or(chunk_size).max(1);
        let batch_end = cursor.saturating_add(step).min(total_sessions);
        let mut page_entries = catalog.sessions[cursor..batch_end].to_vec();
        cursor = batch_end;
        if let Some(ref observation) = codex_observation {
            for entry in &mut page_entries {
                entry.running = catalog_entry_runtime_paths(entry)
                    .into_iter()
                    .any(|path| observation.is_running(path));
            }
        }
        let hydrated = hydrate_catalog_page(
            adapter,
            &page_entries,
            &mut hydration_skipped,
            &mut cache,
            &mut counters,
            scan_config,
            params,
        );
        sessions.extend(hydrated);
        if target_count.is_none() {
            break;
        }
    }
    counters.cache_entries = cache.entry_count();
    counters.cache_bytes = cache.byte_count();
    counters.cache_discards = counters.cache_discards.saturating_add(cache.discard_count);
    cache.save();
    let mut skipped = catalog.skipped;
    skipped.append(&mut hydration_skipped);
    let returned_sessions = sessions.len();
    let has_more = cursor < total_sessions;

    (
        json!({
            "ok": true,
            "schemaVersion": CONVERSATION_SCHEMA_VERSION,
            "mode": "native-history",
            "scanMode": "browse",
            "importMode": "precise-adapter",
            "readOnly": true,
            "agentId": agent_id,
            "adapterId": adapter.id(),
            "adapterLabel": adapter.label(),
            "sessions": sessions,
            "page": {
                "offset": offset,
                "limit": scan_config.page.limit,
                "returned": returned_sessions,
                "totalSessions": total_sessions,
                "hasMore": has_more
            },
            "sources": {
                "filesSeen": catalog.files_seen,
                "directoryEntriesSeen": catalog.directory_entries_seen,
                "skipped": skipped
            }
        }),
        counters,
    )
}

pub(crate) fn load_session_catalog(
    adapter: HistoryAdapter,
    params: &Value,
    _now: SystemTime,
) -> SessionCatalog {
    let cutoff = UNIX_EPOCH;
    let roots = history_roots(adapter, params);
    let mut catalog = SessionCatalog::default();
    match adapter {
        HistoryAdapter::Codex => codex_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::OpenCode | HistoryAdapter::KiloCode => {
            openagent_catalog(adapter, &roots, cutoff, &mut catalog);
        }
        HistoryAdapter::Copilot => copilot_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::KimiCode => kimi_code_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::ClaudeCode => claude_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::Pi | HistoryAdapter::LicoAgent => {
            pi_catalog(&roots, cutoff, &mut catalog);
        }
        HistoryAdapter::CommandCode => {
            super::grok_command_code::command_code_catalog(&roots, cutoff, &mut catalog);
        }
        HistoryAdapter::Grok => {
            super::grok_command_code::grok_catalog(&roots, cutoff, &mut catalog);
        }
        HistoryAdapter::Hermes => hermes_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::DeepSeekHarness => deepseek_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::Antigravity => antigravity_catalog(&roots, cutoff, &mut catalog),
        HistoryAdapter::Devin => devin_catalog(&roots, &mut catalog),
        _ => generic_file_catalog(adapter, &roots, cutoff, &mut catalog),
    }
    sort_and_dedupe_catalog(adapter, &mut catalog.sessions);
    catalog
}

/// Resolve a task's recorded layout owner before directory pruning. This reads
/// catalog metadata only and keeps the eventual exact parse in one conversation.
pub(crate) fn delegated_transcript_owner_ids(
    adapter: HistoryAdapter,
    params: &Value,
    requested: &str,
) -> Vec<String> {
    let catalog = load_session_catalog(adapter, params, SystemTime::now());
    catalog
        .sessions
        .into_iter()
        .flat_map(|entry| {
            let paths = match entry.hydrate {
                CatalogHydration::TranscriptWithDelegatedTasks { delegated, .. } => delegated,
                CatalogHydration::File(path) => vec![path],
                _ => Vec::new(),
            };
            paths.into_iter().filter_map(|path| {
                let (child, parent) = delegated_transcript_lineage(&path)?;
                (child == requested).then_some(parent)
            })
        })
        .collect()
}

fn sort_and_dedupe_catalog(adapter: HistoryAdapter, sessions: &mut Vec<CatalogSession>) {
    sessions.sort_by(|left, right| {
        catalog_content_rank(right)
            .cmp(&catalog_content_rank(left))
            .then_with(|| right.recency().cmp(&left.recency()))
            .then_with(|| left.source_path.cmp(&right.source_path))
            .then_with(|| left.native_session_id.cmp(&right.native_session_id))
    });
    let mut kept = BTreeMap::<String, usize>::new();
    let mut merged = Vec::<CatalogSession>::with_capacity(sessions.len());
    for entry in sessions.drain(..) {
        let key = catalog_dedupe_key(adapter, &entry);
        match kept.get(&key).copied() {
            Some(index) => absorb_duplicate_catalog_entry(&mut merged[index], entry),
            None => {
                kept.insert(key, merged.len());
                merged.push(entry);
            }
        }
    }
    merged.sort_by(|left, right| {
        right
            .recency()
            .cmp(&left.recency())
            .then_with(|| left.source_path.cmp(&right.source_path))
            .then_with(|| left.native_session_id.cmp(&right.native_session_id))
    });
    *sessions = merged;
}

/// A metadata-only entry never wins over an entry that can hydrate content, so
/// the same conversation recorded in several agent stores keeps the richest
/// source and only borrows metadata from the others.
fn catalog_content_rank(entry: &CatalogSession) -> u8 {
    if matches!(entry.hydrate, CatalogHydration::None) {
        return 0;
    }
    match entry.source_kind.as_str() {
        "vscode-copilot-workspace-storage" | "vscode-copilot-global-storage"
            if entry
                .source_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| matches!(extension, "jsonl" | "ndjson")) =>
        {
            2
        }
        _ => 1,
    }
}

/// Carry metadata a duplicate entry knows and the kept entry does not.
fn absorb_duplicate_catalog_entry(kept: &mut CatalogSession, duplicate: CatalogSession) {
    if kept.working_directory.is_none() {
        kept.working_directory = duplicate.working_directory;
    }
    if kept.title.is_none() {
        kept.title = duplicate.title;
    }
    if kept.model.is_none() {
        kept.model = duplicate.model;
    }
    if kept.created_at.is_none() {
        kept.created_at = duplicate.created_at;
    }
    kept.updated_at = match (kept.updated_at, duplicate.updated_at) {
        (Some(kept_at), Some(other)) => Some(kept_at.max(other)),
        (kept_at, other) => kept_at.or(other),
    };
    if kept.message_count.is_none() {
        kept.message_count = duplicate.message_count;
    }
    kept.running |= duplicate.running;
}

fn catalog_dedupe_key(adapter: HistoryAdapter, entry: &CatalogSession) -> String {
    // Native identity is the conversation key; source paths are hydration
    // locations. Only records without identity fall back to a source locator.
    if !entry.native_session_id.is_empty() {
        return format!("{}\n{}", adapter.id(), entry.native_session_id);
    }
    format!(
        "{}\n{}\n{}",
        adapter.id(),
        entry.source_path.display(),
        entry.native_session_id
    )
}

// ---------------------------------------------------------------------------
// Page hydration: parse content files for the returned page only.
// ---------------------------------------------------------------------------

/// Browse pages return a newest-message preview with exact continuation facts.
/// Message text is never rewritten; selecting a row enters exact paging.
const CATALOG_HYDRATED_MESSAGE_CAP: usize = super::DEFAULT_HISTORY_MESSAGE_LIMIT;

/// Bounded-work counters for one browse pass. Internal diagnostics only: the
/// public catalog DTO is unchanged, and tests assert cache bounds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BrowseWorkCounters {
    pub(crate) cache_hits: usize,
    pub(crate) cache_misses: usize,
    pub(crate) cache_entries: usize,
    pub(crate) cache_bytes: usize,
    pub(crate) cache_discards: usize,
    /// Sessions materialized by content parses on cache misses. Cache hits
    /// parse nothing; a scoped shared-store unit counts only the page's
    /// sessions and their lineage children.
    pub(crate) parsed_sessions: usize,
}

// ---------------------------------------------------------------------------
// Codex: state_*.sqlite threads (fail-closed) + fresh rollout supplement.
// ---------------------------------------------------------------------------

/// How Codex names one delegated thread.
///
/// Codex gives each delegated agent a nickname and a role and keeps them in the
/// thread database, not in the rollout. They are the only curated labels the
/// store has for delegated work, so a card that ignores them falls back to
/// whatever the first prompt line happens to be.
#[derive(Clone, Debug, Default)]
pub(crate) struct CodexDelegatedLabel {
    pub(crate) title: Option<String>,
    pub(crate) role: Option<String>,
}

// ---------------------------------------------------------------------------
// OpenCode / Kilo Code: native session table with archive and parent filters.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Hermes: `state.db` session rows (one per profile island) plus file artifacts.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Copilot: CLI session-store rows plus precise VS Code chat stores/transcripts.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Kimi Code: one state.json per session directory; wire files only for pages.
// ---------------------------------------------------------------------------

struct DelegatedTranscriptUnit {
    transcript: Option<PathBuf>,
    /// Delegated transcripts with their last-modified time, newest first after
    /// grouping so the browse bound keeps the most recent work.
    delegated: Vec<(SystemTime, PathBuf)>,
    modified_at: SystemTime,
    source_kind: String,
}

impl Default for DelegatedTranscriptUnit {
    fn default() -> Self {
        Self {
            transcript: None,
            delegated: Vec::new(),
            modified_at: UNIX_EPOCH,
            source_kind: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Antigravity: one conversation per brain directory, project path in the
// trajectory database beside it.
// ---------------------------------------------------------------------------

const ANTIGRAVITY_BRAIN_DIRECTORY: &str = "brain";
const ANTIGRAVITY_TRAJECTORY_DIRECTORY: &str = "conversations";
const ANTIGRAVITY_TRANSCRIPT: &str = ".system_generated/logs/transcript.jsonl";
/// The trajectory metadata record is a small protobuf; a conversation that grew
/// a large one is not describing a project directory.
const MAX_ANTIGRAVITY_TRAJECTORY_METADATA_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Claude Code: one transcript per session; titles from a bounded head probe.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Pi: first-line session header plus file mtime.
// ---------------------------------------------------------------------------

fn pi_catalog(roots: &[HistoryRoot], cutoff: SystemTime, catalog: &mut SessionCatalog) {
    for root in roots {
        let discovery = discover_history_files(
            HistoryAdapter::Pi,
            std::slice::from_ref(root),
            HistoryDiscoveryOptions::default(),
        );
        catalog.files_seen += discovery.files_seen;
        catalog.directory_entries_seen += discovery.directory_entries_seen;
        catalog.skipped.extend(discovery.skipped);
        for candidate in discovery.candidates {
            if candidate.modified_at < cutoff {
                continue;
            }
            let (native_session_id, created_at, working_directory) = pi_header(&candidate.path);
            catalog.sessions.push(CatalogSession {
                native_session_id,
                source_path: candidate.path.clone(),
                source_kind: candidate.source_kind,
                title: None,
                created_at,
                updated_at: Some(candidate.modified_at),
                working_directory,
                message_count: None,
                model: None,
                running: false,
                hydrate: CatalogHydration::File(candidate.path),
            });
        }
    }
}

fn pi_header(path: &Path) -> (String, Option<SystemTime>, Option<String>) {
    let header = super::pi::pi_session_header(path);
    (
        header.native_session_id,
        header
            .created_at
            .as_deref()
            .and_then(rfc3339_to_system_time),
        header.working_directory,
    )
}

// ---------------------------------------------------------------------------
// DeepSeek Harness: session-directory layout plus a header-only artifact read.
// ---------------------------------------------------------------------------

/// The Harness names each session directory by the session's durable identity
/// and keeps the artifact's own header as the first row, so a catalog entry
/// costs one header line — never a full event-log decode. Discovery already
/// collapsed each directory to its newest readable generation.
fn deepseek_catalog(roots: &[HistoryRoot], cutoff: SystemTime, catalog: &mut SessionCatalog) {
    for root in roots {
        let discovery = discover_history_files(
            HistoryAdapter::DeepSeekHarness,
            std::slice::from_ref(root),
            HistoryDiscoveryOptions::default(),
        );
        catalog.files_seen += discovery.files_seen;
        catalog.directory_entries_seen += discovery.directory_entries_seen;
        catalog.skipped.extend(discovery.skipped);
        for candidate in discovery.candidates {
            if candidate.modified_at < cutoff {
                continue;
            }
            let Ok(header) = acop_dsh::read_session_header(&candidate.path) else {
                catalog.skipped.push(json!({
                    "path": candidate.path.to_string_lossy(),
                    "reason": "catalog_source_header_unreadable"
                }));
                continue;
            };
            let native_session_id = if header.id.trim().is_empty() {
                candidate
                    .path
                    .parent()
                    .and_then(|directory| directory.file_name())
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string()
            } else {
                header.id
            };
            if native_session_id.trim().is_empty() {
                catalog.skipped.push(json!({
                    "path": candidate.path.to_string_lossy(),
                    "reason": "catalog_session_identity_missing"
                }));
                continue;
            }
            let created_at = header
                .created_at_ms
                .map(|millis| UNIX_EPOCH + std::time::Duration::from_millis(millis));
            let working_directory = header
                .cwd
                .as_deref()
                .and_then(super::project_workspace::bounded_project_workspace);
            catalog.sessions.push(CatalogSession {
                native_session_id,
                source_path: candidate.path.clone(),
                source_kind: candidate.source_kind,
                title: None,
                created_at,
                updated_at: Some(candidate.modified_at),
                working_directory,
                message_count: None,
                model: None,
                running: false,
                hydrate: CatalogHydration::File(candidate.path),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Generic file-metadata catalog for adapters without a native index.
// ---------------------------------------------------------------------------

fn generic_file_catalog(
    adapter: HistoryAdapter,
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        generic_file_root_catalog(adapter, root, cutoff, catalog);
    }
}

fn generic_file_root_catalog(
    adapter: HistoryAdapter,
    root: &HistoryRoot,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    let discovery = discover_history_files(
        adapter,
        std::slice::from_ref(root),
        HistoryDiscoveryOptions::default(),
    );
    catalog.files_seen += discovery.files_seen;
    catalog.directory_entries_seen += discovery.directory_entries_seen;
    catalog.skipped.extend(discovery.skipped);
    for candidate in discovery.candidates {
        push_generic_file_catalog_session(adapter, candidate, cutoff, catalog);
    }
}

fn push_generic_file_catalog_session(
    adapter: HistoryAdapter,
    candidate: HistoryFileCandidate,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    if candidate.modified_at < cutoff {
        return;
    }
    if adapter == HistoryAdapter::Factory
        && candidate.path.extension().is_some_and(|ext| ext == "jsonl")
    {
        let path = candidate.path;
        let Ok(Some(header)) = acop_factory::probe_session_header(&path) else {
            catalog
                .skipped
                .push(json!({"path": path, "reason": "catalog_source_header_unreadable"}));
            return;
        };
        catalog.sessions.push(CatalogSession {
            native_session_id: header
                .id
                .unwrap_or_else(|| acop_factory::codec().session_id(&path)),
            source_path: path.clone(),
            source_kind: candidate.source_kind,
            title: header.title,
            created_at: header
                .first_timestamp
                .as_deref()
                .and_then(rfc3339_to_system_time),
            updated_at: header
                .last_timestamp
                .as_deref()
                .and_then(rfc3339_to_system_time)
                .or(Some(candidate.modified_at)),
            working_directory: header.cwd.as_deref().and_then(bounded_project_workspace),
            message_count: None,
            model: None,
            running: false,
            hydrate: CatalogHydration::File(path),
        });
        return;
    }
    let Ok(metadata) = fs::metadata(&candidate.path) else {
        catalog.skipped.push(json!({
            "path": candidate.path.to_string_lossy(),
            "reason": "catalog_source_metadata_failed"
        }));
        return;
    };
    let scan_config = HistoryScanConfig::from_params(&json!({}));
    let parsed = parse_history_file(
        adapter,
        &candidate.path,
        &candidate.source_kind,
        &metadata,
        scan_config.clone(),
    );
    let parsed = finalize_history_sessions(parsed, &scan_config);
    if parsed.is_empty() {
        catalog.skipped.push(json!({
            "path": candidate.path.to_string_lossy(),
            "reason": "catalog_source_has_no_conversation"
        }));
        return;
    }
    for session in parsed {
        let Some(native_session_id) = session
            .get("nativeSessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
        else {
            catalog.skipped.push(json!({
                "path": candidate.path.to_string_lossy(),
                "reason": "catalog_session_identity_missing"
            }));
            continue;
        };
        let timestamp = |key: &str| {
            session
                .get(key)
                .and_then(Value::as_str)
                .and_then(rfc3339_to_system_time)
        };
        catalog.sessions.push(CatalogSession {
            native_session_id,
            source_path: candidate.path.clone(),
            source_kind: candidate.source_kind.clone(),
            title: session
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            created_at: timestamp("createdAt"),
            updated_at: timestamp("updatedAt").or(Some(candidate.modified_at)),
            working_directory: session
                .get("workingDirectory")
                .and_then(Value::as_str)
                .map(str::to_string),
            message_count: session
                .get("messageCount")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .or_else(|| {
                    session
                        .get("messages")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                }),
            model: session
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            running: session.get("running").and_then(Value::as_bool) == Some(true),
            hydrate: CatalogHydration::File(candidate.path.clone()),
        });
    }
}

// ---------------------------------------------------------------------------
// Shared helpers.
// ---------------------------------------------------------------------------

fn collect_named_files(
    dir: &Path,
    name: &str,
    _depth: usize,
    catalog: &mut SessionCatalog,
    out: &mut Vec<PathBuf>,
) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut children = Vec::new();
        for entry in entries.flatten() {
            catalog.directory_entries_seen = catalog.directory_entries_seen.saturating_add(1);
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                children.push(path);
            } else if entry.file_name().to_str() == Some(name) {
                out.push(path);
            }
        }
        children.sort_by(|left, right| right.cmp(left));
        pending.extend(children);
    }
}

fn collect_named_files_bounded(
    dir: &Path,
    name: &str,
    depth: usize,
    max_depth: usize,
    catalog: &mut SessionCatalog,
    out: &mut Vec<PathBuf>,
) {
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        catalog.directory_entries_seen += 1;
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_named_files_bounded(&path, name, depth + 1, max_depth, catalog, out);
        } else if entry.file_name().to_str() == Some(name) {
            out.push(path);
        }
    }
}

fn sqlite_columns(
    connection: &Connection,
    table: &str,
) -> std::result::Result<HashSet<String>, rusqlite::Error> {
    // Table names are compile-time constants at every call site.
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect()
}

fn rfc3339_to_system_time(value: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(value.trim(), &Rfc3339)
        .ok()
        .map(SystemTime::from)
}

pub(in crate::domain::conversation::history) fn epoch_to_system_time(
    value: i64,
) -> Option<SystemTime> {
    epoch_number_to_rfc3339(value).and_then(|text| rfc3339_to_system_time(&text))
}

#[path = "catalog_hydration.rs"]
mod hydration;
pub(crate) use hydration::stream_catalog_browse_page;
use hydration::{
    catalog_entry_runtime_paths, declared_delegated_title, hydrate_catalog_page, kimi_wire_files,
};

#[path = "catalog_codex_index.rs"]
mod codex_index;
pub(crate) use codex_index::{
    apply_codex_spawn_lineage, codex_delegated_thread_ids, codex_spawn_lineage,
};
use codex_index::{
    codex_catalog, codex_database_spawn_lineage, codex_state_database, explicit_lineage_root,
    openagent_catalog,
};

#[path = "catalog_sqlite_indexes.rs"]
mod sqlite_indexes;
pub(crate) use sqlite_indexes::apply_openagent_parent_lineage;
use sqlite_indexes::{copilot_catalog, devin_catalog, hermes_catalog, read_openagent_sessions};

#[path = "catalog_transcript_indexes.rs"]
mod transcript_indexes;
use transcript_indexes::{antigravity_catalog, claude_catalog, kimi_code_catalog};

#[cfg(test)]
mod deepseek_tests {
    use super::*;

    #[test]
    fn user_sessions_with_probe_like_names_are_visible() {
        let temp = tempfile::tempdir().unwrap();
        let session = temp
            .path()
            .join("user-licoup-agent-probe-project/session-id");
        std::fs::create_dir_all(&session).unwrap();
        let header = json!({
            "type": "session", "version": acop_dsh::FORMAT_VERSION, "id": "session-id",
            "cwd": "/workspace/licoup-agent-probe-project", "createdAt": 1700000000123_i64
        });
        std::fs::write(session.join("session.jsonl"), format!("{header}\n")).unwrap();
        let mut catalog = SessionCatalog::default();
        deepseek_catalog(
            &[HistoryRoot {
                path: temp.path().to_owned(),
                source_kind: "deepseek-harness-session-store".to_owned(),
                explicitly_selected: true,
            }],
            UNIX_EPOCH,
            &mut catalog,
        );
        assert_eq!(catalog.sessions.len(), 1);
        assert_eq!(catalog.sessions[0].native_session_id, "session-id");
    }
}
