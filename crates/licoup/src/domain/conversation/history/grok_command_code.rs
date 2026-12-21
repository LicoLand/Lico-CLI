//! Native history catalogs and session parsers for Grok Build (`~/.grok/sessions`)
//! and Command Code (`~/.commandcode/projects`).

use super::catalog::{CatalogHydration, CatalogSession, SessionCatalog};
use super::project_workspace::bounded_project_workspace;
use super::query_filter::{display_path, title_from_text};
use super::*;
use crate::domain::conversation::source_catalog::HistoryRoot;
use std::io::{BufRead, BufReader};

fn rfc3339_to_system_time(raw: &str) -> Option<SystemTime> {
    let parsed = OffsetDateTime::parse(raw.trim(), &Rfc3339).ok()?;
    let nanos = parsed.unix_timestamp_nanos();
    if nanos <= 0 {
        return Some(UNIX_EPOCH);
    }
    let secs = u64::try_from(nanos / 1_000_000_000).ok()?;
    let subsec = u32::try_from(nanos % 1_000_000_000).ok()?;
    Some(UNIX_EPOCH + std::time::Duration::new(secs, subsec))
}

fn millis_to_rfc3339(ms: i64) -> Option<String> {
    if ms <= 0 {
        return None;
    }
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
}

// ---------------------------------------------------------------------------
// Grok Build (`~/.grok/sessions/<percent-encoded-cwd>/<session-uuid>/`)
// ---------------------------------------------------------------------------

pub(crate) fn grok_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        let Ok(cwd_entries) = fs::read_dir(&root.path) else {
            continue;
        };
        for cwd_entry in cwd_entries.flatten() {
            catalog.directory_entries_seen += 1;
            let cwd_dir = cwd_entry.path();
            if !cwd_dir.is_dir() {
                continue;
            }
            let Ok(session_entries) = fs::read_dir(&cwd_dir) else {
                continue;
            };
            for session_entry in session_entries.flatten() {
                catalog.directory_entries_seen += 1;
                let session_dir = session_entry.path();
                if !session_dir.is_dir() {
                    continue;
                }
                let chat_path = session_dir.join("chat_history.jsonl");
                let Ok(meta) = fs::metadata(&chat_path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                catalog.files_seen += 1;
                let modified_at = meta.modified().unwrap_or(UNIX_EPOCH);
                let summary_path = session_dir.join("summary.json");
                let summary = fs::read_to_string(&summary_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                let fallback_id = session_dir
                    .file_name()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let native_session_id = summary
                    .as_ref()
                    .and_then(|s| s.get("info"))
                    .and_then(|i| i.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(fallback_id);
                if native_session_id.is_empty() {
                    continue;
                }
                let title = summary.as_ref().and_then(extract_grok_summary_title);
                let created_at = summary
                    .as_ref()
                    .and_then(|s| s.get("created_at"))
                    .and_then(Value::as_str)
                    .and_then(rfc3339_to_system_time);
                let updated_at = summary
                    .as_ref()
                    .and_then(|s| {
                        s.get("last_active_at")
                            .or_else(|| s.get("updated_at"))
                            .and_then(Value::as_str)
                    })
                    .and_then(rfc3339_to_system_time)
                    .or(Some(modified_at));
                if updated_at.or(created_at).unwrap_or(UNIX_EPOCH) < cutoff {
                    continue;
                }
                let working_directory = summary
                    .as_ref()
                    .and_then(|s| s.get("info"))
                    .and_then(|i| i.get("cwd"))
                    .and_then(Value::as_str)
                    .and_then(bounded_project_workspace);
                let model = summary
                    .as_ref()
                    .and_then(|s| s.get("current_model_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                catalog.sessions.push(CatalogSession {
                    native_session_id,
                    source_path: chat_path.clone(),
                    source_kind: root.source_kind.clone(),
                    title,
                    created_at,
                    updated_at,
                    working_directory,
                    message_count: None,
                    model,
                    running: false,
                    hydrate: CatalogHydration::File(chat_path),
                });
            }
        }
    }
}

fn extract_grok_summary_title(summary: &Value) -> Option<String> {
    for key in ["generated_title", "title", "session_summary"] {
        if let Some(raw) = summary
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(title_from_text(raw));
        }
    }
    None
}

fn clean_grok_user_block(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<system-reminder>")
        || trimmed.starts_with("<user_info>")
        || trimmed.starts_with("<environment_context>")
    {
        return None;
    }
    if let Some(start) = trimmed.find("<user_query>")
        && let Some(end) = trimmed.rfind("</user_query>")
        && end > start + "<user_query>".len()
    {
        let inner = trimmed[start + "<user_query>".len()..end].trim();
        if !inner.is_empty() {
            return Some(inner.to_string());
        }
    }
    Some(trimmed.to_string())
}

pub(crate) fn parse_grok_session(
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    scan_config: &HistoryScanConfig,
) -> Vec<Value> {
    let Some(session_dir) = path.parent() else {
        return Vec::new();
    };
    let summary = fs::read_to_string(session_dir.join("summary.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let fallback_id = session_dir
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let native_session_id = summary
        .as_ref()
        .and_then(|s| s.get("info"))
        .and_then(|i| i.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(fallback_id);
    if native_session_id.is_empty() {
        return Vec::new();
    }
    if let Some(wanted) = scan_config.single_session_id()
        && wanted != native_session_id
    {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let summary_model = summary
        .as_ref()
        .and_then(|s| s.get("current_model_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut messages = Vec::<Value>::new();
    let reader = BufReader::new(file);
    for (line_idx, line) in reader.lines().enumerate() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if record.get("synthetic_reason").is_some() {
            continue;
        }
        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let ts = extract_timestamp(&record);
        match record_type {
            "user" => {
                let mut parts = Vec::<String>::new();
                match record.get("content") {
                    Some(Value::String(s)) => {
                        if let Some(cleaned) = clean_grok_user_block(s) {
                            parts.push(cleaned);
                        }
                    }
                    Some(Value::Array(items)) => {
                        for item in items {
                            if item.get("synthetic_reason").is_some() {
                                continue;
                            }
                            if let Some(text) = item.get("text").and_then(Value::as_str)
                                && let Some(cleaned) = clean_grok_user_block(text)
                            {
                                parts.push(cleaned);
                            }
                        }
                    }
                    _ => {}
                }
                let joined = parts.join("\n\n");
                if !joined.trim().is_empty()
                    && let Some(msg) = plain_history_message(
                        HistoryAdapter::Grok,
                        path,
                        line_idx,
                        0,
                        "user",
                        &joined,
                        ts,
                    )
                {
                    messages.push(msg);
                }
            }
            "reasoning" => {
                let thinking = record
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| item.get("text").and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .or_else(|| {
                        record
                            .get("text")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                if !thinking.trim().is_empty() {
                    messages.push(structured_history_message(
                        HistoryAdapter::Grok,
                        path,
                        line_idx,
                        0,
                        HistoryMessageKind::Reasoning,
                        "reasoning",
                        &json!({ "thinking": thinking }),
                        ts,
                    ));
                }
            }
            "assistant" => {
                let model = record
                    .get("model_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| summary_model.clone());
                let mut block_idx = 0usize;
                if let Some(content) = record
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && let Some(mut msg) = plain_history_message(
                        HistoryAdapter::Grok,
                        path,
                        line_idx,
                        block_idx,
                        "agent",
                        content,
                        ts.clone(),
                    )
                {
                    if let Some(ref m) = model {
                        msg["model"] = json!(m);
                    }
                    messages.push(msg);
                    block_idx += 1;
                }
                if let Some(calls) = record.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let call_id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let name = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| call.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let args = call
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .or_else(|| call.get("arguments"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        messages.push(structured_history_message(
                            HistoryAdapter::Grok,
                            path,
                            line_idx,
                            block_idx,
                            HistoryMessageKind::ToolCall,
                            name,
                            &json!({ "id": call_id, "name": name, "arguments": args }),
                            ts.clone(),
                        ));
                        block_idx += 1;
                    }
                }
            }
            "tool_result" => {
                let call_id = record
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let content = record
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        record
                            .get("content")
                            .map(Value::to_string)
                            .unwrap_or_default()
                    });
                messages.push(structured_history_message(
                    HistoryAdapter::Grok,
                    path,
                    line_idx,
                    0,
                    HistoryMessageKind::ToolResult,
                    "toolResult",
                    &json!({ "id": call_id, "output": content }),
                    ts,
                ));
            }
            _ => {}
        }
    }
    if messages.is_empty() {
        return Vec::new();
    }
    backfill_transcript_message_times(&mut messages, path);
    let title = summary.as_ref().and_then(extract_grok_summary_title);
    let mut session = session_from_messages_with_title(
        HistoryAdapter::Grok,
        path,
        metadata,
        source_kind,
        native_session_id,
        messages,
        title,
    );
    if let Some(object) = session.as_object_mut() {
        if let Some(cwd) = summary
            .as_ref()
            .and_then(|s| s.get("info"))
            .and_then(|i| i.get("cwd"))
            .and_then(Value::as_str)
            .and_then(bounded_project_workspace)
        {
            object.insert("workingDirectory".to_string(), json!(cwd));
        }
        if let Some(model) = summary_model {
            object.insert("model".to_string(), json!(model));
        }
        if let Some(created) = summary
            .as_ref()
            .and_then(|s| s.get("created_at"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            object.insert("createdAt".to_string(), json!(created));
        }
        if let Some(updated) = summary
            .as_ref()
            .and_then(|s| s.get("last_active_at").or_else(|| s.get("updated_at")))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            object.insert("updatedAt".to_string(), json!(updated));
        }
        if let Ok(usage_raw) = fs::read_to_string(session_dir.join("usage.json"))
            && let Ok(usage_doc) = serde_json::from_str::<Value>(&usage_raw)
            && let Some(u) = usage_doc.get("session")
        {
            let input = u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
            let output = u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
            let cache_read = u
                .get("cachedReadTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total = u
                .get("totalTokens")
                .and_then(Value::as_u64)
                .unwrap_or(input + output);
            if total > 0 {
                object.insert(
                    "usage".to_string(),
                    json!({
                        "inputTokens": input,
                        "outputTokens": output,
                        "cacheReadTokens": cache_read,
                        "totalTokens": total,
                    }),
                );
            }
        }
    }
    vec![session]
}

// ---------------------------------------------------------------------------
// Command Code (`~/.commandcode/projects/<slug>/<uuid>.jsonl` + `<uuid>.meta.json`)
// ---------------------------------------------------------------------------

struct CommandCodeHeader {
    native_session_id: String,
    created_at: Option<SystemTime>,
    working_directory: Option<String>,
    title: Option<String>,
    model: Option<String>,
}

fn read_command_code_header(path: &Path) -> CommandCodeHeader {
    let fallback_id = path
        .file_stem()
        .and_then(|v| v.to_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "command-code-session".to_string());
    let first_line = fs::File::open(path)
        .ok()
        .and_then(|f| BufReader::new(f).lines().next())
        .and_then(Result::ok)
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("session"));
    let native_session_id = first_line
        .as_ref()
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(fallback_id);
    let created_at = first_line
        .as_ref()
        .and_then(|v| v.get("timestamp"))
        .and_then(Value::as_str)
        .and_then(rfc3339_to_system_time);
    let working_directory = first_line
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .and_then(bounded_project_workspace);
    let meta_path = path.with_extension("meta.json");
    let meta = fs::read_to_string(&meta_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let title = meta
        .as_ref()
        .and_then(|m| m.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(title_from_text);
    let model = meta
        .as_ref()
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    CommandCodeHeader {
        native_session_id,
        created_at,
        working_directory,
        title,
        model,
    }
}

pub(crate) fn command_code_catalog(
    roots: &[HistoryRoot],
    cutoff: SystemTime,
    catalog: &mut SessionCatalog,
) {
    for root in roots {
        let discovery = discover_history_files(
            HistoryAdapter::CommandCode,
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
            let header = read_command_code_header(&candidate.path);
            catalog.sessions.push(CatalogSession {
                native_session_id: header.native_session_id,
                source_path: candidate.path.clone(),
                source_kind: candidate.source_kind,
                title: header.title,
                created_at: header.created_at,
                updated_at: Some(candidate.modified_at),
                working_directory: header.working_directory,
                message_count: None,
                model: header.model,
                running: false,
                hydrate: CatalogHydration::File(candidate.path),
            });
        }
    }
}

pub(crate) fn parse_command_code_session(
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    scan_config: &HistoryScanConfig,
) -> Vec<Value> {
    let header = read_command_code_header(path);
    if let Some(wanted) = scan_config.single_session_id()
        && wanted != header.native_session_id
    {
        return Vec::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut current_model = header.model.clone();
    let mut messages = Vec::<Value>::new();
    let reader = BufReader::new(file);
    for (line_idx, line) in reader.lines().enumerate() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match record.get("type").and_then(Value::as_str).unwrap_or_default() {
            "model_change" => {
                if let Some(m) = record
                    .get("model")
                    .or_else(|| record.get("modelId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    current_model = Some(m.to_string());
                }
            }
            "message" => {
                let Some(msg_obj) = record.get("message") else {
                    continue;
                };
                let role = msg_obj
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let meta_source = msg_obj
                    .get("meta")
                    .and_then(|m| m.get("source"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let ts = record
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        msg_obj
                            .get("meta")
                            .and_then(|m| m.get("createdAt"))
                            .and_then(Value::as_i64)
                            .and_then(millis_to_rfc3339)
                    });
                let mut block_idx = 0usize;
                match msg_obj.get("content") {
                    Some(Value::String(text)) => {
                        let out_role = if role == "assistant" { "agent" } else { "user" };
                        if meta_source != "tool"
                            && let Some(mut msg) = plain_history_message(
                                HistoryAdapter::CommandCode,
                                path,
                                line_idx,
                                block_idx,
                                out_role,
                                text,
                                ts,
                            )
                        {
                            if out_role == "agent"
                                && let Some(ref m) = current_model
                            {
                                msg["model"] = json!(m);
                            }
                            messages.push(msg);
                        }
                    }
                    Some(Value::Array(blocks)) => {
                        let mut text_chunks = Vec::<String>::new();
                        for block in blocks {
                            let btype = block
                                .get("type")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            match btype {
                                "text" => {
                                    if meta_source != "tool"
                                        && let Some(t) = block.get("text").and_then(Value::as_str)
                                        && !t.trim().is_empty()
                                    {
                                        text_chunks.push(t.to_string());
                                    }
                                }
                                "thinking" | "reasoning" => {
                                    if let Some(thinking) = block
                                        .get("thinking")
                                        .or_else(|| block.get("text"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty())
                                    {
                                        messages.push(structured_history_message(
                                            HistoryAdapter::CommandCode,
                                            path,
                                            line_idx,
                                            block_idx,
                                            HistoryMessageKind::Reasoning,
                                            "reasoning",
                                            &json!({ "thinking": thinking }),
                                            ts.clone(),
                                        ));
                                        block_idx += 1;
                                    }
                                }
                                "tool_use" => {
                                    let call_id = block
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    let name = block
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool");
                                    let input =
                                        block.get("input").cloned().unwrap_or(Value::Null);
                                    messages.push(structured_history_message(
                                        HistoryAdapter::CommandCode,
                                        path,
                                        line_idx,
                                        block_idx,
                                        HistoryMessageKind::ToolCall,
                                        name,
                                        &json!({ "id": call_id, "name": name, "arguments": input }),
                                        ts.clone(),
                                    ));
                                    block_idx += 1;
                                }
                                "tool_result" => {
                                    let call_id = block
                                        .get("tool_use_id")
                                        .or_else(|| block.get("id"))
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    let content_text = match block.get("content") {
                                        Some(Value::String(s)) => s.clone(),
                                        Some(Value::Array(arr)) => arr
                                            .iter()
                                            .filter_map(|b| b.get("text").and_then(Value::as_str))
                                            .collect::<Vec<_>>()
                                            .join("\n"),
                                        Some(other) => other.to_string(),
                                        None => String::new(),
                                    };
                                    messages.push(structured_history_message(
                                        HistoryAdapter::CommandCode,
                                        path,
                                        line_idx,
                                        block_idx,
                                        HistoryMessageKind::ToolResult,
                                        "toolResult",
                                        &json!({
                                            "id": call_id,
                                            "output": content_text,
                                            "isError": block.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                                        }),
                                        ts.clone(),
                                    ));
                                    block_idx += 1;
                                }
                                _ => {}
                            }
                        }
                        if !text_chunks.is_empty() {
                            let out_role = if role == "assistant" { "agent" } else { "user" };
                            let joined = text_chunks.join("\n\n");
                            if let Some(mut msg) = plain_history_message(
                                HistoryAdapter::CommandCode,
                                path,
                                line_idx,
                                block_idx,
                                out_role,
                                &joined,
                                ts,
                            ) {
                                if out_role == "agent"
                                    && let Some(ref m) = current_model
                                {
                                    msg["model"] = json!(m);
                                }
                                messages.push(msg);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if messages.is_empty() {
        return Vec::new();
    }
    backfill_transcript_message_times(&mut messages, path);
    let mut session = session_from_messages_with_title(
        HistoryAdapter::CommandCode,
        path,
        metadata,
        source_kind,
        header.native_session_id,
        messages,
        header.title,
    );
    if let Some(object) = session.as_object_mut() {
        if let Some(cwd) = header.working_directory {
            object.insert("workingDirectory".to_string(), json!(cwd));
        }
        if let Some(model) = current_model {
            object.insert("model".to_string(), json!(model));
        }
    }
    let _ = display_path;
    vec![session]
}
