//! Process contract proof using a synthetic CLI, with no linked kernel or GUI.
//!
//! The subject is the optional `lico-subagent-mcp` binary, so this target needs
//! the `service` feature. Building the crate without it yields the neutral MCP
//! engine alone, and this proof does not apply there.
#![cfg(all(unix, feature = "service"))]
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
};
const MCP: &str = env!("CARGO_BIN_EXE_lico-subagent-mcp");

struct Fixture {
    root: PathBuf,
    cli: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("licoup-mcp-contract-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let cli = root.join("fixture-cli");
        fs::write(&cli, r##"#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const [flag, root, action, mode] = process.argv.slice(2);
if (process.argv.length !== 6 || flag !== '--data-home' || action !== 'serve' || mode !== '--stdio') process.exit(1);
if (fs.realpathSync(root) !== fs.realpathSync(path.dirname(process.argv[1]))) process.exit(1);
const allowed = new Set(['PATH', 'HOME', 'USERPROFILE', 'APPDATA', 'XDG_CONFIG_HOME']);
if (fs.realpathSync(process.env.HOME) !== fs.realpathSync(root)) process.exit(1);
// CoreFoundation adds this key even when Node starts with an empty environment.
if (process.platform === 'darwin') allowed.add('__CF_USER_TEXT_ENCODING');
if (Object.keys(process.env).some(key => !allowed.has(key))) process.exit(1);
const marker = path.join(root, 'synthetic-kernel-state');
if (!fs.existsSync(marker)) fs.writeFileSync(marker, 'turn:fixture:running');
const tools = ['lico_subagents_list','lico_subagent_probe','lico_subagent_delegate','lico_subagent_continue','lico_subagent_cancel','lico_assistant_profiles'].map(name => ({name,inputSchema:{type:'object',additionalProperties:false,properties:{},required:[]}}));
const room = path.join(root,'room.json');
if (fs.existsSync(room)) tools.push(...JSON.parse(fs.readFileSync(room,'utf8')));
require('node:readline').createInterface({input:process.stdin}).on('line', line => {
  const request = JSON.parse(line);
  let result = {callers:['fixture'],tools};
  function respond(result) {
    process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:request.id,result:{exitCode:0,json:result}})+'\n');
  }
  if (request.params.args[1] === 'execute') {
    const call = JSON.parse(request.params.args[3]);
    result = {accepted:true,operation:call.name,state:fs.readFileSync(marker,'utf8')};
    if (call.name === 'lico_prism_summon') {
      result.bound = call.caller.providerId === 'fixture' && call.caller.conversationId === 'room:1'
        && call.caller.membershipId === 'seat:1' && call.caller.prismRunLineage === 'opaque:1'
        && !('prismRunLineage' in call.arguments);
    }
    if (call.name === 'lico_subagents_list' && fs.existsSync(path.join(root,'hold-list'))) {
      fs.writeFileSync(path.join(root,'list-started'),'yes');
      const timer = setInterval(() => {
        if (fs.existsSync(path.join(root,'cancelled'))) { clearInterval(timer); respond(result); }
      }, 10);
      return;
    }
    if (call.name === 'lico_subagent_cancel') fs.writeFileSync(path.join(root,'cancelled'),'yes');
  }
  respond(result);
});
"##).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, cli }
    }
    fn command(&self) -> Command {
        let mut command = Command::new(MCP);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            .arg("--data-home")
            .arg(&self.root);
        command
    }
    fn service(&self, action: &str) -> Command {
        let mut command = self.command();
        command
            .args(["service", action, "--cli-path"])
            .arg(&self.cli);
        command
    }
    fn lifecycle(&self, action: &str) -> Value {
        let output = self.service(action).output().unwrap();
        assert!(
            output.status.success(),
            "synthetic service lifecycle failed"
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn connector(&self) -> Child {
        self.connector_command().spawn().unwrap()
    }
    fn connector_command(&self) -> Command {
        let mut command = self.command();
        command
            .args(["--caller", "fixture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self
            .command()
            .args(["service", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn exchange(input: &mut impl Write, output: &mut impl BufRead, value: Value) -> Value {
    writeln!(input, "{value}").unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert!(output.read_line(&mut line).unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}
#[test]
fn explicit_payload_approval_is_checked_before_start_serve_and_reload() {
    let fixture = Fixture::new();
    let wrong = format!("sha256:{}", "0".repeat(64));
    let digest = format!("sha256:{:x}", Sha256::digest(fs::read(MCP).unwrap()));
    let rejected = fixture
        .service("start")
        .args(["--approved-digest", &wrong])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(!fixture.root.join("synthetic-kernel-state").exists());
    let probe = fixture.root.join("probe-cli");
    fs::write(&probe, "#!/bin/sh\n: > \"$2/cli-invoked\"\nexit 1\n").unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    let refused = fixture
        .command()
        .args(["service", "serve", "--cli-path"])
        .arg(probe)
        .args(["--approved-digest", &wrong])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!fixture.root.join("cli-invoked").exists());
    let accepted = fixture
        .service("start")
        .args(["--approved-digest", &digest])
        .output()
        .unwrap();
    assert!(accepted.status.success());
    let refused = fixture
        .service("reload")
        .args(["--approved-digest", &wrong])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(fixture.lifecycle("status")["state"], "running");
}

#[test]
fn service_requires_an_explicit_cli_path() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .args(["service", "start"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!fixture.root.join("synthetic-kernel-state").exists());
}

#[test]
fn gateway_registers_and_routes_the_complete_room_catalog() {
    let fixture = Fixture::new();
    let tools = lico_application::room::CAPABILITIES
        .iter()
        .map(|entry| entry.tool())
        .collect::<Vec<_>>();
    fs::write(
        fixture.root.join("room.json"),
        serde_json::to_vec(&tools).unwrap(),
    )
    .unwrap();
    assert_eq!(fixture.lifecycle("start")["state"], "running");
    let mut connector = fixture
        .connector_command()
        .env("LICOUP_MCP_CONVERSATION_ID", "room:1")
        .env("LICOUP_MCP_MEMBERSHIP_ID", "seat:1")
        .env("PRISM_RUN_LINEAGE", "opaque:1")
        .spawn()
        .unwrap();
    let mut input = connector.stdin.take().unwrap();
    let mut output = BufReader::new(connector.stdout.take().unwrap());
    exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),
    );
    let listed = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    );
    let published = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 17);
    assert_eq!(published.len(), 5 + tools.len());
    for tool in tools {
        assert!(
            published
                .iter()
                .any(|op| op["name"] == tool["name"] && op["inputSchema"] == tool["inputSchema"])
        );
    }
    let called = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"lico_prism_summon","arguments":{"conversationId":"room:1","agentId":"pi","prompt":"Review","sourceEventIds":["event:1"],"dryRun":true}
        }}),
    );
    assert_eq!(
        called["result"]["structuredContent"]["operation"],
        "lico_prism_summon"
    );
    assert_eq!(called["result"]["structuredContent"]["bound"], true);
    for arguments in [
        json!({"sandboxId":"box:1","verifyArgs":["check"]}),
        json!({"sandboxId":"box:1","verifyCommand":"check"}),
        json!({"sandboxId":"box:1","prismRunLineage":"forged"}),
    ] {
        let rejected = exchange(
            &mut input,
            &mut output,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
                "name":"lico_prism_sandbox_inspect","arguments":arguments
            }}),
        );
        assert!(
            rejected.get("error").is_some() || rejected["result"]["isError"] == true,
            "{rejected}"
        );
    }
    drop(input);
    assert!(connector.wait().unwrap().success());
}

#[test]
fn reload_renews_existing_connector_and_preserves_native_turn_state() {
    let fixture = Fixture::new();
    assert_eq!(fixture.lifecycle("start")["state"], "running");
    let mut connector = fixture.connector();
    let mut input = connector.stdin.take().unwrap();
    let mut output = BufReader::new(connector.stdout.take().unwrap());
    let initialized = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),
    );
    assert_eq!(
        initialized["result"]["serverInfo"]["name"],
        "lico-up-subagents"
    );
    let list = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    );
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
    let rejected = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"lico_assistant_profiles","arguments":{}}}),
    );
    assert_eq!(rejected["error"]["code"], -32601);
    assert_eq!(fixture.lifecycle("stop")["state"], "stopped");
    let unavailable = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":30,"method":"tools/call","params":{"name":"lico_subagent_delegate","arguments":{}}}),
    );
    assert_eq!(unavailable["id"], 30);
    assert_eq!(
        unavailable["error"]["data"]["reasonCode"],
        "mcp_module_unavailable"
    );
    assert_eq!(
        unavailable["error"]["data"]["requestMayHaveExecuted"],
        false
    );
    assert_eq!(fixture.lifecycle("start")["state"], "running");
    assert_eq!(fixture.lifecycle("reload")["state"], "running");
    let call = exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"lico_subagents_list","arguments":{}}}),
    );
    assert_eq!(
        call["result"]["structuredContent"]["state"],
        "turn:fixture:running"
    );
    drop(input);
    assert!(connector.wait().unwrap().success());
    assert_eq!(fixture.lifecycle("stop")["state"], "stopped");
    assert_eq!(
        fs::read_to_string(fixture.root.join("synthetic-kernel-state")).unwrap(),
        "turn:fixture:running"
    );
}

#[test]
fn cancellation_has_a_reserved_session_while_inventory_is_held() {
    let fixture = Fixture::new();
    fixture.lifecycle("start");
    let mut connector = fixture.connector();
    let mut input = connector.stdin.take().unwrap();
    let mut output = BufReader::new(connector.stdout.take().unwrap());
    exchange(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}}),
    );
    fs::write(fixture.root.join("hold-list"), "synthetic hold").unwrap();
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"lico_subagents_list","arguments":{}}})).unwrap();
    input.flush().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !fixture.root.join("list-started").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "synthetic inventory did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"lico_subagent_cancel","arguments":{}}})).unwrap();
    input.flush().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let responses = (0..2)
            .map(|_| {
                let mut line = String::new();
                output.read_line(&mut line).unwrap();
                serde_json::from_str::<Value>(&line).unwrap()
            })
            .collect::<Vec<_>>();
        send.send(responses).unwrap();
    });
    let responses = receive
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("cancel must pass the held synthetic inventory request");
    assert!(
        responses
            .iter()
            .any(|v| v["id"] == 3 && v["result"]["structuredContent"]["accepted"] == true)
    );
    drop(input);
    assert!(connector.wait().unwrap().success());
}

#[test]
fn stale_discovery_after_an_owned_service_crash_does_not_block_stop() {
    let fixture = Fixture::new();
    let mut service = fixture
        .service("serve")
        .env("LICOUP_PARENT_SENTINEL", "poison")
        .env("PRISM_RUN_LINEAGE", "opaque:parent")
        .env("LICOUP_MCP_CONVERSATION_ID", "room:parent")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if fixture.lifecycle("status")["state"] == "running" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "synthetic service did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    service.kill().unwrap();
    service.wait().unwrap();
    assert_eq!(fixture.lifecycle("stop")["state"], "stopped");
    assert!(
        !fixture
            .root
            .join("client-state/subagent-mcp/discovery.json")
            .exists()
    );
}

#[test]
fn missing_saved_data_home_refuses_the_real_service_writer_path() {
    let fixture_root = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("licoup-mcp-missing-home-{}", uuid::Uuid::new_v4()));
    let home = fixture_root.join("home");
    let missing_data_root = fixture_root.join("removed-volume/licoup-data");
    #[cfg(target_os = "macos")]
    let locator_parent = home.join("Library/Application Support/LicoUp");
    #[cfg(not(target_os = "macos"))]
    let locator_parent = home.join(".config/licoup");
    fs::create_dir_all(&locator_parent).unwrap();
    fs::set_permissions(&locator_parent, fs::Permissions::from_mode(0o700)).unwrap();
    let locator = locator_parent.join("data-home");
    fs::write(&locator, format!("{}\n", missing_data_root.display())).unwrap();
    fs::set_permissions(&locator, fs::Permissions::from_mode(0o600)).unwrap();

    let output = Command::new(MCP)
        .args(["service", "serve", "--cli-path"])
        .arg(MCP)
        .env_clear()
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(!missing_data_root.exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("service operation failed"));
    fs::remove_dir_all(fixture_root).unwrap();
}
