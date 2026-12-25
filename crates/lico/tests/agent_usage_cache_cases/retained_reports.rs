use super::support::*;

#[test]
fn workspace_report_prefers_full_scan_before_limit_without_hiding_scoped_diagnostics() {
    let root = temp_dir("workspace-before-diagnostic");
    let store = ClientStateStore::new(root.clone()).unwrap();
    let report = |day: u8, agents: &[&str]| {
        json!({
            "schemaVersion": 7, "mode": "local-token-usage",
            "tokenSourceMode": "native-metadata-first-incremental",
            "generatedAt": format!("2026-07-{day:02}T12:00:00Z"),
            "summary": {"agentCount":agents.len()},
            "agents":agents.iter().map(|id| json!({"agentId":id,"history":{}})).collect::<Vec<_>>()
        })
    };
    let mut items = vec![report(1, &["codex", "opencode"])];
    items.extend((2..=20).map(|day| report(day, &["codex"])));
    store
        .write_collection("agent-usage-reports", json!({"items":items}))
        .unwrap();
    let mut params = json!({"stateRoot":root,"limit":"1"});
    let workspace = agent_usage::report(&params).unwrap();
    assert_eq!(workspace["reports"].as_array().unwrap().len(), 1);
    assert_eq!(workspace["reports"][0]["summary"]["agentCount"], 2);
    for key in ["agent", "target"] {
        params[key] = json!("codex");
        let scoped = agent_usage::report(&params).unwrap();
        assert_eq!(scoped["reports"][0]["generatedAt"], "2026-07-20T12:00:00Z");
        params.as_object_mut().unwrap().remove(key);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn retained_model_projection_folds_variants_without_rewriting_observations() {
    let root = temp_dir("retained-model-projection");
    let store = ClientStateStore::new(root.clone()).unwrap();
    fs::create_dir_all(root.join("model-registry")).unwrap();
    fs::write(
        root.join("model-registry/catalog.json"),
        json!({
            "source":"fixture","fetchedAt":"0","skippedEntries":0,
            "catalog":{"models":{
                "openai/gpt-6-astra":{"name":"GPT-6 Astra"},
                "openai/gpt-6-astra-fast":{"name":"GPT-6 Astra Fast"}
            },"providers":{}}
        })
        .to_string(),
    )
    .unwrap();
    let raw = json!([
        {"model":"gpt-6-astra-fast","effort":"extra_high","promptTokens":9,"completionTokens":2,"cachedInputTokens":4,"totalTokens":11,"requestCount":1},
        {"model":"gpt-6-astra","totalTokens":3,"requestCount":1,"extra":"preserve"}
    ]);
    let factory = json!([{"model":json!({"id":"custom:chatgpt/gpt-6-astra","providerID":"relay"}).to_string(),"effort":"off","totalTokens":5,"requestCount":1}]);
    let item = json!({
        "schemaVersion":7,"mode":"local-token-usage","tokenSourceMode":"native-metadata-first-incremental",
        "generatedAt":"2026-07-06T12:00:00Z","modelRegistryRevision":"old","summary":{"agentCount":2},
        "agents":[
            {"agentId":"codex","history":{"modelTokenUsage":{},"dailyUsage":[{"date":"2026-07-05","rawModelUsage":raw}]}},
            {"agentId":"factory","history":{"dailyUsage":[{"date":"2026-07-05","rawModelUsage":factory}]}}
        ]
    });
    store
        .write_collection("agent-usage-reports", json!({"items":[item]}))
        .unwrap();
    let params = json!({"stateRoot":root});
    let first = agent_usage::report(&params).unwrap();
    let report = &first["reports"][0];
    assert!(!first["modelRegistryRevision"].as_str().unwrap().is_empty());
    assert_eq!(
        report["modelRegistryRevision"],
        first["modelRegistryRevision"]
    );
    let history = &report["agents"][0]["history"];
    let day = &history["dailyUsage"][0];
    assert_eq!(day["rawModelUsage"], raw);
    let primary = &day["modelTokenUsage"]["openai/gpt-6-astra"];
    assert_eq!(primary["totalTokens"], 14);
    assert_eq!(primary["variants"]["xhigh+fast"]["cachedInputTokens"], 4);
    assert_eq!(history["modelTokenUsage"], day["modelTokenUsage"]);
    assert_eq!(
        report["agents"][1]["history"]["dailyUsage"][0]["modelTokenUsage"]["openai/gpt-6-astra"]["variants"]
            ["off"]["totalTokens"],
        5
    );
    let scoped = agent_usage::report(&json!({"stateRoot":root,"agent":"codex"})).unwrap();
    assert_eq!(scoped["reports"][0], *report);
    let saved = store.read_collection("agent-usage-reports").unwrap();
    for (index, expected) in [raw, factory].iter().enumerate() {
        assert_eq!(
            &saved["items"][0]["agents"][index]["history"]["dailyUsage"][0]["rawModelUsage"],
            expected
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_state_roots_isolate_model_registry_for_fresh_and_retained_usage() {
    let fixture = temp_dir("usage-registry-state-scope");
    let history = fixture.join("history");
    let first = fixture.join("first");
    let second = fixture.join("second");
    fs::create_dir_all(&history).unwrap();
    fs::write(history.join("rollout.jsonl"), [
        json!({"timestamp":"2026-07-10T10:00:00Z","type":"session_meta","payload":{"id":"synthetic-registry-session"}}).to_string(),
        json!({"timestamp":"2026-07-10T10:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"synthetic-turn"}}).to_string(),
        json!({"timestamp":"2026-07-10T10:00:00Z","type":"turn_context","payload":{"turn_id":"synthetic-turn","model":"scoped-selector","effort":"high"}}).to_string(),
        token_event("2026-07-10T10:00:01Z", (6, 2, 4), (6, 2, 4)),
    ].join("\n") + "\n").unwrap();
    let write_catalog = |root: &Path, id: &str| {
        fs::create_dir_all(root.join("model-registry")).unwrap();
        fs::write(
            root.join("model-registry/catalog.json"),
            json!({
                "source":"synthetic-public-catalog",
                "fetchedAt":"0",
                "skippedEntries":0,
                "catalog": {
                    "models": {id: {"name":"scoped-selector"}},
                    "providers": {}
                }
            })
            .to_string(),
        )
        .unwrap();
    };
    write_catalog(&first, "example/model-1");
    let portable = first.join("client-state");
    let portable_scan = agent_usage::scan(&scan_params(&history, &portable)).unwrap();
    assert!(
        !portable_scan["modelRegistryRevision"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        portable_scan["agents"][0]["history"]["dailyUsage"][0]["modelTokenUsage"]["example/model-1"]
            ["totalTokens"],
        10
    );
    let retained = agent_usage::report(&json!({"stateRoot":portable})).unwrap();
    assert_eq!(
        retained["modelRegistryRevision"],
        portable_scan["modelRegistryRevision"]
    );
    assert_eq!(
        retained["reports"][0]["agents"][0]["history"]["dailyUsage"][0]["modelTokenUsage"]["example/model-1"]
            ["totalTokens"],
        10
    );
    write_catalog(&portable, "example/override");
    let override_scan = agent_usage::scan(&scan_params(&history, &portable)).unwrap();
    assert_eq!(
        override_scan["agents"][0]["history"]["dailyUsage"][0]["modelTokenUsage"]["example/override"]
            ["totalTokens"],
        10
    );
    let first_report = agent_usage::scan(&scan_params(&history, &first)).unwrap();
    assert_eq!(
        first_report["agents"][0]["history"]["dailyUsage"][0]["modelTokenUsage"]["example/model-1"]
            ["totalTokens"],
        10
    );

    let second_report = agent_usage::scan(&scan_params(&history, &second)).unwrap();
    assert_eq!(second_report["modelRegistryRevision"], "");
    assert_eq!(
        second_report["agents"][0]["history"]["dailyUsage"][0]["modelTokenUsage"]["scoped-selector"]
            ["totalTokens"],
        10
    );

    write_catalog(&second, "example/model-2");
    for (root, id) in [(&second, "example/model-2"), (&first, "example/model-1")] {
        let retained = agent_usage::report(&json!({"stateRoot":root.to_string_lossy()})).unwrap();
        assert!(
            !retained["modelRegistryRevision"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            retained["reports"][0]["agents"][0]["history"]["dailyUsage"][0]["modelTokenUsage"][id]
                ["totalTokens"],
            10
        );
    }
    fs::remove_dir_all(fixture).unwrap();
}

#[test]
fn retained_reports_keep_only_current_contract_and_sort_by_timestamp() {
    let state_root = temp_dir("usage-report-current-contract-state");
    let store = ClientStateStore::new(state_root.clone()).unwrap();
    store
        .write_collection(
            "agent-usage-reports",
            json!({
                "items": [
                    {
                        "schemaVersion": 7,
                        "mode": "local-token-usage",
                        "tokenSourceMode": String::from("native-metadata-first-incremental"),
                        "generatedAt": "2026-07-10T12:00:00Z",
                        "summary": {"totalTokens": 12},
                        "agents": []
                    },
                    {
                        "schemaVersion": 7,
                        "mode": "invalid-mode",
                        "tokenSourceMode": String::from("native-metadata-first-incremental"),
                        "generatedAt": "2026-07-11T12:00:00Z",
                        "summary": {"totalTokens": 999},
                        "agents": []
                    },
                    {
                        "schemaVersion": 7,
                        "mode": "local-token-usage",
                        "tokenSourceMode": String::from("native-metadata-first-incremental"),
                        "generatedAt": "2026-07-09T12:00:00Z",
                        "summary": {"totalTokens": 9},
                        "agents": []
                    }
                ]
            }),
        )
        .unwrap();

    let listed = agent_usage::report(&json!({
        "stateRoot": state_root.to_string_lossy(),
        "limit": 10
    }))
    .unwrap();
    let reports = listed["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0]["summary"]["totalTokens"], 12);
    assert_eq!(reports[1]["summary"]["totalTokens"], 9);

    let retained = store.read_collection("agent-usage-reports").unwrap();
    let items = retained["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item["schemaVersion"] == 7));
    assert!(items.iter().all(|item| item["mode"] == "local-token-usage"));
    assert!(
        items
            .iter()
            .all(|item| { item["tokenSourceMode"] == "native-metadata-first-incremental" })
    );
    assert_eq!(items[0]["summary"]["totalTokens"], 9);
    assert_eq!(items[1]["summary"]["totalTokens"], 12);
    assert!(!retained.to_string().contains("invalid-mode"));
}
