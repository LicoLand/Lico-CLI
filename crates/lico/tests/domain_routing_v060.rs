//! Stage 1 & Stage 2 verification for v0.6.0 orthogonal domain routing,
//! channel isolation, macOS kqueue parent-exit binding, and crate isolation.

use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct IsolatedHome(PathBuf);

impl IsolatedHome {
    fn new(tag: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("licoup-v060-{tag}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&path).expect("create isolated home");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn licoup_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lico"));
    cmd.env_remove("LICO_HOME")
        .env_remove("LICO_PORTABLE_DIR")
        .env_remove("LICOUP_PORTABLE_DIR")
        .env("LICOUP_HOME", home)
        .env("HOME", home.join("home"))
        .env("XDG_CONFIG_HOME", home.join("home/config"))
        .env("XDG_DATA_HOME", home.join("home/share"))
        .env("LICO_MOBILE_RELAY_NATIVE_SECRET_STORE", "disabled");
    cmd
}

#[test]
fn commands_catalog_exposes_all_eight_orthogonal_domains() {
    let home = IsolatedHome::new("catalog");
    let output = licoup_cmd(home.path())
        .args(["commands", "--json"])
        .output()
        .expect("run commands --json");
    assert!(
        output.status.success(),
        "commands --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let catalog: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(catalog["schema"], "licoup.cli-catalog/v1");
    let domains = catalog["domains"]
        .as_array()
        .expect("domains array must exist");
    let prefixes: BTreeSet<&str> = domains
        .iter()
        .filter_map(|d| d["prefix"].as_str())
        .collect();
    let expected: BTreeSet<&str> = [
        "targets",
        "statistics",
        "gateway",
        "network",
        "extensions",
        "conversation",
        "migrate",
        "system",
    ]
    .into_iter()
    .collect();
    assert_eq!(prefixes, expected);

    let canonical = catalog["canonicalCommands"]
        .as_array()
        .expect("canonicalCommands array must exist");
    assert!(
        canonical.len() >= 100,
        "expected full canonical route catalog, got {}",
        canonical.len()
    );
}

#[test]
fn all_eight_domain_prefixes_execute_cleanly_without_global_lock() {
    let home = IsolatedHome::new("domains");

    // 1. targets
    let targets = licoup_cmd(home.path())
        .args(["targets", "catalog", "--json"])
        .output()
        .unwrap();
    assert!(
        targets.status.success(),
        "targets catalog failed: {}",
        String::from_utf8_lossy(&targets.stderr)
    );
    let targets_json: Value = serde_json::from_slice(&targets.stdout).unwrap();
    assert_eq!(targets_json["ok"], true);

    // 2. statistics
    let stats = licoup_cmd(home.path())
        .args(["statistics", "quota", "snapshot", "--json"])
        .output()
        .unwrap();
    assert!(
        stats.status.success(),
        "statistics quota snapshot failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stats_json: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert!(stats_json["snapshots"].is_array());

    // 3. gateway
    let gateway = licoup_cmd(home.path())
        .args(["gateway", "channel", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        gateway.status.success(),
        "gateway channel status failed: {}",
        String::from_utf8_lossy(&gateway.stderr)
    );
    serde_json::from_slice::<Value>(&gateway.stdout).expect("valid gateway JSON");

    // 4. network
    let network = licoup_cmd(home.path())
        .args(["network", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        network.status.success(),
        "network status failed: {}",
        String::from_utf8_lossy(&network.stderr)
    );
    serde_json::from_slice::<Value>(&network.stdout).expect("valid network JSON");

    // 5. extensions
    let extensions = licoup_cmd(home.path())
        .args([
            "extensions",
            "package",
            "catalog",
            &home.path().to_string_lossy(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        extensions.status.success(),
        "extensions package catalog failed: stdout={} stderr={}",
        String::from_utf8_lossy(&extensions.stdout),
        String::from_utf8_lossy(&extensions.stderr)
    );
    serde_json::from_slice::<Value>(&extensions.stdout).expect("valid extensions JSON");

    // 6. conversation (help descriptor without spawning host)
    let conv = licoup_cmd(home.path())
        .args(["conversation", "--help", "--json"])
        .output()
        .unwrap();
    assert!(
        conv.status.success(),
        "conversation --help failed: {}",
        String::from_utf8_lossy(&conv.stderr)
    );
    let conv_json: Value = serde_json::from_slice(&conv.stdout).unwrap();
    assert_eq!(conv_json["prefix"], "conversation");

    // 7. migrate
    for args in [
        &["migrate", "status", "--json"][..],
        &["migrate", "patch", "check", "--json"][..],
        &["migrate", "plan", "--json"][..],
        &["migrate", "run", "--json"][..],
        &[
            "migrate",
            "dismiss",
            "--domain",
            "conversation",
            "--from",
            "v20",
            "--json",
        ][..],
    ] {
        let out = licoup_cmd(home.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["domain"], "migrate");
    }

    // 8. system
    let sys = licoup_cmd(home.path())
        .args(["system", "state", "get", "settings", "--json"])
        .output()
        .unwrap();
    assert!(
        sys.status.success(),
        "system state get failed: {}",
        String::from_utf8_lossy(&sys.stderr)
    );
    serde_json::from_slice::<Value>(&sys.stdout).expect("valid system JSON");

    // Legacy normalization check
    let normalized = lico::ffi::commands::normalize_legacy_cli_args(
        ["agent-usage", "report", "--json"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    );
    assert_eq!(
        normalized,
        vec!["statistics", "token", "usage", "report", "--json"]
    );
}

#[test]
fn conversation_stdio_rpc_rejects_non_conversation_domains() {
    let home = IsolatedHome::new("isolation");
    let mut child = ChildGuard(
        licoup_cmd(home.path())
            .args(["conversation", "serve", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn conversation serve --stdio"),
    );
    let mut stdin = child.0.stdin.take().expect("stdin");
    let stdout = child.0.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let blocked = [
        ("targets", vec!["targets", "catalog", "--json"]),
        (
            "statistics",
            vec!["statistics", "quota", "snapshot", "--json"],
        ),
        ("gateway", vec!["gateway", "channel", "status", "--json"]),
        ("network", vec!["network", "status", "--json"]),
        (
            "extensions",
            vec!["extensions", "package", "catalog", "--json"],
        ),
        ("migrate", vec!["migrate", "status", "--json"]),
        (
            "system",
            vec!["system", "state", "get", "settings", "--json"],
        ),
    ];

    for (idx, (domain, args)) in blocked.iter().enumerate() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": idx + 1,
            "method": "cli.execute",
            "params": { "args": args },
        });
        writeln!(stdin, "{req}").expect("write request");
        stdin.flush().expect("flush request");

        let mut line = String::new();
        reader.read_line(&mut line).expect("read response");
        let resp: Value = serde_json::from_str(&line).expect("valid JSON-RPC response");
        assert_eq!(resp["id"], idx + 1);
        assert_eq!(
            resp["error"]["data"]["code"], "domain_channel_isolated",
            "domain {domain} must be rejected with domain_channel_isolated, got: {resp}"
        );
    }

    // Stop the spawned host cleanly so no background host lingers.
    let shutdown = json!({
        "jsonrpc": "2.0",
        "id": 999,
        "method": "shutdown",
        "params": { "host": true },
    });
    writeln!(stdin, "{shutdown}").expect("write shutdown");
    stdin.flush().expect("flush shutdown");
    let mut line = String::new();
    let _ = reader.read_line(&mut line);
}

#[cfg(target_os = "macos")]
#[test]
fn conversation_host_exits_promptly_when_client_pid_exits() {
    let home = IsolatedHome::new("kqueue-exit");
    // Spawn a dummy parent process we control and can kill deterministically.
    let mut dummy_parent = ChildGuard(
        Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dummy parent"),
    );
    let parent_pid = dummy_parent.0.id();

    let mut host = ChildGuard(
        licoup_cmd(home.path())
            .args(["rpc", "conversation-host"])
            .arg("--owner-pid")
            .arg(parent_pid.to_string())
            .env("LICOUP_CLIENT_PID", std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn conversation-host"),
    );

    // Wait until host writes host-generation (proving listener + kqueue watcher are active).
    let gen_path = home
        .path()
        .join("client-state")
        .join("conversation-runtime")
        .join("host-generation");
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while !gen_path.exists() {
        assert!(
            Instant::now() < ready_deadline,
            "conversation-host did not become ready in time"
        );
        if let Some(status) = host.0.try_wait().unwrap() {
            panic!("conversation-host exited early with {status}");
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    // Kill the dummy parent and measure host shutdown latency.
    let kill_at = Instant::now();
    dummy_parent.0.kill().expect("kill dummy parent");
    dummy_parent.0.wait().expect("reap dummy parent");

    let exit_deadline = kill_at + Duration::from_millis(300);
    loop {
        if let Some(status) = host.0.try_wait().expect("try_wait host") {
            let elapsed = kill_at.elapsed();
            assert!(
                status.success(),
                "conversation-host should exit cleanly on parent exit, got {status} after {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_millis(300),
                "expected shutdown <300ms, took {elapsed:?}"
            );
            return;
        }
        if Instant::now() >= exit_deadline {
            panic!(
                "conversation-host did not exit within 300ms of parent exit (elapsed {:?})",
                kill_at.elapsed()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn network_serve_stdio_runs_isolated_and_exits_on_eof() {
    let home = IsolatedHome::new("network-serve");
    let mut child = ChildGuard(
        licoup_cmd(home.path())
            .args(["network", "serve", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn network serve --stdio"),
    );
    let stdin = child.0.stdin.take().expect("stdin");
    let stdout = child.0.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read ready line");
    let ready: Value = serde_json::from_str(&line).expect("valid ready JSON");
    assert_eq!(ready["ok"], true);
    assert_eq!(ready["domain"], "network");
    assert_eq!(ready["action"], "serve");
    // Closing stdin stops the isolated network serve loop cleanly.
    drop(stdin);
    let status = child.0.wait().expect("wait network serve");
    assert!(status.success(), "network serve exited with {status}");
    // Confirm conversation-host was never spawned.
    assert!(
        !home
            .path()
            .join("client-state")
            .join("conversation-runtime")
            .join("host-generation")
            .exists(),
        "network serve must not spawn conversation-host"
    );
}

#[test]
fn pre_dispatch_process_modes_accept_trailing_json_and_lico_home() {
    let home = IsolatedHome::new("pre-dispatch-json");

    // 1. conversation serve --help --json & network serve --help --json
    for (args, expected_domain) in [
        (
            &["conversation", "serve", "--help", "--json"][..],
            "conversation",
        ),
        (&["network", "serve", "--help", "--json"][..], "network"),
    ] {
        let out = licoup_cmd(home.path()).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let payload: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["domain"], expected_domain);
        assert_eq!(payload["action"], "serve");
    }

    // 2. network serve --stdio --json (using LICO_HOME instead of LICOUP_HOME)
    let mut net_child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_lico"))
            .env_remove("LICOUP_HOME")
            .env("LICO_HOME", home.path())
            .env("HOME", home.path())
            .args(["network", "serve", "--stdio", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn network serve --stdio --json"),
    );
    let net_stdin = net_child.0.stdin.take().unwrap();
    let mut net_reader = BufReader::new(net_child.0.stdout.take().unwrap());
    let mut line = String::new();
    net_reader.read_line(&mut line).unwrap();
    let ready: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ready["ok"], true);
    assert_eq!(ready["domain"], "network");
    drop(net_stdin);
    assert!(net_child.0.wait().unwrap().success());

    // 3. conversation serve --stdio --json handshake + conversation turn steer structured payload
    let mut conv_child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_lico"))
            .env_remove("LICOUP_HOME")
            .env("LICO_HOME", home.path())
            .env("HOME", home.path())
            .args(["conversation", "serve", "--stdio", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn conversation serve --stdio --json"),
    );
    let mut conv_stdin = conv_child.0.stdin.take().unwrap();
    let mut conv_reader = BufReader::new(conv_child.0.stdout.take().unwrap());
    writeln!(
        conv_stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 1, "method": "rpc.ping", "params": {}})
    )
    .unwrap();
    conv_stdin.flush().unwrap();
    line.clear();
    conv_reader.read_line(&mut line).unwrap();
    let ping: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ping["result"]["ok"], true);

    // Structured interaction callback payload via `lico conversation turn steer`
    let mut steer = Command::new(env!("CARGO_BIN_EXE_lico"))
        .env_remove("LICOUP_HOME")
        .env("LICO_HOME", home.path())
        .env("HOME", home.path())
        .args([
            "conversation",
            "turn",
            "steer",
            "--stdin-json",
            "true",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn conversation turn steer");
    writeln!(
        steer.stdin.take().unwrap(),
        "{}",
        json!({
            "agent": "codex",
            "sessionId": "missing-session",
            "turnId": "missing-turn",
            "adapterCallbackTokenRef": "missing-token",
            "interactionResponse": {"allow": true},
        })
    )
    .unwrap();
    let steer_out = steer.wait_with_output().unwrap();
    let steer_body: Value = serde_json::from_slice(&steer_out.stdout).expect("valid steer JSON");
    assert_eq!(steer_body["ok"], false);
    assert_eq!(
        steer_body["error"]["code"], "native_interaction_route_missing",
        "expected typed native_interaction_route_missing, got: {steer_body}"
    );

    writeln!(
        conv_stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {"host": true}})
    )
    .unwrap();
    conv_stdin.flush().unwrap();
    line.clear();
    let _ = conv_reader.read_line(&mut line);

    // 4. Bare `conversation serve --json` reports cli_required_option_missing, not cli_operation_unsupported
    let bare = licoup_cmd(home.path())
        .args(["conversation", "serve", "--json"])
        .output()
        .unwrap();
    assert!(!bare.status.success());
    let bare_err: Value = serde_json::from_slice(&bare.stdout).unwrap();
    assert_eq!(bare_err["error"]["code"], "cli_required_option_missing");
}

#[test]
fn cmd_domain_crates_have_zero_cross_dependencies() {
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(&manifest_path)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let meta: Value = serde_json::from_slice(&output.stdout).expect("valid metadata JSON");
    let packages = meta["packages"].as_array().expect("packages array");

    let contracts = packages
        .iter()
        .find(|pkg| pkg["name"].as_str() == Some("lico-contracts"))
        .expect("lico-contracts L0 crate must exist in workspace");
    let contract_deps: BTreeSet<&str> = contracts["dependencies"]
        .as_array()
        .expect("dependencies array")
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert_eq!(
        contract_deps,
        BTreeSet::from(["serde", "serde_json", "thiserror"]),
        "lico-contracts must remain a pure L0 crate with zero runtime dependencies"
    );

    for pkg in packages {
        let name = pkg["name"].as_str().unwrap_or_default();
        assert!(
            !name.starts_with("licoup"),
            "legacy crate name {name} must not remain in workspace"
        );
    }

    let entry = packages
        .iter()
        .find(|pkg| pkg["name"].as_str() == Some("lico-public-gateway-entry"))
        .expect("lico-public-gateway-entry must exist");
    let entry_deps: Vec<&str> = entry["dependencies"]
        .as_array()
        .expect("dependencies array")
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(
        !entry_deps.contains(&"lico"),
        "lico-public-gateway-entry must never depend back on top-level lico"
    );
}
