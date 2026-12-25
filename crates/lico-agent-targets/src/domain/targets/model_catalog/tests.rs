use super::*;

/// The packaged driver declarations these catalog fixtures project.
fn fixture() -> crate::port::AgentTargetPort {
    crate::port::fixtures::packaged()
}

#[test]
fn grok_requires_cache_or_explicit_configuration() {
    let home = tempfile::tempdir().unwrap();
    let params = json!({"homeDir": home.path(), "enableAgentCliModelLookup": false});
    let scan =
        |config: Option<&Path>| model_catalog_for_target(&fixture(), "grok", config, &params);
    let empty = scan(None);
    assert_eq!(empty["status"], "unavailable");
    assert_eq!(empty["models"], json!([]));
    assert_eq!(empty["defaultModel"], "");
    let dir = home.path().join(".grok");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("models_cache.json"),
        r#"{"models":[{"id":"restricted-model"}]}"#,
    )
    .unwrap();
    let cached = scan(None);
    assert_eq!(cached["sources"], json!(["grok-models-cache"]));
    assert_eq!(cached["models"].as_array().unwrap().len(), 1);
    assert_eq!(cached["models"][0]["name"], "restricted-model");
    assert_eq!(cached["defaultModel"], "");
    let config = dir.join("config.json");
    fs::write(&config, r#"{"model":"restricted-model"}"#).unwrap();
    assert_eq!(scan(Some(&config))["defaultModel"], "restricted-model");
}

/// The canonical-registry facts arrive through the port, so this fixture
/// answers them the way `licoup-model-facts` answers them: one admitted
/// selector resolves to one canonical identity, and the snapshot carries a
/// revision. The projection claim is the same one this test always made — the
/// catalog attaches the canonical identity without rewriting the admitted
/// selector — and it is now stated at the boundary the identity crosses.
fn registry_fixture() -> crate::port::AgentTargetPort {
    fn resolve(
        raw: &str,
        provider_id: Option<&str>,
        _source_agent_id: Option<&str>,
    ) -> Option<crate::port::CanonicalModelFacts> {
        if raw == "native-selector" && provider_id == Some("relay") {
            return Some(crate::port::CanonicalModelFacts {
                id: "example/model-3".to_string(),
                lab_id: "example".to_string(),
            });
        }
        None
    }
    fn revision() -> String {
        "example-registry-revision".to_string()
    }
    crate::port::AgentTargetPort {
        resolve_canonical_model: resolve,
        model_registry_revision: revision,
        ..crate::port::fixtures::packaged()
    }
}

#[test]
fn native_model_catalog_attaches_registry_identity_without_rewriting_admitted_selector() {
    let mut entries = BTreeMap::new();
    add_model_catalog_entry_with_provider(
        &mut entries,
        "native-selector",
        Some("Native Model"),
        Some("relay"),
        Some("Relay"),
        "native-cli",
        BTreeSet::from(["high".to_owned()]),
    );
    let value = build_model_catalog(
        &registry_fixture(),
        "codex",
        entries,
        BTreeSet::from(["native-cli".to_owned()]),
        Vec::new(),
        Some("native-selector".to_owned()),
    );
    assert_eq!(value["defaultModel"], "native-selector");
    assert_eq!(value["models"][0]["name"], "native-selector");
    assert_eq!(value["models"][0]["canonicalModelId"], "example/model-3");
    assert_eq!(value["models"][0]["modelLabId"], "example");
    assert_eq!(value["models"][0]["reasoningEfforts"], json!(["high"]));
    assert_eq!(value["modelRegistryRevision"], "example-registry-revision");
}

/// The registry resolves both native speed selectors of one model to a single
/// canonical identity; that resolution rule is model facts' claim and is
/// asserted by its own tests. This fixture answers it the way the registry
/// answers it, so the claim here is the catalog's: every row carries the
/// identity the owner resolved and the admitted selector is never rewritten.
fn sample_registry_fixture() -> crate::port::AgentTargetPort {
    fn resolve(
        raw: &str,
        provider_id: Option<&str>,
        _source_agent_id: Option<&str>,
    ) -> Option<crate::port::CanonicalModelFacts> {
        if provider_id.is_some_and(|provider| provider != "example") {
            return None;
        }
        raw.strip_prefix("sample-")
            .filter(|suffix| *suffix == "2.5" || *suffix == "2.5-fast")
            .map(|_| crate::port::CanonicalModelFacts {
                id: "example/sample-2.5".to_string(),
                lab_id: "example".to_string(),
            })
    }
    crate::port::AgentTargetPort {
        resolve_canonical_model: resolve,
        ..crate::port::fixtures::packaged()
    }
}

#[test]
fn sample_catalog_retains_native_speed_selectors_with_one_global_identity() {
    for target in ["codex", "opencode"] {
        let mut entries = BTreeMap::new();
        for selector in ["sample-2.5", "sample-2.5-fast"] {
            add_model_catalog_entry(&mut entries, selector, "native-cli", BTreeSet::new());
        }
        let value = build_model_catalog(
            &sample_registry_fixture(),
            target,
            entries,
            BTreeSet::from(["native-cli".to_owned()]),
            Vec::new(),
            Some("sample-2.5-fast".to_owned()),
        );
        assert_eq!(value["defaultModel"], "sample-2.5-fast");
        let models = value["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        for model in models {
            assert_eq!(model["canonicalModelId"], "example/sample-2.5");
            assert_eq!(model["modelLabId"], "example");
        }
        assert_eq!(
            models
                .iter()
                .map(|model| model["name"].as_str().unwrap())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["sample-2.5", "sample-2.5-fast"])
        );
    }
}

#[test]
fn native_catalog_uses_shared_display_typography_for_unresolved_models() {
    for (name, expected) in [
        ("custom/deepseek-v4-flash", "DeepSeek V4 Flash"),
        ("custom/gpt-reserve", "GPT Reserve"),
        ("custom/grok-bot-default", "Grok Bot"),
    ] {
        let mut entries = BTreeMap::new();
        add_model_catalog_entry(&mut entries, name, "native-cli", BTreeSet::new());
        let catalog = build_model_catalog(
            &fixture(),
            "codex",
            entries,
            BTreeSet::new(),
            Vec::new(),
            None,
        );
        assert_eq!(catalog["models"][0]["name"], name);
        assert_eq!(catalog["models"][0]["displayName"], expected);
        assert!(catalog["models"][0].get("canonicalModelId").is_none());
        let display_only = json!({"displayName": name});
        assert_eq!(model_name_from_value(&display_only), name);
        assert_eq!(
            model_display_name_from_value(&display_only, "").as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn ephemeral_models_are_presented_before_the_regular_catalog() {
    let mut entries = BTreeMap::new();
    add_model_catalog_entry(&mut entries, "gpt-6-luna", "native-cli", BTreeSet::new());
    add_model_catalog_entry(
        &mut entries,
        "gpt-reserve",
        "codex-app-server",
        BTreeSet::new(),
    );
    entries
        .get_mut("gpt-reserve")
        .expect("reserve entry")
        .ephemeral = true;

    let catalog = build_model_catalog(
        &fixture(),
        "test-target",
        entries,
        BTreeSet::from(["codex-app-server".to_owned()]),
        Vec::new(),
        None,
    );
    assert_eq!(catalog["models"][0]["name"], "gpt-reserve");
    assert_eq!(catalog["models"][0]["ephemeral"], true);
}

#[test]
fn codex_reserve_rows_from_non_authoritative_sources_are_hidden() {
    let catalog = model_catalog_for_target(
        &fixture(),
        "codex",
        None,
        &json!({
            "includeHistoryModelCatalog": false,
            "modelCatalogFixture": {
                "codex": {
                    "defaultModel": "gpt-reserve",
                    "models": [
                        {"name": "gpt-6-luna"},
                        {"name": "gpt-reserve"}
                    ]
                }
            }
        }),
    );
    assert_eq!(catalog["defaultModel"], "");
    assert!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["name"] != "gpt-reserve")
    );
}

#[cfg(unix)]
#[test]
fn codex_catalog_reuses_the_selected_binary_for_live_rate_limits() {
    use std::sync::OnceLock;

    // The App Server reader is the engines' owner, and its own tests assert the
    // rate-limit projection that produces the reserve row. What this asserts is
    // the inventory's half: the selected executable is the one the reader is
    // asked to read, because a second PATH lookup here would make the live
    // account response disappear.
    static OBSERVED_BINARY: OnceLock<String> = OnceLock::new();
    fn app_server_catalog(binary: &Path) -> anyhow::Result<Value> {
        OBSERVED_BINARY
            .set(binary.to_string_lossy().into_owned())
            .ok();
        Ok(json!({
            "defaultModel": "gpt-6-luna",
            "models": [
                {"name": "gpt-6-luna", "displayName": "GPT-6 Luna"},
                {"name": "gpt-reserve", "displayName": "GPT Reserve", "ephemeral": true},
            ],
        }))
    }
    let port = crate::port::AgentTargetPort {
        codex_app_server_model_catalog: app_server_catalog,
        ..fixture()
    };
    let home = temp_test_dir("codex-selected-catalog");
    let selected = home.join("selected-path");
    fs::write(&selected, []).unwrap();

    let catalog = model_catalog_for_target(
        &port,
        "codex",
        None,
        &json!({
            "homeDir": home,
            "includeHistoryModelCatalog": false,
            "enableAgentCliModelLookup": true,
            "codexCliPath": display_path(selected.clone()),
        }),
    );

    assert_eq!(
        OBSERVED_BINARY.get().map(String::as_str),
        Some(selected.to_string_lossy().as_ref())
    );
    assert!(
        catalog["sources"]
            .as_array()
            .unwrap()
            .contains(&json!("codex-app-server"))
    );
    let reserve = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["name"] == "gpt-reserve")
        .unwrap();
    assert_eq!(reserve["ephemeral"], true);
    fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn selected_catalog_processes_observe_their_shell_environment_policy() {
    // Each lookup passes "models" as its only argument. printenv exits
    // successfully with a blank line for a present, empty variable and
    // fails for a missing one, without enumerating the environment.
    let _pin = crate::platform::user_shell_environment::pin_process_env_snapshot_for_testing(&[(
        "models", "",
    )]);
    let home = temp_test_dir("catalog-shell-environment");
    for (target, path_key, source, expected) in [
        (
            "antigravity",
            "antigravityCliPath",
            "antigravity-cli:models",
            "empty",
        ),
        ("kilo-code", "kiloCliPath", "kilo-cli:models", "empty"),
        (
            "opencode",
            "opencodeCliPath",
            "opencode-cli:models",
            "command-exited",
        ),
    ] {
        let catalog = super::model_catalog_for_target(
            &fixture(),
            target,
            None,
            &json!({
                "homeDir": home,
                "includeHistoryModelCatalog": false,
                "enableAgentCliModelLookup": true,
                (path_key): "/usr/bin/printenv",
            }),
        );
        assert!(
            catalog["diagnostics"].as_array().unwrap().iter().any(
                |diagnostic| diagnostic["source"] == source && diagnostic["status"] == expected
            ),
            "{target}"
        );
    }
    fs::remove_dir_all(home).unwrap();
}

// Catalog tests must not discover the developer's real Agent configuration or
// launch a login shell. Explicit fixture homes remain owned by each case.
fn model_catalog_for_target(
    port: &crate::port::AgentTargetPort,
    target: &str,
    config_path: Option<&Path>,
    params: &Value,
) -> Value {
    let _snapshot =
        crate::platform::user_shell_environment::pin_process_env_snapshot_for_testing(&[]);
    let mut params = params.clone();
    params
        .as_object_mut()
        .unwrap()
        .entry("homeDir")
        .or_insert_with(|| json!(display_path(temp_test_dir("isolated-home"))));
    super::model_catalog_for_target(port, target, config_path, &params)
}

#[path = "tests_config_documents.rs"]
mod config_documents;

#[path = "tests_config_copilot.rs"]
mod config_copilot;

#[path = "tests_antigravity.rs"]
mod antigravity;

#[path = "tests_kimi_code.rs"]
mod kimi_code;

#[path = "tests_config_collections.rs"]
mod config_collections;

#[path = "tests_kilo.rs"]
mod kilo;

#[path = "tests_history.rs"]
mod history;

#[path = "tests_normalization.rs"]
mod normalization;

#[path = "tests_provider.rs"]
mod provider;

#[path = "tests_reasoning.rs"]
mod reasoning;

#[path = "tests_merge.rs"]
mod merge;

#[path = "tests_builtin.rs"]
mod builtin;

#[path = "tests_claude_code.rs"]
mod claude_code;

#[path = "tests_opencode.rs"]
mod opencode;

fn display_path(path: PathBuf) -> String {
    path.to_string_lossy().to_string()
}

fn temp_test_dir(name: &str) -> PathBuf {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "lico-target-model-catalog-{name}-{}-{}",
        now.as_secs(),
        now.subsec_nanos(),
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[path = "tests_picker_revision.rs"]
mod picker_revision;

#[path = "tests_deepseek.rs"]
mod deepseek;
