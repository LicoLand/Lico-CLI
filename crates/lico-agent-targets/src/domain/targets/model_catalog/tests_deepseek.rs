use super::super::deepseek::SOURCE;
use super::*;

#[cfg(unix)]
#[test]
fn concurrent_failed_probes_isolate_sessions_and_preserve_similarly_named_user_data() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let session = home
        .path()
        .join(".dsh/sessions/user-licoup-agent-probe-work");
    fs::create_dir_all(&session).unwrap();
    fs::write(session.join("data"), "keep").unwrap();
    let program = home.path().join("dsh");
    fs::write(
        &program,
        r#"#!/bin/sh
printf '%s|%s|%s\n' "$HOME" "$DSH_HOME" "$PWD" >> "$0.paths"
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let params = json!({"homeDir": home.path(), "deepseekHarnessCliPath": program, "enableAgentCliModelLookup": true});
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| model_catalog_for_target(&fixture(), "deepseek-harness", None, &params));
        }
    });
    assert_eq!(fs::read_to_string(session.join("data")).unwrap(), "keep");
    let paths = fs::read_to_string(program.with_extension("paths")).unwrap();
    let mut homes = BTreeSet::new();
    for line in paths.lines() {
        let parts: Vec<_> = line.split('|').map(Path::new).collect();
        assert_eq!(parts[1], parts[0].join(".dsh"));
        assert_eq!(parts[2], parts[0]);
        assert!(!parts[0].exists());
        homes.insert(parts[0]);
    }
    assert_eq!(homes.len(), 2);
}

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
