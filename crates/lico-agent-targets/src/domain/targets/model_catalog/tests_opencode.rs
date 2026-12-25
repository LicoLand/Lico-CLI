use super::super::opencode::{
    collect_opencode_models_from_cli_output, collect_opencode_provider_catalog,
    retain_opencode_provider_scoped_models,
};
use super::*;

#[test]
fn opencode_provider_config_surfaces_qualified_models() {
    let home = temp_test_dir("opencode-provider-catalog");
    let config_path = home.join(".config").join("opencode").join("opencode.jsonc");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    fs::write(
        &config_path,
        json!({
            "provider": {
                "anthropic": {
                    "name": "Anthropic",
                    "models": {
                        "claude-sonnet-4-5": { "name": "Claude Sonnet 4.5" },
                        "claude-opus-4-6": { "name": "Claude Opus 4.6" }
                    }
                },
                "openai": {
                    "models": ["gpt-5.4"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "opencode",
        Some(&config_path),
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
        }),
    );
    let names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(names.contains(&"anthropic/claude-sonnet-4-5"));
    assert!(names.contains(&"anthropic/claude-opus-4-6"));
    assert!(names.contains(&"openai/gpt-5.4"));
    assert!(names.iter().all(|name| name.contains('/')));
    assert!(!names.contains(&"Claude Sonnet 4.5"));
    let anthropic = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == "anthropic/claude-sonnet-4-5")
        .unwrap();
    assert_eq!(anthropic["providerId"], json!("anthropic"));
    assert_eq!(anthropic["provider"], json!("Anthropic"));
}

#[test]
fn opencode_cli_output_reads_provider_scoped_lines() {
    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    let added = collect_opencode_models_from_cli_output(
        "anthropic/claude-sonnet-4-5\nopenai/gpt-5.4 - GPT-5.4\n",
        "opencode-cli:models",
        &mut entries,
    );
    assert_eq!(added, 2);
    assert!(
        entries
            .values()
            .any(|entry| entry.name == "anthropic/claude-sonnet-4-5"
                && entry.provider_id.as_deref() == Some("anthropic"))
    );
    assert!(
        entries.values().any(|entry| entry.name == "openai/gpt-5.4"
            && entry.provider_id.as_deref() == Some("openai"))
    );
}

#[test]
fn opencode_json_providers_are_not_an_empty_catalog() {
    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    collect_opencode_provider_catalog(
        &json!({
            "providers": [
                {
                    "id": "anthropic",
                    "models": { "claude-haiku-4-5": { "name": "Haiku 4.5" } }
                }
            ]
        }),
        "opencode-config",
        &mut entries,
    );
    assert!(
        entries
            .values()
            .any(|entry| entry.name == "anthropic/claude-haiku-4-5")
    );
}

#[test]
fn opencode_cli_json_array_reads_provider_scoped_models() {
    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    let added = collect_opencode_models_from_cli_output(
        r#"["anthropic/claude-sonnet-4-5","openai/gpt-5.4"]"#,
        "opencode-cli:models",
        &mut entries,
    );
    assert_eq!(added, 2);
    assert!(
        entries
            .values()
            .any(|entry| entry.name == "anthropic/claude-sonnet-4-5")
    );
    assert!(entries.values().any(|entry| entry.name == "openai/gpt-5.4"));
}

#[test]
fn opencode_provider_without_nested_models_accepts_cli_selectors() {
    let mut entries = BTreeMap::new();
    collect_opencode_provider_catalog(
        &json!({
            "provider": {
                "anthropic": { "npm": "@ai-sdk/anthropic" },
                "openai": { "npm": "@ai-sdk/openai" }
            }
        }),
        "opencode-config",
        &mut entries,
    );
    assert!(entries.is_empty());
    let source = "opencode-cli:models";
    assert_eq!(
        collect_opencode_models_from_cli_output(
            "anthropic/claude-sonnet-4-5\nopenai/gpt-5.4\n",
            source,
            &mut entries,
        ),
        2
    );
    retain_opencode_provider_scoped_models(&mut entries);
    let names = entries
        .values()
        .map(|entry| entry.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        names,
        BTreeSet::from(["anthropic/claude-sonnet-4-5", "openai/gpt-5.4"])
    );
    assert!(entries.values().all(|entry| entry.sources.contains(source)));
}

#[cfg(unix)]
#[test]
fn opencode_failed_lookup_preserves_configured_models() {
    let home = temp_test_dir("opencode-provider-fallback");
    let config_path = home.join("opencode.json");
    fs::write(
        &config_path,
        r#"{"provider":{"openai":{"models":["gpt-5.4"]}}}"#,
    )
    .unwrap();
    let catalog = model_catalog_for_target(
        &fixture(),
        "opencode",
        Some(&config_path),
        &json!({
            "homeDir": home,
            "includeHistoryModelCatalog": false,
            "enableAgentCliModelLookup": true,
            "opencodeCliPath": "/usr/bin/false",
        }),
    );
    assert!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["name"] == "openai/gpt-5.4")
    );
    assert!(
        !catalog["sources"]
            .as_array()
            .unwrap()
            .contains(&json!("opencode-cli:models"))
    );
    assert!(
        catalog["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["source"] == "opencode-cli:models"
                && diagnostic["status"] == "command-exited")
    );
    fs::remove_dir_all(home).unwrap();
}
