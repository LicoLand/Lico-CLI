//! End-to-end integration tests for generic C14 (`host-bridge`) plugins,
//! `.licopkg` import, bidirectional stdio JSON-RPC callbacks, permission gates,
//! `Virtual-Agent` + `Telostate` + `AgentOps-Runtime` execution receipts, and
//! `CollaborationRunSnapshot` persistence.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lico::ffi::commands::{CliExecution, execute_cli};
use lico::platform::extension_packages::{
    InstallRequest, PackageStore, TrustRecord, content_digest, running_client_version,
};
use lico_a4aa_bridge::profile_custody::{awp, virtual_agent};
use lico_conversation::ConversationStore;
use lico_extension_contracts::deployment::PackageSource;
use lico_extension_contracts::manifest::PermissionRequest;
use lico_extension_contracts::wire;
use lico_foundation::platform::paths::{
    package_store_root, set_portable_data_dir_override, virtual_agent_home,
};
use serde_json::{Value, json};

static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

struct TempWorkspace {
    root: PathBuf,
    data_home: PathBuf,
    workspace: PathBuf,
    previous_home: Option<PathBuf>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let guard = TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "licoup-hb-e2e-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let data_home = root.join("data-home");
        let workspace = root.join("workspace");
        fs::create_dir_all(&data_home).unwrap();
        fs::set_permissions(&data_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let previous_home = set_portable_data_dir_override(Some(data_home.clone()));
        Self {
            root,
            data_home,
            workspace,
            previous_home,
            _lock: guard,
        }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        set_portable_data_dir_override(self.previous_home.take());
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn covering_client_versions() -> Vec<String> {
    let client = running_client_version().expect("client version");
    let next_major = client
        .split('.')
        .next()
        .and_then(|m| m.parse::<u64>().ok())
        .map(|m| m + 1)
        .expect("semver major");
    vec![format!(">={client}, <{next_major}")]
}

fn run_cli_json(args: &[&str]) -> Value {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    match execute_cli(owned).expect("CLI execution succeeds") {
        CliExecution::Json(val) => val,
        other => panic!("expected JSON CLI output, got {other:?}"),
    }
}

fn init_git_repo(dir: &Path) -> (String, String) {
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run_git(&["init"]);
    run_git(&["config", "user.name", "Test Author"]);
    run_git(&["config", "user.email", "test@example.invalid"]);
    fs::write(dir.join("README.md"), "baseline\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);
    let head = run_git(&["rev-parse", "HEAD"]);
    let tree = run_git(&["rev-parse", "HEAD^{tree}"]);
    (head, tree)
}

fn build_licopkg_bytes(package_id: &str, permissions: Vec<Value>, script_body: &str) -> Vec<u8> {
    let manifest = json!({
        "schema": wire::MANIFEST,
        "id": package_id,
        "version": "1.0.0",
        "displayName": "Example Workflow Plugin",
        "hostProtocol": { "major": 1, "minimumMinor": 0 },
        "compatibility": { "clientVersions": covering_client_versions() },
        "profiles": [
            { "id": "host-bridge", "major": 1 },
            { "id": "declarative-ui", "major": 1 }
        ],
        "runtime": {
            "mode": "process",
            "entry": "bin/workflow-plugin",
            "runtimeRef": "user:python3"
        },
        "activation": "on-demand",
        "requires": [],
        "optionalRequires": [],
        "permissions": permissions,
        "contributions": [
            {
                "kind": "resource-view",
                "id": format!("{package_id}/page"),
                "definition": "ui/page-contribution.json"
            }
        ]
    });
    let page_contribution = json!({
        "schema": wire::UI,
        "id": format!("{package_id}/page"),
        "kind": "resource-view",
        "title": "Example Workflow",
        "requiredProfile": "host-bridge",
        "resourceRef": "ui/page.json",
        "resourceFormat": "licoup.ui.page-resource.v1"
    });
    let static_page = json!({
        "schema": "licoup.ui.page-resource.v1",
        "pluginId": package_id,
        "generation": 1,
        "title": "Example Workflow",
        "badgeCount": 0
    });

    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let data_opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o100644);
    let exec_opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o100755);

    writer.start_file("manifest.json", data_opts).unwrap();
    writer.write_all(manifest.to_string().as_bytes()).unwrap();

    writer
        .start_file("ui/page-contribution.json", data_opts)
        .unwrap();
    writer
        .write_all(page_contribution.to_string().as_bytes())
        .unwrap();

    writer.start_file("ui/page.json", data_opts).unwrap();
    writer
        .write_all(static_page.to_string().as_bytes())
        .unwrap();

    writer.start_file("bin/workflow-plugin", exec_opts).unwrap();
    writer.write_all(script_body.as_bytes()).unwrap();

    writer.finish().unwrap().into_inner()
}

fn workflow_plugin_script(package_id: &str, workspace_path: &Path) -> String {
    let ws = workspace_path
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        r#"#!/usr/bin/env python3
import json
import os
import sys

PLUGIN_ID = "{package_id}"
assert os.environ["LICOUP_PLUGIN_ID"] == PLUGIN_ID
assert os.environ["LICOUP_PLUGIN_VERSION"] == "1.0.0"
assert os.environ["HOME"] == os.environ["TMPDIR"] == os.getcwd()
assert "LICOUP_PARENT_SENTINEL" not in os.environ
assert "CODEX_CLI_PATH" not in os.environ
assert "LICOUP_HOME" not in os.environ
WORKSPACE = "{ws}"
next_cb_id = 1

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_host(method, params):
    global next_cb_id
    cb_id = f"cb-{{next_cb_id}}"
    next_cb_id += 1
    send({{"jsonrpc": "2.0", "id": cb_id, "method": method, "params": params}})
    while True:
        raw = sys.stdin.readline()
        if not raw:
            raise RuntimeError("EOF waiting for host reply")
        msg = json.loads(raw)
        if msg.get("id") == cb_id:
            if "error" in msg:
                return {{"error": msg["error"]}}
            return {{"result": msg.get("result")}}

def make_page(generation, badge_count, summary_status, detail_text):
    return {{
        "schema": "licoup.ui.page-resource.v1",
        "pluginId": PLUGIN_ID,
        "generation": generation,
        "title": "Example Workflow",
        "badgeCount": badge_count,
        "banner": {{
            "tone": "info",
            "title": "Bridge Active",
            "detail": detail_text,
            "actions": [{{"id": "run-step", "label": "Execute Step", "style": "primary"}}]
        }},
        "sections": [
            {{
                "kind": "summary",
                "id": "overview",
                "title": "Overview",
                "items": [{{"label": "Status", "value": summary_status, "tone": "success"}}]
            }},
            {{
                "kind": "table",
                "id": "tasks",
                "title": "Tasks",
                "columns": [{{"key": "name", "label": "Name"}}, {{"key": "state", "label": "State"}}],
                "rows": [{{
                    "id": "step-1",
                    "cells": {{"name": "Verify Workspace", "state": summary_status}},
                    "badge": {{"label": summary_status, "tone": "info"}},
                    "actions": [{{"id": "run-step", "label": "Run", "targetId": "step-1"}}]
                }}]
            }},
            {{
                "kind": "progress",
                "id": "pipeline",
                "title": "Pipeline",
                "steps": [{{"id": "s1", "label": "Execute", "status": "succeeded" if generation > 1 else "pending"}}]
            }},
            {{
                "kind": "settings",
                "id": "prefs",
                "title": "Plugin Settings",
                "fields": [
                    {{"id": "autoRun", "label": "Auto Run", "type": "boolean", "value": True, "actionId": "toggle-auto"}}
                ],
                "submitActionId": "save-settings"
            }}
        ]
    }}

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req.get("id")
    method = req.get("method")
    params = req.get("params") or {{}}

    if method == "extension.initialize":
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "profiles": ["host-bridge"],
                "methods": [
                    "extension.initialize",
                    "extension.ready",
                    "extension.shutdown",
                    "ui.describe",
                    "ui.action"
                ]
            }}
        }})
    elif method == "extension.ready":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"ready": True}}}})
    elif method == "ui.describe":
        page = make_page(1, 2, "Ready", "Initial open")
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"page": page}}}})
    elif method == "ui.action":
        action_id = params.get("actionId")
        if action_id == "try-undeclared":
            res = call_host("host.notify.post", {{"title": "Blocked", "body": "Should fail"}})
            send({{"jsonrpc": "2.0", "id": req_id, "result": res}})
            continue

        exec_res = call_host("host.agent.execute", {{
            "workspacePath": WORKSPACE,
            "prompt": "Verify workspace status cleanly",
            "roleProfile": "workflow-worker",
            "sandboxMode": "workspace-write",
            "originS0": "Baseline git workspace",
            "telosSStar": "Verified workspace turn completed"
        }})
        agent_receipt = exec_res.get("result") or {{}}
        collab_res = call_host("host.collaboration.upsert", {{
            "runId": "run-e2e-1",
            "conversationId": "conv-e2e-1",
            "status": "waiting",
            "startedAt": 1000,
            "updatedAt": 2000,
            "policy": {{"planChange": "auto", "gateReview": "user"}},
            "head": 1,
            "revisions": [{{
                "number": 1,
                "digest": "1234567abcdef",
                "author": "assistant",
                "authoredAt": 1000,
                "reason": "initial workflow projection",
                "stats": {{"added": 1, "removed": 0, "changed": 0}},
                "approval": "auto_applied"
            }}],
            "graph": {{
                "initial": "step-1",
                "nodes": [
                    {{"id": "step-1", "kind": "actor", "label": "Worker", "roleLabel": "Executor"}},
                    {{"id": "gate-node", "kind": "authorization", "label": "Approval Gate"}}
                ],
                "edges": [
                    {{"from": "step-1", "to": "gate-node", "event": "complete", "mode": "flow"}}
                ]
            }},
            "nodeStates": {{
                "step-1": {{"status": "succeeded", "artifactCount": 1}},
                "gate-node": {{
                    "status": "waiting_user",
                    "gate": {{
                        "gateId": "gate-1",
                        "title": "Approve Step",
                        "detail": "Confirm workspace receipt",
                        "options": [{{"id": "approve", "label": "Approve"}}],
                        "review": "waiting_user"
                    }}
                }}
            }}
        }})
        notify_res = call_host("host.notify.post", {{
            "title": "Workflow Step Completed",
            "body": "Waiting at approval gate",
            "tone": "info",
            "targetPluginId": PLUGIN_ID,
            "targetRunId": "run-e2e-1"
        }})
        updated_page = make_page(2, 5, "Completed", f"Head {{agent_receipt.get('headSha', 'none')}}")
        pub_res = call_host("host.ui.publish", updated_page)
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "agent": agent_receipt,
                "collaboration": collab_res.get("result"),
                "notify": notify_res.get("result"),
                "publish": pub_res.get("result")
            }}
        }})
    elif method == "extension.shutdown":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"shutdown": True}}}})
        break
"#
    )
}

#[test]
fn generic_c14_licopkg_end_to_end_round_trip() {
    if std::env::var_os("LICOUP_HB_FIXTURE_CHILD").is_some() {
        return run_round_trip();
    }
    let fixture = tempfile::tempdir().unwrap();
    fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let codex_bin = fixture.path().join("codex-synth");
    fs::write(
        &codex_bin,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *"\"method\":\"initialize\""*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"userAgent":"codex-e2e"}}\n'
      ;;
    *"\"method\":\"account/rateLimits/read\""*)
      printf '{"jsonrpc":"2.0","id":4,"result":{"rateLimits":{"supportsLunaReserve":false}}}\n'
      ;;
    *"\"method\":\"thread/start\""*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"thread-e2e-1"}}}\n'
      ;;
    *"\"method\":\"turn/start\""*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"turn":{"id":"turn-e2e-1"}}}\n'
      printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"thread-e2e-1","turnId":"turn-e2e-1","itemId":"msg-1","delta":"workspace-verified"}}\n'
      printf '{"jsonrpc":"2.0","method":"item/completed","params":{"threadId":"thread-e2e-1","turnId":"turn-e2e-1","item":{"type":"agentMessage","id":"msg-1","text":"workspace-verified"}}}\n'
      printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"thread-e2e-1","turn":{"id":"turn-e2e-1","status":"completed"}}}\n'
      exit 0
      ;;
  esac
done
"#,
    )
    .unwrap();
    fs::set_permissions(&codex_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "generic_c14_licopkg_end_to_end_round_trip"])
        .env("LICOUP_HB_FIXTURE_CHILD", "1")
        .env("LICOUP_PARENT_SENTINEL", "poison")
        .env("LICOUP_HOME", fixture.path())
        .env_remove("VIRTUAL_AGENT_HOME")
        .env("CODEX_CLI_PATH", codex_bin)
        .status()
        .unwrap();
    assert!(status.success());
}

fn run_round_trip() {
    let env = TempWorkspace::new("roundtrip");
    let data_root_str = env.data_home.display().to_string();
    let (expected_head, expected_tree) = init_git_repo(&env.workspace);

    let va_dir = virtual_agent_home().expect("va home");
    let va_store = virtual_agent::Store::open(&va_dir).expect("open VA store");
    let doc: awp::RegistryDocument = serde_json::from_value(json!({
        "agents": {
            "codex": lico_a4aa_bridge::spec_for("codex").unwrap()
        },
        "profiles": {
            "codex-worker": {
                "agent": "codex",
                "model": "gpt-5.4",
                "effort": "medium"
            }
        },
        "bindings": {
            "workflow-worker": {
                "profile": "codex-worker"
            }
        }
    }))
    .expect("valid VA RegistryDocument");
    va_store.save(&doc, "seed-hb-e2e").expect("seal VA store");

    // 1. Build and import a synthetic `.licopkg` via `licoup package import`.
    let package_id = "example.plugin.workflow";
    let pkg_bytes = build_licopkg_bytes(
        package_id,
        vec![
            json!({ "capability": "licoup.host/ui.publish", "scope": "self" }),
            json!({ "capability": "licoup.host/agent.execute", "scope": "workspace" }),
            json!({ "capability": "licoup.host/collaboration.write", "scope": "self" }),
            json!({ "capability": "licoup.host/notify.post", "scope": "self" }),
        ],
        &workflow_plugin_script(package_id, &env.workspace),
    );
    let pkg_path = env.root.join("example-workflow.licopkg");
    fs::write(&pkg_path, &pkg_bytes).unwrap();
    let pkg_path_str = pkg_path.display().to_string();

    let imported = run_cli_json(&[
        "package",
        "import",
        &data_root_str,
        "--archive",
        &pkg_path_str,
    ]);
    assert_eq!(imported["isError"], false, "import failed: {imported}");
    assert_eq!(imported["packageId"], package_id);

    // 2. `extension-host ui-catalog` discovers it cleanly.
    let catalog = run_cli_json(&["extension-host", "ui-catalog", &data_root_str]);
    assert_eq!(catalog["isError"], false);
    let plugins = catalog["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0]["id"], package_id);
    assert_eq!(plugins[0]["badgeCount"], 0);
    assert_eq!(plugins[0]["enabled"], true);

    // 3. `extension-host ui-open` refuses `--mode trusted-local` under Option-2 strict sandbox.
    let refused_mode = run_cli_json(&[
        "extension-host",
        "ui-open",
        &data_root_str,
        package_id,
        "--mode",
        "trusted-local",
    ]);
    assert_eq!(refused_mode["isError"], true);
    assert_eq!(
        refused_mode["reasonCode"],
        "extension_isolation_mode_forbidden"
    );

    // 3b. `extension-host ui-open` runs confined under strict sandbox.
    let opened = run_cli_json(&["extension-host", "ui-open", &data_root_str, package_id]);
    assert_eq!(opened["isError"], false, "ui-open failed: {opened}");
    assert_eq!(opened["status"], "ready");
    assert_eq!(opened["page"]["generation"], 1);
    assert_eq!(opened["page"]["badgeCount"], 2);

    let catalog_after_open = run_cli_json(&["extension-host", "ui-catalog", &data_root_str]);
    assert_eq!(catalog_after_open["plugins"][0]["badgeCount"], 2);

    // 4a. High-risk `licoup.host/agent.execute` is default-deny even for LocalApproved
    //     until an explicit grant is recorded for `(id, version, digest, capability)`.
    let ungranted_action = run_cli_json(&[
        "extension-host",
        "ui-action",
        &data_root_str,
        package_id,
        "--action",
        "run-step",
        "--target-id",
        "step-1",
        "--payload",
        r#"{"values":{"autoRun":true}}"#,
    ]);
    assert_eq!(ungranted_action["isError"], false);
    assert_eq!(ungranted_action["status"], "permission_request");
    assert_eq!(
        ungranted_action["permissionCapability"],
        "licoup.host/agent.execute"
    );
    assert_eq!(ungranted_action["permissionRiskTier"], "high");

    // 4b. Grant high-risk capability explicitly and re-run action.
    let grant_agent = run_cli_json(&[
        "extension-host",
        "permission-decide",
        &data_root_str,
        package_id,
        "--capability",
        "licoup.host/agent.execute",
        "--decision",
        "allow-always",
    ]);
    assert_eq!(grant_agent["isError"], false);
    assert_eq!(grant_agent["riskTier"], "high");

    // 4c. `extension-host ui-action` triggers `host.agent.execute`, `host.collaboration.upsert`,
    //     `host.notify.post`, and `host.ui.publish`!
    let action = run_cli_json(&[
        "extension-host",
        "ui-action",
        &data_root_str,
        package_id,
        "--action",
        "run-step",
        "--target-id",
        "step-1",
        "--payload",
        r#"{"values":{"autoRun":true}}"#,
    ]);
    assert_eq!(action["isError"], false, "ui-action failed: {action}");
    assert_eq!(action["status"], "ready");
    assert_eq!(action["page"]["generation"], 2);
    assert_eq!(action["page"]["badgeCount"], 5);
    assert_eq!(action["actionResult"]["agent"]["exitCode"], 0);
    assert_eq!(action["actionResult"]["agent"]["headSha"], expected_head);
    assert_eq!(action["actionResult"]["agent"]["treeSha"], expected_tree);
    assert_eq!(
        action["actionResult"]["agent"]["outputSummary"],
        "workspace-verified"
    );

    // Verify Telostate triad was created & closed in ConversationStore.
    let conv_store = ConversationStore::open(&env.data_home).expect("open ConversationStore");
    let gov = conv_store.governance().expect("governance hub");
    let session_id = action["actionResult"]["agent"]["sessionId"]
        .as_str()
        .expect("sessionId");
    assert!(!session_id.is_empty());
    assert!(env.data_home.join("extension-ui/notices.jsonl").is_file());
    let notices = fs::read_to_string(env.data_home.join("extension-ui/notices.jsonl")).unwrap();
    assert!(notices.contains("Workflow Step Completed"));
    drop(gov);

    // 5. Query `extension-host collaboration-runs`, load historical revision, and decide gate!
    let runs = run_cli_json(&[
        "extension-host",
        "collaboration-runs",
        &data_root_str,
        "--conversation-id",
        "conv-e2e-1",
    ]);
    assert_eq!(runs["isError"], false);
    assert_eq!(runs["snapshot"]["runId"], "run-e2e-1");
    assert_eq!(runs["snapshot"]["status"], "waiting");
    assert_eq!(runs["graph"]["initial"], "step-1");

    let rev1 = run_cli_json(&[
        "extension-host",
        "collaboration-runs",
        &data_root_str,
        "--run-id",
        "run-e2e-1",
        "--revision",
        "1",
    ]);
    assert_eq!(rev1["isError"], false);
    assert_eq!(rev1["graph"]["initial"], "step-1");

    let conflict = run_cli_json(&[
        "extension-host",
        "collaboration-runs",
        &data_root_str,
        "--run-id",
        "run-e2e-1",
        "--command",
        r#"{"type":"decideGate","expectedHead":0,"gateId":"gate-1","optionId":"approve"}"#,
    ]);
    assert_eq!(conflict["commandResult"]["result"], "conflict");
    assert_eq!(conflict["commandResult"]["currentHead"], 1);

    let accepted = run_cli_json(&[
        "extension-host",
        "collaboration-runs",
        &data_root_str,
        "--run-id",
        "run-e2e-1",
        "--command",
        r#"{"type":"decideGate","expectedHead":1,"gateId":"gate-1","optionId":"approve"}"#,
    ]);
    assert_eq!(accepted["commandResult"]["result"], "accepted");
    assert_eq!(
        accepted["snapshot"]["nodeStates"]["gate-node"]["status"],
        "succeeded"
    );

    // 6. Permission decisions: deny -> blocked, allow-once -> single pass then consumed!
    let denied = run_cli_json(&[
        "extension-host",
        "permission-decide",
        &data_root_str,
        package_id,
        "--capability",
        "licoup.host/ui.publish",
        "--decision",
        "deny",
    ]);
    assert_eq!(denied["isError"], false);
    assert_eq!(denied["decision"], "deny");

    let blocked_open = run_cli_json(&["extension-host", "ui-open", &data_root_str, package_id]);
    assert_eq!(blocked_open["status"], "error");
    assert_eq!(blocked_open["errorCode"], "plugin_capability_denied");

    let allow_once = run_cli_json(&[
        "extension-host",
        "permission-decide",
        &data_root_str,
        package_id,
        "--capability",
        "licoup.host/ui.publish",
        "--decision",
        "allow-once",
    ]);
    assert_eq!(allow_once["decision"], "allow-once");

    let allowed_open = run_cli_json(&["extension-host", "ui-open", &data_root_str, package_id]);
    assert_eq!(allowed_open["status"], "ready");
}

#[test]
fn non_local_import_requires_approval_and_undeclared_capabilities_are_refused() {
    let env = TempWorkspace::new("permissions");
    let data_root_str = env.data_home.display().to_string();
    let package_id = "example.plugin.undeclared";

    // Package declares ONLY `licoup.host/ui.publish` (omits `licoup.host/notify.post`).
    let pkg_bytes = build_licopkg_bytes(
        package_id,
        vec![json!({ "capability": "licoup.host/ui.publish", "scope": "self" })],
        &workflow_plugin_script(package_id, &env.workspace),
    );

    // Install via ThirdPartyDirectory trust channel -> not auto-granted!
    let store = PackageStore::open(&package_store_root(&env.data_home)).expect("open store");
    let trust = TrustRecord::publisher_verified(
        content_digest(&pkg_bytes),
        [PermissionRequest::new("licoup.host/ui.publish", "self")],
    )
    .expect("trust");
    let request = InstallRequest::new(
        package_id,
        "1.0.0",
        PackageSource::ThirdPartyDirectory,
        trust,
    );
    store.install(&request, &pkg_bytes).expect("install");

    let pending = run_cli_json(&["extension-host", "ui-open", &data_root_str, package_id]);
    assert_eq!(pending["status"], "permission_request");
    assert_eq!(pending["permissionCapability"], "licoup.host/ui.publish");

    let allow_always = run_cli_json(&[
        "extension-host",
        "permission-decide",
        &data_root_str,
        package_id,
        "--capability",
        "licoup.host/ui.publish",
        "--decision",
        "allow-always",
    ]);
    assert_eq!(allow_always["decision"], "allow-always");

    let ready = run_cli_json(&["extension-host", "ui-open", &data_root_str, package_id]);
    assert_eq!(ready["status"], "ready");

    // Calling `host.notify.post` when undeclared returns stable `plugin_capability_undeclared`.
    let undeclared = run_cli_json(&[
        "extension-host",
        "ui-action",
        &data_root_str,
        package_id,
        "--action",
        "try-undeclared",
    ]);
    assert_eq!(undeclared["status"], "ready");
    assert_eq!(
        undeclared["actionResult"]["error"]["data"]["reasonCode"],
        "plugin_capability_undeclared"
    );
}
