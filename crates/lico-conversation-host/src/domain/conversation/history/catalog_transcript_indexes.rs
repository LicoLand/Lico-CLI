use super::*;

pub(super) fn kimi_code_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        if root.source_kind != "kimi-code-session-store" {
            continue;
        }
        let mut state_files = Vec::<PathBuf>::new();
        collect_named_files(&root.path, "state.json", 0, catalog, &mut state_files);
        for path in state_files {
            catalog.files_seen += 1;
            match read_kimi_state(&path) {
                Some(entry) => {
                    if entry.recency() >= cutoff {
                        catalog.sessions.push(entry);
                    }
                }
                None => catalog.skipped.push(json!({
                    "path": path.to_string_lossy(),
                    "reason": "kimi_state_unreadable"
                })),
            }
        }
    }
}

pub(super) fn read_kimi_state(path: &Path) -> Option<CatalogSession> {
    let raw = fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<Value>(&raw).ok()?;
    let session_dir = path.parent()?.to_path_buf();
    let native_session_id = session_dir.file_name()?.to_str()?.to_string();
    let wire = kimi_wire_files(&session_dir).into_iter().next();
    Some(CatalogSession {
        native_session_id,
        source_path: wire.unwrap_or_else(|| path.to_path_buf()),
        source_kind: "kimi-code-session-store".to_string(),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        created_at: value
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(rfc3339_to_system_time),
        updated_at: value
            .get("updatedAt")
            .and_then(Value::as_str)
            .and_then(rfc3339_to_system_time),
        working_directory: value
            .get("workDir")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string),
        message_count: None,
        model: None,
        running: false,
        hydrate: CatalogHydration::KimiWireDirectory(session_dir),
    })
}

/// Group discovered transcripts by the conversation they belong to, so each
/// conversation carries its delegated task transcripts instead of letting them
/// occupy their own browse rows.
pub(super) fn group_delegated_transcripts(
    candidates: Vec<super::super::super::history_discovery::HistoryFileCandidate>,
) -> BTreeMap<String, DelegatedTranscriptUnit> {
    let mut transcripts = BTreeMap::<String, DelegatedTranscriptUnit>::new();
    for candidate in candidates {
        let Some(session_id) = transcript_conversation_id(&candidate.path) else {
            continue;
        };
        if transcript_is_delegated(&candidate.path)
            && !delegated_file_is_transcript(&candidate.path)
        {
            // Workflow bookkeeping beside a delegated task is not a conversation.
            continue;
        }
        let unit = transcripts.entry(session_id).or_default();
        if transcript_is_delegated(&candidate.path) {
            unit.delegated
                .push((candidate.modified_at, candidate.path.clone()));
        } else {
            unit.transcript = Some(candidate.path.clone());
        }
        unit.modified_at = unit.modified_at.max(candidate.modified_at);
        unit.source_kind = candidate.source_kind;
    }
    for unit in transcripts.values_mut() {
        // Newest delegated work first; every explicitly related child remains
        // part of the hydration unit.
        unit.delegated
            .sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    }
    transcripts
}

pub(super) fn push_delegated_transcript_units(
    units: BTreeMap<String, DelegatedTranscriptUnit>,
    working_directory: Option<&str>,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for (native_session_id, unit) in units {
        if unit.modified_at < cutoff {
            continue;
        }
        let Some(transcript) = unit.transcript else {
            // Every orphan keeps its task identity. The missing parent's id
            // cannot name any of these separate hydration units.
            for (updated_at, orphan) in unit.delegated {
                let Some((task_id, _)) = delegated_transcript_lineage(&orphan) else {
                    continue;
                };
                catalog.sessions.push(CatalogSession {
                    native_session_id: task_id,
                    source_path: orphan.clone(),
                    source_kind: unit.source_kind.clone(),
                    title: None,
                    created_at: None,
                    updated_at: Some(updated_at),
                    working_directory: working_directory.map(str::to_string),
                    message_count: None,
                    model: None,
                    running: false,
                    hydrate: CatalogHydration::File(orphan),
                });
            }
            continue;
        };
        catalog.sessions.push(CatalogSession {
            native_session_id,
            source_path: transcript.clone(),
            source_kind: unit.source_kind,
            title: None,
            created_at: None,
            updated_at: Some(unit.modified_at),
            working_directory: working_directory.map(str::to_string),
            message_count: None,
            model: None,
            running: false,
            hydrate: CatalogHydration::TranscriptWithDelegatedTasks {
                transcript,
                delegated: unit.delegated.into_iter().map(|(_, path)| path).collect(),
            },
        });
    }
}

/// Antigravity keeps one conversation per directory under
/// `~/.gemini/antigravity/brain/<conversationId>/` and its readable transcript at
/// `.system_generated/logs/transcript.jsonl`.
///
/// The same tree also holds the CLI's own rotating logs, crash reports, skill
/// bundles, and knowledge files. Cataloguing files generically turned thousands
/// of log lines into conversations and exhausted the discovery budget before any
/// real conversation was reached, so the browse list held no Antigravity
/// conversation at all and none of them had a project directory.
pub(super) fn antigravity_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        if root.source_kind != "antigravity-bridge" {
            // IDE state and CLI logs hold no conversation transcript.
            continue;
        }
        let brain = root.path.join(ANTIGRAVITY_BRAIN_DIRECTORY);
        let Ok(entries) = fs::read_dir(&brain) else {
            continue;
        };
        let trajectories = root.path.join(ANTIGRAVITY_TRAJECTORY_DIRECTORY);
        let mut conversations = Vec::<PathBuf>::new();
        for entry in entries.flatten() {
            catalog.directory_entries_seen += 1;
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                conversations.push(path);
            }
        }
        conversations.sort();
        for conversation in conversations {
            let Some(conversation_id) = conversation
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let transcript = conversation.join(ANTIGRAVITY_TRANSCRIPT);
            let Ok(metadata) = fs::metadata(&transcript) else {
                continue;
            };
            catalog.files_seen += 1;
            let modified_at = metadata.modified().unwrap_or(UNIX_EPOCH);
            if modified_at < cutoff {
                continue;
            }
            catalog.sessions.push(CatalogSession {
                native_session_id: conversation_id.to_string(),
                source_path: transcript.clone(),
                source_kind: root.source_kind.clone(),
                title: None,
                created_at: None,
                updated_at: Some(modified_at),
                working_directory: antigravity_trajectory_workspace(&trajectories, conversation_id),
                message_count: None,
                model: None,
                running: false,
                hydrate: CatalogHydration::File(transcript),
            });
        }
    }
}

/// Project directory of one Antigravity conversation.
///
/// Antigravity records the workspace as a `file://` URI inside the trajectory
/// metadata record of `conversations/<conversationId>.db`. The record is a
/// protobuf with no published schema, so the URI is recovered by scanning the
/// bytes rather than by decoding fields, and only a bounded absolute project
/// directory is accepted.
pub(super) fn antigravity_trajectory_workspace(
    trajectories: &Path,
    conversation_id: &str,
) -> Option<String> {
    let database = trajectories.join(format!("{conversation_id}.db"));
    if !database.is_file() {
        return None;
    }
    let connection = open_read_only_connection(&database)?;
    if !sqlite_table_exists(&connection, "trajectory_metadata_blob") {
        return None;
    }
    let mut statement = connection
        .prepare("SELECT data FROM trajectory_metadata_blob LIMIT 4")
        .ok()?;
    let rows = statement
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .ok()?;
    for record in rows.flatten() {
        if record.len() > MAX_ANTIGRAVITY_TRAJECTORY_METADATA_BYTES {
            continue;
        }
        if let Some(workspace) = first_file_uri_workspace(&record) {
            return Some(workspace);
        }
    }
    None
}

/// First `file:///…` path embedded in an opaque record, as a bounded project
/// directory. Scanning stops at the first byte that cannot belong to a path so a
/// neighbouring protobuf field is never absorbed into it.
pub(super) fn first_file_uri_workspace(record: &[u8]) -> Option<String> {
    const PREFIX: &[u8] = b"file:///";
    let start = record
        .windows(PREFIX.len())
        .position(|window| window == PREFIX)?
        + PREFIX.len()
        - 1;
    let end = record[start..]
        .iter()
        .position(|byte| {
            !matches!(byte, 0x20..=0x7e) || matches!(byte, b'"' | b'<' | b'>' | b'|' | b'?' | b'*')
        })
        .map(|offset| start + offset)
        .unwrap_or(record.len());
    let candidate = std::str::from_utf8(&record[start..end]).ok()?;
    bounded_project_workspace(candidate)
}

pub(super) fn claude_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        if root.source_kind != "claude-project-transcripts" {
            // `~/.claude.json` is client configuration and prompt history, not a
            // conversation store.
            continue;
        }
        let discovery = discover_history_files(
            HistoryAdapter::ClaudeCode,
            std::slice::from_ref(root),
            HistoryDiscoveryOptions::default(),
        );
        catalog.files_seen += discovery.files_seen;
        catalog.directory_entries_seen += discovery.directory_entries_seen;
        catalog.skipped.extend(discovery.skipped);
        // Claude Code stores each delegated task under
        // `<sessionId>/subagents/agent-<taskId>.jsonl`, so grouping is what keeps
        // sidechain work inside its conversation. Tool results, workflow records,
        // and other per-session artifacts share the tree and are not
        // conversations.
        let candidates = discovery
            .candidates
            .into_iter()
            .filter(|candidate| claude_transcript_candidate(&candidate.path))
            .collect::<Vec<_>>();
        let units = group_delegated_transcripts(candidates);
        let mut grouped = SessionCatalog::default();
        push_delegated_transcript_units(units, None, cutoff, &mut grouped);
        for mut entry in grouped.sessions {
            entry.title = claude_head_title(&entry.source_path);
            catalog.sessions.push(entry);
        }
    }
}

/// Whether one file in the Claude Code project tree is a conversation transcript.
///
/// The tree also holds `tool-results/<id>.txt`, `workflows/<id>.json`, and other
/// per-session artifacts. None of them is a conversation, and listing them fills
/// the browse list with empty rows.
pub(super) fn claude_transcript_candidate(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "jsonl" | "ndjson") {
        return false;
    }
    if transcript_is_delegated(path) {
        return delegated_file_is_transcript(path);
    }
    !path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .any(|component| matches!(component, "tool-results" | "workflows"))
}

/// Cheap title probe: scan only a bounded head prefix of the transcript for the
/// first summary or user line instead of parsing the session content.
pub(super) fn claude_head_title(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut head = Vec::new();
    reader
        .by_ref()
        .take(MAX_TITLE_PROBE_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    let head = String::from_utf8_lossy(&head);
    for line in head.lines().take(MAX_TITLE_PROBE_LINES) {
        if line.len() > MAX_TITLE_PROBE_LINE_BYTES {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("summary") => {
                if let Some(summary) = value
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                {
                    return Some(title_from_text(summary));
                }
            }
            Some("user") => {
                let message = value.get("message")?;
                let text = match message.get("content") {
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(Value::Array(blocks)) => blocks.iter().find_map(|block| {
                        (block.get("type").and_then(Value::as_str) == Some("text"))
                            .then(|| block.get("text").and_then(Value::as_str))
                            .flatten()
                            .map(str::to_string)
                    }),
                    _ => None,
                };
                if let Some(text) = text.filter(|value| !value.trim().is_empty()) {
                    return Some(title_from_text(&text));
                }
            }
            _ => {}
        }
    }
    None
}
