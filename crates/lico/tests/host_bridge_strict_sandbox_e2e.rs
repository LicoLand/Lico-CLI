//! Real-device integration tests for Option-2 strict sandbox enforcement,
//! C14 `host.custody.*` & `host.peer.*` mediation, high-risk grant scoping by
//! `(pluginId, version, digest, capability)`, digest-change invalidation, and
//! controlled `startup` resident plugin activation/teardown.

#![cfg(target_os = "macos")]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use lico::platform::extension_host::isolation::IsolationMode;
use lico::platform::extension_host::{HostBridgeSupervisor, PermissionDecisionKind};
use lico::platform::extension_packages::{
    InstallRequest, PackageStore, TrustRecord, content_digest, running_client_version,
};
use lico_extension_contracts::deployment::PackageSource;
use lico_extension_contracts::host_bridge::UiActionRequest;
use lico_extension_contracts::manifest::PermissionRequest;
use lico_extension_contracts::profile;
use lico_extension_contracts::wire;
use lico_foundation::platform::paths::package_store_root;
use serde_json::{Value, json};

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

fn build_package_bytes(
    package_id: &str,
    version: &str,
    activation: &str,
    sentinel_path: &Path,
) -> Vec<u8> {
    let manifest = json!({
        "schema": wire::MANIFEST,
        "id": package_id,
        "version": version,
        "displayName": "Strict Sandbox Probe",
        "hostProtocol": { "major": 1, "minimumMinor": 0 },
        "compatibility": { "clientVersions": covering_client_versions() },
        "profiles": [
            { "id": "host-bridge", "major": 1 },
            { "id": "declarative-ui", "major": 1 }
        ],
        "runtime": {
            "mode": "process",
            "entry": "bin/probe-plugin",
            "runtimeRef": "user:python3"
        },
        "activation": activation,
        "requires": [],
        "optionalRequires": [],
        "permissions": [
            { "capability": profile::CAPABILITY_HOST_UI_PUBLISH, "scope": "self" },
            { "capability": profile::CAPABILITY_HOST_CUSTODY_ACCESS, "scope": "self" },
            { "capability": profile::CAPABILITY_HOST_PEER_HANDOFF, "scope": "self" },
            { "capability": profile::CAPABILITY_HOST_CARRIER_BACKGROUND, "scope": "self" }
        ],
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
        "title": "Strict Probe",
        "requiredProfile": "host-bridge",
        "resourceRef": "ui/page.json",
        "resourceFormat": "licoup.ui.page-resource.v1"
    });
    let static_page = json!({
        "schema": "licoup.ui.page-resource.v1",
        "pluginId": package_id,
        "generation": 1,
        "title": "Strict Probe",
        "badgeCount": 0,
        "sections": []
    });
    let script = format!(
        r#"#!/usr/bin/env python3
import base64, json, os, sys

PLUGIN_ID = {package_id:?}
SENTINEL = {sentinel:?}
NEXT_ID = 1

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_host(method, params):
    global NEXT_ID
    cid = NEXT_ID
    NEXT_ID += 1
    send({{"jsonrpc": "2.0", "id": cid, "method": method, "params": params}})
    while True:
        line = sys.stdin.readline()
        if not line:
            raise RuntimeError("eof")
        msg = json.loads(line)
        if msg.get("id") == cid and "method" not in msg:
            return msg

def page(gen=1):
    return {{
        "schema": "licoup.ui.page-resource.v1",
        "pluginId": PLUGIN_ID,
        "generation": gen,
        "title": "Strict Probe",
        "badgeCount": gen,
        "sections": []
    }}

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method")
    params = req.get("params") or {{}}
    if method == "extension.initialize":
        send({{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "protocol": {{"major": 1, "minimumMinor": 0}},
                "profiles": ["host-bridge", "declarative-ui"],
                "methods": ["extension.initialize", "extension.ready", "extension.shutdown", "ui.describe", "ui.action"]
            }}
        }})
    elif method == "extension.ready":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"ready": True}}}})
    elif method == "extension.shutdown":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"stopped": True}}}})
        break
    elif method == "ui.describe":
        send({{"jsonrpc": "2.0", "id": rid, "result": {{"pid": os.getpid(), "home": os.environ.get("HOME", ""), "page": page(1)}}}})
    elif method == "ui.action":
        action = params.get("actionId")
        if action == "sandbox-probe":
            blocked = False
            err_name = ""
            try:
                with open(SENTINEL, "r") as f:
                    f.read()
            except Exception as exc:
                blocked = isinstance(exc, PermissionError)
                err_name = type(exc).__name__
            send({{"jsonrpc": "2.0", "id": rid, "result": {{
                "pid": os.getpid(),
                "home": os.environ.get("HOME", ""),
                "cwd": os.getcwd(),
                "outsideReadBlocked": blocked,
                "error": err_name,
                "page": page(2)
            }}}})
        elif action == "custody-roundtrip":
            s_b64 = base64.urlsafe_b64encode(b"secret-alpha").decode().rstrip("=")
            w_b64 = base64.urlsafe_b64encode(b"wrong").decode().rstrip("=")
            r_set = call_host("host.custody.set", {{"ref": "device.key", "secretBase64": s_b64}})
            if "error" in r_set:
                send({{"jsonrpc": "2.0", "id": rid, "result": {{"error": r_set["error"]}}}})
                continue
            r_get = call_host("host.custody.get", {{"ref": "device.key"}})
            r_sia = call_host("host.custody.setIfAbsent", {{"ref": "device.key", "secretBase64": w_b64}})
            r_dim_miss = call_host("host.custody.deleteIfMatches", {{"ref": "device.key", "expectedBase64": w_b64}})
            r_dim_hit = call_host("host.custody.deleteIfMatches", {{"ref": "device.key", "expectedBase64": s_b64}})
            r_get_after = call_host("host.custody.get", {{"ref": "device.key"}})
            send({{"jsonrpc": "2.0", "id": rid, "result": {{
                "pid": os.getpid(),
                "set": r_set.get("result"),
                "get": r_get.get("result"),
                "setIfAbsent": r_sia.get("result"),
                "deleteIfMatchesMiss": r_dim_miss.get("result"),
                "deleteIfMatchesHit": r_dim_hit.get("result"),
                "getAfter": r_get_after.get("result"),
                "page": page(3)
            }}}})
        elif action == "peer-roundtrip":
            r_status = call_host("host.peer.status", {{}})
            if "error" in r_status:
                send({{"jsonrpc": "2.0", "id": rid, "result": {{"error": r_status["error"]}}}})
                continue
            rev0 = r_status["result"]["revision"]
            r_sync = call_host("host.peer.syncCoordination", {{
                "expectedRevision": rev0,
                "autoTakeoverByLicoup": True,
                "updatedBy": "licoup-plugin"
            }})
            rev1 = r_sync["result"]["revision"]
            r_to_plugin = call_host("host.peer.requestHandoff", {{
                "targetOwner": "licoup-plugin",
                "expectedRevision": rev1,
                "drain": True,
                "requestedBy": "licoup-plugin"
            }})
            rev2 = r_to_plugin["result"]["revision"]
            r_to_standalone = call_host("host.peer.requestHandoff", {{
                "targetOwner": "standalone",
                "expectedRevision": rev2,
                "drain": True,
                "requestedBy": "standalone"
            }})
            send({{"jsonrpc": "2.0", "id": rid, "result": {{
                "pid": os.getpid(),
                "status": r_status.get("result"),
                "sync": r_sync.get("result"),
                "toPlugin": r_to_plugin.get("result"),
                "toStandalone": r_to_standalone.get("result"),
                "page": page(4)
            }}}})
        else:
            send({{"jsonrpc": "2.0", "id": rid, "result": {{"ok": True, "pid": os.getpid(), "page": page(5)}}}})
"#,
        sentinel = sentinel_path.display().to_string(),
    );

    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let opts = zip::write::SimpleFileOptions::default();
        let exec_opts = opts.unix_permissions(0o755);
        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(serde_json::to_vec_pretty(&manifest).unwrap().as_slice())
            .unwrap();
        zip.start_file("ui/page-contribution.json", opts).unwrap();
        zip.write_all(
            serde_json::to_vec_pretty(&page_contribution)
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        zip.start_file("ui/page.json", opts).unwrap();
        zip.write_all(serde_json::to_vec_pretty(&static_page).unwrap().as_slice())
            .unwrap();
        zip.start_file("bin/probe-plugin", exec_opts).unwrap();
        zip.write_all(script.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

fn install_local_pkg(store: &PackageStore, package_id: &str, version: &str, bytes: &[u8]) {
    let perms = [
        PermissionRequest::new(profile::CAPABILITY_HOST_UI_PUBLISH, "self"),
        PermissionRequest::new(profile::CAPABILITY_HOST_CUSTODY_ACCESS, "self"),
        PermissionRequest::new(profile::CAPABILITY_HOST_PEER_HANDOFF, "self"),
        PermissionRequest::new(profile::CAPABILITY_HOST_CARRIER_BACKGROUND, "self"),
    ];
    let trust = TrustRecord::local_approved(content_digest(bytes), perms).expect("trust");
    let req = InstallRequest::new(package_id, version, PackageSource::LocalImport, trust);
    store.install(&req, bytes).expect("install");
}

#[test]
fn strict_sandbox_custody_peer_digest_invalidation_and_resident_startup() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_home = temp.path().join("data-home");
    fs::create_dir_all(&data_home).unwrap();
    fs::set_permissions(&data_home, fs::Permissions::from_mode(0o700)).unwrap();
    let sentinel = temp.path().join("outside-secret.txt");
    fs::write(&sentinel, "do-not-read").unwrap();

    let package_id = "io.example.strict-probe";
    let store = PackageStore::open(&package_store_root(&data_home)).expect("open store");
    let pkg_v1 = build_package_bytes(package_id, "1.0.0", "startup", &sentinel);
    install_local_pkg(&store, package_id, "1.0.0", &pkg_v1);

    let sup =
        HostBridgeSupervisor::open(&data_home, IsolationMode::Restricted).expect("supervisor");

    // 1. Seatbelt confinement holds even for LocalImport + LocalApproved.
    let probe = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "sandbox-probe".to_owned(),
                ..Default::default()
            },
        )
        .expect("sandbox probe");
    assert_eq!(probe.status, "ready", "unexpected probe: {probe:?}");
    assert_eq!(probe.action_result["outsideReadBlocked"], true);
    let home = probe.action_result["home"].as_str().unwrap();
    let cwd = probe.action_result["cwd"].as_str().unwrap();
    assert_eq!(home, cwd, "HOME must equal write_root under Option-2");
    assert!(home.starts_with(data_home.canonicalize().unwrap().to_str().unwrap()));

    // 2. Ungranted high-risk `host.custody.*` and `host.peer.*` are default-deny with riskTier=high.
    let ungranted_custody = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "custody-roundtrip".to_owned(),
                ..Default::default()
            },
        )
        .expect("ungranted custody");
    assert_eq!(ungranted_custody.status, "permission_request");
    assert_eq!(
        ungranted_custody.permission_capability.as_deref(),
        Some(profile::CAPABILITY_HOST_CUSTODY_ACCESS)
    );
    assert_eq!(ungranted_custody.permission_risk_tier, Some("high"));

    let ungranted_peer = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "peer-roundtrip".to_owned(),
                ..Default::default()
            },
        )
        .expect("ungranted peer");
    assert_eq!(ungranted_peer.status, "permission_request");
    assert_eq!(
        ungranted_peer.permission_capability.as_deref(),
        Some(profile::CAPABILITY_HOST_PEER_HANDOFF)
    );
    assert_eq!(ungranted_peer.permission_risk_tier, Some("high"));

    // 3. Resident startup does NOT launch before grants AND autoTakeoverByLicoup=true.
    let before = sup.reconcile_resident_plugins().expect("reconcile before");
    assert!(before.plugins.is_empty());

    // 4. Grant high-risk capabilities explicitly for v1.0.0 digest.
    for cap in [
        profile::CAPABILITY_HOST_CUSTODY_ACCESS,
        profile::CAPABILITY_HOST_PEER_HANDOFF,
        profile::CAPABILITY_HOST_CARRIER_BACKGROUND,
    ] {
        let rec = sup
            .decide_permission(package_id, cap, PermissionDecisionKind::AllowAlways)
            .expect("grant");
        assert_eq!(rec.risk_tier, "high");
        assert_eq!(rec.package_version, "1.0.0");
    }

    // 5. Full `host.custody.*` roundtrip works through host mediation.
    let custody_ok = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "custody-roundtrip".to_owned(),
                ..Default::default()
            },
        )
        .expect("custody ok");
    assert_eq!(custody_ok.status, "ready");
    assert_eq!(custody_ok.action_result["set"]["ok"], true);
    assert_eq!(custody_ok.action_result["get"]["found"], true);
    assert_eq!(custody_ok.action_result["setIfAbsent"]["stored"], false);
    assert_eq!(
        custody_ok.action_result["deleteIfMatchesMiss"]["deleted"],
        false
    );
    assert_eq!(
        custody_ok.action_result["deleteIfMatchesHit"]["deleted"],
        true
    );
    assert_eq!(custody_ok.action_result["getAfter"]["found"], false);

    // 6. Full `host.peer.*` roundtrip works through host mediation.
    let peer_ok = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "peer-roundtrip".to_owned(),
                ..Default::default()
            },
        )
        .expect("peer ok");
    assert_eq!(peer_ok.status, "ready");
    assert_eq!(peer_ok.action_result["sync"]["autoTakeoverByLicoup"], true);
    assert_eq!(
        peer_ok.action_result["toPlugin"]["transition"],
        "none->licoup-plugin"
    );
    assert_eq!(
        peer_ok.action_result["toStandalone"]["transition"],
        "licoup-plugin->standalone"
    );

    // 7. Controlled `startup` activation spawns one resident PID that survives ui_open & ui_action.
    let active = sup.reconcile_resident_plugins().expect("reconcile active");
    assert_eq!(active.plugins.len(), 1);
    let resident_pid = active.plugins[0].pid.expect("resident pid");
    assert_eq!(active.plugins[0].state, "active");

    let open_res = sup.ui_open(package_id, None).expect("resident ui_open");
    assert_eq!(open_res.status, "ready");
    let act_res = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "noop".to_owned(),
                ..Default::default()
            },
        )
        .expect("resident ui_action");
    assert_eq!(act_res.status, "ready");
    assert_eq!(
        act_res.action_result["pid"].as_u64(),
        Some(resident_pid as u64),
        "ui_action must reuse resident session without killing it"
    );

    // 8. Revoking a high-risk grant immediately stops the resident plugin.
    let _ = sup
        .decide_permission(
            package_id,
            profile::CAPABILITY_HOST_CUSTODY_ACCESS,
            PermissionDecisionKind::Deny,
        )
        .expect("revoke");
    let status_after_revoke = sup.resident_status().expect("resident status");
    assert!(
        status_after_revoke
            .plugins
            .iter()
            .all(|p| p.state != "active"),
        "revoking high-risk grant must stop resident session: {status_after_revoke:?}"
    );

    // 9. Version/digest change invalidates prior `allow-always` grants (fail closed).
    let pkg_v2 = build_package_bytes(package_id, "1.0.1", "startup", &sentinel);
    install_local_pkg(&store, package_id, "1.0.1", &pkg_v2);
    let after_upgrade = sup
        .ui_action(
            package_id,
            None,
            UiActionRequest {
                action_id: "peer-roundtrip".to_owned(),
                ..Default::default()
            },
        )
        .expect("peer after upgrade");
    assert_eq!(
        after_upgrade.status, "permission_request",
        "upgraded version/digest must invalidate previous allow-always grant"
    );
    assert_eq!(after_upgrade.permission_risk_tier, Some("high"));

    let _ = Value::Null;
    sup.shutdown_resident_plugins();
}
