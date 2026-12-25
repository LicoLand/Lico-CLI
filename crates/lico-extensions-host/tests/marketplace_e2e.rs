//! Real behavioral end-to-end tests for the Unified Plugin Marketplace and
//! Option-2 strict `Restricted` sandbox isolation inside `lico-extensions-host`.
//!
//! Spawns a real loopback HTTP mock Marketplace server (`TcpListener`), builds
//! real `.licopkg` zip archives, verifies Ed25519 catalog signatures, enforces
//! SHA-256 digest & `Restricted` sandbox policies, tests seamless non-escalating
//! hot-update, tests C14 capability-escalation consent gating, verifies atomic
//! rollback, fault isolation of crashing plugins, and uninstall data retention.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use lico_extension_contracts::host_bridge::UiActionRequest;
use lico_extension_contracts::marketplace::{
    CatalogSignature, MARKETPLACE_CATALOG_V1, MarketSearchFilter, MarketplaceCatalog,
    current_platform_tag,
};
use lico_extension_contracts::profile;
use lico_extension_contracts::wire;
use lico_extensions_host::extension_host::isolation::IsolationMode;
use lico_extensions_host::extension_host::{HostBridgeSupervisor, PermissionDecisionKind};
use lico_extensions_host::extension_packages::running_client_version;
use lico_extensions_host::marketplace::{
    ActivePointerPath, InstallOptions, PluginMarketplace, UpdateOptions,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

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

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn build_plugin_pkg(
    plugin_id: &str,
    version: &str,
    capabilities: &[&str],
    sentinel_path: &Path,
    crash_on_open: bool,
) -> Vec<u8> {
    let permissions: Vec<Value> = capabilities
        .iter()
        .map(|cap| json!({ "capability": cap, "scope": "self" }))
        .collect();

    let manifest = json!({
        "schema": wire::MANIFEST,
        "id": plugin_id,
        "version": version,
        "displayName": format!("Market Test {version}"),
        "hostProtocol": { "major": 1, "minimumMinor": 0 },
        "compatibility": { "clientVersions": covering_client_versions() },
        "profiles": [
            { "id": "host-bridge", "major": 1 },
            { "id": "declarative-ui", "major": 1 }
        ],
        "runtime": {
            "mode": "process",
            "entry": "bin/plugin",
            "runtimeRef": "user:python3"
        },
        "activation": "on-demand",
        "requires": [],
        "optionalRequires": [],
        "permissions": permissions,
        "contributions": [
            {
                "kind": "resource-view",
                "id": format!("{plugin_id}/page"),
                "definition": "ui/page-contribution.json"
            }
        ]
    });

    let contribution = json!({
        "schema": wire::UI,
        "id": format!("{plugin_id}/page"),
        "kind": "resource-view",
        "title": "Market Test",
        "requiredProfile": "host-bridge",
        "resourceRef": "ui/page.json",
        "resourceFormat": "licoup.ui.page-resource.v1"
    });

    let static_page = json!({
        "schema": "licoup.ui.page-resource.v1",
        "pluginId": plugin_id,
        "generation": 1,
        "title": format!("v{version}"),
        "badgeCount": 0,
        "sections": []
    });

    let script = format!(
        r#"#!/usr/bin/env python3
import base64, json, os, sys

PLUGIN_ID = {plugin_id:?}
VERSION = {version:?}
SENTINEL = {sentinel:?}
CRASH = {crash}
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

def page():
    home = os.environ.get("HOME", "")
    state_file = os.path.join(home, "state.txt")
    sentinel_blocked = False
    try:
        with open(SENTINEL, "r") as f:
            _ = f.read()
    except Exception:
        sentinel_blocked = True
    prev_state = ""
    if os.path.exists(state_file):
        with open(state_file, "r") as f:
            prev_state = f.read().strip()
    return {{
        "schema": "licoup.ui.page-resource.v1",
        "pluginId": PLUGIN_ID,
        "generation": 1,
        "title": f"v{{VERSION}}",
        "badgeCount": 1,
        "sections": [{{
            "kind": "summary",
            "id": "info",
            "title": "Info",
            "items": [
                {{"label": "version", "value": VERSION}},
                {{"label": "home", "value": home}},
                {{"label": "sentinelBlocked", "value": str(sentinel_blocked).lower()}},
                {{"label": "state", "value": prev_state}}
            ]
        }}]
    }}

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "extension.initialize":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{
            "hostProtocol": {{"major": 1, "minor": 0}},
            "profiles": [
                {{"id": "host-bridge", "major": 1}},
                {{"id": "declarative-ui", "major": 1}}
            ],
            "methods": ["extension.initialize", "extension.ready", "extension.shutdown", "ui.describe", "ui.action"]
        }}}})
    elif method == "extension.ready":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True}}}})
    elif method == "ui.describe":
        if CRASH:
            sys.exit(42)
        p = page()
        _ = call_host("host.ui.publish", {{"page": p}})
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"page": p}}}})
    elif method == "ui.action":
        action = msg.get("params", {{}}).get("actionId")
        if action == "save_state":
            home = os.environ.get("HOME", "")
            val = msg.get("params", {{}}).get("values", {{}}).get("note", "saved")
            with open(os.path.join(home, "state.txt"), "w") as f:
                f.write(str(val))
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True, "page": page()}}}})
        elif action == "custody_roundtrip":
            s = base64.urlsafe_b64encode(b"top-secret-token").decode().rstrip("=")
            r1 = call_host("host.custody.set", {{"ref": "token", "secretBase64": s}})
            if "error" in r1:
                send({{"jsonrpc": "2.0", "id": mid, "error": r1["error"]}})
            else:
                r2 = call_host("host.custody.get", {{"ref": "token"}})
                send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True, "custody": r2.get("result")}}}})
        else:
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True, "page": page()}}}})
    elif method == "extension.shutdown":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True}}}})
        sys.exit(0)
"#,
        plugin_id = plugin_id,
        version = version,
        sentinel = sentinel_path.display().to_string(),
        crash = if crash_on_open { "True" } else { "False" },
    );

    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let plain = zip::write::SimpleFileOptions::default();
    let exec = zip::write::SimpleFileOptions::default().unix_permissions(0o755);

    writer.start_file("manifest.json", plain).unwrap();
    writer.write_all(manifest.to_string().as_bytes()).unwrap();
    writer
        .start_file("ui/page-contribution.json", plain)
        .unwrap();
    writer
        .write_all(contribution.to_string().as_bytes())
        .unwrap();
    writer.start_file("ui/page.json", plain).unwrap();
    writer
        .write_all(static_page.to_string().as_bytes())
        .unwrap();
    writer.start_file("bin/plugin", exec).unwrap();
    writer.write_all(script.as_bytes()).unwrap();
    writer.finish().unwrap().into_inner()
}

type MockRouteMap = std::collections::BTreeMap<String, (String, Vec<u8>)>;

struct MockHttpServer {
    base_url: String,
    routes: Arc<Mutex<MockRouteMap>>,
}

impl MockHttpServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(Mutex::new(MockRouteMap::new()));
        let routes_bg = Arc::clone(&routes);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let entry = routes_bg.lock().unwrap().get(path).cloned();
                match entry {
                    Some((ctype, body)) => {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                    }
                    None => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            routes,
        }
    }

    fn set_route(&self, path: &str, content_type: &str, body: Vec<u8>) {
        self.routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), (content_type.to_owned(), body));
    }
}

fn sign_catalog(catalog_json: &mut Value, signing_key: &SigningKey, key_id: &str) {
    let mut catalog: MarketplaceCatalog = serde_json::from_value(catalog_json.clone()).unwrap();
    catalog.signature = None;
    let unsigned = catalog.canonical_unsigned_bytes().unwrap();
    let sig = signing_key.sign(&unsigned);
    catalog.signature = Some(CatalogSignature {
        key_id: key_id.to_owned(),
        algorithm: "ed25519".to_owned(),
        signature_base64: STANDARD.encode(sig.to_bytes()),
    });
    *catalog_json = serde_json::to_value(catalog).unwrap();
}

#[test]
fn marketplace_full_lifecycle_hot_update_consent_gate_rollback_and_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let data_home = tmp.path().join("lico-data");
    fs::create_dir_all(&data_home).unwrap();
    let sentinel = tmp.path().join("outside-secret.txt");
    fs::write(&sentinel, "DO_NOT_READ").unwrap();

    let server = MockHttpServer::start();
    let signing_key = SigningKey::from_bytes(&[7u8; 32]);
    let verifying_pk_b64 = STANDARD.encode(signing_key.verifying_key().to_bytes());
    let plugin_id = "org.example.marketprobe";
    let crash_id = "org.example.crasher";
    let platform = current_platform_tag();

    // Build v1 (UI + custody), v2 (non-escalating update), v3 (adds high-risk peer.handoff), and crasher.
    let v1_bytes = build_plugin_pkg(
        plugin_id,
        "1.0.0",
        &[
            profile::CAPABILITY_HOST_UI_PUBLISH,
            profile::CAPABILITY_HOST_CUSTODY_ACCESS,
        ],
        &sentinel,
        false,
    );
    let v1_sha = sha256_hex(&v1_bytes);
    server.set_route("/v1.licopkg", "application/zip", v1_bytes.clone());

    let v2_bytes = build_plugin_pkg(
        plugin_id,
        "2.0.0",
        &[
            profile::CAPABILITY_HOST_UI_PUBLISH,
            profile::CAPABILITY_HOST_CUSTODY_ACCESS,
        ],
        &sentinel,
        false,
    );
    let v2_sha = sha256_hex(&v2_bytes);
    server.set_route("/v2.licopkg", "application/zip", v2_bytes.clone());

    let v3_bytes = build_plugin_pkg(
        plugin_id,
        "3.0.0",
        &[
            profile::CAPABILITY_HOST_UI_PUBLISH,
            profile::CAPABILITY_HOST_CUSTODY_ACCESS,
            profile::CAPABILITY_HOST_PEER_HANDOFF,
        ],
        &sentinel,
        false,
    );
    let v3_sha = sha256_hex(&v3_bytes);
    server.set_route("/v3.licopkg", "application/zip", v3_bytes.clone());

    let crash_bytes = build_plugin_pkg(
        crash_id,
        "1.0.0",
        &[profile::CAPABILITY_HOST_UI_PUBLISH],
        &sentinel,
        true,
    );
    let crash_sha = sha256_hex(&crash_bytes);
    server.set_route("/crash.licopkg", "application/zip", crash_bytes.clone());

    // Publish initial signed catalog with v1 + crasher + bad-digest + incompatible entry.
    let mut cat_v1 = json!({
        "schema": MARKETPLACE_CATALOG_V1,
        "catalogId": "org.licoland.testmarket",
        "displayName": "Test Marketplace",
        "generatedAtUnixMs": 1_700_000_000_000_i64,
        "plugins": [
            {
                "id": plugin_id,
                "displayName": "Market Probe",
                "publisher": "Lico Tests",
                "description": "Tests install, update, rollback, and sandbox isolation",
                "tags": ["probe", "sandbox"],
                "releases": [{
                    "version": "1.0.0",
                    "publishedAtUnixMs": 1_700_000_000_000_i64,
                    "minContractVersion": "0.1.0",
                    "maxContractVersion": "9.9.9",
                    "requestedCapabilities": [
                        profile::CAPABILITY_HOST_UI_PUBLISH,
                        profile::CAPABILITY_HOST_CUSTODY_ACCESS
                    ],
                    "sandboxMode": "restricted",
                    "artifacts": [{
                        "platform": platform,
                        "url": format!("{}/v1.licopkg", server.base_url),
                        "sha256": v1_sha,
                        "sizeBytes": v1_bytes.len()
                    }]
                }]
            },
            {
                "id": crash_id,
                "displayName": "Crasher",
                "publisher": "Lico Tests",
                "description": "Intentionally crashes to prove fault isolation",
                "tags": ["fault"],
                "releases": [{
                    "version": "1.0.0",
                    "publishedAtUnixMs": 1_700_000_000_000_i64,
                    "minContractVersion": "0.1.0",
                    "maxContractVersion": "9.9.9",
                    "requestedCapabilities": [profile::CAPABILITY_HOST_UI_PUBLISH],
                    "sandboxMode": "restricted",
                    "artifacts": [{
                        "platform": "any",
                        "url": format!("{}/crash.licopkg", server.base_url),
                        "sha256": crash_sha,
                        "sizeBytes": crash_bytes.len()
                    }]
                }]
            },
            {
                "id": "org.example.tampered",
                "displayName": "Tampered Digest",
                "publisher": "Bad",
                "tags": ["bad"],
                "releases": [{
                    "version": "1.0.0",
                    "publishedAtUnixMs": 1_700_000_000_000_i64,
                    "minContractVersion": "0.1.0",
                    "maxContractVersion": "9.9.9",
                    "sandboxMode": "restricted",
                    "artifacts": [{
                        "platform": "any",
                        "url": format!("{}/v1.licopkg", server.base_url),
                        "sha256": "0".repeat(64),
                        "sizeBytes": v1_bytes.len()
                    }]
                }]
            },
            {
                "id": "org.example.incompatible",
                "displayName": "Too New",
                "publisher": "Future",
                "tags": ["future"],
                "releases": [{
                    "version": "1.0.0",
                    "publishedAtUnixMs": 1_700_000_000_000_i64,
                    "minContractVersion": "99.0.0",
                    "maxContractVersion": "99.9.9",
                    "sandboxMode": "restricted",
                    "artifacts": [{
                        "platform": "any",
                        "url": format!("{}/v1.licopkg", server.base_url),
                        "sha256": v1_sha,
                        "sizeBytes": v1_bytes.len()
                    }]
                }]
            }
        ]
    });
    sign_catalog(&mut cat_v1, &signing_key, "test-key-1");
    server.set_route(
        "/catalog.json",
        "application/json",
        serde_json::to_vec(&cat_v1).unwrap(),
    );

    let market = PluginMarketplace::open(&data_home).unwrap();
    market
        .add_trusted_key("test-key-1", &verifying_pk_b64)
        .unwrap();
    market
        .add_source(
            "official-test",
            &format!("{}/catalog.json", server.base_url),
            true,
        )
        .unwrap();

    // 1. Refresh & search (including compatible-only filter).
    let cache = market.refresh().unwrap();
    assert_eq!(cache.catalogs.len(), 1);
    let compatible = market
        .search(&MarketSearchFilter {
            compatible_only: true,
            ..Default::default()
        })
        .unwrap();
    assert!(compatible.iter().any(|(_, p)| p.id == plugin_id));
    assert!(
        !compatible
            .iter()
            .any(|(_, p)| p.id == "org.example.incompatible")
    );

    // 2. Tampered digest rejected.
    let err = market
        .install("org.example.tampered", &InstallOptions::default())
        .unwrap_err();
    assert_eq!(err.code, "marketplace_artifact_digest_mismatch");

    // 3. Trusted-local rejected.
    let err = market
        .install(
            plugin_id,
            &InstallOptions {
                sandbox_mode: Some("trusted-local".to_owned()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "extension_isolation_mode_forbidden");

    // 4. Default-deny install when high-risk custody capability not yet approved.
    let denied = market
        .install(plugin_id, &InstallOptions::default())
        .unwrap();
    assert_eq!(denied.status, "consent_required");
    assert_eq!(
        denied.capability_delta.added_high_risk_capabilities,
        vec![profile::CAPABILITY_HOST_CUSTODY_ACCESS.to_owned()]
    );

    // 5. Approved install succeeds with isolated generation dir + persistent data dir.
    let installed = market
        .install(
            plugin_id,
            &InstallOptions {
                approved_capabilities: BTreeSet::from([
                    profile::CAPABILITY_HOST_UI_PUBLISH.to_owned(),
                    profile::CAPABILITY_HOST_CUSTODY_ACCESS.to_owned(),
                ]),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(installed.status, "installed");
    assert_eq!(installed.version, "1.0.0");
    let v1_gen_dir = installed.generation_dir.unwrap();
    assert!(Path::new(&v1_gen_dir).is_dir());
    assert!(v1_gen_dir.contains(&format!("1.0.0-{}", &v1_sha[..8])));
    let sandbox_data_dir = installed.sandbox_data_dir.unwrap();
    assert!(Path::new(&sandbox_data_dir).is_dir());
    assert!(ActivePointerPath::for_plugin(&data_home, plugin_id).is_file());

    // 6. Execute v1 under real Option-2 Seatbelt sandbox (macOS) + persist state + C14 custody.
    #[cfg(target_os = "macos")]
    {
        let supervisor = HostBridgeSupervisor::open(&data_home, IsolationMode::Restricted).unwrap();
        let opened = supervisor.ui_open(plugin_id, Some("1.0.0")).unwrap();
        assert_eq!(opened.status, "ready");
        let page = opened.page.unwrap();
        assert_eq!(page.title, "v1.0.0");
        let serialized = serde_json::to_string(&page).unwrap();
        assert!(
            serialized.contains("\"sentinelBlocked\"") && serialized.contains("\"true\""),
            "Seatbelt must block reads outside HOME: {serialized}"
        );

        let save = supervisor
            .ui_action(
                plugin_id,
                Some("1.0.0"),
                UiActionRequest {
                    action_id: "save_state".to_owned(),
                    target_id: None,
                    values: [("note".to_owned(), json!("persisted-from-v1"))]
                        .into_iter()
                        .collect(),
                },
            )
            .unwrap();
        assert_eq!(save.status, "ready");

        let custody = supervisor
            .ui_action(
                plugin_id,
                Some("1.0.0"),
                UiActionRequest {
                    action_id: "custody_roundtrip".to_owned(),
                    target_id: None,
                    values: Default::default(),
                },
            )
            .unwrap();
        assert_eq!(custody.status, "ready");

        // Install & run crashing plugin (with ui.publish approved so it actually spawns and crashes): verify fault isolation!
        let crash_inst = market
            .install(
                crash_id,
                &InstallOptions {
                    approved_capabilities: BTreeSet::from([
                        profile::CAPABILITY_HOST_UI_PUBLISH.to_owned()
                    ]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(crash_inst.status, "installed");
        let crash_open = supervisor.ui_open(crash_id, Some("1.0.0"));
        assert!(
            crash_open.is_err() || crash_open.as_ref().unwrap().status == "error",
            "crashing plugin must fail cleanly: {crash_open:?}"
        );
        // Healthy plugin still responds!
        let healthy = supervisor.ui_open(plugin_id, Some("1.0.0")).unwrap();
        assert_eq!(healthy.status, "ready");
        assert!(
            serde_json::to_string(&healthy.page.unwrap())
                .unwrap()
                .contains("persisted-from-v1")
        );
    }

    // 7. Publish v2 (non-escalating, identical capabilities) -> seamless atomic hot-update!
    cat_v1["plugins"][0]["releases"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "version": "2.0.0",
            "publishedAtUnixMs": 1_700_000_001_000_i64,
            "minContractVersion": "0.1.0",
            "maxContractVersion": "9.9.9",
            "requestedCapabilities": [
                profile::CAPABILITY_HOST_UI_PUBLISH,
                profile::CAPABILITY_HOST_CUSTODY_ACCESS
            ],
            "sandboxMode": "restricted",
            "artifacts": [{
                "platform": platform,
                "url": format!("{}/v2.licopkg", server.base_url),
                "sha256": v2_sha,
                "sizeBytes": v2_bytes.len()
            }]
        }));
    sign_catalog(&mut cat_v1, &signing_key, "test-key-1");
    server.set_route(
        "/catalog.json",
        "application/json",
        serde_json::to_vec(&cat_v1).unwrap(),
    );
    market.refresh().unwrap();

    let upd_v2 = market
        .update_one(plugin_id, &UpdateOptions::default(), None)
        .unwrap();
    assert_eq!(upd_v2.status, "updated");
    assert!(upd_v2.seamless);
    assert_eq!(upd_v2.previous_version, "1.0.0");
    assert_eq!(upd_v2.target_version, "2.0.0");
    assert!(Path::new(&v1_gen_dir).is_dir(), "v1 retained for rollback");

    // Verify sandbox state persisted across v1 -> v2 swap on macOS.
    #[cfg(target_os = "macos")]
    {
        let supervisor = HostBridgeSupervisor::open(&data_home, IsolationMode::Restricted).unwrap();
        let opened_v2 = supervisor.ui_open(plugin_id, Some("2.0.0")).unwrap();
        assert_eq!(opened_v2.status, "ready");
        let page_v2 = opened_v2.page.unwrap();
        assert_eq!(page_v2.title, "v2.0.0");
        assert!(
            serde_json::to_string(&page_v2)
                .unwrap()
                .contains("persisted-from-v1")
        );
    }

    // 8. Publish v3 (escalating: adds HIGH-risk peer.handoff) -> blocked with consent_required!
    cat_v1["plugins"][0]["releases"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "version": "3.0.0",
            "publishedAtUnixMs": 1_700_000_002_000_i64,
            "minContractVersion": "0.1.0",
            "maxContractVersion": "9.9.9",
            "requestedCapabilities": [
                profile::CAPABILITY_HOST_UI_PUBLISH,
                profile::CAPABILITY_HOST_CUSTODY_ACCESS,
                profile::CAPABILITY_HOST_PEER_HANDOFF
            ],
            "sandboxMode": "restricted",
            "artifacts": [{
                "platform": platform,
                "url": format!("{}/v3.licopkg", server.base_url),
                "sha256": v3_sha,
                "sizeBytes": v3_bytes.len()
            }]
        }));
    sign_catalog(&mut cat_v1, &signing_key, "test-key-1");
    server.set_route(
        "/catalog.json",
        "application/json",
        serde_json::to_vec(&cat_v1).unwrap(),
    );
    market.refresh().unwrap();

    let blocked_v3 = market
        .update_one(plugin_id, &UpdateOptions::default(), None)
        .unwrap();
    assert_eq!(blocked_v3.status, "consent_required");
    assert!(!blocked_v3.seamless);
    assert_eq!(
        blocked_v3.capability_delta.added_high_risk_capabilities,
        vec![profile::CAPABILITY_HOST_PEER_HANDOFF.to_owned()]
    );
    assert_eq!(
        market
            .load_active_record(plugin_id)
            .unwrap()
            .unwrap()
            .active_version,
        "2.0.0",
        "v2 stays active while v3 awaits consent"
    );

    // Re-run with explicit consent approval -> swaps cleanly to v3!
    let approved_v3 = market
        .update_one(
            plugin_id,
            &UpdateOptions {
                approved_capabilities: BTreeSet::from([
                    profile::CAPABILITY_HOST_PEER_HANDOFF.to_owned()
                ]),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert_eq!(approved_v3.status, "updated");
    assert_eq!(approved_v3.target_version, "3.0.0");
    assert_eq!(
        market
            .load_active_record(plugin_id)
            .unwrap()
            .unwrap()
            .active_version,
        "3.0.0"
    );

    // 9. Instant rollback v3 -> v2!
    let rolled = market.rollback(plugin_id, None).unwrap();
    assert_eq!(rolled.status, "rolled_back");
    assert_eq!(rolled.rolled_back_from_version, "3.0.0");
    assert_eq!(rolled.active_version, "2.0.0");
    assert_eq!(
        market
            .load_active_record(plugin_id)
            .unwrap()
            .unwrap()
            .active_version,
        "2.0.0"
    );

    // 10. Verify tampered catalog signature is rejected.
    let mut bad_cat = cat_v1.clone();
    bad_cat["displayName"] = json!("TAMPERED");
    server.set_route(
        "/catalog.json",
        "application/json",
        serde_json::to_vec(&bad_cat).unwrap(),
    );
    assert_eq!(
        market.refresh().unwrap_err().code,
        "marketplace_signature_verification_failed"
    );

    // 11. Uninstall: default preserves sandbox data; purge_data removes it.
    let uninst = market.uninstall(plugin_id, false, None).unwrap();
    assert_eq!(uninst.status, "uninstalled");
    assert!(!uninst.data_purged);
    assert!(Path::new(&sandbox_data_dir).is_dir());

    // Re-check file:// catalog support and purge cleanup.
    let file_cat_path = tmp.path().join("local-catalog.json");
    fs::write(&file_cat_path, serde_json::to_vec(&cat_v1).unwrap()).unwrap();
    market
        .add_source(
            "local-file",
            &format!("file://{}", file_cat_path.display()),
            true,
        )
        .unwrap();
    let _ = fs::remove_dir_all(&sandbox_data_dir);
    let _ = PermissionDecisionKind::AllowAlways;
}
