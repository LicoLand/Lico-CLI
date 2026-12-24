use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use std::{io::Write, process::Stdio};

use serde_json::{Value, json};

struct Fixture {
    root: tempfile::TempDir,
    cli: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        licoup_foundation::platform::file_security::ensure_private_dir(root.path()).unwrap();
        let cli = root
            .path()
            .join(format!("lico{}", std::env::consts::EXE_SUFFIX));
        fs::copy(env!("CARGO_BIN_EXE_lico"), &cli).unwrap();
        Self { root, cli }
    }

    fn cmd(&self, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("LICOUP_HOME", self.root.path().join("home"))
            .env("LICO_MOBILE_RELAY_NATIVE_SECRET_STORE", "disabled");
        cmd
    }
}

#[test]
fn bundled_cli_refuses_before_opening_metadata_or_data_home() {
    let f = Fixture::new();
    let metadata = f.root.path().join("portable/package-metadata/licoup");
    fs::create_dir_all(&metadata).unwrap();
    fs::write(metadata.join("packaging-modules.json"), b"unreadable JSON").unwrap();
    for layout in ["Fixture.app/Contents/MacOS", "portable", "portable/bin"] {
        let dir = f.root.path().join(layout);
        fs::create_dir_all(&dir).unwrap();
        let cli = dir.join(f.cli.file_name().unwrap());
        fs::copy(&f.cli, &cli).unwrap();
        let out = f
            .cmd(&cli)
            .args(["self-update", "--manifest-path", "absent", "--json"])
            .output()
            .unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!out.status.success());
        assert_eq!(result["error"]["code"], "desktop_managed");
    }
    assert!(!f.root.path().join("home").exists());
}

#[cfg(unix)]
#[test]
fn dangling_portable_metadata_and_symlinked_bundle_cli_are_desktop_managed() {
    let f = Fixture::new();
    for parts in ["package-metadata", "package-metadata/licoup"] {
        let dir = f.root.path().join(if parts.contains('/') {
            "second"
        } else {
            "first"
        });
        let broken = dir.join(parts);
        fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("missing", broken).unwrap();
        let cli = dir.join("lico");
        fs::copy(&f.cli, &cli).unwrap();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(cli, &alias).unwrap();
        let out = f
            .cmd(&alias)
            .args(["self-update", "--manifest-path", "absent", "--json"])
            .output()
            .unwrap();
        let response: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(response["error"]["code"], "desktop_managed");
        assert!(!dir.join(".licoup-self-update").exists());
    }
}

#[cfg(unix)]
#[test]
fn installed_hook_records_from_shipped_cli_without_data_home_access() {
    let f = Fixture::new();
    let config = f.root.path().join("config");
    let out = f
        .cmd(&f.cli)
        .env("LICO_ANTIGRAVITY_GEMINI_CONFIG_DIR", &config)
        .args(["adapter", "antigravity", "install", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let hooks: Value =
        serde_json::from_slice(&fs::read(config.join("hooks.json")).unwrap()).unwrap();
    let command = hooks["lico-up-antigravity-session"]["Stop"][0]["command"]
        .as_str()
        .unwrap();
    let blocked = f.root.path().join("not-a-directory");
    fs::write(&blocked, b"").unwrap();
    let receipt = f.root.path().join("receipt.json");
    let mut child = f
        .cmd(Path::new("/bin/sh"))
        .args(["-c", command])
        .env("LICOUP_HOME", &blocked)
        .env("LICO_ANTIGRAVITY_SESSION_RECEIPT", &receipt)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"conversationId":"synthetic-session"}"#)
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["receipt"],
        "recorded"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(receipt).unwrap()).unwrap()["conversationId"],
        "synthetic-session"
    );
}

#[test]
fn named_and_generic_stdio_updates_refuse_request_selected_trust() {
    let f = Fixture::new();
    let mut server = f
        .cmd(&f.cli)
        .args(["serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    for (id, method, params) in [
        (
            1,
            "cli.selfUpdate",
            json!({"publicKeysPath":"fixture-keys.json","check":true}),
        ),
        (
            2,
            "cli.execute",
            json!({"args":["self-update","--check","--public-keys-path","fixture-keys.json"]}),
        ),
        (
            3,
            "update.apply",
            json!({"publicKeysPath":"fixture-keys.json","execute":true}),
        ),
    ] {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
    }
    drop(input);
    let out = server.wait_with_output().unwrap();
    let _ = f
        .cmd(&f.cli)
        .args(["rpc", "conversation-host", "--stop"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let frames: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 3);
    assert!(
        frames.iter().all(|v| v.get("error").is_some()),
        "{frames:?}"
    );
    assert!(!f.root.path().join(".licoup-self-update").exists());
}
