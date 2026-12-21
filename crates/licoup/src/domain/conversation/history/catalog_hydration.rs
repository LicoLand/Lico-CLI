use super::*;

pub(super) fn hydrate_catalog_page(
    adapter: HistoryAdapter,
    page: &[CatalogSession],
    skipped: &mut Vec<Value>,
    cache: &mut HistoryProjectionCache,
    counters: &mut BrowseWorkCounters,
    scan_config: &HistoryScanConfig,
    params: &Value,
) -> Vec<Value> {
    let mut units = BTreeMap::<PathBuf, (String, CatalogHydration, Vec<usize>)>::new();
    for (index, entry) in page.iter().enumerate() {
        match &entry.hydrate {
            CatalogHydration::File(path) => {
                let unit = units.entry(path.clone()).or_insert_with(|| {
                    (
                        entry.source_kind.clone(),
                        CatalogHydration::File(path.clone()),
                        Vec::new(),
                    )
                });
                unit.2.push(index);
            }
            CatalogHydration::KimiWireDirectory(directory) => {
                let unit = units.entry(directory.clone()).or_insert_with(|| {
                    (
                        entry.source_kind.clone(),
                        CatalogHydration::KimiWireDirectory(directory.clone()),
                        Vec::new(),
                    )
                });
                unit.2.push(index);
            }
            CatalogHydration::TranscriptWithDelegatedTasks {
                transcript,
                delegated,
            } => {
                let unit = units.entry(transcript.clone()).or_insert_with(|| {
                    (
                        entry.source_kind.clone(),
                        CatalogHydration::TranscriptWithDelegatedTasks {
                            transcript: transcript.clone(),
                            delegated: delegated.clone(),
                        },
                        Vec::new(),
                    )
                });
                unit.2.push(index);
            }
            CatalogHydration::None => {}
        }
    }

    let mut resolved = BTreeMap::<usize, Value>::new();
    let mut units_with_content = HashSet::<&PathBuf>::new();
    for (unit_path, (source_kind, hydration, indexes)) in &units {
        // A hydration unit is shared by every page entry that names it. A
        // shared store (one OpenCode/Kilo database) must not pay a whole-store
        // parse for a page slice: the unit parse and its cache key are scoped
        // to the sessions this page renders.
        let unit_scope = indexes
            .iter()
            .map(|index| page[*index].native_session_id.trim())
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        let mut unit_scan_config = scan_config.clone();
        unit_scan_config.hydrate_session_ids = unit_scope.clone();
        let key = projection_cache_key(adapter, source_kind, hydration, params, &unit_scope);
        let sessions = match key.as_ref().and_then(|key| cache.get(key)) {
            Some(cached) => {
                counters.cache_hits += 1;
                cached
            }
            None => {
                if key.is_some() {
                    counters.cache_misses += 1;
                }
                let parsed = parse_catalog_unit(
                    adapter,
                    unit_path,
                    source_kind,
                    hydration,
                    params,
                    &unit_scan_config,
                );
                counters.parsed_sessions += parsed.len();
                let parsed = catalog_cache_projection(parsed);
                if let Some(key) = key.as_ref().filter(|_| !parsed.is_empty()) {
                    cache.insert(key.clone(), parsed.clone());
                }
                parsed
            }
        };
        if !sessions.is_empty() {
            units_with_content.insert(unit_path);
        }
        for index in indexes {
            let wanted = page[*index].native_session_id.as_str();
            let Some(session) = sessions.iter().find(|session| {
                session
                    .get("nativeSessionId")
                    .and_then(Value::as_str)
                    .is_some_and(|native_id| native_id == wanted)
            }) else {
                continue;
            };
            let mut session = session.clone();
            if let Some(object) = session.as_object_mut() {
                // Native catalog metadata wins over content-derived projection.
                if let Some(title) = page[*index]
                    .title
                    .as_deref()
                    .filter(|title| meaningful_explicit_title(title))
                {
                    object.insert("title".to_string(), json!(title_from_text(title)));
                }
                if let Some(working_directory) = page[*index]
                    .working_directory
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                {
                    object.insert("workingDirectory".to_string(), json!(working_directory));
                }
                if let Some(model) = page[*index]
                    .model
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                {
                    object.insert("model".to_string(), json!(model));
                }
                if adapter == HistoryAdapter::Copilot {
                    if let Some(created_at) = page[*index].created_at {
                        object.insert("createdAt".to_string(), json!(system_time(created_at)));
                    }
                    if let Some(updated_at) = page[*index].updated_at {
                        object.insert("updatedAt".to_string(), json!(system_time(updated_at)));
                    }
                }
                if page[*index].running {
                    object.insert("running".to_string(), json!(true));
                } else {
                    object.remove("running");
                }
                let recorded_message_count = object
                    .get("messageCount")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
                    let total = recorded_message_count
                        .unwrap_or(messages.len())
                        .max(messages.len());
                    trim_browse_messages(messages);
                    let returned = messages.len();
                    let start = total.saturating_sub(returned);
                    let next_before = (start > 0)
                        .then(|| messages.first())
                        .flatten()
                        .and_then(|message| message.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    object.insert("messageCount".to_string(), json!(total));
                    object.insert("sourceMessageCount".to_string(), json!(total));
                    object.insert(
                        "messagePage".to_string(),
                        json!({
                            "start": start,
                            "endExclusive": total,
                            "returned": returned,
                            "total": total,
                            "hasEarlier": start > 0,
                            "nextBefore": next_before
                        }),
                    );
                }
                super::super::query::retain_message_page_semantics(object);
            }
            resolved.insert(*index, session);
        }
    }

    page.iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            if let Some(session) = resolved.remove(&index) {
                return Some(session);
            }
            // A source that parsed into conversations, none of which is this
            // entry, means the entry identity does not name a conversation in it
            // — an index key, a config record, or workflow bookkeeping. A stub
            // there would put an empty row in the browse list.
            if (adapter == HistoryAdapter::Factory
                && entry
                    .source_path
                    .extension()
                    .is_some_and(|ext| ext == "jsonl"))
                || catalog_entry_content_source(entry)
                    .is_some_and(|unit| units_with_content.contains(&unit))
            {
                skipped.push(json!({
                    "path": entry.source_path.to_string_lossy(),
                    "reason": "catalog_entry_is_not_a_conversation"
                }));
                return None;
            }
            catalog_session_stub(adapter, entry).or_else(|| {
                skipped.push(json!({
                    "path": entry.source_path.to_string_lossy(),
                    "reason": "catalog_metadata_unavailable"
                }));
                None
            })
        })
        .collect()
}

/// Streaming variant of the browse list: hydrate one catalog unit at a time
/// and hand each finished session projection to `emit` in ascending page
/// order within its unit, dropping the unit's parsed JSON before the next
/// unit is read. Units are processed in order of their earliest page index,
/// so emission order matches the list order except when one hydration unit
/// straddles another unit's entries — a rare shared-store overlap the wire
/// order does not contractually depend on. Returns the same metadata fields
/// the DOM list projects (minus the sessions array).
pub(crate) fn stream_catalog_browse_page<F: FnMut(&Value), G: FnOnce(&Value)>(
    adapter: HistoryAdapter,
    agent_id: &str,
    params: &Value,
    scan_config: &HistoryScanConfig,
    mut emit: F,
    start: G,
) -> (usize, Value) {
    let mut catalog = load_session_catalog(adapter, params, SystemTime::now());
    let archived = archived_native_sessions(agent_id);
    if !archived.is_empty() {
        catalog
            .sessions
            .retain(|session| !archived.contains(session.native_session_id.as_str()));
    }
    let total_sessions = catalog.sessions.len();
    let offset = scan_config.page.offset;
    let target_count = scan_config.page.limit;
    let codex_observation =
        (adapter == HistoryAdapter::Codex).then(CodexRuntimeObservation::capture);
    start(&json!({
        "offset": offset,
        "limit": scan_config.page.limit,
        "totalSessions": total_sessions,
        "hasMore": scan_config.page.has_more(total_sessions)
    }));
    let mut cache = HistoryProjectionCache::open(params);
    let mut counters = BrowseWorkCounters::default();
    let mut hydration_skipped = Vec::new();
    let mut emitted = 0_usize;
    let mut cursor = offset.min(total_sessions);
    let default_chunk = target_count
        .unwrap_or_else(|| total_sessions.saturating_sub(cursor))
        .max(1);

    while cursor < total_sessions {
        let remaining_needed = target_count.map(|limit| limit.saturating_sub(emitted));
        if remaining_needed == Some(0) {
            break;
        }
        let step = remaining_needed.unwrap_or(default_chunk).max(1);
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
        for session in hydrated {
            emit(&session);
            emitted += 1;
        }
        if target_count.is_none() {
            break;
        }
    }
    cache.save();
    let mut skipped = catalog.skipped;
    skipped.append(&mut hydration_skipped);
    let has_more = cursor < total_sessions;
    let _ = &counters;
    (
        emitted,
        json!({
            "page": {
                "offset": offset,
                "limit": scan_config.page.limit,
                "totalSessions": total_sessions,
                "hasMore": has_more
            },
            "sources": {
                "filesSeen": catalog.files_seen,
                "directoryEntriesSeen": catalog.directory_entries_seen,
                "skipped": skipped
            }
        }),
    )
}

pub(super) fn catalog_cache_projection(mut sessions: Vec<Value>) -> Vec<Value> {
    for session in &mut sessions {
        let Some(object) = session.as_object_mut() else {
            continue;
        };
        let total = object
            .get("messageCount")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .or_else(|| {
                object
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::len)
            })
            .unwrap_or(0);
        let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) else {
            continue;
        };
        trim_browse_messages(messages);
        let returned = messages.len();
        let start = total.saturating_sub(returned);
        let next_before = (start > 0)
            .then(|| messages.first())
            .flatten()
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        object.insert("messageCount".to_string(), json!(total));
        object.insert("sourceMessageCount".to_string(), json!(total));
        object.insert(
            "messagePage".to_string(),
            json!({
                "start": start,
                "endExclusive": total,
                "returned": returned,
                "total": total,
                "hasEarlier": start > 0,
                "nextBefore": next_before
            }),
        );
        super::super::query::retain_message_page_semantics(object);
    }
    sessions
}

pub(super) fn trim_browse_messages(messages: &mut Vec<Value>) {
    let overflow = messages.len().saturating_sub(CATALOG_HYDRATED_MESSAGE_CAP);
    if overflow > 0 {
        messages.drain(0..overflow);
    }
}

/// Hydration unit key of one catalog entry, when it has content to parse.
pub(super) fn catalog_entry_content_source(entry: &CatalogSession) -> Option<&PathBuf> {
    match &entry.hydrate {
        CatalogHydration::File(path) => Some(path),
        CatalogHydration::KimiWireDirectory(directory) => Some(directory),
        CatalogHydration::TranscriptWithDelegatedTasks { transcript, .. } => Some(transcript),
        CatalogHydration::None => None,
    }
}

pub(super) fn catalog_entry_runtime_paths(entry: &CatalogSession) -> Vec<&Path> {
    match &entry.hydrate {
        CatalogHydration::File(path) => vec![path.as_path()],
        CatalogHydration::TranscriptWithDelegatedTasks {
            transcript,
            delegated,
            ..
        } => std::iter::once(transcript.as_path())
            .chain(delegated.iter().map(PathBuf::as_path))
            .collect(),
        CatalogHydration::KimiWireDirectory(_) | CatalogHydration::None => Vec::new(),
    }
}

pub(super) fn parse_catalog_unit(
    adapter: HistoryAdapter,
    unit_path: &Path,
    source_kind: &str,
    hydration: &CatalogHydration,
    params: &Value,
    scan_config: &HistoryScanConfig,
) -> Vec<Value> {
    let mut sessions = Vec::<Value>::new();
    match hydration {
        CatalogHydration::File(path) => {
            if let Ok(metadata) = fs::metadata(path) {
                sessions.extend(parse_catalog_history_file(
                    adapter,
                    path,
                    source_kind,
                    &metadata,
                    scan_config,
                ));
            }
        }
        CatalogHydration::KimiWireDirectory(directory) => {
            for wire in kimi_wire_files(directory) {
                if let Ok(metadata) = fs::metadata(&wire) {
                    sessions.extend(parse_history_file(
                        adapter,
                        &wire,
                        source_kind,
                        &metadata,
                        scan_config.clone(),
                    ));
                }
            }
        }
        CatalogHydration::TranscriptWithDelegatedTasks {
            transcript,
            delegated,
        } => {
            if let Ok(metadata) = fs::metadata(transcript) {
                sessions.extend(parse_history_file(
                    adapter,
                    transcript,
                    source_kind,
                    &metadata,
                    scan_config.clone(),
                ));
            }
            for child in delegated {
                let Ok(metadata) = fs::metadata(child) else {
                    continue;
                };
                let child_sessions =
                    parse_catalog_history_file(adapter, child, source_kind, &metadata, scan_config);
                sessions.extend(child_sessions);
            }
        }
        CatalogHydration::None => {
            let _ = unit_path;
        }
    }
    if sessions.is_empty() {
        return sessions;
    }
    if adapter == HistoryAdapter::Codex {
        let parents = codex_database_spawn_lineage(params);
        apply_codex_spawn_lineage(params, &parents, &mut sessions);
    }
    if matches!(adapter, HistoryAdapter::OpenCode | HistoryAdapter::KiloCode) {
        apply_openagent_parent_lineage(adapter, params, &mut sessions);
    }
    finalize_history_sessions(sessions, scan_config)
}

pub(super) fn parse_catalog_history_file(
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    scan_config: &HistoryScanConfig,
) -> Vec<Value> {
    parse_history_file(adapter, path, source_kind, metadata, scan_config.clone())
}

/// Task label from the instruction the conversation handed the delegated agent.
pub(super) fn declared_delegated_title(session: &Value) -> Option<String> {
    delegated_task_prompt_text(session)
        .and_then(delegated_task_label)
        .or_else(|| {
            session
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

pub(super) fn kimi_wire_files(session_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(session_dir.join("agents")) else {
        return Vec::new();
    };
    let mut wires = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path().join("wire.jsonl"))
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
        })
        .collect::<Vec<_>>();
    wires.sort();
    wires
}

/// Build the full session JSON shape from catalog metadata alone, with an empty
/// message list; content stays deferred until the session is expanded or searched.
pub(super) fn catalog_session_stub(
    adapter: HistoryAdapter,
    entry: &CatalogSession,
) -> Option<Value> {
    let metadata = fs::metadata(&entry.source_path)
        .or_else(|_| {
            entry
                .source_path
                .parent()
                .map_or_else(|| fs::metadata("."), fs::metadata)
        })
        .or_else(|_| fs::metadata(std::env::temp_dir()))
        .ok()?;
    let mut session = session_from_messages_with_title(
        adapter,
        &entry.source_path,
        &metadata,
        &entry.source_kind,
        entry.native_session_id.clone(),
        Vec::new(),
        entry.title.clone(),
    );
    if let Some(object) = session.as_object_mut() {
        if let Some(updated_at) = entry.updated_at {
            object.insert("updatedAt".to_string(), json!(system_time(updated_at)));
        }
        if let Some(created_at) = entry.created_at {
            object.insert("createdAt".to_string(), json!(system_time(created_at)));
        }
        if let Some(working_directory) = entry
            .working_directory
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            object.insert("workingDirectory".to_string(), json!(working_directory));
        }
        if let Some(model) = entry
            .model
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            object.insert("model".to_string(), json!(model));
        }
        if entry.running {
            object.insert("running".to_string(), json!(true));
        }
        object.insert(
            "messageCount".to_string(),
            json!(entry.message_count.unwrap_or(0)),
        );
        let total = entry.message_count.unwrap_or(0);
        object.insert("sourceMessageCount".to_string(), json!(total));
        object.insert(
            "messagePage".to_string(),
            json!({
                "start": total,
                "endExclusive": total,
                "returned": 0,
                "total": total,
                "hasEarlier": false,
                "nextBefore": Value::Null
            }),
        );
    }
    Some(session)
}

/// Cache identity of one hydration unit: every source file that shaped the
/// projection, plus the Codex thread database the parser consulted for
/// delegated labels. A missing or unreadable source makes the key unavailable
/// so the unit is parsed fresh instead of trusting an ambiguous cache state.
pub(super) fn projection_cache_key(
    adapter: HistoryAdapter,
    source_kind: &str,
    hydration: &CatalogHydration,
    params: &Value,
    scope: &BTreeSet<String>,
) -> Option<ProjectionCacheKey> {
    let adapter_id = adapter.id().to_string();
    let source_kind = source_kind.to_string();
    let scope = scope.iter().cloned().collect();
    match hydration {
        CatalogHydration::File(path) => Some(ProjectionCacheKey {
            adapter_id,
            source_kind,
            kind: if matches!(adapter, HistoryAdapter::Devin | HistoryAdapter::Factory) {
                "acop-file".to_string()
            } else {
                "file".to_string()
            },
            sources: catalog_source_fingerprints(path)?,
            authority: None,
            scope,
        }),
        CatalogHydration::KimiWireDirectory(directory) => {
            let sources = kimi_wire_files(directory)
                .into_iter()
                .filter_map(|path| SourceFingerprint::from_path(&path))
                .collect::<Vec<_>>();
            if sources.is_empty() {
                return None;
            }
            Some(ProjectionCacheKey {
                adapter_id,
                source_kind,
                kind: "kimi-wire-directory".to_string(),
                sources,
                authority: None,
                scope,
            })
        }
        CatalogHydration::TranscriptWithDelegatedTasks {
            transcript,
            delegated,
            ..
        } => {
            let mut sources = Vec::with_capacity(1 + delegated.len());
            sources.push(SourceFingerprint::from_path(transcript)?);
            for child in delegated {
                sources.push(SourceFingerprint::from_path(child)?);
            }
            let authority = (adapter == HistoryAdapter::Codex)
                .then(|| codex_state_database(params))
                .flatten()
                .and_then(|path| {
                    let mut fingerprints = catalog_source_fingerprints(&path)?;
                    let database = fingerprints.remove(0);
                    sources.extend(fingerprints);
                    Some(database)
                });
            Some(ProjectionCacheKey {
                adapter_id,
                source_kind,
                kind: "transcript-delegated".to_string(),
                sources,
                authority,
                scope,
            })
        }
        CatalogHydration::None => None,
    }
}

pub(super) fn catalog_source_fingerprints(path: &Path) -> Option<Vec<SourceFingerprint>> {
    let mut sources = vec![SourceFingerprint::from_path(path)?];
    if path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension, "db" | "sqlite" | "sqlite3" | "vscdb"))
    {
        // A committed SQLite write can live entirely in WAL while the main
        // database's size and modification time stay unchanged.
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        if let Some(fingerprint) = SourceFingerprint::from_path(Path::new(&wal)) {
            sources.push(fingerprint);
        }
    }
    Some(sources)
}
