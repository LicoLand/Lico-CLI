use super::super::deepseek::SOURCE;
use super::*;

#[test]
fn disabled_lookup_does_not_publish_an_installed_catalogue() {
    let catalog = model_catalog_for_target(
        &fixture(),
        "deepseek-harness",
        None,
        &json!({ "enableAgentCliModelLookup": false }),
    );
    assert!(catalog["models"].as_array().unwrap().is_empty());
    assert!(
        catalog["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["source"] == SOURCE && item["status"] == "disabled" })
    );
}

#[test]
fn unconfigured_home_returns_empty_catalog_without_hardcoded_fallback() {
    let temp_home = std::env::temp_dir().join(format!(
        "licoup-dsh-empty-home-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&temp_home).unwrap();
    let catalog = model_catalog_for_target(
        &fixture(),
        "deepseek-harness",
        None,
        &json!({
            "enableAgentCliModelLookup": true,
            "deepseekHarnessCliPath": "not-a-real-harness",
            "homeDir": temp_home,
        }),
    );
    let _ = std::fs::remove_dir_all(&temp_home);
    assert!(
        catalog["models"].as_array().unwrap().is_empty(),
        "an unconfigured home without a live dsh binary must not emit hardcoded fallback models: {catalog}"
    );
    assert!(
        catalog["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["source"] == SOURCE && item["status"] == "empty" })
    );
}

#[test]
fn configured_dsh_profile_patch_publishes_declared_provider_models() {
    let temp_home = std::env::temp_dir().join(format!(
        "licoup-dsh-configured-home-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let profile_dir = temp_home.join(".dsh").join("profiles").join("sdk");
    std::fs::create_dir_all(&profile_dir).unwrap();
    std::fs::write(
        profile_dir.join("cordis.patch.yml"),
        "plugins:\n  llm-pi-ai:\n    providers:\n      deepseek-official:\n        baseURL: https://api.deepseek.com\n        models:\n          - id: deepseek-chat\n          - id: deepseek-reasoner\n",
    )
    .unwrap();

    let catalog = model_catalog_for_target(
        &fixture(),
        "deepseek-harness",
        None,
        &json!({
            "enableAgentCliModelLookup": true,
            "deepseekHarnessCliPath": "not-a-real-harness",
            "homeDir": temp_home,
        }),
    );
    let _ = std::fs::remove_dir_all(&temp_home);
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 2, "{catalog}");
    assert!(
        models
            .iter()
            .any(|m| { m["name"] == "deepseek-chat" && m["providerId"] == "deepseek-official" })
    );
    assert!(
        models.iter().any(|m| {
            m["name"] == "deepseek-reasoner" && m["providerId"] == "deepseek-official"
        })
    );
    assert!(
        catalog["sources"]
            .as_array()
            .unwrap()
            .contains(&json!(SOURCE))
    );
}
