use super::*;

#[test]
#[cfg(unix)]
fn native_append_recovers_cached_request_options_without_recounting_tokens() {
    use std::io::Write;
    let root = std::env::temp_dir().join(format!("lico-usage-context-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let path = root.join("synthetic.jsonl");
    fs::write(
        &path,
        b"{\"type\":\"request\",\"model\":\"raw-model\",\"effort\":\"high\",\"fast\":false}\n",
    )
    .unwrap();
    let calendar =
        UsageWindow::from_params(&json!({"now":"2026-07-15T12:00:00Z", "historyDays":1}));
    let initial = parse_stable_source(
        HistoryAdapter::ClaudeCode,
        &path,
        "jsonl",
        None,
        0,
        &calendar,
        &mut deepseek::Reader::default(),
    )
    .unwrap();
    let cached = |parsed: &StableParse| CachedSource {
        modified_ns: parsed.metadata.modified_ns,
        size: parsed.metadata.size,
        file_id: parsed.metadata.file_id.clone(),
        parsed_bytes: parsed.parsed.parsed_bytes,
        append_guard: append_guard(&path, parsed.metadata.size).unwrap(),
        request_context: parsed.parsed.request_context.clone(),
        ..Default::default()
    };
    let previous = cached(&initial);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", json!({"type":"assistant", "timestamp":"2026-07-15T10:00:00Z", "message":{"model":"raw-model", "usage":{"input_tokens":10,"output_tokens":2}}})).unwrap();
    let appended = parse_stable_source(
        HistoryAdapter::ClaudeCode,
        &path,
        "jsonl",
        Some(&previous),
        0,
        &calendar,
        &mut deepseek::Reader::default(),
    )
    .unwrap();
    assert!(appended.append);
    assert_eq!(appended.parsed.summary.total_tokens(), 12);
    let known = agent_statistics::contract::UsageVariant {
        effort: Some("high".to_owned()),
        fast: Some(false),
    };
    assert_eq!(
        appended.parsed.summary.daily_usage["2026-07-15"].model_variants
            [&("raw-model".to_owned(), known)]
            .total_tokens,
        12
    );
    let previous = cached(&appended);
    writeln!(file, "{}", json!({"type":"request","model":"raw-model"})).unwrap();
    writeln!(file, "{}", json!({"type":"assistant", "timestamp":"2026-07-15T11:00:00Z", "message":{"model":"raw-model", "usage":{"input_tokens":5,"output_tokens":1}}})).unwrap();
    let next = parse_stable_source(
        HistoryAdapter::ClaudeCode,
        &path,
        "jsonl",
        Some(&previous),
        1,
        &calendar,
        &mut deepseek::Reader::default(),
    )
    .unwrap();
    assert!(next.append);
    assert_eq!(next.parsed.summary.total_tokens(), 6);
    assert_eq!(
        next.parsed.summary.daily_usage["2026-07-15"].model_variants
            [&("raw-model".to_owned(), Default::default())]
            .total_tokens,
        6
    );
    drop(file);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn snapshot_heavy_adapters_are_throttled_without_affecting_append_adapters() {
    assert_eq!(
        cache_refresh_interval_ms(HistoryAdapter::Antigravity),
        10 * CACHE_REFRESH_INTERVAL_MS
    );
    assert_eq!(
        cache_refresh_interval_ms(HistoryAdapter::Copilot),
        10 * CACHE_REFRESH_INTERVAL_MS
    );
    assert_eq!(
        cache_refresh_interval_ms(HistoryAdapter::Pi),
        CACHE_REFRESH_INTERVAL_MS
    );
}
