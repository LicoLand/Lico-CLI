use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::SigningKey;
use licoup_foundation::platform::file_security::{
    atomic_write_private_text_bounded, ensure_private_dir,
};
use rand_core::OsRng;
use serde_json::json;

pub const KEY_FILE: &str = "interop-test-signers.json";
pub fn verifier_name() -> String {
    format!("licoup-interop-test-only{}", std::env::consts::EXE_SUFFIX)
}
pub fn repo() -> Result<PathBuf> {
    Ok(Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()?)
}

pub fn build(repo: &Path, work: &Path, output: &Path, with_signer: bool) -> Result<PathBuf> {
    let source = work.join("source");
    let files = Command::new("git")
        .current_dir(repo)
        .args(["ls-files", "-co", "--exclude-standard", "-z"])
        .output()?;
    ensure!(
        files.status.success(),
        "could not enumerate workspace inputs"
    );
    for file in std::str::from_utf8(&files.stdout)?
        .split('\0')
        .filter(|f| !f.is_empty())
    {
        let original = repo.join(file);
        if !original.exists() {
            continue;
        }
        ensure!(
            original.canonicalize()?.starts_with(repo),
            "fixture source outside worktree"
        );
        let dest = source.join(file);
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::copy(original, dest)?;
    }
    let offline = "offline-root-interop-test";
    let online = "online-channel-interop-test";
    let roles = [
        (offline, SigningKey::generate(&mut OsRng)),
        (online, SigningKey::generate(&mut OsRng)),
    ];
    let mut pins = json!({"offlineRootKeyId":offline,"onlineSigningKeyId":online,"keys":{}});
    for (id, key) in &roles {
        pins["keys"][id] = json!({"publicKey":STANDARD.encode(key.verifying_key().as_bytes())});
    }
    fs::write(
        source.join("crates/licoup/resources/client-update-public-keys.json"),
        serde_json::to_vec(&pins)?,
    )?;
    let target = work.join("target");
    let mut cmd = Command::new(env!("CARGO"));
    cmd.current_dir(&source)
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_PROFILE_DEV_DEBUG", "0")
        .args([
            "build",
            "--locked",
            "--offline",
            "-p",
            "licoup",
            "--bin",
            "lico",
        ]);
    if with_signer {
        cmd.args(["--example", "sign-cli-release"]);
    }
    ensure!(cmd.status()?.success(), "fixture build failed");

    ensure_private_dir(output)?;
    let debug = target.join("debug");
    fs::copy(
        debug.join(format!("lico{}", std::env::consts::EXE_SUFFIX)),
        output.join(verifier_name()),
    )?;
    let mut signers = pins;
    signers["testOnly"] = true.into();
    for (id, key) in roles {
        signers["keys"][id]["seedBase64"] = STANDARD.encode(key.as_bytes()).into();
    }
    atomic_write_private_text_bounded(
        &output.join(KEY_FILE),
        &serde_json::to_string_pretty(&signers)?,
        4096,
    )?;
    Ok(debug)
}
