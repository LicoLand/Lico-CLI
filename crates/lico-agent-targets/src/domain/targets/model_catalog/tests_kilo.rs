use super::super::kilo::replace_kilo_models_from_cli_output;
use super::*;

#[test]
fn kilo_cli_output_replaces_local_fallback_only_with_provider_qualified_selectors() {
    let mut entries = BTreeMap::new();
    let source = "kilo-cli:models";
    add_model_catalog_entry(
        &mut entries,
        "local/recent",
        "kilo-local-db",
        BTreeSet::new(),
    );
    assert!(!replace_kilo_models_from_cli_output(
        "ignored log line\n",
        source,
        &mut entries
    ));
    assert!(entries.contains_key("local/recent"));

    assert!(replace_kilo_models_from_cli_output(
        "kilo/kilo-auto/free\nanthropic/claude-opus-4-6\nopenai/gpt-5.5\nignored log line\n",
        source,
        &mut entries,
    ));
    let names = entries
        .values()
        .map(|entry| entry.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        names,
        BTreeSet::from([
            "kilo/kilo-auto/free",
            "anthropic/claude-opus-4-6",
            "openai/gpt-5.5"
        ])
    );
    assert!(entries.values().all(|entry| entry.sources.contains(source)));
    assert_eq!(
        entries
            .values()
            .find(|entry| entry.name == "openai/gpt-5.5")
            .and_then(|entry| entry.provider_id.as_deref()),
        Some("openai")
    );
}

#[test]
fn kilo_model_catalog_reads_vscode_state_and_local_db() {
    let home = temp_test_dir("kilo-model-catalog");
    let vscode_root = match std::env::consts::OS {
        "windows" => default_app_data_dir(&home).join("Code"),
        "macos" => home
            .join("Library")
            .join("Application Support")
            .join("Code"),
        _ => home.join(".config").join("Code"),
    };
    let vscode_state = vscode_root
        .join("User")
        .join("globalStorage")
        .join("state.vscdb");
    fs::create_dir_all(vscode_state.parent().unwrap()).unwrap();
    let connection = Connection::open(&vscode_state).unwrap();
    connection
        .execute(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            (
                "kilocode.kilo-code",
                json!({
                    "recentModels": [
                        {
                            "providerID": "kilo",
                            "modelID": "anthropic/claude-opus-4.6",
                            "variant": "max"
                        }
                    ],
                    "favoriteModels": [
                        {
                            "providerID": "kilo",
                            "modelID": "~anthropic/claude-opus-latest"
                        }
                    ],
                    "variantSelections": {
                        "agent/code/kilo/anthropic/claude-opus-4.6": "low"
                    }
                })
                .to_string(),
            ),
        )
        .unwrap();
    drop(connection);

    let kilo_db = home
        .join(".local")
        .join("share")
        .join("kilo")
        .join("kilo.db");
    fs::create_dir_all(kilo_db.parent().unwrap()).unwrap();
    let connection = Connection::open(&kilo_db).unwrap();
    connection
        .execute(
            "CREATE TABLE session_message (type TEXT, time_created INTEGER, data TEXT)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_message (type, time_created, data) VALUES (?1, ?2, ?3)",
            (
                "model-switched",
                1_i64,
                json!({
                    "model": {
                        "providerID": "kilo",
                        "id": "deepseek/deepseek-v4",
                        "variant": "default"
                    }
                })
                .to_string(),
            ),
        )
        .unwrap();
    drop(connection);

    let catalog = model_catalog_for_target(
        &fixture(),
        "kilo-code",
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
            "enableAgentCliModelLookup": true,
            "disableKiloCliModelLookup": true,
        }),
    );
    let models = catalog["models"].as_array().unwrap();
    assert!(models.iter().any(|model| {
        model["name"] == "kilo/anthropic/claude-opus-4.6"
            && model["providerId"] == "kilo"
            && model["reasoningEfforts"]
                .as_array()
                .unwrap()
                .contains(&json!("max"))
            && model["reasoningEfforts"]
                .as_array()
                .unwrap()
                .contains(&json!("low"))
    }));
    assert!(models.iter().any(
        |model| model["name"] == "kilo/~anthropic/claude-opus-latest"
            && model["providerId"] == "kilo"
    ));
    assert!(
        models
            .iter()
            .any(|model| model["name"] == "kilo/deepseek/deepseek-v4"
                && model["providerId"] == "kilo")
    );
}

#[test]
fn kilo_model_catalog_excludes_session_identities() {
    let home = temp_test_dir("kilo-session-identities");
    let vscode_root = match std::env::consts::OS {
        "windows" => default_app_data_dir(&home).join("Code"),
        "macos" => home
            .join("Library")
            .join("Application Support")
            .join("Code"),
        _ => home.join(".config").join("Code"),
    };
    let vscode_state = vscode_root
        .join("User")
        .join("globalStorage")
        .join("state.vscdb");
    fs::create_dir_all(vscode_state.parent().unwrap()).unwrap();
    let connection = Connection::open(&vscode_state).unwrap();
    connection
        .execute(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            (
                "kilocode.kilo-code",
                json!({
                    "recentModels": [
                        {
                            "providerID": "kilo",
                            "modelID": "anthropic/claude-sonnet-4.6"
                        },
                        {
                            "id": "session/ses_01fakekilosessionid"
                        }
                    ],
                    "variantSelections": {
                        "session/ses_01anotherfakeid": "max",
                        "agent/code/kilo/anthropic/claude-sonnet-4.6": "low"
                    }
                })
                .to_string(),
            ),
        )
        .unwrap();
    drop(connection);

    let kilo_db = home
        .join(".local")
        .join("share")
        .join("kilo")
        .join("kilo.db");
    fs::create_dir_all(kilo_db.parent().unwrap()).unwrap();
    let connection = Connection::open(&kilo_db).unwrap();
    connection
        .execute(
            "CREATE TABLE session (model TEXT, time_updated INTEGER)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session (model, time_updated) VALUES (?1, ?2)",
            ("session/ses_01storedsession", 1_i64),
        )
        .unwrap();
    drop(connection);

    let catalog = model_catalog_for_target(
        &fixture(),
        "kilo-code",
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
            "enableAgentCliModelLookup": true,
            "disableKiloCliModelLookup": true,
        }),
    );
    let names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(names.contains(&"kilo/anthropic/claude-sonnet-4.6"));
    assert!(
        !names
            .iter()
            .any(|name| name.contains("session/") || name.contains("ses_")),
        "session identities leaked into Kilo models: {names:?}"
    );
}

#[test]
fn kilo_unused_agent_catalog_skips_other_app_vscode_state() {
    let home = temp_test_dir("kilo-unused-vscode");
    let vscode_root = match std::env::consts::OS {
        "windows" => default_app_data_dir(&home).join("Code"),
        "macos" => home
            .join("Library")
            .join("Application Support")
            .join("Code"),
        _ => home.join(".config").join("Code"),
    };
    let vscode_state = vscode_root
        .join("User")
        .join("globalStorage")
        .join("state.vscdb");
    fs::create_dir_all(vscode_state.parent().unwrap()).unwrap();
    let connection = Connection::open(&vscode_state).unwrap();
    connection
        .execute(
            "CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
            (
                "kilocode.kilo-code",
                json!({
                    "recentModels": [
                        {
                            "providerID": "kilo",
                            "modelID": "anthropic/claude-opus-4.6"
                        }
                    ]
                })
                .to_string(),
            ),
        )
        .unwrap();
    drop(connection);

    let unused = model_catalog_for_target(
        &fixture(),
        "kilo-code",
        None,
        &json!({
            "homeDir": display_path(home.clone()),
            "includeHistoryModelCatalog": false,
        }),
    );
    let selected = model_catalog_for_target(
        &fixture(),
        "kilo-code",
        None,
        &json!({
            "homeDir": display_path(home),
            "includeHistoryModelCatalog": false,
            "enableAgentCliModelLookup": true,
            "disableKiloCliModelLookup": true,
        }),
    );
    let unused_names = unused["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|model| model["name"].as_str())
        .collect::<Vec<_>>();
    let selected_names = selected["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|model| model["name"].as_str())
        .collect::<Vec<_>>();
    let unused_has_vscode = unused_names.contains(&"kilo/anthropic/claude-opus-4.6");
    assert!(selected_names.contains(&"kilo/anthropic/claude-opus-4.6"));
    if cfg!(target_os = "macos") {
        assert!(
            !unused_has_vscode,
            "unused-agent Kilo catalog must not stat VS Code Application Support"
        );
    }
    assert!(
        selected["sources"]
            .as_array()
            .unwrap()
            .contains(&json!("kilo-vscode-state"))
    );
}
