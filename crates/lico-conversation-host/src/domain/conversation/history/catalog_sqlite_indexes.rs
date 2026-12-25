use super::*;

/// Devin's catalog is one indexed metadata read over `sessions`: the store
/// can reach tens of gigabytes, so listing never touches `message_nodes`.
/// Rows arrive already ordered by `idx_sessions_activity`; message content is
/// hydrated later, scoped to the page the caller renders.
pub(super) fn devin_catalog(roots: &[HistoryRoot], catalog: &mut SessionCatalog) {
    for root in roots {
        if root.source_kind != "devin-cli-sessions" {
            continue;
        }
        let db_path = root.path.join("sessions.db");
        match acop_devin::list_session_summaries(&db_path, Some(100)) {
            Ok(summaries) => {
                catalog.files_seen += 1;
                catalog.sessions.extend(summaries.into_iter().map(|s| {
                    CatalogSession {
                        native_session_id: s.id,
                        source_path: db_path.clone(),
                        source_kind: root.source_kind.clone(),
                        title: s.title,
                        created_at: s.created_at.and_then(epoch_to_system_time),
                        updated_at: s.last_activity_at.and_then(epoch_to_system_time),
                        working_directory: s
                            .working_directory
                            .as_deref()
                            .and_then(bounded_project_workspace),
                        message_count: None,
                        model: s.model,
                        running: false,
                        hydrate: CatalogHydration::File(db_path.clone()),
                    }
                }));
            }
            Err(_) if db_path.exists() => catalog
                .skipped
                .push(json!({"path": db_path, "reason": "devin_sessions_read_failed"})),
            Err(_) => {}
        }
    }
}

pub(super) fn read_openagent_sessions(
    adapter: HistoryAdapter,
    db_path: &Path,
    cutoff: SystemTime,
) -> std::result::Result<Vec<CatalogSession>, Value> {
    let fail = |reason: &str| json!({"path": db_path.to_string_lossy(), "reason": reason});
    let connection =
        open_read_only_connection(db_path).ok_or_else(|| fail("openagent_state_open_failed"))?;
    if !sqlite_table_exists(&connection, "session") {
        return Err(fail("openagent_state_schema_unrecognized"));
    }
    let columns = sqlite_columns(&connection, "session")
        .map_err(|_| fail("openagent_state_schema_unrecognized"))?;
    for required in ["id", "time_updated"] {
        if !columns.contains(required) {
            return Err(fail("openagent_state_schema_unrecognized"));
        }
    }
    let optional_column = |name: &str| {
        if columns.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let mut sql = format!(
        "SELECT id, {}, {}, {}, {}, time_updated, {} FROM session WHERE time_updated >= ?1",
        optional_column("title"),
        optional_column("directory"),
        optional_column("model"),
        optional_column("time_created"),
        optional_column("parent_id"),
    );
    if columns.contains("time_archived") {
        sql.push_str(" AND (time_archived IS NULL OR time_archived = 0)");
    }
    sql.push_str(" ORDER BY time_updated DESC, id ASC");
    let cutoff_millis = cutoff
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let mut statement = connection
        .prepare(&sql)
        .map_err(|_| fail("openagent_state_schema_unrecognized"))?;
    let rows = statement
        .query_map([cutoff_millis], |row| {
            Ok((
                CatalogSession {
                    native_session_id: row.get(0)?,
                    source_path: db_path.to_path_buf(),
                    source_kind: match adapter {
                        HistoryAdapter::KiloCode => "kilo-session-database".to_string(),
                        _ => "opencode-session-database".to_string(),
                    },
                    title: row
                        .get::<_, Option<String>>(1)?
                        .filter(|value| !value.trim().is_empty()),
                    created_at: row.get::<_, Option<i64>>(4)?.and_then(epoch_to_system_time),
                    updated_at: row.get::<_, Option<i64>>(5)?.and_then(epoch_to_system_time),
                    working_directory: row
                        .get::<_, Option<String>>(2)?
                        .as_deref()
                        .and_then(bounded_project_workspace),
                    message_count: None,
                    model: row
                        .get::<_, Option<String>>(3)?
                        .filter(|value| !value.trim().is_empty()),
                    // The session store holds the conversation too, so the browse row
                    // carries its messages instead of rendering as an empty row.
                    running: false,
                    hydrate: CatalogHydration::File(db_path.to_path_buf()),
                },
                row.get::<_, Option<String>>(6)?,
            ))
        })
        .map_err(|_| fail("openagent_state_read_failed"))?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row.map_err(|_| fail("openagent_state_read_failed"))?);
    }
    let parents = entries
        .iter()
        .filter_map(|(entry, parent)| {
            parent
                .as_ref()
                .filter(|parent| !parent.trim().is_empty())
                .map(|parent| (entry.native_session_id.clone(), parent.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let present = entries
        .iter()
        .map(|(entry, _)| entry.native_session_id.clone())
        .collect::<HashSet<_>>();
    Ok(entries
        .into_iter()
        .filter_map(|(entry, _)| {
            (explicit_lineage_root(&entry.native_session_id, &parents, &present)
                == entry.native_session_id)
                .then_some(entry)
        })
        .collect())
}

/// Apply the same explicit `session.parent_id` relation used by browse catalog
/// filtering to exact and search projections. Prompt text never participates.
pub(crate) fn apply_openagent_parent_lineage(
    adapter: HistoryAdapter,
    params: &Value,
    sessions: &mut [Value],
) {
    let mut parents = BTreeMap::<String, String>::new();
    for root in history_roots(adapter, params) {
        let database = match (adapter, root.source_kind.as_str()) {
            (HistoryAdapter::KiloCode, "kilo-session-database") => root.path,
            (HistoryAdapter::OpenCode, "opencode-data") => root.path.join("opencode.db"),
            _ => continue,
        };
        let Some(connection) = open_read_only_connection(&database) else {
            continue;
        };
        if !sqlite_table_exists(&connection, "session") {
            continue;
        }
        let Ok(columns) = sqlite_columns(&connection, "session") else {
            continue;
        };
        if !columns.contains("id") || !columns.contains("parent_id") {
            continue;
        }
        let Ok(mut statement) = connection.prepare(
            "SELECT id, parent_id FROM session WHERE parent_id IS NOT NULL ORDER BY id ASC",
        ) else {
            continue;
        };
        let Ok(rows) = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) else {
            continue;
        };
        for (child, parent) in rows.flatten() {
            if !child.trim().is_empty() && !parent.trim().is_empty() && child != parent {
                parents.insert(child, parent);
            }
        }
    }
    if parents.is_empty() {
        return;
    }
    for session in sessions.iter_mut() {
        let Some(id) = session
            .get("nativeSessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let Some(parent) = parents.get(&id) else {
            continue;
        };
        if let Some(object) = session.as_object_mut() {
            object.insert("delegatedSubagent".to_string(), json!(true));
            object.insert("parentSessionId".to_string(), json!(parent));
        }
    }
}

/// The Hermes store root is the agent's whole application home, so session
/// metadata comes from the agent-owned `sessions` table — never from decoding
/// the container, which would re-probe every row for every stored session.
/// Profile islands keep their own `state.db` beside the shared one. Remaining
/// artifacts (request dumps, imported transcripts) still contribute through
/// the bounded file lane.
pub(super) fn hermes_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        let mut state_databases = vec![root.path.join("state.db")];
        collect_named_files_bounded(
            &root.path.join("profiles"),
            "state.db",
            0,
            2,
            catalog,
            &mut state_databases,
        );
        for database in &state_databases {
            match read_hermes_sessions(database) {
                Ok(entries) => {
                    catalog.files_seen += 1;
                    catalog.sessions.extend(entries);
                }
                Err(skip) => {
                    if database.exists() {
                        catalog.skipped.push(skip);
                    }
                }
            }
        }
        let state_databases = state_databases.into_iter().collect::<HashSet<PathBuf>>();
        let discovery = discover_history_files(
            HistoryAdapter::Hermes,
            std::slice::from_ref(root),
            HistoryDiscoveryOptions::default(),
        );
        catalog.files_seen += discovery.files_seen;
        catalog.directory_entries_seen += discovery.directory_entries_seen;
        catalog.skipped.extend(discovery.skipped);
        for candidate in discovery.candidates {
            if state_databases.contains(&candidate.path) {
                continue;
            }
            push_generic_file_catalog_session(HistoryAdapter::Hermes, candidate, cutoff, catalog);
        }
    }
}

pub(super) fn read_hermes_sessions(
    db_path: &Path,
) -> std::result::Result<Vec<CatalogSession>, Value> {
    let fail = |reason: &str| json!({"path": db_path.to_string_lossy(), "reason": reason});
    let connection =
        open_read_only_connection(db_path).ok_or_else(|| fail("hermes_state_open_failed"))?;
    if !sqlite_table_exists(&connection, "sessions") {
        return Err(fail("hermes_state_schema_unrecognized"));
    }
    let columns = sqlite_columns(&connection, "sessions")
        .map_err(|_| fail("hermes_state_schema_unrecognized"))?;
    if !columns.contains("id") {
        return Err(fail("hermes_state_schema_unrecognized"));
    }
    let optional_column = |name: &str| {
        if columns.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let mut where_clauses = Vec::<&str>::new();
    if columns.contains("hidden") {
        where_clauses.push("COALESCE(hidden, 0) = 0");
    }
    if columns.contains("archived") {
        where_clauses.push("COALESCE(archived, 0) = 0");
    }
    if columns.contains("message_count") {
        where_clauses.push("COALESCE(message_count, 0) > 0");
    }
    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_clauses.join(" AND "))
    };
    let sql = format!(
        "SELECT id, {}, {}, {}, {}, {}, {}, {}, {}{} FROM sessions{}",
        optional_column("title"),
        optional_column("display_name"),
        optional_column("model"),
        optional_column("cwd"),
        optional_column("started_at"),
        optional_column("last_activity_at"),
        optional_column("message_count"),
        optional_column("ended_at"),
        if columns.contains("source") {
            ", source"
        } else {
            ", NULL"
        },
        where_sql,
    );
    let has_messages_table = sqlite_table_exists(&connection, "messages");
    let mut statement = connection
        .prepare(&sql)
        .map_err(|_| fail("hermes_state_schema_unrecognized"))?;
    let rows = statement
        .query_map([], |row| {
            let title: Option<String> = row.get(1)?;
            let display_name: Option<String> = row.get(2)?;
            let started_raw: Option<f64> = row.get(5)?;
            let last_activity_raw: Option<f64> = row.get(6)?;
            let ended_raw: Option<f64> = row.get(8)?;
            let created_at = started_raw.and_then(epoch_real_to_system_time);
            let updated_at = last_activity_raw
                .or(ended_raw)
                .or(started_raw)
                .and_then(epoch_real_to_system_time);
            Ok(CatalogSession {
                native_session_id: row.get(0)?,
                source_path: db_path.to_path_buf(),
                source_kind: "hermes-state-database".to_string(),
                title: title
                    .or(display_name)
                    .filter(|value| !value.trim().is_empty()),
                created_at,
                updated_at,
                working_directory: row
                    .get::<_, Option<String>>(4)?
                    .as_deref()
                    .and_then(bounded_project_workspace),
                message_count: row
                    .get::<_, Option<i64>>(7)?
                    .map(|value| value.max(0) as usize),
                model: row
                    .get::<_, Option<String>>(3)?
                    .filter(|value| !value.trim().is_empty()),
                running: ended_raw.is_none() && last_activity_raw.is_some(),
                hydrate: if has_messages_table {
                    CatalogHydration::File(db_path.to_path_buf())
                } else {
                    CatalogHydration::None
                },
            })
        })
        .map_err(|_| fail("hermes_state_read_failed"))?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row.map_err(|_| fail("hermes_state_read_failed"))?);
    }
    Ok(entries)
}

pub(super) fn epoch_real_to_system_time(value: f64) -> Option<SystemTime> {
    value
        .is_finite()
        .then(|| UNIX_EPOCH + std::time::Duration::from_secs_f64(value.max(0.0)))
}

pub(super) fn copilot_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        match root.source_kind.as_str() {
            "copilot-cli-session-store" => copilot_sqlite_catalog(root, cutoff, catalog),
            "vscode-copilot-workspace-storage" => {
                copilot_vscode_workspace_catalog(root, cutoff, catalog)
            }
            "vscode-copilot-global-storage" => {
                copilot_vscode_store_catalog(&root.path.join("state.vscdb"), root, cutoff, catalog);
                copilot_vscode_transcript_catalog(&root.path, root, cutoff, catalog);
            }
            _ => generic_file_root_catalog(HistoryAdapter::Copilot, root, cutoff, catalog),
        }
    }
}

pub(super) fn copilot_vscode_workspace_catalog(
    root: &HistoryRoot,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    let Ok(entries) = fs::read_dir(&root.path) else {
        return;
    };
    let mut workspaces = Vec::<PathBuf>::new();
    for entry in entries.flatten() {
        catalog.directory_entries_seen = catalog.directory_entries_seen.saturating_add(1);
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            workspaces.push(entry.path());
        }
    }
    workspaces.sort();
    for workspace in workspaces {
        copilot_vscode_store_catalog(&workspace.join("state.vscdb"), root, cutoff, catalog);
        copilot_vscode_transcript_catalog(&workspace, root, cutoff, catalog);
    }
}

pub(super) fn copilot_vscode_transcript_catalog(
    parent: &Path,
    root: &HistoryRoot,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    let transcript_root = parent.join("GitHub.copilot-chat/transcripts");
    if !transcript_root.is_dir() {
        return;
    }
    let discovery = discover_history_files(
        HistoryAdapter::Copilot,
        std::slice::from_ref(&HistoryRoot {
            path: transcript_root,
            source_kind: root.source_kind.clone(),
            explicitly_selected: root.explicitly_selected,
        }),
        HistoryDiscoveryOptions::default(),
    );
    catalog.files_seen += discovery.files_seen;
    catalog.directory_entries_seen += discovery.directory_entries_seen;
    catalog.skipped.extend(discovery.skipped);
    for candidate in discovery.candidates {
        let extension = candidate
            .path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        if matches!(extension, "jsonl" | "ndjson") {
            push_generic_file_catalog_session(HistoryAdapter::Copilot, candidate, cutoff, catalog);
        }
    }
}

pub(super) fn copilot_vscode_store_catalog(
    store: &Path,
    root: &HistoryRoot,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    let Ok(metadata) = fs::metadata(store) else {
        return;
    };
    let store_recency = metadata.modified().unwrap_or(UNIX_EPOCH);
    if store_recency < cutoff {
        return;
    }
    catalog.files_seen += 1;
    let Some(connection) = open_read_only_connection(store) else {
        catalog.skipped.push(json!({
            "path": store.to_string_lossy(),
            "reason": "copilot_vscode_store_unreadable"
        }));
        return;
    };
    let document = match copilot_chat_sessions_document(&connection) {
        Ok(Some(document)) => document,
        Ok(None) => {
            catalog.skipped.push(json!({
                "path": store.to_string_lossy(),
                "reason": "copilot_vscode_store_has_no_conversations"
            }));
            return;
        }
        Err(error) => {
            let reason = match error {
                CopilotChatSessionsReadError::SchemaUnrecognized => {
                    "copilot_vscode_store_schema_unrecognized"
                }
                CopilotChatSessionsReadError::ReadFailed => "copilot_vscode_store_read_failed",
                CopilotChatSessionsReadError::InvalidPayload => {
                    "copilot_vscode_store_payload_invalid"
                }
            };
            catalog.skipped.push(json!({
                "path": store.to_string_lossy(),
                "reason": reason
            }));
            return;
        }
    };
    let Some(items) = document.get("chatSessions").and_then(Value::as_array) else {
        catalog.skipped.push(json!({
            "path": store.to_string_lossy(),
            "reason": "copilot_vscode_store_schema_unrecognized"
        }));
        return;
    };
    for (index, item) in items.iter().enumerate() {
        let messages = item
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let native_session_id =
            crate::domain::conversation::snapshot_identity::extract_native_session_id(item)
                .unwrap_or_else(|| {
                    session_id(
                        HistoryAdapter::Copilot.id(),
                        store,
                        &format!("chatSessions-{index}"),
                    )
                });
        let created_at = copilot_session_time(item, &["createdAt", "created_at"])
            .or_else(|| messages.iter().filter_map(copilot_message_time).min());
        let updated_at = copilot_session_time(
            item,
            &[
                "updatedAt",
                "updated_at",
                "lastActivity",
                "lastActivityAt",
                "timestamp",
                "time",
            ],
        )
        .or_else(|| messages.iter().filter_map(copilot_message_time).max())
        .or(created_at)
        .unwrap_or(store_recency);
        if updated_at < cutoff {
            continue;
        }
        let working_directory = ["cwd", "workingDirectory", "projectPath"]
            .iter()
            .find_map(|key| item.get(*key).and_then(Value::as_str))
            .and_then(bounded_project_workspace);
        catalog.sessions.push(CatalogSession {
            native_session_id,
            source_path: store.to_path_buf(),
            source_kind: root.source_kind.clone(),
            title: extract_conversation_title(item),
            created_at,
            updated_at: Some(updated_at),
            working_directory,
            message_count: None,
            model: None,
            running: false,
            hydrate: CatalogHydration::File(store.to_path_buf()),
        });
    }
}

pub(super) fn copilot_session_time(value: &Value, keys: &[&str]) -> Option<SystemTime> {
    let object = value.as_object()?;
    keys.iter()
        .find_map(|key| object.get(*key).and_then(copilot_time_value))
}

pub(super) fn copilot_message_time(value: &Value) -> Option<SystemTime> {
    copilot_session_time(
        value,
        &[
            "updatedAt",
            "updated_at",
            "createdAt",
            "created_at",
            "timestamp",
            "time",
            "date",
        ],
    )
}

pub(super) fn copilot_time_value(value: &Value) -> Option<SystemTime> {
    if let Some(text) = value.as_str() {
        return rfc3339_to_system_time(text)
            .or_else(|| text.parse::<i64>().ok().and_then(epoch_to_system_time));
    }
    value.as_i64().and_then(epoch_to_system_time)
}

pub(super) fn copilot_sqlite_catalog(
    root: &HistoryRoot,
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    let session_state_dir = &root.path;
    let Some(copilot_home) = session_state_dir.parent() else {
        return;
    };
    let db_path = copilot_home.join("session-store.db");
    if !db_path.is_file() {
        return;
    }
    match read_copilot_sessions(&db_path, session_state_dir, cutoff) {
        Ok(entries) => {
            catalog.files_seen += 1;
            catalog.sessions.extend(entries);
        }
        Err(skip) => catalog.skipped.push(skip),
    }
}

pub(super) fn read_copilot_sessions(
    db_path: &Path,
    session_state_dir: &Path,
    cutoff: SystemTime,
) -> std::result::Result<Vec<CatalogSession>, Value> {
    let fail = |reason: &str| json!({"path": db_path.to_string_lossy(), "reason": reason});
    let connection =
        open_read_only_connection(db_path).ok_or_else(|| fail("copilot_state_open_failed"))?;
    if !sqlite_table_exists(&connection, "sessions") {
        return Err(fail("copilot_state_schema_unrecognized"));
    }
    let columns = sqlite_columns(&connection, "sessions")
        .map_err(|_| fail("copilot_state_schema_unrecognized"))?;
    for required in ["id", "updated_at"] {
        if !columns.contains(required) {
            return Err(fail("copilot_state_schema_unrecognized"));
        }
    }
    let optional_column = |name: &str| {
        if columns.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let sql = format!(
        "SELECT id, {}, {}, {}, updated_at FROM sessions WHERE updated_at >= ?1 ORDER BY updated_at DESC, id ASC",
        optional_column("cwd"),
        optional_column("summary"),
        optional_column("created_at"),
    );
    let cutoff_text = system_time(cutoff);
    let mut statement = connection
        .prepare(&sql)
        .map_err(|_| fail("copilot_state_schema_unrecognized"))?;
    let rows = statement
        .query_map([cutoff_text], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|_| fail("copilot_state_read_failed"))?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, cwd, summary, created_at, updated_at) =
            row.map_err(|_| fail("copilot_state_read_failed"))?;
        // The store can hold sessions whose on-disk state is gone (for example
        // remote sessions); only locally resumable sessions are listed.
        let state_dir = session_state_dir.join(&id);
        if !state_dir.is_dir() {
            continue;
        }
        let title = summary
            .filter(|value| !value.trim().is_empty())
            .or_else(|| workspace_yaml_title(&state_dir.join("workspace.yaml")));
        entries.push(CatalogSession {
            native_session_id: id,
            source_path: state_dir,
            source_kind: "copilot-cli-session-store".to_string(),
            title,
            created_at: created_at.as_deref().and_then(rfc3339_to_system_time),
            updated_at: updated_at.as_deref().and_then(rfc3339_to_system_time),
            working_directory: cwd.filter(|value| !value.trim().is_empty()),
            message_count: None,
            model: None,
            running: false,
            hydrate: CatalogHydration::None,
        });
    }
    Ok(entries)
}

pub(super) fn workspace_yaml_title(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    for line in raw.lines().take(64) {
        let trimmed = line.trim();
        for key in ["name:", "title:"] {
            if let Some(value) = trimmed.strip_prefix(key) {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}
