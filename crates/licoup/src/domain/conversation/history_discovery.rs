//! Platform-neutral discovery of local agent history files.

use super::source_catalog::{HistoryAdapter, HistoryRoot};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub(crate) struct HistoryFileCandidate {
    pub(crate) path: PathBuf,
    pub(crate) source_kind: String,
    pub(crate) modified_at: SystemTime,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct HistoryDiscoveryOptions {
    pub(crate) archive_mode: bool,
    /// Identities the caller asked for. A file matches when any of them names
    /// it. More than one identity appears when a conversation's delegated work
    /// lives in its own file under its own identity, as Codex records it.
    pub(crate) exact_session_ids: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct HistoryDiscovery {
    pub(crate) candidates: Vec<HistoryFileCandidate>,
    pub(crate) skipped: Vec<Value>,
    pub(crate) files_seen: usize,
    pub(crate) directory_entries_seen: usize,
}

enum HistoryWalkItem {
    Path {
        path: PathBuf,
        store_root: PathBuf,
        source_kind: String,
        explicitly_selected: bool,
        depth: usize,
    },
    Directory {
        path: PathBuf,
        store_root: PathBuf,
        entries: fs::ReadDir,
        source_kind: String,
        explicitly_selected: bool,
        child_depth: usize,
    },
}

pub(crate) fn discover_history_files(
    adapter: HistoryAdapter,
    roots: &[HistoryRoot],
    options: HistoryDiscoveryOptions,
) -> HistoryDiscovery {
    let mut discovery = HistoryDiscovery::default();
    let mut pending = roots
        .iter()
        // Kilo's dedicated database and legacy session roots support exact
        // lookup, but default XDG walks already visit those same paths.
        .filter(|root| {
            adapter != HistoryAdapter::KiloCode
                || root.explicitly_selected
                || !roots.iter().any(|other| {
                    other.source_kind == "kilo-data"
                        && root.path != other.path
                        && root.path.starts_with(&other.path)
                })
        })
        .rev()
        .map(|root| HistoryWalkItem::Path {
            path: root.path.clone(),
            store_root: root.path.clone(),
            source_kind: root.source_kind.clone(),
            explicitly_selected: root.explicitly_selected,
            depth: 0,
        })
        .collect::<Vec<_>>();
    while let Some(item) = pending.pop() {
        match item {
            HistoryWalkItem::Path {
                path,
                store_root,
                source_kind,
                explicitly_selected,
                depth,
            } => discover_path(
                adapter,
                &path,
                &store_root,
                &source_kind,
                explicitly_selected,
                &options,
                &mut discovery,
                depth,
                &mut pending,
            ),
            HistoryWalkItem::Directory {
                path,
                store_root,
                mut entries,
                source_kind,
                explicitly_selected,
                child_depth,
            } => match entries.next() {
                Some(Ok(entry)) => {
                    discovery.directory_entries_seen =
                        discovery.directory_entries_seen.saturating_add(1);
                    pending.push(HistoryWalkItem::Directory {
                        path,
                        store_root: store_root.clone(),
                        entries,
                        source_kind: source_kind.clone(),
                        explicitly_selected,
                        child_depth,
                    });
                    pending.push(HistoryWalkItem::Path {
                        path: entry.path(),
                        store_root,
                        source_kind,
                        explicitly_selected,
                        depth: child_depth,
                    });
                }
                Some(Err(error)) => {
                    discovery.skipped.push(json!({
                        "path": display_path(&path),
                        "reason": "read_dir_entry_failed",
                        "error": error.to_string()
                    }));
                    pending.push(HistoryWalkItem::Directory {
                        path,
                        store_root,
                        entries,
                        source_kind,
                        explicitly_selected,
                        child_depth,
                    });
                }
                None => {}
            },
        }
    }
    if adapter == HistoryAdapter::DeepSeekHarness {
        retain_newest_deepseek_generations(&mut discovery.candidates);
    }
    discovery
}

/// One Harness session directory can hold several generations of the same log
/// (`session.jsonl`, `session.v3.jsonl.zstd`, …) — generations of one artifact,
/// not distinct conversations. The reader is written against
/// `CURRENT_FORMAT_VERSION`, so the newest generation it can decode wins; a
/// directory whose artifacts are all newer falls back to the newest one, which
/// the parser then refuses by name instead of guessing at an unread schema.
fn retain_newest_deepseek_generations(candidates: &mut Vec<HistoryFileCandidate>) {
    use licoup_agent_deepseek::session_store::CURRENT_FORMAT_VERSION;
    use std::collections::BTreeMap;
    let mut best = BTreeMap::<std::path::PathBuf, (u64, usize)>::new();
    let mut fallback = BTreeMap::<std::path::PathBuf, (u64, usize)>::new();
    let mut keep = std::collections::BTreeSet::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let (Some(directory), Some(generation)) = (
            candidate.path.parent(),
            crate::domain::conversation::source_catalog::deepseek_generation(&candidate.path),
        ) else {
            keep.insert(index);
            continue;
        };
        let target = if generation <= CURRENT_FORMAT_VERSION {
            &mut best
        } else {
            &mut fallback
        };
        match target.get(directory) {
            Some((kept, _)) if *kept >= generation => {}
            _ => {
                target.insert(directory.to_path_buf(), (generation, index));
            }
        }
    }
    for directory in best.keys().chain(fallback.keys()) {
        let index = best
            .get(directory)
            .or_else(|| fallback.get(directory))
            .map(|(_, index)| *index);
        if let Some(index) = index {
            keep.insert(index);
        }
    }
    let mut index = 0usize;
    candidates.retain(|_| {
        let retained = keep.contains(&index);
        index += 1;
        retained
    });
}

#[allow(clippy::too_many_arguments)]
fn discover_path(
    adapter: HistoryAdapter,
    path: &Path,
    store_root: &Path,
    source_kind: &str,
    explicitly_selected: bool,
    options: &HistoryDiscoveryOptions,
    discovery: &mut HistoryDiscovery,
    depth: usize,
    pending: &mut Vec<HistoryWalkItem>,
) {
    if adapter != HistoryAdapter::Copilot
        && !options.archive_mode
        && let Some(reason) = excluded_history_path_reason(path)
    {
        record_skip(discovery, path, reason);
        return;
    }
    if !explicitly_selected
        && crate::domain::targets::scan_paths::denied(
            path,
            licoup_foundation::platform::paths::user_home_from_env().as_deref(),
        )
    {
        record_skip(discovery, path, "denied_personal_location");
        return;
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            record_skip(discovery, path, "not_present");
            return;
        }
        Err(error) => {
            discovery.skipped.push(json!({
                "path": display_path(path),
                "reason": "metadata_failed",
                "error": error.to_string()
            }));
            return;
        }
    };
    if metadata.file_type().is_symlink() {
        let reason = if crate::domain::targets::scan_paths::symlink_escapes_denied_location(path) {
            "denied_symlink_escape"
        } else {
            "symlink_not_followed"
        };
        record_skip(discovery, path, reason);
        return;
    }
    if metadata.is_dir() {
        // Kilo also keeps plugins, logs and caches under its data directories.
        // Database files and explicitly selected roots are independent of this walk.
        if adapter == HistoryAdapter::KiloCode
            && !explicitly_selected
            && depth > 0
            && !kilo_store_directory_admitted(store_root, path)
        {
            record_skip(discovery, path, "excluded_non_history_directory");
            return;
        }
        // The Hermes store root is the agent's whole application home
        // (`{home}/.hermes`): toolchains, vendored runtimes, caches, checkouts
        // and log trees sit beside the session-bearing layout. Descending
        // those subtrees reads hundreds of thousands of non-session artifacts
        // per call and burns CPU for the process lifetime, so browse and
        // exact reads descend only where Hermes persists conversations —
        // `sessions/` and profile islands (`profiles/<name>`). Root-level
        // files (the shared `state.db`, imported `<id>.jsonl`) are unaffected:
        // directory admission only ever gates descent.
        if adapter == HistoryAdapter::Hermes
            && !explicitly_selected
            && depth > 0
            && !hermes_store_directory_admitted(store_root, path)
        {
            record_skip(discovery, path, "excluded_non_history_directory");
            return;
        }
        // Devin's CLI home holds one conversation database at its root beside
        // massive operational trees (`logs/`, `session_locks/`, `summaries/`,
        // `plugins_cache/` — tens of thousands of files that never carry
        // conversations). Browse reads only the root-level `sessions.db` and
        // never descends.
        if adapter == HistoryAdapter::Devin && !explicitly_selected && depth > 0 {
            record_skip(discovery, path, "excluded_non_history_directory");
            return;
        }
        // Directed exact lookup visits only deterministic layout paths: once a
        // tree-identity store puts conversation directories at a known depth,
        // siblings that no requested identity can name are skipped without
        // descending. Structural directories (`agent-transcripts`, `agents`)
        // and every ancestor of a requested identity are always kept, so
        // delegated tasks inside a conversation directory stay discoverable.
        if exact_directory_can_be_pruned(
            adapter,
            source_kind,
            path,
            &options.exact_session_ids,
            depth,
        ) {
            record_skip(discovery, path, "exact_session_miss");
            return;
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => {
                discovery.skipped.push(json!({
                    "path": display_path(path),
                    "reason": "read_dir_failed",
                    "error": error.to_string()
                }));
                return;
            }
        };
        pending.push(HistoryWalkItem::Directory {
            path: path.to_path_buf(),
            store_root: store_root.to_path_buf(),
            entries,
            source_kind: source_kind.to_owned(),
            explicitly_selected,
            child_depth: depth.saturating_add(1),
        });
        return;
    }
    if !metadata.is_file() {
        record_skip(discovery, path, "unsupported_file_type");
        return;
    }

    if !exact_session_candidate(adapter, path, source_kind, options) {
        return;
    }
    discovery.files_seen = discovery.files_seen.saturating_add(1);
    let extension = extension(path);
    if !adapter.accepts_file(path, &extension) {
        return;
    }
    discovery.candidates.push(HistoryFileCandidate {
        path: path.to_path_buf(),
        source_kind: source_kind.to_owned(),
        modified_at: metadata.modified().unwrap_or(UNIX_EPOCH),
    });
}

fn exact_session_candidate(
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    options: &HistoryDiscoveryOptions,
) -> bool {
    if options.exact_session_ids.is_empty() {
        return true;
    }
    options
        .exact_session_ids
        .iter()
        .any(|session_id| exact_session_candidate_for_id(adapter, path, source_kind, session_id))
}

fn exact_session_candidate_for_id(
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    session_id: &str,
) -> bool {
    match (adapter, source_kind) {
        (HistoryAdapter::Codex, "codex-session-store" | "codex-archived-session-store") => path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|stem| stem == session_id || stem.ends_with(&format!("-{session_id}"))),
        // Claude Code keeps one directory per conversation and puts each
        // delegated task inside it under its own name, so matching only the file
        // name would drop every delegated task of the requested conversation.
        // Matching any path component also keeps the read from parsing every
        // conversation of every project.
        // Kimi Code keeps every agent of one conversation under
        // `<session>/agents/<id>/wire.jsonl`, so the conversation directory is the
        // only part of the path that names it.
        (HistoryAdapter::ClaudeCode, "claude-project-transcripts")
        | (HistoryAdapter::KimiCode, "kimi-code-session-store") => {
            path_identity_matches(path, session_id)
        }
        // The Harness names each session directory by the session's durable
        // identity, so the directory component is the exact match.
        (HistoryAdapter::DeepSeekHarness, "deepseek-harness-session-store") => {
            path_identity_matches(path, session_id)
        }
        (
            HistoryAdapter::Codex,
            "codex-prompt-history"
            | "codex-session-index"
            | "codex-memory"
            | "codex-rollout-summary",
        ) => false,
        _ => true,
    }
}

fn path_identity_matches(path: &Path, session_id: &str) -> bool {
    path.components()
        .filter_map(|component| component.as_os_str().to_str())
        .any(|component| component == session_id)
        || path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem == session_id)
}

/// Whether a directory cannot hold any file of the requested exact sessions
/// and should be skipped without descending. Only tree-identity stores with a
/// deterministic conversation-directory depth are pruned; every other adapter
/// keeps its complete full walk and the per-file identity predicate.
fn exact_directory_can_be_pruned(
    adapter: HistoryAdapter,
    source_kind: &str,
    path: &Path,
    exact_session_ids: &[String],
    depth: usize,
) -> bool {
    if exact_session_ids.is_empty() {
        return false;
    }
    let (prunable_from, structural) = match (adapter, source_kind) {
        (HistoryAdapter::ClaudeCode, "claude-project-transcripts") => (2, &[][..]),
        (HistoryAdapter::KimiCode, "kimi-code-session-store") => (2, &["agents"][..]),
        // Sessions live at `<root>/<project>/<session id>/`: the project layer
        // at depth 1 is not an identity, the session directory at depth 2 is.
        (HistoryAdapter::DeepSeekHarness, "deepseek-harness-session-store") => (2, &[][..]),
        _ => return false,
    };
    if depth < prunable_from {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if structural.contains(&name) {
        return false;
    }
    let any_id_in_path = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .any(|component| exact_session_ids.iter().any(|id| component == id));
    !any_id_in_path
}

fn kilo_store_directory_admitted(root: &Path, directory: &Path) -> bool {
    let Ok(relative) = directory.strip_prefix(root) else {
        return false;
    };
    let mut parts = relative.iter().filter_map(|part| part.to_str());
    match parts.next() {
        Some("tasks" | "sessions" | "session") => true,
        Some("storage") => matches!(
            parts.next(),
            None | Some(
                "session"
                    | "sessions"
                    | "tasks"
                    | "message"
                    | "part"
                    | "session_diff"
                    | "session_share"
            )
        ),
        _ => false,
    }
}

/// Whether a directory under a Hermes store root may hold session artifacts:
/// `sessions/` request dumps (and anything nested beneath them) plus profile
/// islands — `profiles/<name>` files are read for each island's own
/// `state.db`, and `profiles/<name>/sessions/` keeps the island's dumps.
/// Every other subtree is application machinery, not history.
fn hermes_store_directory_admitted(store_root: &Path, directory: &Path) -> bool {
    let Ok(relative) = directory.strip_prefix(store_root) else {
        return false;
    };
    let mut components = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str());
    match components.next() {
        Some("sessions") => true,
        Some("profiles") => components.nth(1).is_none_or(|name| name == "sessions"),
        _ => false,
    }
}

fn excluded_history_path_reason(path: &Path) -> Option<&'static str> {
    let components = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>();
    if components
        .windows(2)
        .any(|window| window == [".system_generated", "tasks"])
    {
        return Some("excluded_generated_task_logs");
    }
    if let Some(reason) = excluded_delegated_bookkeeping_reason(path, &components) {
        return Some(reason);
    }
    components
        .iter()
        .any(|name| {
            matches!(
                *name,
                "node_modules" | ".git" | "target" | "build" | "dist" | ".next"
            )
        })
        .then_some("excluded_non_history_directory")
}

/// Bookkeeping an agent writes beside a delegated task.
///
/// Claude Code stores `<task>.meta.json`, `journal.jsonl`, and raw
/// `tool-results/` output next to the task transcripts. None of them is a
/// conversation, and `<task>.meta.json` is actively harmful: it carries no
/// session field, so the generic reader falls back to the nearest conversation
/// directory and the record claims the conversation's own identity. The delegated
/// tasks then attach to that record instead of the conversation and disappear
/// from it.
fn excluded_delegated_bookkeeping_reason(path: &Path, components: &[&str]) -> Option<&'static str> {
    if components.contains(&"tool-results") {
        return Some("excluded_raw_tool_output");
    }
    if !components.contains(&"subagents") {
        return None;
    }
    let stem = path.file_stem().and_then(|value| value.to_str())?;
    (stem == "journal" || stem.ends_with(".meta")).then_some("excluded_delegated_task_bookkeeping")
}

fn record_skip(discovery: &mut HistoryDiscovery, path: &Path, reason: &'static str) {
    discovery.skipped.push(json!({
        "path": display_path(path),
        "reason": reason
    }));
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

#[cfg(test)]
#[path = "history_discovery_tests.rs"]
mod tests;
