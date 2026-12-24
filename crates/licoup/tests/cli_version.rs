use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

struct IsolatedHome(PathBuf);

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_with_isolated_home(args: &[&str]) -> (Output, IsolatedHome) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock must be after the Unix epoch")
        .as_nanos();
    let home = IsolatedHome(
        std::env::temp_dir().join(format!("licoup-process-{}-{nonce}", std::process::id())),
    );
    assert!(!home.0.exists(), "test data home must start absent");

    let output = Command::new(env!("CARGO_BIN_EXE_lico"))
        .args(args)
        .env("LICOUP_HOME", &home.0)
        .output()
        .expect("packaged CLI binary must launch");
    (output, home)
}

#[test]
fn version_flag_reports_the_package_version_without_opening_data_home() {
    let (output, home) = run_with_isolated_home(&["--version"]);

    assert!(
        output.status.success(),
        "version command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("lico {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(
        !home.0.exists(),
        "version command must not initialize its data home"
    );
}

#[test]
fn serve_help_is_available_without_opening_data_home() {
    let (output, home) = run_with_isolated_home(&["serve", "--help"]);

    assert!(
        output.status.success(),
        "serve help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage: lico serve --stdio"));
    assert!(stdout.contains("JSON-RPC 2.0"));
    assert!(
        !home.0.exists(),
        "serve help must not initialize its data home"
    );
}

#[test]
fn resource_scan_alias_returns_json_from_isolated_data_home() {
    let (output, _home) = run_with_isolated_home(&["resource", "scan", "--json"]);

    assert!(
        output.status.success(),
        "resource scan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .expect("resource scan --json must print valid JSON");
}
