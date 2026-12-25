use super::*;
use serde_json::json;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_file(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "lico-native-usage-parser-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn window() -> UsageWindow {
    UsageWindow::from_params(&json!({"now": "2026-07-15T12:00:00Z"}))
}

#[test]
fn append_parser_reads_only_complete_exact_usage_records() {
    let path = temp_file("append");
    fs::write(
        &path,
        concat!(
            "{\"type\":\"assistant\",\"timestamp\":\"2026-07-15T10:00:00Z\",",
            "\"model\":\"claude-test\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-07-15T10:01:00Z\",",
            "\"usage\":{\"input_tokens\":99"
        ),
    )
    .unwrap();
    let first = parse_append_source(
        HistoryAdapter::ClaudeCode,
        &path,
        0,
        &window(),
        false,
        Default::default(),
    )
    .unwrap();
    assert_eq!(first.summary.total_tokens(), 12);
    assert!(first.parsed_bytes < fs::metadata(&path).unwrap().len());
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b",\"output_tokens\":1}}\n")
        .unwrap();
    let second = parse_append_source(
        HistoryAdapter::ClaudeCode,
        &path,
        first.parsed_bytes,
        &window(),
        true,
        first.request_context.clone(),
    )
    .unwrap();
    assert_eq!(second.summary.total_tokens(), 100);
    fs::remove_file(path).unwrap();
}

#[test]
fn openclaw_append_parser_does_not_estimate_gateway_consumption_from_text() {
    let path = temp_file("openclaw-gateway-append");
    fs::write(
        &path,
        [
            r#"{"type":"user.message","timestamp":"2026-07-15T10:00:00Z","sessionId":"synthetic-session","message":"history text is not gateway usage"}"#,
            r#"{"type":"assistant.message","timestamp":"2026-07-15T10:00:01Z","sessionId":"synthetic-session","message":"response text is not gateway usage"}"#,
        ]
        .join("\n"),
    )
    .unwrap();

    let parsed = parse_append_source(
        HistoryAdapter::OpenClaw,
        &path,
        0,
        &window(),
        false,
        Default::default(),
    )
    .unwrap();
    assert_eq!(parsed.summary.total_tokens(), 0);
    assert_eq!(parsed.summary.explicit_records, 0);
    assert_eq!(parsed.summary.estimated_records, 0);
    fs::remove_file(path).unwrap();
}

#[test]
fn kimi_exact_usage_scopes_and_gemini_usage_metadata_are_normalized() {
    let kimi = explicit_usage_event(
        HistoryAdapter::KimiCode,
        &json!({
            "type": "StatusUpdate",
            "time": "2026-07-15T10:00:00Z",
            "model": "kimi-test",
            "token_usage": {
                "input_other": 80,
                "input_cache_read": 20,
                "input_cache_creation": 5,
                "output": 15
            }
        }),
        &window(),
    )
    .unwrap();
    assert_eq!(kimi.usage.total_tokens, 120);

    let kimi_session = explicit_usage_event(
        HistoryAdapter::KimiCode,
        &json!({
            "type": "usage.record",
            "time": "2026-07-15T10:01:00Z",
            "model": "kimi-test",
            "usageScope": "session",
            "usage": {
                "inputOther": 40,
                "inputCacheRead": 10,
                "inputCacheCreation": 3,
                "output": 12
            }
        }),
        &window(),
    )
    .unwrap();
    assert_eq!(kimi_session.usage.prompt_tokens, 53);
    assert_eq!(kimi_session.usage.cached_input_tokens, 10);
    assert_eq!(kimi_session.usage.completion_tokens, 12);
    assert_eq!(kimi_session.usage.total_tokens, 65);
    assert!(kimi_session.cumulative_key.is_none());

    let gemini = explicit_usage_event(
        HistoryAdapter::Antigravity,
        &json!({
            "type": "step.completed",
            "timestamp": "2026-07-15T10:00:00Z",
            "usageMetadata": {
                "promptTokenCount": 100,
                "cachedContentTokenCount": 40,
                "candidatesTokenCount": 12,
                "totalTokenCount": 112
            }
        }),
        &window(),
    )
    .unwrap();
    assert_eq!(gemini.usage.prompt_tokens, 100);
    assert_eq!(gemini.usage.cached_input_tokens, 40);
    assert_eq!(gemini.usage.completion_tokens, 12);

    assert!(
        explicit_usage_event(
            HistoryAdapter::KimiCode,
            &json!({
                "type": "StatusUpdate",
                "time": "2026-07-15T10:02:00Z",
                "usageScope": "session",
                "token_usage": {"input_other": 100, "output": 10}
            }),
            &window(),
        )
        .is_none()
    );
}

#[test]
fn copilot_nested_usage_metadata_is_read_without_context_estimation() {
    let event = explicit_usage_event(
        HistoryAdapter::Copilot,
        &json!({
            "type": "assistant.message",
            "data": {
                "timestamp": "2026-07-15T10:00:00Z",
                "sessionId": "copilot-session",
                "model": "copilot-test",
                "usage": {"input_tokens": 18, "output_tokens": 4},
                "conversationTokens": 999_999,
                "currentTokens": 999_999
            }
        }),
        &window(),
    )
    .unwrap();

    assert_eq!(event.usage.total_tokens, 22);
    assert_eq!(event.usage.model.as_deref(), Some("copilot-test"));
}

#[test]
fn openagent_database_projects_session_watermarks_and_cross_day_messages() {
    let path = temp_file("openagent.sqlite");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session (
               id TEXT, model TEXT, time_created INTEGER, time_updated INTEGER,
               tokens_input INTEGER, tokens_output INTEGER, tokens_reasoning INTEGER,
               tokens_cache_read INTEGER, tokens_cache_write INTEGER
             );
             CREATE TABLE message (
               id TEXT, session_id TEXT, time_created INTEGER, data TEXT
             );
             INSERT INTO session VALUES(
               'single-day','model-a',1784080800000,1784080860000,60,5,2,30,10
             );
             INSERT INTO session VALUES(
               'cross-day','model-b',1783994400000,1784080800000,999,999,0,0,0
             );",
        )
        .unwrap();
    for (id, session, timestamp, data) in [
        (
            "partial-message",
            "single-day",
            1_784_080_800_000i64,
            json!({"effort":"high", "tokens": {"input": 50, "output": 5}}),
        ),
        (
            "cross-day-1",
            "cross-day",
            1_783_994_400_000i64,
            json!({"model":"model-b", "tokens": {"input": 10, "output": 2}}),
        ),
        (
            "cross-day-2",
            "cross-day",
            1_784_080_800_000i64,
            json!({"model":"model-b", "tokens": {"input": 20, "output": 3}}),
        ),
    ] {
        connection
            .execute(
                "INSERT INTO message VALUES(?1,?2,?3,?4)",
                rusqlite::params![id, session, timestamp, data.to_string()],
            )
            .unwrap();
    }
    drop(connection);

    let parsed = parse_openagent_usage_database(&path, &window()).unwrap();
    let summary = parsed.summary;
    assert_eq!(summary.total_tokens(), 142);
    assert_eq!(summary.session_count, 2);
    assert_eq!(parsed.cumulative_snapshots.len(), 2);
    assert!(
        parsed
            .cumulative_snapshots
            .iter()
            .all(|snapshot| !snapshot.projects_usage)
    );
    assert_eq!(
        summary.daily_usage["2026-07-15"].model_usage["model-b"].total_tokens,
        23
    );
    assert_eq!(
        summary.daily_usage["2026-07-14"].model_usage["model-b"].total_tokens,
        12
    );
    fs::remove_file(path).unwrap();
}
#[test]
fn actual_request_context_survives_append_and_resets_before_missing_effort() {
    let path = temp_file("request-options");
    fs::write(&path, [
        json!({"type":"request.start","model":"k3","reasoning":{"effort":"high"}}),
        json!({"type":"usage.record","timestamp":"2026-07-15T10:00:00Z","usage":{"inputOther":10,"output":2}})
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")+"\n").unwrap();
    let first = parse_append_source(
        HistoryAdapter::KimiCode,
        &path,
        0,
        &window(),
        false,
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        first.summary.daily_usage["2026-07-15"].model_variants[&(
            "k3".to_owned(),
            UsageVariant {
                effort: Some("high".into()),
                fast: None
            }
        )]
            .total_tokens,
        12
    );
    fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(([
        json!({"type":"usage.record","timestamp":"2026-07-15T10:01:00Z","usage":{"inputOther":3,"output":1}}),
        json!({"type":"request.start","model":"k3"}),
        json!({"type":"usage.record","timestamp":"2026-07-15T10:02:00Z","usage":{"inputOther":5,"output":1}})
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")+"\n").as_bytes()).unwrap();
    let second = parse_append_source(
        HistoryAdapter::KimiCode,
        &path,
        first.parsed_bytes,
        &window(),
        true,
        first.request_context,
    )
    .unwrap();
    let day = &second.summary.daily_usage["2026-07-15"];
    assert_eq!(
        day.model_variants[&(
            "k3".to_owned(),
            UsageVariant {
                effort: Some("high".into()),
                fast: None
            }
        )]
            .total_tokens,
        4
    );
    assert_eq!(
        day.model_variants[&("k3".to_owned(), UsageVariant::default())].total_tokens,
        6
    );
    assert_eq!(day.total_tokens, 10);
    fs::remove_file(path).unwrap();
}

#[test]
fn catalog_file_adapters_preserve_actual_options_and_counter_conservation() {
    use crate::domain::conversation::source_catalog::usage_adapter_for_agent;
    let path = temp_file("all-file-adapters");
    fs::write(&path,json!({"type":"usage.record","timestamp":"2026-07-15T10:00:00Z","model":"synthetic-model","effort":"medium","fast":true,"usage":{"input_tokens":10,"output_tokens":2}}).to_string()+"\n").unwrap();
    for agent in agent_statistics::contract::supported_agents() {
        let Some(adapter) = usage_adapter_for_agent(agent.id) else {
            continue;
        };
        if matches!(
            adapter,
            HistoryAdapter::Codex | HistoryAdapter::OpenClaw | HistoryAdapter::Hermes
        ) {
            continue;
        }
        let parsed =
            parse_append_source(adapter, &path, 0, &window(), false, Default::default()).unwrap();
        assert_eq!(parsed.summary.total_tokens(), 12, "{}", agent.id);
        let values = parsed.summary.daily_usage["2026-07-15"]
            .model_variants
            .values();
        assert_eq!(
            values.map(|usage| usage.total_tokens).sum::<u64>(),
            12,
            "{}",
            agent.id
        );
        assert!(
            parsed.summary.daily_usage["2026-07-15"]
                .model_variants
                .keys()
                .all(|(_, variant)| variant.effort.as_deref() == Some("medium")
                    && variant.fast == Some(true)),
            "{}",
            agent.id
        );
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn file_adapters_resolve_placeholders_from_same_record_or_current_request_only() {
    use crate::domain::conversation::source_catalog::usage_adapter_for_agent;
    let path = temp_file("placeholder-file-adapters");
    let records = [
        json!({"type":"request.start","model":"default","effort":"high"}),
        json!({"type":"usage.record","model":"default","message":{"model":"actual-a"},"timestamp":"2026-07-15T10:00:00Z","usage":{"input_tokens":10,"output_tokens":2}}),
        json!({"type":"request.start","model":"actual-b","effort":"medium"}),
        json!({"type":"usage.record","model":"unknown","timestamp":"2026-07-15T10:00:01Z","usage":{"input_tokens":7,"output_tokens":1}}),
        json!({"type":"turn.completed"}),
        json!({"type":"usage.record","model":"auto","timestamp":"2026-07-15T10:00:02Z","usage":{"input_tokens":4,"output_tokens":1}}),
        json!({"type":"usage.record","model":"default","response":{"model":"actual-c"},"timestamp":"2026-07-15T10:00:03Z","usage":{"input_tokens":8,"output_tokens":2}}),
        json!({"type":"request.start","model":{"id":"default","providerID":"provider-a"},"effort":"max"}),
        json!({"type":"usage.record","model":{"id":"actual-d","providerID":"provider-b"},"timestamp":"2026-07-15T10:00:04Z","usage":{"input_tokens":2,"output_tokens":1}}),
    ];
    fs::write(
        &path,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    for agent in agent_statistics::contract::supported_agents() {
        let Some(adapter) = usage_adapter_for_agent(agent.id) else {
            continue;
        };
        if matches!(
            adapter,
            HistoryAdapter::Codex
                | HistoryAdapter::DeepSeekHarness
                | HistoryAdapter::OpenClaw
                | HistoryAdapter::Hermes
        ) {
            continue;
        }
        let parsed =
            parse_append_source(adapter, &path, 0, &window(), false, Default::default()).unwrap();
        let day = &parsed.summary.daily_usage["2026-07-15"];
        assert_eq!(day.total_tokens, 38, "{}", agent.id);
        assert_eq!(day.model_usage["actual-a"].total_tokens, 12, "{}", agent.id);
        assert_eq!(day.model_usage["actual-b"].total_tokens, 8, "{}", agent.id);
        assert_eq!(day.model_usage["actual-c"].total_tokens, 10, "{}", agent.id);
        assert_eq!(day.model_usage["auto"].total_tokens, 5, "{}", agent.id);
        assert_eq!(
            day.model_variants[&(
                "actual-a".into(),
                UsageVariant {
                    effort: Some("high".into()),
                    fast: None
                }
            )]
                .total_tokens,
            12
        );
        assert_eq!(
            day.model_variants[&(
                "actual-b".into(),
                UsageVariant {
                    effort: Some("medium".into()),
                    fast: None
                }
            )]
                .total_tokens,
            8
        );
        let (_, recorded) = day
            .model_variants
            .iter()
            .find(|((raw, variant), _)| {
                let selected = agent_statistics::variant::model_selection(raw);
                selected.id == "actual-d"
                    && selected.provider_id.as_deref() == Some("provider-b")
                    && variant == &UsageVariant::default()
            })
            .expect("different explicit provider does not inherit request effort");
        assert_eq!(recorded.total_tokens, 3);
    }
    fs::remove_file(path).unwrap();
}

#[test]
fn snapshot_adapters_preserve_actual_model_inside_the_same_native_record() {
    let cases = [
        (
            HistoryAdapter::ClaudeCode,
            json!({"type":"assistant","model":"default","timestamp":"2026-07-15T10:00:00Z","message":{"role":"assistant","content":"synthetic reply","model":"actual-model","usage":{"input_tokens":10,"output_tokens":2}}}),
        ),
        (
            HistoryAdapter::Pi,
            json!({"type":"message","model":"default","timestamp":"2026-07-15T10:00:00Z","message":{"role":"assistant","content":"synthetic reply","model":"actual-model","usage":{"input_tokens":10,"output_tokens":2}}}),
        ),
        (
            HistoryAdapter::Copilot,
            json!({"type":"assistant.message","timestamp":"2026-07-15T10:00:00Z","data":{"content":"synthetic reply","model":"default","usage":{"model":"actual-model","input_tokens":10,"output_tokens":2}}}),
        ),
        (
            HistoryAdapter::KimiCode,
            json!({"type":"usage.record","usageScope":"turn","model":"default","timestamp":"2026-07-15T10:00:00Z","usage":{"model":"actual-model","input_tokens":10,"output_tokens":2}}),
        ),
        (
            HistoryAdapter::LicoAgent,
            json!({"type":"usage.record","model":"default","timestamp":"2026-07-15T10:00:00Z","usage":{"model":"actual-model","input_tokens":10,"output_tokens":2}}),
        ),
    ];
    for (adapter, record) in cases {
        let directory = temp_file("placeholder-native-snapshot");
        let path = if adapter == HistoryAdapter::KimiCode {
            directory.join("agents").join("worker").join("wire.jsonl")
        } else {
            directory.join("transcript.jsonl")
        };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, record.to_string() + "\n").unwrap();
        let parsed = parse_snapshot_source(
            adapter,
            &path,
            "fixture",
            &fs::metadata(&path).unwrap(),
            &window(),
        )
        .unwrap();
        assert_eq!(parsed.summary.total_tokens(), 12, "{}", adapter.id());
        assert_eq!(
            parsed.summary.daily_usage["2026-07-15"]
                .model_usage
                .get("actual-model")
                .map(|usage| usage.total_tokens),
            Some(12),
            "{}: {:?}",
            adapter.id(),
            parsed.summary.daily_usage["2026-07-15"]
                .model_usage
                .keys()
                .collect::<Vec<_>>()
        );
        fs::remove_dir_all(directory).unwrap();
    }
}
#[test]
fn observed_estimated_variant_survives_an_explicit_model_change() {
    let path = temp_file("estimated-model-change");
    fs::write(&path,[
        json!({"type":"request.start","model":"model-a","effort":"high"}),
        json!({"type":"assistant","model":"model-b","effort":"low","fast":true,"timestamp":"2026-07-15T10:00:00Z","text":"synthetic"})
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")+"\n").unwrap();
    let parsed = parse_append_source(
        HistoryAdapter::ClaudeCode,
        &path,
        0,
        &window(),
        false,
        Default::default(),
    )
    .unwrap();
    let day = &parsed.summary.daily_usage["2026-07-15"];
    assert!(day.model_variants.contains_key(&(
        "model-b".to_owned(),
        UsageVariant {
            effort: Some("low".into()),
            fast: Some(true)
        }
    )));
    assert_eq!(day.model_variants.len(), 1);
    fs::remove_file(path).unwrap();
}
#[test]
fn lico_snapshot_counts_each_model_call_once_and_covers_turn_text() {
    let path = temp_file("lico-usage").with_extension("jsonl");
    fs::write(&path,[
        json!({"type":"session","id":"synthetic-lico"}),
        json!({"type":"message","role":"user","text":"synthetic prompt","timestamp":"2026-07-15T10:00:00Z"}),
        json!({"type":"message","role":"assistant","text":"synthetic response","timestamp":"2026-07-15T10:00:00Z"}),
        json!({"type":"usage.record","model":"model-a","timestamp":"2026-07-15T10:00:00Z","usage":{"promptTokens":10,"completionTokens":2,"reasoningEffort":"high"}}),
        json!({"type":"usage.record","model":"model-a","timestamp":"2026-07-15T10:00:00Z","usage":{"promptTokens":10,"completionTokens":2,"reasoningEffort":"high"}}),
        json!({"type":"usage.record","model":"model-b","timestamp":"2026-07-15T10:00:00Z","usage":{"promptTokens":10,"completionTokens":2,"reasoningEffort":"low","fast":true}})
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")+"\n").unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let parsed = parse_snapshot_source(
        HistoryAdapter::LicoAgent,
        &path,
        "fixture",
        &metadata,
        &window(),
    )
    .unwrap();
    assert_eq!(parsed.summary.total_tokens(), 36);
    assert_eq!(parsed.summary.estimated_total_tokens, 0);
    assert_eq!(parsed.summary.explicit_records, 3);
    let variants = &parsed.summary.daily_usage["2026-07-15"].model_variants;
    assert_eq!(
        variants[&(
            "model-a".to_owned(),
            UsageVariant {
                effort: Some("high".into()),
                fast: None
            }
        )]
            .total_tokens,
        24
    );
    assert_eq!(
        variants[&(
            "model-b".to_owned(),
            UsageVariant {
                effort: Some("low".into()),
                fast: Some(true)
            }
        )]
            .total_tokens,
        12
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn factory_settings_snapshot_reads_the_cumulative_token_meter() {
    let path = temp_file("factory.settings.json");
    fs::write(
        &path,
        json!({
            "model": "claude-opus-4-6",
            "reasoningEffort": "high",
            "tokenUsage": {
                "inputTokens": 100,
                "outputTokens": 20,
                "cacheCreationTokens": 30,
                "cacheReadTokens": 50,
                "thinkingTokens": 5,
            }
        })
        .to_string(),
    )
    .unwrap();
    let metadata = fs::metadata(&path).unwrap();
    // The snapshot attributes its cumulative meter to the file's modified
    // day, so the window must be anchored at real now rather than the
    // fixed historical fixture window.
    let now_window = UsageWindow::from_params(&json!({}));
    let result = parse_factory_settings_snapshot(&path, &metadata, &now_window).unwrap();
    assert_eq!(result.session_increment, 1);
    // Input + cache creation + cache read are disjoint prompt additions.
    assert_eq!(result.summary.prompt_tokens(), 180);
    assert_eq!(result.summary.completion_tokens(), 20);
    assert_eq!(result.summary.total_tokens(), 200);
    fs::remove_file(path).unwrap();
}
