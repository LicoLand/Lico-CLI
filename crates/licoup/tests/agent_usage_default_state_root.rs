//! Process-level coverage: `agent-usage` subcommands default the ledger
//! `stateRoot` to the portable client-state root, so invocations without
//! `--state-root` exit cleanly instead of failing closed with
//! `usage_ledger_store_unavailable`.
#![cfg(unix)]

use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};

const CLI: &str = env!("CARGO_BIN_EXE_licoup");

fn isolated_home(tag: &str) -> std::path::PathBuf {
    let fixture = std::env::temp_dir().join(format!(
        "licoup-agent-usage-state-root-{}-{}",
        tag,
        uuid::Uuid::new_v4().simple()
    ));
    let home = fixture.join("home");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    home
}

fn run_agent_usage(home: &Path, args: &[&str]) -> (i32, Value) {
    let output = Command::new(CLI)
        .args(args)
        .env("LICOUP_HOME", home)
        .env("HOME", home)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("usage_ledger_store_unavailable"),
        "ledger store must resolve without --state-root: {stderr}"
    );
    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout must be valid JSON ({error}): {stdout}"));
    (output.status.code().unwrap_or(-1), json)
}

#[test]
fn agent_usage_report_without_state_root_exits_zero_with_valid_json() {
    let home = isolated_home("report");
    let (code, json) = run_agent_usage(&home, &["agent-usage", "report", "--limit", "10"]);
    assert_eq!(code, 0, "report must exit 0: {json}");
    assert_eq!(json["ok"], true);
    assert!(json["reports"].is_array(), "reports missing: {json}");
}

#[test]
fn agent_usage_scan_without_state_root_exits_zero_with_valid_json() {
    let home = isolated_home("scan");
    fs::create_dir_all(home.join("model-registry")).unwrap();
    fs::write(
        home.join("model-registry/catalog.json"),
        serde_json::json!({
            "source":"synthetic-public-catalog","fetchedAt":"0","skippedEntries":0,
            "catalog":{"models":{"example/fixture":{"name":"fixture"}},"providers":{}}
        })
        .to_string(),
    )
    .unwrap();
    let (code, json) = run_agent_usage(&home, &["agent-usage", "scan", "--history-days", "7"]);
    assert_eq!(code, 0, "scan must exit 0: {json}");
    assert_eq!(json["ok"], true);
    assert!(json["agents"].is_array(), "agents missing: {json}");
    assert!(!json["modelRegistryRevision"].as_str().unwrap().is_empty());
    let (code, retained) = run_agent_usage(&home, &["agent-usage", "report", "--limit", "1"]);
    assert_eq!(code, 0);
    assert_eq!(
        retained["modelRegistryRevision"],
        json["modelRegistryRevision"]
    );
}
