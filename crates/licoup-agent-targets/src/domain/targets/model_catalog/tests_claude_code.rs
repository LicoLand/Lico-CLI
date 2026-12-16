use super::*;

#[test]
fn catalog_lists_native_aliases_and_the_configured_current_model() {
    let home = temp_test_dir("claude-code-model-options");
    let settings_path = home.join("settings.json");
    fs::write(&settings_path, json!({
        "model": "sonnet",
        "env": {"ANTHROPIC_MODEL": "deepseek-v4-flash", "ANTHROPIC_DEFAULT_OPUS_MODEL": "claude-opus-4-8"}
    }).to_string()).unwrap();
    let catalog = model_catalog_for_target(
        &fixture(),
        "claude-code",
        Some(&settings_path),
        &json!({"homeDir": display_path(home)}),
    );
    let rows = catalog["models"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for name in ["opus", "sonnet", "deepseek-v4-flash"] {
        assert!(rows.iter().any(|row| row["name"] == name), "missing {name}");
    }
    let opus = rows.iter().find(|row| row["name"] == "opus").unwrap();
    assert_eq!(opus["provider"], "Anthropic");
    assert_eq!(opus["displayName"], "Claude Opus 4.8");
    assert_eq!(
        opus["reasoningEfforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
    assert_eq!(opus["providerInferred"], true);
    assert_eq!(catalog["defaultModel"], "deepseek-v4-flash");
    assert_eq!(catalog["sources"], json!(["claude-settings"]));
}

#[test]
fn configured_fable_alias_uses_its_pinned_admitted_model() {
    let home = temp_test_dir("claude-code-fable-alias");
    let path = home.join("settings.json");
    fs::write(&path, json!({"availableModels": ["fable"], "env": {"ANTHROPIC_DEFAULT_FABLE_MODEL": "claude-fable-5-1"}}).to_string()).unwrap();
    let catalog = model_catalog_for_target(
        &fixture(),
        "claude-code",
        Some(&path),
        &json!({"homeDir": display_path(home)}),
    );
    let rows = catalog["models"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "fable");
    assert_eq!(rows[0]["displayName"], "Claude Fable 5.1");
    assert_eq!(
        rows[0]["reasoningEfforts"],
        json!(["low", "medium", "high", "xhigh", "max"])
    );
}

#[test]
fn catalog_respects_an_empty_or_restricted_allowlist() {
    let home = temp_test_dir("claude-code-allowed-models");
    let settings_path = home.join("settings.json");
    fs::write(
        &settings_path,
        json!({"model": "opus", "availableModels": ["sonnet", "haiku"]}).to_string(),
    )
    .unwrap();
    let catalog = model_catalog_for_target(
        &fixture(),
        "claude-code",
        Some(&settings_path),
        &json!({"homeDir": display_path(home.clone())}),
    );
    let names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(names, BTreeSet::from(["sonnet", "haiku"]));
    assert_eq!(catalog["defaultModel"], "");
    fs::write(&settings_path, r#"{"availableModels":[]}"#).unwrap();
    let empty = model_catalog_for_target(
        &fixture(),
        "claude-code",
        Some(&settings_path),
        &json!({"homeDir": display_path(home)}),
    );
    assert_eq!(empty["models"], json!([]));
}

#[test]
fn unconfigured_catalog_has_no_aliases_or_implicit_default() {
    let home = temp_test_dir("claude-code-default-model");
    let catalog = model_catalog_for_target(
        &fixture(),
        "claude-code",
        None,
        &json!({"homeDir": display_path(home)}),
    );
    assert_eq!(catalog["models"], json!([]));
    assert_eq!(catalog["defaultModel"], "");
}
