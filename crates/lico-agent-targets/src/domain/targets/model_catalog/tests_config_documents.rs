use super::*;

#[test]
fn model_catalog_reads_models_from_client_config() {
    let dir = temp_test_dir("model-catalog-config");
    let config_path = dir.join("config.toml");
    fs::write(
        &config_path,
        r#"
model = "gpt-5.5"
model_reasoning_effort = "high"

[profiles.review]
model = "gpt-5.4-mini"
"#,
    )
    .unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        Some(&config_path),
        &json!({"includeHistoryModelCatalog": false}),
    );
    let models = catalog["models"].as_array().unwrap();
    assert!(models.iter().any(|model| {
        model["name"] == "gpt-5.5"
            && model["displayName"] == "GPT-5.5"
            && model["reasoningEfforts"]
                .as_array()
                .unwrap()
                .contains(&json!("high"))
    }));
    assert!(models.iter().any(|model| {
        model["name"] == "gpt-5.4-mini" && model["displayName"] == "GPT-5.4 Mini"
    }));
    let rendered = serde_json::to_string(&catalog).unwrap();
    assert!(!rendered.contains("api_key"));
}

#[test]
fn model_catalog_reads_default_model_from_top_level_config() {
    let dir = temp_test_dir("model-catalog-default-model");
    let config_path = dir.join("config.toml");
    fs::write(
        &config_path,
        r#"
model = "gpt-5.5"

[profiles.review]
model = "gpt-5.4-mini"
"#,
    )
    .unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        Some(&config_path),
        &json!({"includeHistoryModelCatalog": false}),
    );
    // The top-level `model` key is the configured default; nested profile
    // models stay picker entries and never become the default.
    assert_eq!(catalog["defaultModel"], json!("gpt-5.5"));
}

#[test]
fn model_catalog_default_model_prefers_fixture_over_config() {
    let dir = temp_test_dir("model-catalog-default-fixture");
    let config_path = dir.join("config.toml");
    fs::write(&config_path, "model = \"gpt-5.5\"\n").unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        Some(&config_path),
        &json!({
            "includeHistoryModelCatalog": false,
            "modelCatalogFixture": {
                "codex": {
                    "defaultModel": "fixture-model",
                    "models": ["fixture-model"],
                },
            },
        }),
    );
    assert_eq!(catalog["defaultModel"], json!("fixture-model"));
}

#[test]
fn model_catalog_without_default_model_emits_empty_string() {
    let dir = temp_test_dir("model-catalog-no-default-model");
    let config_path = dir.join("config.toml");
    fs::write(&config_path, "model_reasoning_effort = \"high\"\n").unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        Some(&config_path),
        &json!({"includeHistoryModelCatalog": false}),
    );
    assert_eq!(catalog["defaultModel"], json!(""));
}

#[test]
fn model_catalog_reads_codex_structured_model_catalog() {
    let home = temp_test_dir("codex-model-catalog");
    let catalog_path = home
        .join(".codex")
        .join("model-catalogs")
        .join("available.json");
    fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
    fs::write(
        &catalog_path,
        json!({
            "models": [
                {
                    "slug": "gpt-5.4",
                    "display_name": "gpt-5.4",
                    "supported_reasoning_levels": [
                        {"effort": "medium"}
                    ]
                },
                {
                    "slug": "gpt-5.4-mini",
                    "display_name": "GPT-5.4 Mini",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "high"},
                        {"effort": "xhigh"}
                    ]
                },
                {
                    "slug": "deepseek-v4-pro",
                    "display_name": "DeepSeek V4 Pro",
                    "supported_reasoning_levels": [
                        {"effort": "high"}
                    ]
                },
                {
                    "slug": "codex-auto-review",
                    "display_name": "Codex Auto Review",
                    "visibility": "hide",
                    "supported_reasoning_levels": [
                        {"effort": "high"}
                    ]
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
        }),
    );
    let models = catalog["models"].as_array().unwrap();
    assert!(models.iter().any(|model| {
        model["name"] == "gpt-5.4"
            && model["displayName"] == "GPT-5.4"
            && model["reasoningEfforts"]
                .as_array()
                .unwrap()
                .contains(&json!("medium"))
    }));
    assert!(models.iter().any(|model| {
        model["name"] == "gpt-5.4-mini"
            && model["displayName"] == "GPT-5.4 Mini"
            && model["reasoningEfforts"]
                .as_array()
                .unwrap()
                .contains(&json!("xhigh"))
    }));
    assert!(models.iter().any(|model| {
        model["name"] == "deepseek-v4-pro"
            && model["displayName"] == "DeepSeek V4 Pro"
            && model["reasoningEfforts"]
                .as_array()
                .unwrap()
                .contains(&json!("high"))
    }));
    assert!(
        !models
            .iter()
            .any(|model| model["name"] == "codex-auto-review")
    );
}

#[test]
fn model_catalog_reads_codex_models_cache_json() {
    let home = temp_test_dir("codex-models-cache");
    let cache_path = home.join(".codex").join("models_cache.json");
    fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
    fs::write(
        &cache_path,
        json!({
            "fetched_at": "2026-08-05T13:00:00.334386Z",
            "etag": "W/\"bbfb24a13d309e497dccc03e80defa5f\"",
            "client_version": "0.146.0",
            "models": [
                {
                    "slug": "gpt-5.6-sol",
                    "display_name": "GPT-5.6-Sol",
                    "visibility": "list",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "max"}
                    ]
                },
                {
                    "slug": "gpt-5.6-terra",
                    "display_name": "GPT-5.6-Terra",
                    "visibility": "list",
                    "supported_reasoning_levels": [
                        {"effort": "medium"}
                    ]
                },
                {
                    "slug": "gpt-5.6-luna",
                    "display_name": "GPT-5.6-Luna",
                    "visibility": "list",
                    "supported_reasoning_levels": [
                        {"effort": "high"}
                    ]
                },
                {
                    "slug": "gpt-5.5",
                    "display_name": "GPT-5.5",
                    "visibility": "list",
                    "supported_reasoning_levels": [
                        {"effort": "medium"}
                    ]
                },
                {
                    "slug": "gpt-5.3-codex-spark",
                    "display_name": "GPT-5.3-Codex-Spark",
                    "visibility": "list",
                    "supported_reasoning_levels": [
                        {"effort": "low"}
                    ]
                },
                {
                    "slug": "gpt-5.6-sol-wm",
                    "display_name": "GPT-5.6-Sol-WM",
                    "visibility": "hide",
                    "supported_reasoning_levels": [
                        {"effort": "low"}
                    ]
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let custom_catalog = home
        .join(".codex")
        .join("model-catalogs")
        .join("deepseek.json");
    fs::create_dir_all(custom_catalog.parent().unwrap()).unwrap();
    fs::write(
        &custom_catalog,
        json!({
            "models": [
                {
                    "slug": "deepseek-v4-flash",
                    "display_name": "DeepSeek V4 Flash",
                    "visibility": "list",
                    "supported_reasoning_levels": [{"effort": "max"}]
                }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
        }),
    );
    let models = catalog["models"].as_array().unwrap();
    let names: Vec<&str> = models
        .iter()
        .filter_map(|model| model["name"].as_str())
        .collect();
    assert!(names.contains(&"gpt-5.6-sol"));
    assert!(names.contains(&"gpt-5.6-terra"));
    assert!(names.contains(&"gpt-5.6-luna"));
    assert!(names.contains(&"gpt-5.5"));
    assert!(names.contains(&"gpt-5.3-codex-spark"));
    assert!(names.contains(&"deepseek-v4-flash"));
    assert!(!names.contains(&"gpt-5.6-sol-wm"));
    assert!(
        !names
            .iter()
            .any(|name| name.contains('T') || name.starts_with("W/") || *name == "0.146.0"),
        "cache metadata leaked into model names: {names:?}"
    );
}
