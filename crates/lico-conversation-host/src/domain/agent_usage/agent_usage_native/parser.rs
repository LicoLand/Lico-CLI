mod openagent;

use super::models::{CumulativeSnapshot, CumulativeTotals, ParseResult};
use crate::domain::conversation::adapter_dispatch::parse_history_file;
use crate::domain::conversation::history::HistoryScanConfig;
use crate::domain::conversation::source_catalog::HistoryAdapter;
use crate::domain::conversation::usage::extract_token_usage;
use agent_statistics::attribution::{
    estimated_message_usage, message_usage, summarize_sessions, summarize_sessions_exact_only,
};
use agent_statistics::contract::{HistoryUsageSummary, MessageUsage, text_field};
use agent_statistics::variant::{
    UsageRequestContext, UsageVariant, compatible_recorded_models, model_label,
    model_with_provider_fallback, prefer_recorded_model,
};
use agent_statistics::window::UsageWindow;
use anyhow::{Context, Result};
use openagent::parse_openagent_usage_database;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub(super) fn parse_append_source(
    adapter: HistoryAdapter,
    path: &Path,
    start_offset: u64,
    calendar: &UsageWindow,
    has_known_session: bool,
    request_context: UsageRequestContext,
) -> Result<ParseResult> {
    let mut reader =
        BufReader::new(fs::File::open(path).context("native usage append source open failed")?);
    reader.seek(SeekFrom::Start(start_offset))?;
    parse_append_reader(
        adapter,
        reader,
        start_offset,
        calendar,
        has_known_session,
        request_context,
    )
}

pub(super) fn parse_append_prefix(
    adapter: HistoryAdapter,
    path: &Path,
    end_offset: u64,
    calendar: &UsageWindow,
) -> Result<ParseResult> {
    let file = fs::File::open(path).context("native usage prefix source open failed")?;
    anyhow::ensure!(
        file.metadata()?.len() >= end_offset,
        "native usage prefix cursor exceeds source"
    );
    let parsed = parse_append_reader(
        adapter,
        BufReader::new(file.take(end_offset)),
        0,
        calendar,
        true,
        Default::default(),
    )?;
    anyhow::ensure!(
        parsed.parsed_bytes == end_offset,
        "native usage prefix cursor is not a complete record boundary"
    );
    Ok(parsed)
}

fn parse_append_reader(
    adapter: HistoryAdapter,
    mut reader: impl BufRead,
    start_offset: u64,
    calendar: &UsageWindow,
    has_known_session: bool,
    mut request_context: UsageRequestContext,
) -> Result<ParseResult> {
    let mut parsed_bytes = start_offset;
    let mut summary = HistoryUsageSummary::default();
    let mut cumulative_snapshots = Vec::new();
    let mut observed_scopes = BTreeSet::<String>::new();
    let mut saw_unscoped_usage = false;

    loop {
        let line_start = parsed_bytes;
        let mut bytes = Vec::new();
        let read = reader.read_until(b'\n', &mut bytes)?;
        if read == 0 {
            break;
        }
        if bytes.last() != Some(&b'\n') && serde_json::from_slice::<Value>(&bytes).is_err() {
            // A valid final JSON record does not require a trailing newline.
            // Only an actually incomplete tail is left for the next append.
            parsed_bytes = line_start;
            break;
        }
        parsed_bytes = parsed_bytes.saturating_add(read as u64);
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        if bytes.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        update_request_context(adapter, &event, &mut request_context);
        if let Some(mut parsed) = explicit_usage_event(adapter, &event, calendar) {
            apply_request_context(&event, &mut parsed.usage, &request_context);
            if let Some(usage_key) = parsed.cumulative_key {
                let session_key = parsed
                    .session_key
                    .unwrap_or_else(|| opaque_scope("source-session"));
                cumulative_snapshots.push(CumulativeSnapshot {
                    usage_key,
                    session_key,
                    model: parsed.usage.model.clone(),
                    variant: parsed.usage.variant.clone(),
                    first_day: parsed.day.clone(),
                    observed_day: parsed.day,
                    totals: CumulativeTotals {
                        prompt: parsed.usage.prompt_tokens,
                        cached: parsed.usage.cached_input_tokens,
                        completion: parsed.usage.completion_tokens,
                    },
                    projects_usage: true,
                });
                continue;
            }
            record_append_usage(
                parsed,
                &mut summary,
                &mut observed_scopes,
                &mut saw_unscoped_usage,
            );
            continue;
        }
        if !matches!(adapter, HistoryAdapter::OpenClaw | HistoryAdapter::Hermes)
            && let Some(mut parsed) = estimated_usage_event(adapter, &event, calendar)
        {
            apply_request_context(&event, &mut parsed.usage, &request_context);
            record_append_usage(
                parsed,
                &mut summary,
                &mut observed_scopes,
                &mut saw_unscoped_usage,
            );
        }
    }

    let mut session_increment = 0;
    if !has_known_session {
        session_increment = observed_scopes.len() as u64;
        if session_increment == 0 && saw_unscoped_usage {
            session_increment = 1;
        }
    }
    summary.session_count = session_increment;
    summary.message_count = summary
        .explicit_records
        .saturating_add(summary.estimated_records);
    Ok(ParseResult {
        summary,
        parsed_bytes,
        cumulative_snapshots,
        session_increment,
        request_context,
    })
}

pub(super) fn parse_snapshot_source(
    adapter: HistoryAdapter,
    path: &Path,
    source_kind: &str,
    metadata: &fs::Metadata,
    calendar: &UsageWindow,
) -> Result<ParseResult> {
    if adapter == HistoryAdapter::Factory {
        return parse_factory_settings_snapshot(path, metadata, calendar);
    }
    if matches!(adapter, HistoryAdapter::OpenCode | HistoryAdapter::KiloCode)
        && matches!(extension(path).as_str(), "sqlite" | "sqlite3" | "db")
        && let Some(mut parsed) = parse_openagent_usage_database(path, calendar)
    {
        parsed.parsed_bytes = metadata.len();
        parsed.session_increment = parsed.summary.session_count;
        return Ok(parsed);
    }
    let config = HistoryScanConfig::from_params(&json!({"archiveMode": true}));
    let sessions = parse_history_file(adapter, path, source_kind, metadata, config);
    let summary = if matches!(adapter, HistoryAdapter::OpenClaw | HistoryAdapter::Hermes) {
        summarize_sessions_exact_only(&sessions, calendar)
    } else {
        summarize_sessions(&sessions, calendar)
    };
    let session_increment = summary.session_count;
    Ok(ParseResult {
        summary,
        parsed_bytes: metadata.len(),
        session_increment,
        ..ParseResult::default()
    })
}

struct ExplicitUsageEvent {
    usage: MessageUsage,
    day: String,
    session_key: Option<String>,
    cumulative_key: Option<String>,
}

fn record_append_usage(
    parsed: ExplicitUsageEvent,
    summary: &mut HistoryUsageSummary,
    observed_scopes: &mut BTreeSet<String>,
    saw_unscoped_usage: &mut bool,
) {
    if let Some(scope) = parsed.session_key {
        observed_scopes.insert(scope);
    } else {
        *saw_unscoped_usage = true;
    }
    if parsed.usage.total_tokens > 0 {
        summary.add(parsed.usage, Some(parsed.day));
    }
}

fn estimated_usage_event(
    adapter: HistoryAdapter,
    event: &Value,
    calendar: &UsageWindow,
) -> Option<ExplicitUsageEvent> {
    let event_type = event_type(event).to_ascii_lowercase();
    if event_type.contains("quota")
        || event_type.contains("credit")
        || event_type.contains("context_window")
        || event_type.contains("contextwindow")
        || event_type.contains("usage")
        || event_type.contains("metric")
    {
        return None;
    }
    let message = append_message_envelope(adapter, event, &event_type)?;
    let model = model_label(event).or_else(|| model_label(&message));
    let usage = estimated_message_usage(&message, model)?;
    let timestamp = timestamp_value(event)?;
    let day = calendar.date_key(&timestamp)?;
    if !calendar.contains(&day) {
        return None;
    }
    Some(ExplicitUsageEvent {
        usage,
        day,
        session_key: session_scope(event).as_deref().map(opaque_scope),
        cumulative_key: None,
    })
}

fn append_message_envelope(
    adapter: HistoryAdapter,
    event: &Value,
    event_type: &str,
) -> Option<Value> {
    let candidates = [
        event.get("message"),
        event.get("data"),
        event.get("payload"),
        Some(event),
    ];
    let text = candidates.into_iter().flatten().find_map(message_text)?;
    let role = candidates
        .into_iter()
        .flatten()
        .find_map(|candidate| text_field(candidate, &["role", "author"]))
        .or_else(|| {
            if event_type.contains("assistant") || event_type.contains("agent") {
                Some("agent".to_owned())
            } else if event_type.contains("user") || event_type.contains("prompt") {
                Some("user".to_owned())
            } else if adapter == HistoryAdapter::Pi && event_type == "message" {
                event
                    .pointer("/message/role")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else if adapter == HistoryAdapter::LicoAgent && event_type == "message" {
                event.get("role").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            }
        })
        .unwrap_or_else(|| "user".to_owned());
    Some(json!({
        "role": role,
        "text": text,
        "model": model_label(event)
    }))
}

fn message_text(value: &Value) -> Option<String> {
    if let Some(text) = value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_owned());
    }
    if let Some(items) = value.as_array() {
        let parts = items.iter().filter_map(message_text).collect::<Vec<_>>();
        return (!parts.is_empty()).then(|| parts.join("\n"));
    }
    let object = value.as_object()?;
    for key in [
        "text", "content", "message", "thinking", "prompt", "response",
    ] {
        if let Some(text) = object.get(key).and_then(message_text) {
            return Some(text);
        }
    }
    None
}

fn explicit_usage_event(
    adapter: HistoryAdapter,
    event: &Value,
    calendar: &UsageWindow,
) -> Option<ExplicitUsageEvent> {
    let event_type = event_type(event).to_ascii_lowercase();
    if event_type.contains("quota")
        || event_type.contains("credit")
        || event_type.contains("context_window")
        || event_type.contains("contextwindow")
    {
        return None;
    }
    if adapter == HistoryAdapter::KimiCode
        && !matches!(
            event_type.as_str(),
            "usage.record" | "status.update" | "status_update" | "statusupdate"
        )
        && event.get("token_usage").is_none()
        && event.get("tokenUsage").is_none()
    {
        return None;
    }
    let normalized = extract_token_usage(event)?;
    let model = model_label(event).or_else(|| model_label(&normalized));
    let envelope = json!({
        "model": model,
        "usage": normalized
    });
    let mut usage = message_usage(&envelope, model)?;
    usage.variant = UsageVariant::from_metadata(event);
    let timestamp = timestamp_value(event)?;
    let day = calendar.date_key(&timestamp)?;
    if !calendar.contains(&day) {
        return None;
    }
    let session_scope = session_scope(event);
    let usage_scope = text_field(event, &["usageScope", "usage_scope"])
        .unwrap_or_default()
        .to_ascii_lowercase();
    let kimi_usage_record = adapter == HistoryAdapter::KimiCode && event_type == "usage.record";
    // Legacy Kimi status streams may expose a session-wide snapshot. Current
    // `usage.record` entries are different: both `turn` and `session` scopes
    // are exact, additive model calls, while the scope only controls the live
    // current-turn projection.
    if adapter == HistoryAdapter::KimiCode && usage_scope == "session" && !kimi_usage_record {
        return None;
    }
    let is_cumulative = (usage_scope == "session" && !kimi_usage_record)
        || event.get("total_usage").is_some()
        || event.get("totalUsage").is_some()
        || event.pointer("/conversation/total_usage").is_some()
        || event.pointer("/conversation/totalUsage").is_some()
        || event_type.contains("session_usage");
    let session_key = session_scope.as_deref().map(opaque_scope);
    // A session counter is one cumulative stream even when the actual model
    // or effort changes. Splitting its key would count the running total again.
    let cumulative_key =
        is_cumulative.then(|| opaque_scope(session_scope.as_deref().unwrap_or("source-session")));
    Some(ExplicitUsageEvent {
        usage,
        day,
        session_key,
        cumulative_key,
    })
}

fn read_only_connection(path: &Path) -> Option<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()
}

fn table_columns(connection: &Connection, table: &str) -> BTreeSet<String> {
    let Ok(mut statement) = connection.prepare(&format!("PRAGMA table_info({table})")) else {
        return BTreeSet::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(1)) else {
        return BTreeSet::new();
    };
    rows.flatten().collect()
}

fn sqlite_table_exists(connection: &Connection, table: &str) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
            [table],
            |_| Ok(()),
        )
        .is_ok()
}

fn event_type(value: &Value) -> String {
    [
        value.get("type"),
        value.get("event"),
        value.get("eventType"),
        value.get("event_type"),
        value.pointer("/data/type"),
        value.pointer("/payload/type"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)
    .unwrap_or_default()
    .trim()
    .to_owned()
}

fn timestamp_value(value: &Value) -> Option<String> {
    for candidate in [
        value.get("timestamp"),
        value.get("time"),
        value.get("createdAt"),
        value.get("created_at"),
        value.get("date"),
        value.pointer("/data/timestamp"),
        value.pointer("/data/time"),
        value.pointer("/message/timestamp"),
        value.pointer("/message/time"),
        value.pointer("/payload/timestamp"),
        value.pointer("/payload/time"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(text) = candidate
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_owned());
        }
        if let Some(number) = candidate.as_i64() {
            return Some(number.to_string());
        }
        if let Some(number) = candidate.as_u64() {
            return Some(number.to_string());
        }
    }
    None
}

fn apply_request_context(event: &Value, usage: &mut MessageUsage, context: &UsageRequestContext) {
    usage.variant = UsageVariant::from_metadata(event);
    let current = model_label(event);
    let same_model = current.as_ref().is_none_or(|model| {
        context
            .model
            .as_ref()
            .is_none_or(|previous| compatible_recorded_models(previous, model))
    });
    if same_model {
        usage.model = prefer_recorded_model(usage.model.take(), context.model.clone()).map(|raw| {
            context
                .model
                .as_deref()
                .map(|prior| model_with_provider_fallback(&raw, prior))
                .unwrap_or(raw)
        });
        usage.variant = usage.variant.with_fallback(&context.variant);
    }
}

/// Only explicit historical request boundaries or recorded selection changes
/// establish context. A usage event never becomes the next request's default.
fn update_request_context(
    adapter: HistoryAdapter,
    event: &Value,
    context: &mut UsageRequestContext,
) {
    let kind = event_type(event).to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "session"
            | "session.start"
            | "session_start"
            | "session.started"
            | "turn.completed"
            | "turn_complete"
            | "task_complete"
            | "task_failed"
    ) {
        *context = UsageRequestContext::default();
    }
    if adapter == HistoryAdapter::Pi
        && matches!(kind.as_str(), "model_change" | "thinking_level_change")
    {
        if kind == "model_change" {
            context.model = model_label(event);
        } else {
            context.variant = UsageVariant::from_metadata(event);
        }
        return;
    }
    let request_boundary = matches!(
        kind.as_str(),
        "turn_context"
            | "request"
            | "request.start"
            | "request_start"
            | "turn.start"
            | "turn_start"
            | "turn.started"
            | "step.start"
            | "step_start"
    ) || (matches!(kind.as_str(), "user" | "user.message" | "user_message")
        && adapter != HistoryAdapter::Pi);
    if request_boundary {
        *context = UsageRequestContext {
            model: model_label(event),
            variant: UsageVariant::from_metadata(event),
        };
    }
}

fn session_scope(value: &Value) -> Option<String> {
    [Some(value), value.get("data"), value.get("payload")]
        .into_iter()
        .flatten()
        .find_map(|candidate| {
            text_field(
                candidate,
                &[
                    "sessionId",
                    "session_id",
                    "conversationId",
                    "conversation_id",
                    "threadId",
                    "thread_id",
                ],
            )
        })
}

fn opaque_scope(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"lico-native-usage-scope-v1\0");
    hasher.update(value.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn positive(value: i64) -> u64 {
    value.max(0) as u64
}

/// Factory persists one cumulative `tokenUsage` meter per session inside the
/// session's `.settings.json` snapshot. The meter is the session's whole
/// consumption, attributed to the day the snapshot was last written; cache
/// creation and cache read buckets are disjoint prompt additions, and thinking
/// tokens are a subset of output, exactly as the provider reports them.
fn parse_factory_settings_snapshot(
    path: &Path,
    metadata: &fs::Metadata,
    calendar: &UsageWindow,
) -> Result<ParseResult> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("factory usage source unreadable: {}", path.display()))?;
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("factory usage source invalid: {}", path.display()))?;
    let mut summary = HistoryUsageSummary::default();
    let mut session_increment = 0_u64;
    let modified_seconds = metadata
        .modified()
        .ok()
        .and_then(|instant| instant.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let day = calendar.date_key(&modified_seconds.to_string());
    if let Some(usage) = value.get("tokenUsage") {
        session_increment = 1;
        if let Some(day) = day.filter(|day| calendar.contains(day)) {
            let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
            let input = count("inputTokens");
            let cache_read = count("cacheReadTokens");
            let cache_creation = count("cacheCreationTokens");
            let output = count("outputTokens");
            let prompt = input
                .saturating_add(cache_read)
                .saturating_add(cache_creation);
            let total = prompt.saturating_add(output);
            if total > 0 {
                let model = model_label(&json!({
                    "model": value.get("model"),
                    "providerId": value.get("providerLock"),
                }));
                let variant = UsageVariant::from_metadata(&json!({
                    "reasoningEffort": value.get("reasoningEffort"),
                }));
                summary.add(
                    MessageUsage {
                        prompt_tokens: prompt,
                        cached_input_tokens: cache_read,
                        completion_tokens: output,
                        total_tokens: total,
                        model,
                        variant,
                        ..Default::default()
                    },
                    Some(day),
                );
            }
        }
    }
    summary.session_count = session_increment;
    summary.message_count = summary.explicit_records;
    Ok(ParseResult {
        summary,
        parsed_bytes: metadata.len(),
        session_increment,
        ..ParseResult::default()
    })
}

#[cfg(test)]
#[path = "parser/tests.rs"]
mod tests;
