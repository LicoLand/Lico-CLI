use super::*;

pub(super) fn codex_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    let Some(sessions_root) = roots
        .iter()
        .find(|root| root.source_kind == "codex-session-store")
    else {
        return;
    };
    let sessions_dir = sessions_root.path.clone();
    let mut known_ids = HashSet::<String>::new();
    let mut parents_by_child = newest_codex_state_database(&sessions_dir)
        .and_then(|path| read_codex_spawn_edges(&path))
        .unwrap_or_default();
    if let Some(state_db) = newest_codex_state_database(&sessions_dir) {
        match read_codex_state_threads(&state_db, cutoff) {
            Ok(entries) => {
                catalog.files_seen += 1;
                // Every indexed thread counts as known, including a delegated
                // thread folded into its conversation. Otherwise the rollout scan
                // below re-adds it as its own row.
                known_ids.extend(entries.iter().map(|entry| entry.native_session_id.clone()));
                catalog.sessions.extend(entries);
            }
            Err(skip) => catalog.skipped.push(skip),
        }
    }
    // Rollouts the state database has not indexed yet (including every rollout
    // when the schema was rejected) still surface from the session store itself.
    // The archived session store is intentionally left out of browse lists.
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &[HistoryRoot {
            path: sessions_dir,
            source_kind: sessions_root.source_kind.clone(),
            explicitly_selected: sessions_root.explicitly_selected,
        }],
        HistoryDiscoveryOptions::default(),
    );
    catalog.files_seen += discovery.files_seen;
    catalog.directory_entries_seen += discovery.directory_entries_seen;
    catalog.skipped.extend(discovery.skipped);
    for candidate in discovery.candidates {
        if candidate.modified_at < cutoff {
            continue;
        }
        let (recorded_identity, working_directory, parent) =
            codex_rollout_header_facts(&candidate.path);
        // The rollout header owns native identity. The filename UUID is only
        // the layout fallback for a header that records none, so a rollout
        // whose record id differs from its file stem still opens itself.
        let Some(session_id) =
            recorded_identity.or_else(|| rollout_session_id_from_filename(&candidate.path))
        else {
            continue;
        };
        if let Some(parent) = parent {
            parents_by_child.entry(session_id.clone()).or_insert(parent);
        }
        if !known_ids.insert(session_id.clone()) {
            continue;
        }
        catalog.sessions.push(CatalogSession {
            native_session_id: session_id,
            source_path: candidate.path.clone(),
            source_kind: candidate.source_kind,
            title: None,
            created_at: None,
            updated_at: Some(candidate.modified_at),
            working_directory,
            message_count: None,
            model: None,
            running: false,
            hydrate: CatalogHydration::File(candidate.path),
        });
    }
    catalog.sessions =
        fold_codex_delegated_threads(&parents_by_child, std::mem::take(&mut catalog.sessions));
}

/// Fold Codex delegated threads into the conversation that spawned them.
///
/// Codex runs each delegated task as its own thread and records the edge in
/// `thread_spawn_edges`. Without reading that graph every delegated task occupies
/// its own browse row and its conversation shows none of the work it delegated.
pub(super) fn fold_codex_delegated_threads(
    parents_by_child: &BTreeMap<String, String>,
    entries: Vec<CatalogSession>,
) -> Vec<CatalogSession> {
    if parents_by_child.is_empty() {
        return entries;
    }
    let rollout_by_id = entries
        .iter()
        .map(|entry| (entry.native_session_id.clone(), entry.source_path.clone()))
        .collect::<BTreeMap<_, _>>();
    let present = rollout_by_id.keys().cloned().collect::<HashSet<_>>();
    let mut roots_by_child = BTreeMap::<String, String>::new();
    let mut delegated_by_parent = BTreeMap::<String, Vec<PathBuf>>::new();
    for child in rollout_by_id.keys() {
        let root = explicit_lineage_root(child, parents_by_child, &present);
        if root == *child || !rollout_by_id.contains_key(&root) {
            continue;
        }
        roots_by_child.insert(child.clone(), root.clone());
        if let Some(rollout) = rollout_by_id.get(child) {
            delegated_by_parent
                .entry(root)
                .or_default()
                .push(rollout.clone());
        }
    }
    entries
        .into_iter()
        .filter(|entry| !roots_by_child.contains_key(&entry.native_session_id))
        .map(|mut entry| {
            let Some(mut delegated) = delegated_by_parent.remove(&entry.native_session_id) else {
                return entry;
            };
            delegated.sort();
            entry.hydrate = CatalogHydration::TranscriptWithDelegatedTasks {
                transcript: entry.source_path.clone(),
                delegated,
            };
            entry
        })
        .collect()
}

pub(super) fn explicit_lineage_root(
    session_id: &str,
    parents_by_child: &BTreeMap<String, String>,
    present: &HashSet<String>,
) -> String {
    let mut current = session_id.to_string();
    let mut visited = HashSet::new();
    while visited.insert(current.clone()) {
        let Some(parent) = parents_by_child.get(&current) else {
            return current;
        };
        if !present.contains(parent) {
            return current;
        }
        current.clone_from(parent);
    }
    // A cycle has no authoritative root. Leave every member standalone.
    session_id.to_string()
}

/// Mark every parsed Codex session the thread database records as delegated, so
/// the shared merge folds it into its conversation on read paths that build no
/// catalog.
pub(crate) fn apply_codex_spawn_lineage(
    params: &Value,
    parents_by_child: &BTreeMap<String, String>,
    sessions: &mut [Value],
) {
    if parents_by_child.is_empty() {
        return;
    }
    let labels = codex_delegated_labels(params);
    for session in sessions.iter_mut() {
        let Some(own_id) = session
            .get("nativeSessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let Some(parent) = parents_by_child.get(&own_id) else {
            continue;
        };
        let declared = labels.get(&own_id).cloned().unwrap_or_default();
        let title = declared.title.or_else(|| declared_delegated_title(session));
        let Some(object) = session.as_object_mut() else {
            continue;
        };
        object.insert("delegatedSubagent".to_string(), json!(true));
        object.insert("parentSessionId".to_string(), json!(parent));
        if let Some(title) = title {
            object
                .entry("subagentTitle".to_string())
                .or_insert_with(|| json!(title));
        }
        if let Some(role) = declared.role {
            object
                .entry("subagentType".to_string())
                .or_insert_with(|| json!(role));
        }
    }
}

/// Delegated thread ids the requested Codex conversations spawned, so a
/// single-conversation read can pull their rollouts into scope.
pub(crate) fn codex_delegated_thread_ids(
    parents_by_child: &BTreeMap<String, String>,
    requested: &[String],
) -> Vec<String> {
    let mut children_by_parent = BTreeMap::<&str, Vec<&str>>::new();
    for (child, parent) in parents_by_child {
        children_by_parent.entry(parent).or_default().push(child);
    }
    let mut wanted = requested.iter().map(String::as_str).collect::<HashSet<_>>();
    let mut pending = requested
        .iter()
        .map(String::as_str)
        .collect::<VecDeque<_>>();
    let mut children = Vec::new();
    while let Some(parent) = pending.pop_front() {
        for child in children_by_parent.get(parent).into_iter().flatten() {
            if wanted.insert(child) {
                pending.push_back(child);
                children.push((*child).to_string());
            }
        }
    }
    children
}

/// Parent thread of each Codex conversation, for read paths that carry no
/// catalog. Database edges take precedence over explicit rollout-header edges.
pub(crate) fn codex_spawn_lineage(params: &Value) -> BTreeMap<String, String> {
    let mut parents = codex_database_spawn_lineage(params);
    let roots = history_roots(HistoryAdapter::Codex, params);
    let discovery = discover_history_files(
        HistoryAdapter::Codex,
        &roots,
        HistoryDiscoveryOptions::default(),
    );
    for candidate in discovery.candidates {
        let (id, _, parent) = codex_rollout_header_facts(&candidate.path);
        if let (Some(id), Some(parent)) = (id, parent) {
            parents.entry(id).or_insert(parent);
        }
    }
    parents
}

pub(super) fn codex_database_spawn_lineage(params: &Value) -> BTreeMap<String, String> {
    codex_state_database(params)
        .and_then(|state_db| read_codex_spawn_edges(&state_db))
        .unwrap_or_default()
}

pub(super) fn codex_state_database(params: &Value) -> Option<PathBuf> {
    history_roots(HistoryAdapter::Codex, params)
        .iter()
        .find(|root| root.source_kind == "codex-session-store")
        .and_then(|root| newest_codex_state_database(&root.path))
}

pub(crate) fn codex_delegated_labels(params: &Value) -> BTreeMap<String, CodexDelegatedLabel> {
    let Some(state_db) = codex_state_database(params) else {
        return BTreeMap::new();
    };
    let Some(connection) = open_read_only_connection(&state_db) else {
        return BTreeMap::new();
    };
    if !sqlite_table_exists(&connection, "threads") {
        return BTreeMap::new();
    }
    let Ok(columns) = sqlite_columns(&connection, "threads") else {
        return BTreeMap::new();
    };
    let optional = |name: &str| {
        if columns.contains(name) {
            format!("\"{name}\"")
        } else {
            "NULL".to_string()
        }
    };
    let sql = format!(
        "SELECT id, {}, {}, {} FROM threads",
        optional("agent_nickname"),
        optional("agent_role"),
        optional("first_user_message"),
    );
    let Ok(mut statement) = connection.prepare(&sql) else {
        return BTreeMap::new();
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    }) else {
        return BTreeMap::new();
    };
    let mut labels = BTreeMap::new();
    for (id, nickname, role, first_message) in rows.flatten() {
        let clean = |value: Option<String>| {
            value
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let title = clean(first_message)
            .and_then(|message| delegated_task_label(&message))
            .or_else(|| clean(nickname));
        let role = clean(role);
        if title.is_some() || role.is_some() {
            labels.insert(id, CodexDelegatedLabel { title, role });
        }
    }
    labels
}

/// Child thread to parent thread, from the Codex thread database. Returns `None`
/// when the table is absent so an older database simply keeps flat rows.
pub(super) fn read_codex_spawn_edges(state_db: &Path) -> Option<BTreeMap<String, String>> {
    let connection = open_read_only_connection(state_db)?;
    if !sqlite_table_exists(&connection, "thread_spawn_edges") {
        return None;
    }
    let columns = sqlite_columns(&connection, "thread_spawn_edges").ok()?;
    if !columns.contains("parent_thread_id") || !columns.contains("child_thread_id") {
        return None;
    }
    let mut statement = connection
        .prepare("SELECT child_thread_id, parent_thread_id FROM thread_spawn_edges")
        .ok()?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?;
    let mut edges = BTreeMap::<String, String>::new();
    for (child, parent) in rows.flatten() {
        if child.trim().is_empty() || parent.trim().is_empty() || child == parent {
            continue;
        }
        edges.insert(child, parent);
    }
    Some(edges)
}

/// Identity and project directory one Codex rollout records in its
/// `session_meta` header. Record identity is authoritative here: the filename
/// UUID is only a layout fallback for a header that names no identity. Only
/// the bounded head of the file is read; the header is always the first
/// record.
pub(super) fn codex_rollout_header_facts(
    path: &Path,
) -> (Option<String>, Option<String>, Option<String>) {
    (|| {
        let file = fs::File::open(path).ok()?;
        let mut head = Vec::new();
        BufReader::new(file.take(MAX_TITLE_PROBE_BYTES))
            .read_until(b'\n', &mut head)
            .ok()?;
        let head = String::from_utf8_lossy(&head);
        let line = head.lines().next()?;
        let value = serde_json::from_str::<Value>(line).ok()?;
        let payload = value.get("payload").unwrap_or(&value);
        let identity = (value.get("type").and_then(Value::as_str) == Some("session_meta"))
            .then(|| {
                payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
            })
            .flatten();
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(bounded_project_workspace);
        let parent = identity.as_deref().and_then(|id| {
            let (parent, delegated, _) = super::super::codex::codex_rollout_lineage(payload, id);
            delegated.then_some(parent).flatten()
        });
        Some((identity, cwd, parent))
    })()
    .unwrap_or((None, None, None))
}

pub(super) fn newest_codex_state_database(sessions_dir: &Path) -> Option<PathBuf> {
    let codex_dir = sessions_dir.parent()?;
    fs::read_dir(codex_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let version = name
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse::<u64>()
                .ok()?;
            Some((version, entry.path()))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, path)| path)
}

/// Read the codex app-server thread catalog. The database is codex-internal and
/// versioned by filename, so drift in the identity or ordering columns is
/// rejected as a whole and the caller falls back to rollout files instead of
/// trusting partial rows. Presentation columns are additive and project as NULL
/// when an older state schema omits them.
pub(super) fn read_codex_state_threads(
    db_path: &Path,
    cutoff: SystemTime,
) -> std::result::Result<Vec<CatalogSession>, Value> {
    let fail = |reason: &str| json!({"path": db_path.to_string_lossy(), "reason": reason});
    let connection =
        open_read_only_connection(db_path).ok_or_else(|| fail("codex_state_open_failed"))?;
    if !sqlite_table_exists(&connection, "threads") {
        return Err(fail("codex_state_schema_unrecognized"));
    }
    let columns = sqlite_columns(&connection, "threads")
        .map_err(|_| fail("codex_state_schema_unrecognized"))?;
    for required in ["id", "rollout_path", "created_at", "updated_at"] {
        if !columns.contains(required) {
            return Err(fail("codex_state_schema_unrecognized"));
        }
    }
    // Codex's state database is an internal, versioned store. Identity and
    // ordering columns are required for the catalog; presentation columns are
    // additive and must not make the whole catalog disappear when an older
    // state schema omits them.
    let optional_column = |name: &str| {
        if columns.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let cutoff_seconds = cutoff
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let mut statement = connection
        .prepare(&format!(
            "SELECT id, rollout_path, created_at, updated_at, {}, {}, {} \
             FROM threads WHERE COALESCE({}, 0) = 0 AND updated_at >= ?1 \
             ORDER BY updated_at DESC, id ASC",
            optional_column("title"),
            optional_column("cwd"),
            optional_column("model"),
            optional_column("archived"),
        ))
        .map_err(|_| fail("codex_state_schema_unrecognized"))?;
    let rows = statement
        .query_map([cutoff_seconds], |row| {
            let rollout_path: String = row.get(1)?;
            Ok(CatalogSession {
                native_session_id: row.get(0)?,
                source_path: PathBuf::from(&rollout_path),
                source_kind: "codex-session-store".to_string(),
                title: row
                    .get::<_, Option<String>>(4)?
                    .filter(|value| !value.trim().is_empty()),
                created_at: row.get::<_, Option<i64>>(2)?.and_then(epoch_to_system_time),
                updated_at: row.get::<_, Option<i64>>(3)?.and_then(epoch_to_system_time),
                working_directory: row
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .and_then(bounded_project_workspace),
                message_count: None,
                model: row
                    .get::<_, Option<String>>(6)?
                    .filter(|value| !value.trim().is_empty()),
                running: false,
                hydrate: CatalogHydration::File(PathBuf::from(rollout_path)),
            })
        })
        .map_err(|_| fail("codex_state_read_failed"))?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row.map_err(|_| fail("codex_state_read_failed"))?);
    }
    Ok(entries)
}

pub(super) fn openagent_catalog(
    adapter: HistoryAdapter,
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        let db_path = match (adapter, root.source_kind.as_str()) {
            (HistoryAdapter::KiloCode, "kilo-session-database") => root.path.clone(),
            (HistoryAdapter::OpenCode, "opencode-data") => root.path.join("opencode.db"),
            _ => continue,
        };
        match read_openagent_sessions(adapter, &db_path, cutoff) {
            Ok(entries) => {
                catalog.files_seen += 1;
                catalog.sessions.extend(entries);
            }
            Err(skip) => {
                if db_path.exists() {
                    catalog.skipped.push(skip);
                }
            }
        }
    }
}
