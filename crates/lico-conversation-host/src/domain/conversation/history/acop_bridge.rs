//! Bridge from LicoUp's history read path to ACOP codecs.
//!
//! For agents with a published a4aa store card, Agent Context Operators
//! codecs own the persisted-session format: file acceptance, container
//! enumeration, native decoding and record projection. This module maps
//! `HistoryAdapter` to the codec and folds the canonical conversation
//! back into the session shape the product layers (delegated collapse,
//! semantic assembly, privacy projection, pagination) already consume.
//! Adapters without a card — Lico Agent, WorkBuddy, CodeBuddy, Trae and
//! VS Code — keep their existing parsers.

use super::{
    HistoryMessageKind, HistoryScanConfig, backfill_transcript_message_times, extract_role,
    extract_text, find_string, history_message_kind_from_semantic, native_history_message_id,
    normalize_history_message_semantic, plain_history_message, session_from_messages_with_title,
    structured_history_message,
};
use crate::domain::conversation::source_catalog::HistoryAdapter;
use acop::codec::{Codec, Decoded};
use acop::model::Body;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const MAX_MATERIALIZED_MESSAGES: usize = 400;
const DEVIN_BROWSE_PREVIEW_NODES: usize = 6;
const DEVIN_RECENT_SESSIONS: usize = 10;

/// The codec that owns this adapter's persisted-session store, when one
/// exists. Codec ids come from the a4aa cards, which differ from the
/// adapter ids for `claude-code`/`deepseek-harness`/`kilo-code`/
/// `kimi-code`.
pub(crate) fn codec_for(adapter: HistoryAdapter) -> Option<&'static dyn Codec> {
    Some(match adapter {
        HistoryAdapter::Antigravity => acop_antigravity::codec(),
        HistoryAdapter::ClaudeCode => acop_claude::codec(),
        HistoryAdapter::Codex => acop_codex::codec(),
        HistoryAdapter::Copilot => acop_copilot::codec(),
        HistoryAdapter::DeepSeekHarness => acop_dsh::codec(),
        HistoryAdapter::Devin => acop_devin::codec(),
        HistoryAdapter::Factory => acop_factory::codec(),
        HistoryAdapter::Hermes => acop_hermes::codec(),
        HistoryAdapter::KiloCode => acop_kilo_code::codec(),
        HistoryAdapter::KimiCode => acop_kimi_code::codec(),
        HistoryAdapter::OpenClaw => acop_openclaw::codec(),
        HistoryAdapter::OpenCode => acop_opencode::codec(),
        HistoryAdapter::Pi => acop_pi::codec(),
        _ => return None,
    })
}

/// One history-file read through the codec: the file expands to session
/// units (a container file can hold many), each decodes to a canonical
/// conversation and folds into the session projection the catalog and
/// query layers consume.
pub(crate) fn sessions_from_store(
    codec: &dyn Codec,
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    scan_config: &HistoryScanConfig,
) -> Vec<Value> {
    let scope = scan_config.shared_store_session_scope();
    if adapter == HistoryAdapter::Hermes
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "db" | "sqlite" | "sqlite3"
                )
            })
        && let Some(hermes_sessions) =
            decode_hermes_sqlite_store(path, source_kind, metadata, scan_config)
    {
        return hermes_sessions;
    }
    if adapter == HistoryAdapter::Devin {
        // A selected id is already the primary key. Never enumerate the shared
        // database just to find that row, nor walk the branch beyond the cap.
        let ids = match scope {
            Some(ids) => ids.into_iter().collect(),
            None => acop_devin::list_session_summaries(path, Some(DEVIN_RECENT_SESSIONS))
                .unwrap_or_default()
                .into_iter()
                .map(|summary| summary.id)
                .collect::<Vec<_>>(),
        };
        let cap = if scan_config.has_single_session_filter() {
            MAX_MATERIALIZED_MESSAGES
        } else {
            DEVIN_BROWSE_PREVIEW_NODES
        };
        return ids
            .into_iter()
            .filter_map(|id| {
                let decoded = acop_devin::decode_session_bounded(path, &id, Some(cap)).ok()??;
                project_session(
                    adapter,
                    path,
                    source_kind,
                    metadata,
                    Some(&id),
                    decoded,
                    Some(cap),
                )
            })
            .collect();
    }
    if adapter == HistoryAdapter::Factory && path.extension().is_some_and(|ext| ext == "jsonl") {
        // One transcript per file. Browse has already probed the header; on
        // an exact lookup a declared nonmatching id avoids decoding this file.
        // A matching filename must still surface a conflicting declared id
        // to the caller's exact-session mismatch check.
        if let Some(id) = scan_config.single_session_id()
            && !super::query::exact_hydration_locator_matches(path, id)
            && acop_factory::probe_session_header(path)
                .ok()
                .flatten()
                .and_then(|h| h.id)
                .is_some_and(|declared| declared != id)
        {
            return Vec::new();
        }
        return codec
            .decode(path)
            .ok()
            .and_then(|decoded| {
                project_session(
                    adapter,
                    path,
                    source_kind,
                    metadata,
                    None,
                    decoded,
                    Some(MAX_MATERIALIZED_MESSAGES),
                )
            })
            .into_iter()
            .collect();
    }
    let Ok(refs) = codec.sessions_in_file(path) else {
        return Vec::new();
    };
    // `retain_requested_session_lineage`: the page scope names roots;
    // descendants of a scoped session join the fold through their
    // declared parent edge, transitively. Only container-addressed refs
    // (`key = Some`) filter here — their ref id is the declared session
    // id. A file-addressed ref's id is only the filename locator guess;
    // the declared id is known after decode, so the file still opens and
    // the session-level `matches_session` filter decides.
    let wanted = scope.as_ref().map(|scope| {
        let mut wanted: std::collections::HashSet<String> = refs
            .iter()
            .filter(|session| session.key.is_some() && scope.contains(&session.id))
            .map(|session| session.id.clone())
            .collect();
        loop {
            let before = wanted.len();
            for session in &refs {
                if session.key.is_none() || wanted.contains(&session.id) {
                    continue;
                }
                if session
                    .parent
                    .as_deref()
                    .is_some_and(|parent| wanted.contains(parent))
                {
                    wanted.insert(session.id.clone());
                }
            }
            if wanted.len() == before {
                break;
            }
        }
        wanted
    });
    refs.into_iter()
        .filter(|session| {
            session.key.is_none()
                || wanted
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(&session.id))
        })
        .filter_map(|session| {
            codec
                .decode_session(&session)
                .ok()
                .map(|decoded| (session, decoded))
        })
        .filter_map(|(session, decoded)| {
            project_session(
                adapter,
                path,
                source_kind,
                metadata,
                session.key.as_deref(),
                decoded,
                None,
            )
        })
        .collect()
}

fn project_session(
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    session_key: Option<&str>,
    decoded: Decoded,
    message_cap: Option<usize>,
) -> Option<Value> {
    let bounded_transcript = message_cap.is_some();
    let is_rollout = adapter == HistoryAdapter::Codex
        && decoded.conversation.records.iter().any(|record| {
            matches!(&record.body, Body::Meta { subtype, .. } if subtype == "session_meta")
        });
    let mut messages = std::collections::VecDeque::<Value>::new();
    let mut discarded = 0usize;
    let mut last_message = None::<usize>;
    let mut session_usage = None::<Value>;
    let mut turn_context_cwd = None::<String>;
    // The current rollout turn (`turn_context` opens one, lifecycle events
    // close it): agent records raised inside a turn carry `sourceTurnId`
    // so execution provenance can bind them to provider turn keys.
    let mut native_turn_id = None::<String>;
    let mut block_index = 0usize;
    let mut previous_line = usize::MAX;
    for (ordinal, record) in decoded.conversation.records.iter().enumerate() {
        let line = decoded
            .record_lines
            .get(ordinal)
            .copied()
            .unwrap_or(ordinal);
        block_index = if line == previous_line {
            block_index + 1
        } else {
            0
        };
        previous_line = line;
        let before = messages.len();
        match &record.body {
            Body::User { text, model, .. } => {
                if let Some(mut message) = plain_history_message(
                    adapter,
                    path,
                    line,
                    block_index,
                    "user",
                    text,
                    record.ts.clone(),
                ) {
                    if let Some(model) = model {
                        message["model"] = json!(model);
                    }
                    last_message = Some(messages.len());
                    messages.push_back(message);
                }
            }
            Body::Assistant { text, model } => {
                if let Some(mut message) = plain_history_message(
                    adapter,
                    path,
                    line,
                    block_index,
                    "agent",
                    text,
                    record.ts.clone(),
                ) {
                    if is_rollout {
                        if let Some(turn) = &native_turn_id {
                            message["sourceTurnId"] = json!(turn);
                        }
                        // `response_item`/`message` payloads name their own
                        // record id — the canonical record keeps it.
                        if let Some(id) = record.id.as_deref().filter(|id| !id.is_empty()) {
                            message["sourceMessageId"] = json!(id);
                        }
                    }
                    if let Some(model) = model {
                        message["model"] = json!(model);
                    }
                    last_message = Some(messages.len());
                    messages.push_back(message);
                }
            }
            Body::Reasoning { text } => {
                last_message = Some(messages.len());
                messages.push_back(structured_history_message(
                    adapter,
                    path,
                    line,
                    block_index,
                    HistoryMessageKind::Reasoning,
                    "reasoning",
                    &json!({ "thinking": text }),
                    record.ts.clone(),
                ));
            }
            Body::ToolCall {
                call_id,
                name,
                args,
            } => {
                last_message = Some(messages.len());
                messages.push_back(structured_history_message(
                    adapter,
                    path,
                    line,
                    block_index,
                    HistoryMessageKind::ToolCall,
                    name,
                    &json!({ "id": call_id, "name": name, "arguments": args }),
                    record.ts.clone(),
                ));
            }
            Body::ToolResult {
                call_id,
                name,
                content,
                is_error,
            } => {
                last_message = Some(messages.len());
                messages.push_back(structured_history_message(
                    adapter,
                    path,
                    line,
                    block_index,
                    HistoryMessageKind::ToolResult,
                    "toolResult",
                    &json!({
                        "id": call_id,
                        "name": name,
                        "content": content,
                        "isError": is_error,
                    }),
                    record.ts.clone(),
                ));
            }
            Body::System { subtype, text } => {
                // The subtype is the record's raw role — the same semantic
                // dispatch the source readers ran: text-carriers through the
                // plain pipeline (per-adapter visibility decides), every
                // declared event kind through the structured projector.
                let kind = history_message_kind_from_semantic(subtype);
                if kind == HistoryMessageKind::Text {
                    if let Some(message) = plain_history_message(
                        adapter,
                        path,
                        line,
                        block_index,
                        subtype,
                        text,
                        record.ts.clone(),
                    ) {
                        last_message = Some(messages.len());
                        messages.push_back(message);
                    }
                } else {
                    last_message = Some(messages.len());
                    messages.push_back(structured_history_message(
                        adapter,
                        path,
                        line,
                        block_index,
                        kind,
                        subtype,
                        &json!({ "text": text }),
                        record.ts.clone(),
                    ));
                }
            }
            Body::Meta { subtype, data } => {
                if adapter == HistoryAdapter::Factory && subtype == "session_start" {
                    // The codec lifts id/title/cwd onto the conversation.
                    continue;
                }
                // Rollout turn tracking: `turn_context` and `task_started`
                // open the current turn, the closing lifecycle events end
                // it — agent records inside carry `sourceTurnId`.
                if is_rollout {
                    match subtype.as_str() {
                        "session_meta" => native_turn_id = None,
                        "turn_context" => {
                            native_turn_id = find_string(data, &["turn_id", "turnId"])
                                .filter(|id| !id.is_empty());
                        }
                        _ if subtype.starts_with("event:") => {
                            let lifecycle = &subtype["event:".len()..];
                            if lifecycle == "task_started" {
                                native_turn_id = find_string(data, &["turn_id", "turnId"])
                                    .filter(|id| !id.is_empty());
                            } else if matches!(
                                lifecycle,
                                "task_complete"
                                    | "task_cancelled"
                                    | "turn_aborted"
                                    | "turn_cancelled"
                                    | "turn_completed"
                            ) {
                                native_turn_id = None;
                            }
                        }
                        _ => {}
                    }
                }
                if matches!(
                    subtype.as_str(),
                    "subagent-lineage" | "session-agent" | "session_meta"
                ) {
                    // Session-fact records stamp fields on the session
                    // itself; they are never transcript messages.
                    let _ = data;
                    continue;
                }
                if subtype == "row" {
                    // A store row with no decodable JSON is the source's
                    // "record" card fallback: raw `name: value` lines under
                    // the `record` role, carrying the table/key the
                    // locator named (`ItemTable/chat.first`).
                    let text = data
                        .as_object()
                        .map(|fields| {
                            fields
                                .iter()
                                .filter_map(|(name, value)| {
                                    value.as_str().map(|value| format!("{name}: {value}"))
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    let mut message = json!({
                        "id": native_history_message_id(adapter, path, line, block_index),
                        "role": "record",
                        "text": text,
                        "createdAt": record.ts.clone().unwrap_or_default(),
                        "sourcePath": super::display_path(path),
                        "sourceFields": data,
                    });
                    if let Some((table, row_key)) = session_key.and_then(|key| key.split_once('/'))
                    {
                        message["sourceTable"] = json!(table);
                        message["sourceKey"] = json!(row_key);
                    }
                    last_message = Some(messages.len());
                    messages.push_back(message);
                    continue;
                }
                if subtype == "usage" {
                    // Usage rides the record that produced it: folded onto
                    // the last visible message like the source parsers did
                    // (`usage` + `usageScope` on the same message object),
                    // or onto the session itself when it leads the store.
                    let usage = extract_usage_value(data);
                    match (usage, last_message) {
                        (Some(usage), Some(index)) => {
                            messages[index]["usage"] = usage;
                            messages[index]["usageScope"] = json!("request-response");
                        }
                        (usage @ Some(_), None) => session_usage = usage,
                        _ => {}
                    }
                    continue;
                }
                // Codex rollout bookkeeping subtypes only ever come out of
                // the native rollout decoder — dispatch them through the
                // same projection contract the rollout reader had instead
                // of surfacing every one as a metadata card.
                if codex_rollout_meta(subtype, data, &mut turn_context_cwd) {
                    continue;
                }
                if let Some(sub) = subtype.strip_prefix("event:") {
                    // `event_msg` lines that mirror the visible records or
                    // bare lifecycle noise carry no card; everything else
                    // goes through the structured projector under the
                    // payload's own item semantic.
                    let normalized = normalize_history_message_semantic(sub);
                    if normalized.ends_with("-delta")
                        || matches!(
                            normalized.as_str(),
                            "agent-message" | "user-message" | "task-started" | "task-complete"
                        )
                    {
                        continue;
                    }
                    let kind = if matches!(
                        normalized.as_str(),
                        "token-count" | "usage" | "turn-metadata"
                    ) {
                        HistoryMessageKind::Metadata
                    } else if matches!(normalized.as_str(), "turn-aborted" | "stream-error") {
                        HistoryMessageKind::Error
                    } else {
                        history_message_kind_from_semantic(sub)
                    };
                    if matches!(kind, HistoryMessageKind::Text | HistoryMessageKind::Event)
                        && normalized != "warning"
                    {
                        continue;
                    }
                    last_message = Some(messages.len());
                    messages.push_back(structured_history_message(
                        adapter,
                        path,
                        line,
                        block_index,
                        kind,
                        sub,
                        data,
                        record.ts.clone(),
                    ));
                    continue;
                }
                if let Some(item) = subtype.strip_prefix("response_item:") {
                    // A `response_item` payload the codec had no dedicated
                    // body for still follows `codex_response_item_message`:
                    // known structured kinds project, text-like payloads
                    // need a text carrier or they carry nothing.
                    let kind = history_message_kind_from_semantic(item);
                    if kind != HistoryMessageKind::Text {
                        last_message = Some(messages.len());
                        messages.push_back(structured_history_message(
                            adapter,
                            path,
                            line,
                            block_index,
                            kind,
                            item,
                            data,
                            record.ts.clone(),
                        ));
                    } else if let Some(text) = extract_text(data)
                        .or_else(|| data.get("text").and_then(Value::as_str).map(String::from))
                    {
                        let role = extract_role(data);
                        if let Some(message) = plain_history_message(
                            adapter,
                            path,
                            line,
                            block_index,
                            &role,
                            &text,
                            record.ts.clone(),
                        ) {
                            last_message = Some(messages.len());
                            messages.push_back(message);
                        }
                    }
                    continue;
                }
                last_message = Some(messages.len());
                messages.push_back(structured_history_message(
                    adapter,
                    path,
                    line,
                    block_index,
                    HistoryMessageKind::Metadata,
                    subtype,
                    data,
                    record.ts.clone(),
                ));
            }
        }
        if let Some(cap) = message_cap
            && messages.len() > before
        {
            // Retain native message IDs for stable exact-page cursors. Later
            // blocks of a multi-block row already have distinct locator IDs.
            if block_index == 0 {
                if let Some(id) = &record.id {
                    messages[before]["id"] = json!(id);
                } else if adapter == HistoryAdapter::Factory {
                    messages[before]["id"] =
                        json!(format!("factory-message-{}", discarded + before));
                }
            }
            if messages.len() > cap {
                messages.pop_front();
                discarded += 1;
                last_message = last_message.and_then(|i| i.checked_sub(1));
            }
        }
    }
    if bounded_transcript && messages.is_empty() {
        return None;
    }
    let mut messages = Vec::from(messages);
    // Rollout-native conversations (a `session_meta` head is present)
    // source every visible record from `response_item` lines; the
    // legacy parser stamped that envelope type on each message and the
    // semantic evidence layer reads it back.
    if is_rollout {
        for message in &mut messages {
            if let Some(object) = message.as_object_mut() {
                object
                    .entry("sourceEventType".to_string())
                    .or_insert_with(|| json!("response_item"));
            }
        }
    }
    backfill_transcript_message_times(&mut messages, path);
    let mut value = session_from_messages_with_title(
        adapter,
        path,
        metadata,
        source_kind,
        decoded.conversation.session_id.clone(),
        messages,
        decoded.conversation.title.clone(),
    );
    if let Some(object) = value.as_object_mut() {
        if bounded_transcript && let Some(title) = &decoded.conversation.title {
            object.insert("title".to_string(), json!(title));
        }
        let cwd = decoded
            .conversation
            .cwd
            .as_deref()
            .or(turn_context_cwd.as_deref())
            .and_then(super::project_workspace::bounded_project_workspace);
        if let Some(cwd) = cwd {
            if bounded_transcript {
                object.insert("cwd".to_string(), json!(cwd));
            }
            object
                .entry("workingDirectory".to_string())
                .or_insert_with(|| Value::String(cwd));
        }
        // Canonical timestamps come from the store itself — a container
        // session's `createdAt`/`updatedAt` outrank the file's stat times.
        if let Some(created_at) = &decoded.conversation.created_at {
            object.insert("createdAt".to_string(), json!(created_at));
        }
        if let Some(key) = session_key {
            object.insert("sourceSessionKey".to_string(), json!(key));
        }
        if let Some(updated_at) = &decoded.conversation.updated_at {
            object.insert("updatedAt".to_string(), json!(updated_at));
        }
        if let Some(usage) = session_usage {
            object.insert("usage".to_string(), usage);
        }
    }
    if !(bounded_transcript && adapter == HistoryAdapter::Factory) {
        stamp_session_lineage(adapter, path, &decoded, &mut value);
    }
    Some(value)
}

/// Codex rollout bookkeeping records — only ever produced by the native
/// rollout decoder — that the source reader consumed as group facts
/// (`turn_context` feeds the session cwd) or dropped outright
/// (`world_state`, `token_usage_record`, unknown envelope types). Returns
/// true when the record must not surface as a transcript message.
fn codex_rollout_meta(subtype: &str, data: &Value, turn_context_cwd: &mut Option<String>) -> bool {
    match subtype {
        "turn_context" => {
            if turn_context_cwd.is_none() {
                *turn_context_cwd = find_string(data, &["cwd", "workingDirectory", "projectPath"])
                    .filter(|value| !value.trim().is_empty());
            }
            true
        }
        "world_state" | "token_usage_record" => true,
        subtype => subtype.starts_with("codex:"),
    }
}

/// Session-level lineage the store declares: delegated transcripts are
/// identified by their place in the tree (Claude
/// Code `subagents/` files), and Codex rollouts carry `thread_spawn` inside
/// the `session_meta` payload, which travels verbatim as `meta{session_meta}`
/// evidence on the canonical conversation.
fn stamp_session_lineage(
    adapter: HistoryAdapter,
    path: &Path,
    decoded: &Decoded,
    value: &mut Value,
) {
    // Store-declared session facts travel as leading `meta` records on
    // the canonical conversation (`subagent-lineage`, `session-agent`):
    // they lift back onto the session fields the merge and browse
    // layers read — `parentSessionId` folds children, `model` and
    // `projectPath` label the row.
    for record in &decoded.conversation.records {
        let Body::Meta { subtype, data } = &record.body else {
            continue;
        };
        if !matches!(subtype.as_str(), "subagent-lineage" | "session-agent") {
            continue;
        }
        let Some(object) = value.as_object_mut() else {
            break;
        };
        if let Some(parent) = data.get("parentSessionId").and_then(Value::as_str) {
            object.insert("parentSessionId".to_string(), json!(parent));
            if subtype == "subagent-lineage" {
                object.insert("delegatedSubagent".to_string(), json!(true));
            }
        }
        if let Some(kind) = data.get("subagentTypeName").and_then(Value::as_str) {
            object.insert("subagentType".to_string(), json!(kind));
        }
        if adapter != HistoryAdapter::Devin
            && let Some(title) = data
                .get("subagentTitle")
                .or_else(|| data.get("title"))
                .and_then(Value::as_str)
        {
            object.insert("subagentTitle".to_string(), json!(title));
        }
        if let Some(model) = data.get("model").and_then(Value::as_str) {
            object
                .entry("model".to_string())
                .or_insert_with(|| json!(model));
        }
        if let Some(agent_name) = data.get("agent").and_then(Value::as_str) {
            object
                .entry("nativeAgent".to_string())
                .or_insert_with(|| json!(agent_name));
        }
        // `directory` (bounded) drives `workingDirectory`; the recorded
        // `path` is a separate display fact under its own key.
        if let Some(project) = data
            .get("projectPath")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            object
                .entry("projectPath".to_string())
                .or_insert_with(|| json!(project));
        }
        break;
    }
    if matches!(adapter, HistoryAdapter::ClaudeCode) {
        super::delegated_transcripts::apply_transcript_identity(value, path);
        super::delegated_transcripts::mark_delegated_transcript_session(value, path);
    }
    if adapter == HistoryAdapter::Codex {
        let session_meta =
            decoded
                .conversation
                .records
                .iter()
                .find_map(|record| match &record.body {
                    Body::Meta { subtype, data } if subtype == "session_meta" => Some(data),
                    _ => None,
                });
        let Some(payload) = session_meta else {
            return;
        };
        let (parent, is_subagent, title) =
            super::codex::codex_rollout_lineage(payload, &decoded.conversation.session_id);
        let Some(object) = value.as_object_mut() else {
            return;
        };
        if let Some(parent) = parent {
            object.insert("parentSessionId".to_string(), json!(parent));
        }
        if is_subagent {
            object.insert("delegatedSubagent".to_string(), json!(true));
        }
        if let Some(title) = title {
            object.insert("subagentTitle".to_string(), json!(title));
        }
    }
}

/// The token counters a `meta{usage}` record carries: already-normalized
/// store columns (`promptTokens`…) pass through verbatim, raw envelopes
/// (`{"tokens": …}`, `{"usage": …}`) go through the usage normalizer.
fn extract_usage_value(data: &Value) -> Option<Value> {
    let mut usage = crate::domain::conversation::usage::extract_token_usage(data)
        .or_else(|| data.get("promptTokens").map(|_| data.clone()))?;
    if let Some(model) = agent_statistics::variant::model_label(data) {
        usage["model"] = json!(model);
    }
    Some(usage)
}

fn hermes_epoch_to_rfc3339(ts: f64) -> Option<String> {
    if !ts.is_finite() || ts <= 0.0 {
        return None;
    }
    let nanos = (ts * 1_000_000_000.0) as i128;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

fn decode_hermes_sqlite_store(
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    scan_config: &HistoryScanConfig,
) -> Option<Vec<Value>> {
    use super::project_workspace::bounded_project_workspace;
    use super::query_filter::title_from_text;
    use super::sqlite_sessions::codec::{open_read_only_connection, sqlite_table_exists};
    use std::collections::{BTreeMap, HashSet};

    let conn = open_read_only_connection(path)?;
    if !sqlite_table_exists(&conn, "sessions") || !sqlite_table_exists(&conn, "messages") {
        return None;
    }
    let session_cols: HashSet<String> = conn
        .prepare("PRAGMA table_info(sessions)")
        .ok()?
        .query_map([], |r| r.get::<_, String>(1))
        .ok()?
        .filter_map(Result::ok)
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let msg_cols: HashSet<String> = conn
        .prepare("PRAGMA table_info(messages)")
        .ok()?
        .query_map([], |r| r.get::<_, String>(1))
        .ok()?
        .filter_map(Result::ok)
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if !session_cols.contains("id")
        || !msg_cols.contains("session_id")
        || !msg_cols.contains("role")
    {
        return None;
    }

    let opt_s = |name: &str| {
        if session_cols.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };
    let opt_m = |name: &str| {
        if msg_cols.contains(name) {
            name.to_string()
        } else {
            "NULL".to_string()
        }
    };

    let scope = scan_config.shared_store_session_scope();
    let target_ids: Vec<String> = match scope {
        Some(ids) => ids.into_iter().filter(|s| !s.trim().is_empty()).collect(),
        None => {
            let mut stmt = conn
                .prepare(
                    "SELECT id FROM sessions WHERE COALESCE(message_count, 1) > 0 \
                     ORDER BY COALESCE(last_activity_at, ended_at, started_at, 0) DESC LIMIT 40",
                )
                .ok()?;
            stmt.query_map([], |r| r.get::<_, String>(0))
                .ok()?
                .filter_map(Result::ok)
                .collect()
        }
    };
    if target_ids.is_empty() {
        return Some(Vec::new());
    }

    struct HermesSessionMeta {
        title: Option<String>,
        model: Option<String>,
        cwd: Option<String>,
        created_at: Option<String>,
        updated_at: Option<String>,
        parent_session_id: Option<String>,
    }

    let placeholders = (1..=target_ids.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let session_sql = format!(
        "SELECT id, {}, {}, {}, {}, {}, {}, {}, {} FROM sessions WHERE id IN ({})",
        opt_s("title"),
        opt_s("display_name"),
        opt_s("model"),
        opt_s("cwd"),
        opt_s("started_at"),
        opt_s("last_activity_at"),
        opt_s("ended_at"),
        opt_s("parent_session_id"),
        placeholders,
    );
    let params_refs: Vec<&dyn rusqlite::ToSql> = target_ids
        .iter()
        .map(|s| s as &dyn rusqlite::ToSql)
        .collect();
    let mut meta_by_id = BTreeMap::<String, HermesSessionMeta>::new();
    let mut s_stmt = conn.prepare(&session_sql).ok()?;
    let s_rows = s_stmt
        .query_map(params_refs.as_slice(), |row| {
            let id: String = row.get(0)?;
            let title: Option<String> = row.get(1)?;
            let display_name: Option<String> = row.get(2)?;
            let model: Option<String> = row.get(3)?;
            let cwd: Option<String> = row.get(4)?;
            let started: Option<f64> = row.get(5)?;
            let last_act: Option<f64> = row.get(6)?;
            let ended: Option<f64> = row.get(7)?;
            let parent: Option<String> = row.get(8)?;
            Ok((
                id,
                HermesSessionMeta {
                    title: title
                        .or(display_name)
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .map(|t| title_from_text(&t)),
                    model: model
                        .map(|m| m.trim().to_string())
                        .filter(|m| !m.is_empty()),
                    cwd: cwd.as_deref().and_then(bounded_project_workspace),
                    created_at: started.and_then(hermes_epoch_to_rfc3339),
                    updated_at: last_act
                        .or(ended)
                        .or(started)
                        .and_then(hermes_epoch_to_rfc3339),
                    parent_session_id: parent
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty()),
                },
            ))
        })
        .ok()?;
    for item in s_rows.flatten() {
        meta_by_id.insert(item.0, item.1);
    }

    let active_filter = if msg_cols.contains("active") {
        " AND COALESCE(active, 1) != 0"
    } else {
        ""
    };
    let order_expr = if msg_cols.contains("display_order") {
        "COALESCE(display_order, id) ASC, id ASC"
    } else {
        "id ASC"
    };
    let msg_sql = format!(
        "SELECT id, session_id, role, {}, {}, {}, {}, {}, {}, {} \
         FROM messages WHERE session_id IN ({}){} ORDER BY session_id ASC, {}",
        opt_m("content"),
        opt_m("reasoning"),
        opt_m("reasoning_content"),
        opt_m("tool_call_id"),
        opt_m("tool_calls"),
        opt_m("tool_name"),
        opt_m("timestamp"),
        placeholders,
        active_filter,
        order_expr,
    );
    let mut m_stmt = conn.prepare(&msg_sql).ok()?;
    let m_rows = m_stmt
        .query_map(params_refs.as_slice(), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<f64>>(9)?,
            ))
        })
        .ok()?;

    let mut messages_by_session = BTreeMap::<String, Vec<Value>>::new();
    for item in m_rows.flatten() {
        let (
            row_id,
            sess_id,
            role,
            content,
            reasoning,
            reasoning_content,
            tool_call_id,
            tool_calls_raw,
            tool_name,
            ts_raw,
        ) = item;
        let line = usize::try_from(row_id.max(0)).unwrap_or(0);
        let ts = ts_raw.and_then(hermes_epoch_to_rfc3339);
        let session_model = meta_by_id.get(&sess_id).and_then(|m| m.model.clone());
        let list = messages_by_session.entry(sess_id).or_default();
        if list.len() >= MAX_MATERIALIZED_MESSAGES {
            continue;
        }
        let mut block_idx = 0usize;
        match role.as_str() {
            "user" => {
                if let Some(text) = content.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    && let Some(msg) = plain_history_message(
                        HistoryAdapter::Hermes,
                        path,
                        line,
                        block_idx,
                        "user",
                        text,
                        ts,
                    )
                {
                    list.push(msg);
                }
            }
            "assistant" => {
                let thinking = reasoning
                    .as_deref()
                    .or(reasoning_content.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(thinking) = thinking {
                    list.push(structured_history_message(
                        HistoryAdapter::Hermes,
                        path,
                        line,
                        block_idx,
                        HistoryMessageKind::Reasoning,
                        "reasoning",
                        &json!({ "thinking": thinking }),
                        ts.clone(),
                    ));
                    block_idx += 1;
                }
                if let Some(text) = content.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    && let Some(mut msg) = plain_history_message(
                        HistoryAdapter::Hermes,
                        path,
                        line,
                        block_idx,
                        "agent",
                        text,
                        ts.clone(),
                    )
                {
                    if let Some(ref m) = session_model {
                        msg["model"] = json!(m);
                    }
                    list.push(msg);
                    block_idx += 1;
                }
                if let Some(raw_calls) = tool_calls_raw
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && let Ok(Value::Array(calls)) = serde_json::from_str::<Value>(raw_calls)
                {
                    for call in calls {
                        let cid = call.get("id").and_then(Value::as_str).unwrap_or_default();
                        let cname = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| call.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let cargs = call
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .or_else(|| call.get("arguments"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        list.push(structured_history_message(
                            HistoryAdapter::Hermes,
                            path,
                            line,
                            block_idx,
                            HistoryMessageKind::ToolCall,
                            cname,
                            &json!({ "id": cid, "name": cname, "arguments": cargs }),
                            ts.clone(),
                        ));
                        block_idx += 1;
                    }
                }
            }
            "tool" => {
                let out = content.unwrap_or_default();
                let cid = tool_call_id.unwrap_or_default();
                let tname = tool_name.unwrap_or_else(|| "toolResult".to_string());
                list.push(structured_history_message(
                    HistoryAdapter::Hermes,
                    path,
                    line,
                    block_idx,
                    HistoryMessageKind::ToolResult,
                    "toolResult",
                    &json!({ "id": cid, "name": tname, "output": out }),
                    ts,
                ));
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    for sid in target_ids {
        let Some(mut messages) = messages_by_session.remove(&sid) else {
            continue;
        };
        if messages.is_empty() {
            continue;
        }
        backfill_transcript_message_times(&mut messages, path);
        let meta = meta_by_id.remove(&sid);
        let title = meta.as_ref().and_then(|m| m.title.clone());
        let mut session = session_from_messages_with_title(
            HistoryAdapter::Hermes,
            path,
            metadata,
            source_kind,
            sid,
            messages,
            title,
        );
        if let (Some(object), Some(meta)) = (session.as_object_mut(), meta) {
            if let Some(cwd) = meta.cwd {
                object.insert("workingDirectory".to_string(), json!(cwd));
            }
            if let Some(model) = meta.model {
                object.insert("model".to_string(), json!(model));
            }
            if let Some(created) = meta.created_at {
                object.insert("createdAt".to_string(), json!(created));
            }
            if let Some(updated) = meta.updated_at {
                object.insert("updatedAt".to_string(), json!(updated));
            }
            if let Some(parent) = meta.parent_session_id {
                object.insert("parentSessionId".to_string(), json!(parent));
            }
        }
        out.push(session);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_projection_keeps_the_canonical_model_without_inventing_one() {
        let counters =
            json!({"promptTokens":10,"cachedInputTokens":0,"completionTokens":2,"totalTokens":12});
        let projected =
            extract_usage_value(&json!({"model":"recorded-model","usage":counters})).unwrap();
        assert_eq!(projected["model"], "recorded-model");
        assert_eq!(projected["totalTokens"], 12);
        assert!(
            extract_usage_value(&json!({"usage":counters}))
                .unwrap()
                .get("model")
                .is_none()
        );
    }
}
