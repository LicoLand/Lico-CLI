use super::*;

#[test]
fn refresh_preserves_retired_records_without_projecting_them() {
    let root = temp_root("retained-unknown");
    let params = json!({"stateRoot": root, "now": SYNTHETIC_NOW, "forceRefresh": true});
    let legacy = json!({
        "provider": "cursor",
        "schemaVersion": super::super::contract::SNAPSHOT_SCHEMA_VERSION,
        "snapshot": {"provider": "cursor"},
        "extra": "retained"
    });
    let store = client_state_store(&params).unwrap();
    let mut collection = store.read_collection(SNAPSHOT_COLLECTION).unwrap();
    collection["items"] = json!([legacy]);
    store
        .write_collection(SNAPSHOT_COLLECTION, collection)
        .unwrap();
    let sources = registry(vec![(
        QuotaProvider::Codex,
        synthetic_snapshot(QuotaProvider::Codex, None),
    )]);
    for _ in 0..2 {
        let result =
            command::snapshot_with_sources(&params, &sources, &RefreshGate::new()).unwrap();
        let snapshots = result["snapshots"].as_array().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0]["provider"], "codex");
        let persisted = client_state_store(&params)
            .unwrap()
            .read_collection(SNAPSHOT_COLLECTION)
            .unwrap();
        assert!(persisted["items"].as_array().unwrap().contains(&legacy));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_refresh_failure_retains_stale_snapshot_with_backoff() {
    let root = temp_root("stale-retention");
    let live_sources = registry(vec![(
        QuotaProvider::Codex,
        synthetic_snapshot(QuotaProvider::Codex, Some("2033-05-18T03:33:20Z")),
    )]);
    command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": "2026-08-28T21:00:00Z",
            "forceRefresh": true
        }),
        &live_sources,
        &RefreshGate::new(),
    )
    .unwrap();

    // Two hours later the fetch fails: backoff engages and the retained
    // snapshot is marked stale with its capture age still visible.
    let failing: command::SourceRegistry = [(
        QuotaProvider::Codex,
        Box::new(FixtureSource { snapshot: None }) as Box<dyn QuotaSource>,
    )]
    .into_iter()
    .collect();
    let result = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": "2026-08-28T23:30:00Z",
            "forceRefresh": true,
            "clientActive": false
        }),
        &failing,
        &RefreshGate::new(),
    )
    .unwrap();
    let snapshot = &result["snapshots"][0];
    assert_eq!(snapshot["status"], "stale");
    assert_eq!(snapshot["capturedAt"], "2026-08-28T21:00:00Z");

    let store = client_state_store(&json!({"stateRoot": root.to_string_lossy()})).unwrap();
    let retained = load_retained(&store).unwrap();
    let state = retained.get(&QuotaProvider::Codex).unwrap();
    assert_eq!(state.consecutive_failures, 1);
    let next_due = OffsetDateTime::parse(
        state.next_due_at.as_deref().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let attempted = OffsetDateTime::parse(
        state.last_attempt_at.as_deref().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!((next_due - attempted).whole_seconds(), 120);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_refresh_backfills_missing_reset_from_cache() {
    let root = temp_root("reset-backfill");
    let with_reset = registry(vec![(
        QuotaProvider::KimiCode,
        synthetic_snapshot(QuotaProvider::KimiCode, Some("2033-06-01T00:00:00Z")),
    )]);
    command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": SYNTHETIC_NOW,
            "forceRefresh": true
        }),
        &with_reset,
        &RefreshGate::new(),
    )
    .unwrap();

    // The next fetch omits the reset timestamp; the cached value backfills.
    let without_reset = registry(vec![(
        QuotaProvider::KimiCode,
        synthetic_snapshot(QuotaProvider::KimiCode, None),
    )]);
    let result = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": SYNTHETIC_NOW,
            "forceRefresh": true
        }),
        &without_reset,
        &RefreshGate::new(),
    )
    .unwrap();
    assert_eq!(
        result["snapshots"][0]["windows"][0]["resetsAt"],
        "2033-06-01T00:00:00Z"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_coalescing_guard_serves_retained_while_refresh_runs() {
    let root = temp_root("coalescing");
    let live_sources = registry(vec![(
        QuotaProvider::Antigravity,
        synthetic_snapshot(QuotaProvider::Antigravity, Some("2033-05-19T03:33:20Z")),
    )]);
    command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": SYNTHETIC_NOW,
            "forceRefresh": true
        }),
        &live_sources,
        &RefreshGate::new(),
    )
    .unwrap();

    let gate = RefreshGate::new();
    let permit = gate
        .try_acquire()
        .expect("test holds the in-flight refresh");
    let must_not_fetch: command::SourceRegistry = [(
        QuotaProvider::Antigravity,
        Box::new(FixtureSource { snapshot: None }) as Box<dyn QuotaSource>,
    )]
    .into_iter()
    .collect();
    let result = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": SYNTHETIC_NOW,
            "forceRefresh": true
        }),
        &must_not_fetch,
        &gate,
    )
    .unwrap();
    drop(permit);

    // The coalesced tick served the retained live snapshot without fetching.
    assert_eq!(result["snapshots"][0]["status"], "live");
    assert_eq!(result["snapshots"][0]["windows"][0]["usedPercent"], 42.5);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_backoff_skips_refetch_until_due_without_a_snapshot() {
    use std::sync::atomic::AtomicUsize;

    struct CountingSource {
        calls: std::sync::Arc<AtomicUsize>,
    }

    impl QuotaSource for CountingSource {
        fn fetch(&self, _now: OffsetDateTime) -> Result<ProviderQuotaSnapshot, QuotaFetchError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(QuotaFetchError::new("fixture_fetch_failed"))
        }
    }

    let root = temp_root("backoff-no-snapshot");
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let failing: command::SourceRegistry = [(
        QuotaProvider::Codex,
        Box::new(CountingSource {
            calls: std::sync::Arc::clone(&calls),
        }) as Box<dyn QuotaSource>,
    )]
    .into_iter()
    .collect();
    let gate = RefreshGate::new();

    // First tick fetches, fails, and records the consecutive-failure backoff;
    // the projection carries an explicit unavailable entry, never fake quota.
    let first = command::snapshot_with_sources(
        &json!({"stateRoot": root.to_string_lossy(), "now": SYNTHETIC_NOW}),
        &failing,
        &gate,
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(first["snapshots"][0]["status"], "unavailable");
    assert_eq!(
        first["snapshots"][0]["windows"].as_array().unwrap().len(),
        0
    );

    // One minute later the provider sits inside its 120-second backoff: the
    // tick serves the retained unavailable projection without refetching.
    let second = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": "2026-08-29T00:01:00Z"
        }),
        &failing,
        &gate,
    )
    .unwrap();
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "backoff bounds fetch attempts before a first success lands"
    );
    assert_eq!(second["snapshots"][0]["status"], "unavailable");

    // Past the backoff window the provider is due again and refetches.
    let _ = command::snapshot_with_sources(
        &json!({
            "stateRoot": root.to_string_lossy(),
            "now": "2026-08-29T00:03:00Z"
        }),
        &failing,
        &gate,
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_redaction_strips_credential_shaped_material() {
    let mut value = json!({
        "agentId": "codex",
        "nested": {"accessToken": String::from("fixture-secret"), "ok": 1},
        "note": "Authorization: Bearer fixture-secret",
        "csrfToken": String::from("fixture-secret")
    });
    assert!(redaction::contains_credential_material(&value));
    redaction::redact_outgoing(&mut value);
    assert!(!redaction::contains_credential_material(&value));
    let serialized = value.to_string();
    assert!(!serialized.contains("fixture-secret"));
    assert_eq!(value["nested"]["ok"], 1);
}

#[test]
fn provider_quota_emitted_artifacts_carry_no_credential_material() {
    let root = temp_root("privacy-boundary");
    let sources = registry(vec![(
        QuotaProvider::Codex,
        synthetic_snapshot(QuotaProvider::Codex, Some("2033-05-18T03:33:20Z")),
    )]);
    let params = json!({
        "stateRoot": root.to_string_lossy(),
        "now": SYNTHETIC_NOW,
        "forceRefresh": true
    });
    let result = command::snapshot_with_sources(&params, &sources, &RefreshGate::new()).unwrap();
    assert!(!redaction::contains_credential_material(&result));

    // The retained collection on disk carries only quota metrics and labels.
    let store = client_state_store(&params).unwrap();
    let retained = store.read_collection(SNAPSHOT_COLLECTION).unwrap();
    let serialized = serde_json::to_string(&retained).unwrap();
    for needle in [
        "codex-access-synthetic",
        "access_token",
        "refresh_token",
        "Bearer",
    ] {
        assert!(
            !serialized.contains(needle),
            "retained state must not carry credential material: {needle}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn provider_quota_capability_flags_match_supported_providers() {
    let capabilities = quota_capabilities();
    assert_eq!(capabilities.len(), 3);
    for entry in &capabilities {
        assert!(QuotaProvider::parse(&entry.provider).is_some());
        assert_eq!(entry.agent_id, entry.provider);
    }
}

#[test]
fn provider_quota_module_header_credits_codexbar_without_vendored_code() {
    let facade = include_str!("../provider_quota.rs");
    assert!(facade.contains("CodexBar"));
    assert!(facade.contains("MIT"));
    assert!(facade.contains("Peter Steinberger"));

    // No vendored CodexBar code exists in the crate: nothing carries the
    // MIT license body that a copied CodexBar source file would include.
    let license_body_marker = ["Permission is hereby granted", ", free of charge"].concat();
    let crate_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![crate_src];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !text.contains(&license_body_marker),
                    "vendored license text found in {}",
                    path.display()
                );
            }
        }
    }
}
