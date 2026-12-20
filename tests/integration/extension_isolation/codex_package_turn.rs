//! Exercise package ownership, installed program resolution, pre-launch
//! validation through the production extension host (`org.licoland.adapter.lico-agent`),
//! and verify that all 13 duplicate third-party `licoup-agent-<vendor>` crates
//! stay retired in favor of upstream `A4AA` / `ACOP` / `AHE`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command as TestCommand;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use licoup::platform::extension_host::isolation::IsolationMode;
use licoup::platform::extension_host::{AgentExecutionCall, ExtensionRuntime};
use licoup::platform::extension_packages::{
    PackageStore, TrustRecord, content_digest, running_client_version,
};
use licoup_extension_contracts::manifest::PermissionRequest;
use licoup_extension_contracts::wire;
use serde_json::{Value, json};

const PACKAGE_ID: &str = "org.licoland.adapter.lico-agent";
const PACKAGE_VERSION: &str = "0.14.0";
const CAPABILITY: &str = "agent-execution.v1";

const RETIRED_VENDOR_CRATES: &[&str] = &[
    "licoup-agent-antigravity",
    "licoup-agent-claude-code",
    "licoup-agent-codex",
    "licoup-agent-copilot",
    "licoup-agent-deepseek",
    "licoup-agent-devin",
    "licoup-agent-factory",
    "licoup-agent-hermes",
    "licoup-agent-kilo",
    "licoup-agent-kimi",
    "licoup-agent-openclaw",
    "licoup-agent-opencode",
    "licoup-agent-pi",
];

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("the repository root is reachable from the crate")
}

fn rust_sources(relative_root: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![repository_root().join(relative_root)];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

#[test]
fn third_party_vendor_adapter_crates_stay_retired_while_lico_agent_serves_extension_host() {
    let root = repository_root();
    let kernel = root.join("crates/licoup/src");

    assert!(
        !kernel.join("platform/codex_app_server.rs").exists(),
        "the kernel must not keep a Codex app-server module"
    );
    assert!(
        !kernel.join("platform/codex_app_server").exists(),
        "the kernel must not keep a Codex app-server module directory"
    );
    for retired in RETIRED_VENDOR_CRATES {
        assert!(
            !root.join("crates").join(retired).exists(),
            "retired third-party adapter crate {retired} must not exist in crates/"
        );
    }

    let sources = rust_sources("crates/licoup/src");
    assert!(!sources.is_empty());
    for path in &sources {
        let text = std::fs::read_to_string(path).expect("a Rust source is readable UTF-8");
        assert!(
            !text.contains("mod codex_app_server;"),
            "the kernel must not declare a Codex app-server module: {}",
            path.display()
        );
        assert!(
            !text.contains("codex_app_server::"),
            "the kernel must not reach a Codex app-server module: {}",
            path.display()
        );
        assert!(
            !text.contains("LicoUp-Plugins"),
            "the kernel must not keep a plugin-repository route: {}",
            path.display()
        );
    }

    let program = std::fs::read_to_string(
        root.join("crates/licoup-agent-lico-agent/src/bin/lico-agent-lico-agent.rs"),
    )
    .expect("the first-party package program is readable");
    for verb in [
        "extension.initialize",
        "extension.ready",
        "agent.describe",
        "agent.execute",
        "agent.cancel",
        "extension.shutdown",
    ] {
        assert!(
            program.contains(verb),
            "the first-party package program must serve the extension host's {verb} verb"
        );
    }
}

fn package_program() -> PathBuf {
    let binary_name = format!("lico-agent-lico-agent{}", std::env::consts::EXE_SUFFIX);
    let mut candidates = Vec::new();
    if let Ok(current) = std::env::current_exe()
        && let Some(directory) = current.parent().and_then(Path::parent)
    {
        candidates.push(directory.join(&binary_name));
    }
    candidates.push(
        repository_root()
            .join("build/crates/licoup/target/debug")
            .join(&binary_name),
    );
    if let Some(target) = std::env::var_os("CARGO_TARGET_DIR") {
        candidates.push(PathBuf::from(target).join("debug").join(&binary_name));
    }
    if let Some(found) = candidates.iter().find(|candidate| candidate.is_file()) {
        return found.clone();
    }
    let status = TestCommand::new("cargo")
        .current_dir(repository_root())
        .args([
            "build",
            "-p",
            "licoup-agent-lico-agent",
            "--bin",
            "lico-agent-lico-agent",
        ])
        .status()
        .expect("cargo build lico-agent-lico-agent");
    assert!(status.success(), "building lico-agent-lico-agent failed");
    candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .expect("built lico-agent-lico-agent binary exists")
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "licoup-lico-agent-package-turn-{tag}-{}-{nanos:x}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("managed root");
        Self { root }
    }

    fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn archive(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, content) in files {
        writer.start_file(*name, options).expect("start file");
        writer.write_all(content).expect("write file");
    }
    writer.finish().expect("finish archive").into_inner()
}

fn manifest_json() -> Vec<u8> {
    let client = running_client_version().expect("the binary declares a product version");
    let next_major = client
        .split('.')
        .next()
        .and_then(|major| major.parse::<u64>().ok())
        .map(|major| major + 1)
        .expect("a semantic major version");
    json!({
        "schema": wire::MANIFEST,
        "id": PACKAGE_ID,
        "version": PACKAGE_VERSION,
        "displayName": "Lico Agent adapter",
        "hostProtocol": { "major": 1, "minimumMinor": 0 },
        "compatibility": { "clientVersions": [format!(">={client}, <{next_major}")] },
        "profiles": [
            { "id": "agent-execution", "major": 1, "capabilities": [CAPABILITY] }
        ],
        "runtime": { "mode": "process", "entry": "bin/lico-agent-lico-agent" },
        "activation": "on-demand",
        "requires": [],
        "optionalRequires": [],
        "permissions": [{ "capability": CAPABILITY, "scope": "self" }],
        "contributions": [],
    })
    .to_string()
    .into_bytes()
}

fn packaged_program_bytes(program: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        let stripped = std::env::temp_dir().join(format!(
            "lico-agent-lico-agent-strip-{}",
            std::process::id()
        ));
        std::fs::copy(program, &stripped).expect("strip staging is writable");
        let ok = std::process::Command::new("strip")
            .arg(&stripped)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        let bytes = std::fs::read(if ok { &stripped } else { program })
            .expect("the compiled package program is readable");
        let _ = std::fs::remove_file(&stripped);
        bytes
    }
    #[cfg(not(unix))]
    {
        std::fs::read(program).expect("the compiled package program is readable")
    }
}

fn install_package(fixture: &Fixture) -> PathBuf {
    let program = package_program();
    let bytes = archive(&[
        ("manifest.json", manifest_json()),
        (
            "bin/lico-agent-lico-agent",
            packaged_program_bytes(&program),
        ),
    ]);
    let store = PackageStore::open(fixture.root()).expect("package store");
    store
        .install_local_import(
            PACKAGE_ID,
            PACKAGE_VERSION,
            TrustRecord::local_approved(
                content_digest(&bytes),
                [PermissionRequest::new(CAPABILITY, "self")],
            )
            .expect("trust"),
            &bytes,
        )
        .expect("local import");
    let entry = store
        .installed_path(PACKAGE_ID, PACKAGE_VERSION)
        .join("bin/lico-agent-lico-agent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755))
            .expect("the installed entry is executable");
    }
    entry
}

#[test]
fn installed_lico_agent_adapter_reports_invalid_configuration_before_launch() {
    let fixture = Fixture::new("turn");
    install_package(&fixture);
    let runtime = ExtensionRuntime::open(fixture.root(), IsolationMode::TrustedLocal)
        .expect("the composed runtime opens over the package store root");

    let program = runtime
        .programs()
        .program_for(
            PACKAGE_ID,
            PACKAGE_VERSION,
            "instance-1",
            &["agent-execution".to_owned()],
        )
        .expect("the installed package resolves to a program");
    assert_eq!(
        program
            .executable
            .file_name()
            .and_then(|name| name.to_str()),
        Some("lico-agent-lico-agent"),
        "the extension host starts the package's declared entry"
    );

    let request = json!({
        "executable": fixture.root().join("absent"),
        "prompt": "test turn",
        "params": {"privateInstructions": "unsupported-channel"},
    });
    let report = runtime
        .serve_agent_execution(
            PACKAGE_ID,
            PACKAGE_VERSION,
            &AgentExecutionCall::new(request).with_wait(Duration::from_secs(60)),
        )
        .expect("the composed runtime serves one agent-execution call");

    assert_eq!(report["capability"], CAPABILITY);
    assert_eq!(report["profile"], "agent-execution");
    assert_eq!(
        report["outcome"]["state"], "completed",
        "the package's own terminal event settles the call: {report}"
    );
    let payload = &report["outcome"]["payload"];
    assert_eq!(payload["outcome"], "failed", "{report}");
    assert_eq!(
        payload["code"], "lico_agent_private_instructions_unsupported",
        "{report}"
    );
    assert_eq!(payload["stage"], "params/privateInstructions", "{report}");

    let facts = runtime
        .carrier()
        .facts(report["instanceId"].as_str().expect("instance id"))
        .expect("live facts for the committed instance");
    assert!(facts.pid > 0);
    assert_eq!(facts.fault(), None, "the package's wire stayed healthy");
    assert!(runtime.programs().instance_root("instance-1").is_dir());
}

#[test]
fn an_uninstalled_adapter_package_produces_no_turn() {
    let fixture = Fixture::new("absent");
    let runtime = ExtensionRuntime::open(fixture.root(), IsolationMode::TrustedLocal)
        .expect("the composed runtime opens over an empty root");
    let failure = runtime
        .serve_agent_execution(
            PACKAGE_ID,
            PACKAGE_VERSION,
            &AgentExecutionCall::new(json!({"prompt": "test turn"})),
        )
        .expect_err("an uninstalled package has no program");
    assert_eq!(failure.code, "extension_program_unavailable");
    assert!(runtime.catalog().is_empty());
}

#[test]
fn the_package_program_describes_itself_without_a_host() {
    let output = TestCommand::new(package_program())
        .arg("--describe")
        .output()
        .expect("the package program runs");
    assert!(output.status.success());
    let described: Value =
        serde_json::from_slice(&output.stdout).expect("the description is one JSON document");
    assert_eq!(described["packageId"], PACKAGE_ID);
    assert_eq!(described["adapterId"], "lico-agent");
    assert_eq!(described["format"], "lico-agent.rpc-stdio-jsonl.v1");
}
