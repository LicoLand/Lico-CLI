use super::*;

fn fixture_catalog(target: &str, models: Value) -> Value {
    let home = temp_test_dir("picker-catalog");
    model_catalog_for_target(
        &fixture(),
        target,
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
            "disableAntigravityCliModelLookup": true,
            "modelCatalogFixture": {target: {"models": models}}
        }),
    )
}

#[test]
fn codex_official_models_precede_custom_and_versions_sort_numerically() {
    let catalog = fixture_catalog(
        "codex",
        json!([
            {"name": "gateway/gpt-8", "providerId": "gateway", "provider": "Gateway"},
            {"name": "gpt-5.9"},
            {"name": "gpt-6-astra"},
            {"name": "gpt-5.10"},
            {"name": "gpt-5.6-sol"},
            {"name": "gpt-5.6-luna"},
            {"name": "gpt-5.6-terra"},
            {"name": "gateway/gpt-7", "providerId": "gateway", "provider": "Gateway"}
        ]),
    );
    let rows = catalog["models"].as_array().unwrap();
    let names = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "gpt-6-astra",
            "gpt-5.10",
            "gpt-5.9",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gateway/gpt-8",
            "gateway/gpt-7"
        ]
    );
    assert_eq!(rows[0]["displayName"], "GPT-6 Astra");
    assert_eq!(rows[0]["provider"], "OpenAI");
}

#[test]
fn antigravity_groups_existing_models_by_their_vendor() {
    let catalog = fixture_catalog(
        "antigravity",
        json!([
            "gpt-oss-120b",
            "claude-opus-4-8",
            "gemini-3.6-flash",
            "gemini-3.7-flash"
        ]),
    );
    let rows = catalog["models"].as_array().unwrap();
    let providers = rows
        .iter()
        .map(|row| row["provider"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(providers, ["Google", "Google", "Anthropic", "OpenAI"]);
    assert_eq!(rows[0]["name"], "gemini-3.7-flash");
    assert!(
        rows.iter()
            .all(|row| row["reasoningEfforts"].as_array().unwrap().is_empty())
    );
}

#[test]
fn scanned_efforts_keep_supported_values_in_increasing_order() {
    let catalog = fixture_catalog(
        "codex",
        json!([{"name": "custom-new-model", "reasoningEfforts": ["max", "high", "xhigh", "low", "medium"]}]),
    );
    assert_eq!(
        catalog["models"][0]["reasoningEfforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
}

#[test]
fn kimi_config_preserves_selector_and_provider_and_per_model_efforts() {
    let home = temp_test_dir("kimi-provider-models");
    let path = home.join("config.toml");
    fs::write(
        &path,
        r#"
default_model = "kimi-code/kimi-k3"
[providers.kimi-code]
type = "kimi"
[providers.gateway]
type = "openai"
name = "Gateway"
[models."gateway/gemini-3.6-flash"]
provider = "gateway"
model = "gemini-3.6-flash"
support_efforts = ["high", "low"]
[models."gateway/gemini-3.7-flash"]
provider = "gateway"
model = "gemini-3.7-flash"
support_efforts = []
[models."kimi-code/kimi-k3"]
provider = "kimi-code"
model = "kimi-k3"
support_efforts = ["max"]
"#,
    )
    .unwrap();
    let catalog = model_catalog_for_target(
        &fixture(),
        "kimi-code",
        Some(&path),
        &json!({"homeDir": display_path(home), "includeHistoryModelCatalog": false}),
    );
    let rows = catalog["models"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["name"], "kimi-code/kimi-k3");
    assert_eq!(rows[0]["provider"], "Kimi Code");
    assert_eq!(rows[0]["displayName"], "Kimi K3");
    assert_eq!(rows[1]["name"], "gateway/gemini-3.7-flash");
    assert_eq!(rows[1]["provider"], "Gateway");
    assert_eq!(rows[1]["reasoningEfforts"], json!([]));
    assert_eq!(rows[2]["reasoningEfforts"], json!(["low", "high"]));
    assert_eq!(catalog["defaultModel"], "kimi-code/kimi-k3");
}
