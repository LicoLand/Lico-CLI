use super::super::antigravity::{
    collect_model_catalog_from_cli_lines, merge_antigravity_cli_models,
};
use super::*;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[test]
fn model_catalog_preserves_antigravity_available_model_names() {
    let catalog = model_catalog_for_target(
        &fixture(),
        "antigravity",
        None,
        &json!({
            "includeHistoryModelCatalog": false,
            "antigravityAvailableModelsJson": json!({
                "models": {
                    "gemini-flash-medium": {
                        "displayName": "Gemini 3.5 Flash (Medium)",
                        "reasoningEfforts": ["low", "medium", "high"]
                    },
                    "claude-opus-thinking": {
                        "displayName": "Claude Opus 4.6 (Thinking)",
                        "reasoningEfforts": ["high"]
                    }
                }
            }).to_string()
        }),
    );

    let names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(names.contains(&"Gemini 3.5 Flash (Medium)"));
    assert!(names.contains(&"Claude Opus 4.6 (Thinking)"));
    assert!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["reasoningEfforts"].as_array().unwrap().is_empty())
    );
}

#[test]
fn model_catalog_reads_antigravity_cli_model_lines() {
    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    let added = collect_model_catalog_from_cli_lines(
        r#"
Model ID          Name
Gemini 3.5 Flash (Medium)
Gemini 3.5 Flash (High)
Claude Opus 4.6 (Thinking)
"#,
        "antigravity-cli:models",
        &mut entries,
    );

    assert_eq!(added, 3);
    assert!(
        entries
            .values()
            .any(|entry| { entry.name == "Gemini 3.5 Flash (Medium)" && entry.provider.is_none() })
    );
    assert!(entries.values().all(|entry| !entry.provider_inferred));
}

#[test]
fn antigravity_cli_model_lines_split_id_from_display_name() {
    let mut entries = BTreeMap::<String, ModelCatalogEntry>::new();
    let added = collect_model_catalog_from_cli_lines(
        "gemini-3.7-flash-high Gemini 3.7 Flash (High)\ngemini-3.7-flash-low  Gemini 3.7 Flash (Low)\n",
        "antigravity-cli:models",
        &mut entries,
    );

    assert_eq!(added, 2);
    let high = entries
        .values()
        .find(|entry| entry.name == "gemini-3.7-flash-high")
        .expect("id-only selector entry");
    assert_eq!(high.display_name, "Gemini 3.7 Flash (High)");
    assert!(
        entries
            .values()
            .any(|entry| entry.name == "gemini-3.7-flash-low"
                && entry.display_name == "Gemini 3.7 Flash (Low)")
    );
    // A capitalized line stays a bare display name with no id column.
    let mut named = BTreeMap::<String, ModelCatalogEntry>::new();
    collect_model_catalog_from_cli_lines(
        "Gemini 3.5 Flash (Medium)\n",
        "antigravity-cli:models",
        &mut named,
    );
    assert!(
        named
            .values()
            .any(|entry| entry.name == "Gemini 3.5 Flash (Medium)")
    );
}

#[test]
fn antigravity_cli_models_replace_settings_only_after_a_nonempty_lookup() {
    let mut entries = BTreeMap::new();
    let source = "antigravity-cli:models";
    add_model_catalog_entry(
        &mut entries,
        "gemini-3.1-pro-preview",
        "config",
        BTreeSet::new(),
    );
    assert!(!merge_antigravity_cli_models(
        "Model ID Name\n",
        source,
        &mut entries,
        true
    ));
    assert!(entries.contains_key("gemini-3.1-pro-preview"));

    assert!(merge_antigravity_cli_models(
        "gemini-3.6-flash-medium\nclaude-opus-4-6-thinking\ngpt-oss-120b-medium\n",
        source,
        &mut entries,
        true,
    ));
    assert_eq!(entries.len(), 3);
    assert!(!entries.contains_key("gemini-3.1-pro-preview"));
    assert!(entries["gemini-3.6-flash-medium"].sources.contains(source));
}

#[cfg(unix)]
#[test]
fn antigravity_cli_timeout_keeps_only_configured_settings_models() {
    let dir = temp_test_dir("antigravity-cli-timeout");
    let gemini = dir.join(".gemini");
    fs::create_dir_all(gemini.join("antigravity-cli")).unwrap();
    fs::write(
        gemini.join("settings.json"),
        r#"{"model":{"name":"gemini-3.1-pro-preview"}}"#,
    )
    .unwrap();
    fs::write(
        gemini.join("antigravity-cli").join("settings.json"),
        r#"{"model":"Gemini 3.5 Flash (High)"}"#,
    )
    .unwrap();
    let sleeper = dir.join("sleep.sh");
    fs::write(&sleeper, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    fs::set_permissions(&sleeper, fs::Permissions::from_mode(0o700)).unwrap();
    let started = Instant::now();
    let catalog = model_catalog_for_target(
        &fixture(),
        "antigravity",
        None,
        &json!({
            "homeDir": dir,
            "includeHistoryModelCatalog": false,
            "enableAgentCliModelLookup": true,
            "antigravityCliPath": sleeper,
            "antigravityCliModelLookupTimeoutMs": 100,
        }),
    );

    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(catalog["diagnostics"].as_array().unwrap().iter().any(
        |diagnostic| diagnostic["source"] == "antigravity-cli:models"
            && diagnostic["status"] == "timeout"
    ));
    let names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"gemini-3.1-pro-preview"));
    assert!(names.contains(&"Gemini 3.5 Flash (High)"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn antigravity_local_catalog_unions_cli_instead_of_replacing() {
    let home = temp_test_dir("antigravity-local-union");
    let available = home
        .join(".gemini")
        .join("antigravity")
        .join("available-models.json");
    fs::create_dir_all(available.parent().unwrap()).unwrap();
    fs::write(
        &available,
        json!({
            "models": {
                "gemini-3-pro": { "displayName": "Gemini 3 Pro" },
                "claude-sonnet-4-6": { "displayName": "Claude Sonnet 4.6" }
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut entries = BTreeMap::new();
    assert!(collect_antigravity_available_models_from_disk(
        &json!({"homeDir": home}),
        &mut entries,
        &mut Vec::new()
    ));
    assert!(merge_antigravity_cli_models(
        "gemini-3-flash\nClaude Sonnet 4.6\n",
        "antigravity-cli:models",
        &mut entries,
        false,
    ));
    assert_eq!(entries.len(), 3);
    assert!(entries.contains_key("gemini 3 pro"));
    assert!(
        entries["gemini-3-flash"]
            .sources
            .contains("antigravity-cli:models")
    );
    assert!(
        entries["claude sonnet 4.6"]
            .sources
            .contains("antigravity-local:available-models")
    );
    fs::remove_dir_all(home).unwrap();
}
