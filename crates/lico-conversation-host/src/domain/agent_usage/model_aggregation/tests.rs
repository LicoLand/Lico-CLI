use super::*;

fn fixture() -> RegistrySnapshot {
    RegistrySnapshot::from_catalog(json!({
        "models":{
            "openai/gpt-6-astra":{"name":"GPT-6 Astra"},
            "openai/gpt-6-astra-fast":{"name":"Astra Express"},
            "lab/series-2.1":{"name":"Series 2.1"},
            "lab/series-2.1-1m":{"name":"Long Series"},
            "lab/series-2.1-256k":{"name":"Wide Series"},
            "lab/other-fast":{"name":"Unpaired Speed"},
            "lab/example":{"name":"Example"},
            "alt/example":{"name":"Example"},
            "openai/example":{"name":"Example"},
            "deepseek/deepseek-v4":{"name":"DeepSeek V4"},
            "deepseek/deepseek-v4.1-flash":{"name":"DeepSeek V4.1 Flash"}
        },"providers":{"test-provider":{"name":"Test Provider"}}
    }))
    .unwrap()
}

#[test]
fn curated_scoped_identities_are_available_without_a_registry() {
    let registry = RegistrySnapshot::empty();
    for (agent, raw, expected, label, variant) in [
        (
            "factory",
            "custom:chatgpt/gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "GPT-6.3 Astra",
            "",
        ),
        (
            "factory",
            "custom:google/gemini-4-carbon",
            "google/gemini-4-carbon",
            "Gemini 4 Carbon",
            "",
        ),
        ("devin", "swe-2-high", "cognition/swe-2", "SWE-2", "high"),
        (
            "devin",
            "swe-2-1-medium-fast",
            "cognition/swe-2.1",
            "SWE-2.1",
            "medium+fast",
        ),
        (
            "devin",
            "swe-2.1-max-lightning",
            "cognition/swe-2.1",
            "SWE-2.1",
            "max+lightning",
        ),
        (
            "devin",
            "swe-2-flash-low",
            "cognition/swe-2-flash",
            "SWE-2 Flash",
            "low",
        ),
        (
            "devin",
            "swe-1-6-minimal",
            "cognition/swe-1.6",
            "SWE-1.6",
            "minimal",
        ),
        ("devin", "swe-1.5", "cognition/swe-1.5", "SWE-1.5", ""),
        (
            "devin",
            "fusion-gpt-6-3-astra-high-sidekick-swe-2-flash-high",
            "openai/gpt-6.3-astra",
            "GPT-6.3 Astra",
            "high+fusion:swe-2-flash-high",
        ),
        (
            "devin",
            "claude-fable-5-2-xhigh",
            "anthropic/claude-fable-5-2",
            "Claude Fable 5.2",
            "xhigh",
        ),
        (
            "antigravity",
            "gemini-4-neon-xhigh",
            "google/gemini-4-neon",
            "Gemini 4 Neon",
            "xhigh",
        ),
        (
            "antigravity",
            "gemini-4-hydrogen-tiered-low",
            "google/gemini-4-hydrogen-tiered",
            "Gemini 4 Hydrogen Tiered",
            "low",
        ),
        (
            "antigravity",
            "gemini-3.5-flash-lite",
            "google/gemini-3.5-flash-lite",
            "Gemini 3.5 Flash Lite",
            "",
        ),
        (
            "antigravity",
            "claude-sonnet-5-5-high",
            "anthropic/claude-sonnet-5-5",
            "Claude Sonnet 5.5",
            "high",
        ),
        (
            "kimi-code",
            "kimi-code/k3-256k",
            "moonshotai/kimi-k3",
            "Kimi K3",
            "256k",
        ),
        ("kimi-code", "k3", "moonshotai/kimi-k3", "Kimi K3", ""),
        ("kimi-code", "kimi:k3", "moonshotai/kimi-k3", "Kimi K3", ""),
        (
            "kimi-code",
            "kimi-k3.1-pro-highspeed",
            "moonshotai/kimi-k3.1-pro",
            "Kimi K3.1 Pro",
            "highspeed",
        ),
        (
            "claude-code",
            "claude-opus-5.5[1m]",
            "anthropic/claude-opus-5-5",
            "Claude Opus 5.5",
            "1m",
        ),
    ] {
        let (model, key) = resolve(&registry, agent, raw, UsageVariant::default());
        assert!(model.canonical, "{agent}: {raw}");
        assert_eq!(
            (model.id.as_str(), model.name.as_str(), key.as_str()),
            (expected, label, variant),
            "{raw}"
        );
    }
}

#[test]
fn registry_folds_only_proven_speed_or_window_tiers() {
    let registry = fixture();
    for (selector, id, variant) in [
        ("Astra Express", "openai/gpt-6-astra", "fast"),
        ("Astra Express[1m]", "openai/gpt-6-astra", "fast+1m"),
        ("Long Series", "lab/series-2.1", "1m"),
        ("Wide Series", "lab/series-2.1", "256k"),
        ("other-fast", "lab/other-fast", ""),
        ("deepseek-v4", "deepseek/deepseek-v4", ""),
        ("deepseek-v4.1-flash", "deepseek/deepseek-v4.1-flash", ""),
    ] {
        let (model, key) = resolve(&registry, "codex", selector, UsageVariant::default());
        assert_eq!(
            (model.id.as_str(), key.as_str()),
            (id, variant),
            "{selector}"
        );
    }
    for agent in [
        "codex",
        "claude-code",
        "copilot",
        "opencode",
        "pi",
        "kilo-code",
        "cursor",
        "command-code",
        "deepseek-harness",
    ] {
        let (model, key) = resolve(
            &registry,
            agent,
            "series-2.1-256k-fast",
            UsageVariant::from_metadata(&json!({"effort":"extra-high"})),
        );
        assert_eq!(model.id, "lab/series-2.1");
        assert_eq!(key, "xhigh+fast+256k");
    }
    for field in ["id", "modelID", "modelId", "model_id", "model", "name"] {
        let raw =
            json!({field:"custom:chatgpt/example","providerID":"relay","effort":"off"}).to_string();
        let (model, key) = resolve(&registry, "factory", &raw, UsageVariant::default());
        assert_eq!(model.id, "openai/example");
        assert_eq!(key, "off");
    }
}

#[test]
fn no_suffix_inference_on_unknown_agents_or_models() {
    let registry = fixture();
    for (agent, selector) in [
        ("third-party", "series-2.1-high"),
        ("third-party", "series-2.1[1m]"),
        ("third-party", "series-2.1-fast"),
        ("third-party", "swe-2-1-high"),
        ("catalog", "series-2.1-fast"),
        ("codex", "codex-auto-review"),
        ("codex", "gpt-6-astra-high"),
        ("opencode", "space-bunny-free"),
        ("pi", "gemma4:e4b"),
        ("claude-code", "<synthetic>"),
        ("devin", "compactor"),
        ("devin", "summarizer"),
        ("devin", "compactor-high"),
        ("devin", "fusion-mystery-high-sidekick-swe-2-low"),
        ("antigravity", "unknown-family-high"),
        ("factory", "research-fast"),
        ("codex", "series-2.1-mini"),
        ("codex", "series-2.1-pro"),
        ("codex", "series-2.1-nano"),
        ("codex", "series-2.1-healthcare"),
        ("codex", "series-2.1-2026-01-01"),
    ] {
        let (model, key) = resolve(&registry, agent, selector, UsageVariant::default());
        assert!(!model.canonical, "{agent} {selector}");
        assert_eq!(
            model.id,
            if agent == "devin" {
                format!("devin/{selector}")
            } else {
                selector.to_string()
            }
        );
        assert!(key.is_empty());
    }
    for route in [
        "auto",
        "default",
        "unknown",
        "unspecified",
        "Others",
        "current-model",
        "test-provider",
        "OpenAI",
        "relay/default",
    ] {
        let (model, _) = resolve(&registry, "codex", route, UsageVariant::default());
        assert_eq!(model.id, "Others");
        assert_eq!(model.name, "Others");
        assert!(!model.canonical);
    }
}

#[test]
fn daily_and_history_rollups_partition_all_counters_and_preserve_raw() {
    let rows = json!([
        {"model":"swe-2.1-low-fast","effort":"extra_high","promptTokens":10,"cachedInputTokens":6,"completionTokens":3,"totalTokens":13,"requestCount":1},
        {"model":"swe-2-1-fast","effort":"xhigh","promptTokens":2,"cachedInputTokens":1,"completionTokens":1,"totalTokens":3,"requestCount":1},
        {"model":"swe-2.1","promptTokens":5,"completionTokens":2,"totalTokens":7,"requestCount":1},
        {"model":"swe-2.1","effort":"persistent","requestCount":1,"tokenUnavailableRequests":1}
    ]);
    let mut report = json!({"agents":[{"agentId":"devin","history":{"modelTokenUsage":{},"dailyUsage":[
        {"rawModelUsage":rows,"modelTokenUsage":{"stale":{}}},
        {"rawModelUsage":[],"modelTokenUsage":{"legacy":{"totalTokens":4,"requestCount":1}}},
        {"modelTokenUsage":{"legacy":{"totalTokens":6,"variants":{"high":{"totalTokens":3}}}}}
    ]}}]});
    let registry = fixture();
    project_report(&registry, &mut report);
    let history = &report["agents"][0]["history"];
    let day = &history["dailyUsage"][0];
    assert_eq!(day["rawModelUsage"], rows);
    assert_eq!(day["modelUsage"], json!({"cognition/swe-2.1":23}));
    let model = &day["modelTokenUsage"]["cognition/swe-2.1"];
    assert_eq!(model["variants"]["xhigh+fast"]["totalTokens"], 16);
    assert_eq!(
        model["variants"]["persistent"]["tokenUnavailableRequests"],
        1
    );
    assert_eq!(model["unattributedVariantUsage"]["totalTokens"], 7);
    assert_eq!(history["modelTokenUsage"]["legacy"]["totalTokens"], 10);
    assert_eq!(
        history["modelTokenUsage"]["legacy"]["unattributedVariantUsage"]["totalTokens"],
        7
    );
    for (counter, expected) in [
        ("promptTokens", 17),
        ("cachedInputTokens", 7),
        ("completionTokens", 6),
        ("totalTokens", 23),
        ("requestCount", 4),
        ("tokenUnavailableRequests", 1),
    ] {
        let sum = model["variants"]
            .as_object()
            .unwrap()
            .values()
            .map(|v| v[counter].as_u64().unwrap())
            .sum::<u64>()
            + model["unattributedVariantUsage"][counter].as_u64().unwrap();
        assert_eq!(sum, expected);
        assert_eq!(model[counter], expected);
        assert_eq!(
            history["modelTokenUsage"]["cognition/swe-2.1"][counter],
            expected
        );
    }
    let first = report.clone();
    project_report(&registry, &mut report);
    assert_eq!(first, report);
}
