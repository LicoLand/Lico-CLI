//! The standalone CLI release has a different artifact and trust context from the desktop bundle.

mod install;
mod source;
#[cfg(all(test, unix))]
mod tests;

use std::{cmp::Ordering, path::Path};

use anyhow::{Context, Result, ensure};
use licoup_foundation::platform::file_security as secure;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::canonical;
use crate::domain::product_identity::ReleaseTrack;

pub mod manifest;
use manifest::{Artifact, MAX_ARCHIVE};

#[derive(Serialize, Deserialize, PartialEq)]
struct Checkpoint {
    sequence: u64,
    digest: String,
}

pub fn run(params: &Value) -> Result<Value> {
    let exe = std::env::current_exe().context("CLI executable unavailable")?;
    if crate::domain::product_identity::desktop_managed_cli(&exe)? {
        return Ok(json!({"ok":false,"errorCode":"desktop_managed","error":{
            "code":"desktop_managed","message":"Bundled CLI updates are managed by the Lico desktop client."
        },"publicMetadataOnly":true}));
    }
    let exe = std::fs::canonicalize(exe).context("CLI executable unavailable")?;
    run_pinned(params, &exe, &manifest::bundled_trust()?)
}

fn run_pinned(params: &Value, exe: &Path, trust: &Value) -> Result<Value> {
    ensure!(
        [
            "publicKeys",
            "publicKeysPath",
            "public-keys-path",
            "stateRoot",
            "state-root"
        ]
        .iter()
        .all(|k| params.get(k).is_none()),
        "CLI update authority is not request configurable"
    );
    let check = super::params::bool_param(params, "check")?;
    if let Some(refused) = platform_refusal(cfg!(windows), check) {
        return Ok(refused);
    }
    let source = source::Source::new(params)?;
    let document = source.manifest()?;
    let (signed, key_ids) = manifest::verify(&document, trust)?;
    let checkpoint = Checkpoint {
        sequence: signed.sequence,
        digest: canonical::canonical_unsigned_sha256(&document),
    };
    let expires = OffsetDateTime::parse(&signed.expires_at, &Rfc3339)?;
    let available = Version::parse(&signed.version)?;
    let host_target = current_host_target()?;
    let target = host_target.target_id.as_str();
    let artifact = signed
        .artifacts
        .iter()
        .find(|a| a.target_id == target)
        .context("CLI release does not support this target")?;
    ensure!(
        exe.file_name()
            .is_some_and(|s| s == host_target.executable_name.as_str()),
        "unexpected CLI executable name"
    );
    let root = super::workspace::private_child(
        exe.parent().context("invalid CLI installation")?,
        ".licoup-self-update",
    )?;
    let lock = secure::open_private_lock_file(&root.join("update.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    ensure!(
        expires > OffsetDateTime::now_utc(),
        "CLI update manifest expired"
    );
    let generation = same_file::Handle::from_path(exe)?;
    let running = install::installed_version(exe)?;
    let track = |v: &Version| {
        if v.pre.is_empty() {
            ReleaseTrack::Stable
        } else {
            ReleaseTrack::Nightly
        }
    };
    ensure!(
        super::params::allowed_transition(track(&running), track(&available)),
        "CLI update release track transition is forbidden"
    );
    let update = available.cmp_precedence(&running) == Ordering::Greater;
    let record = root.join("checkpoint.json");
    let previous = secure::read_existing_private_text_bounded(&record, 512)?
        .map(|s| serde_json::from_str::<Checkpoint>(&s))
        .transpose()
        .context("invalid CLI update checkpoint")?;
    if let Some(previous) = &previous {
        ensure!(
            checkpoint.sequence > previous.sequence || checkpoint == *previous,
            "CLI update replay or equivocation"
        );
    }
    if previous.as_ref() != Some(&checkpoint) {
        secure::atomic_write_private_text_bounded(
            &record,
            &serde_json::to_string(&checkpoint)?,
            512,
        )?;
    }
    let phase = if !update {
        "upToDate"
    } else if check {
        "updateAvailable"
    } else {
        install::apply(
            exe,
            artifact,
            &host_target.executable_name,
            &source,
            &signed.version,
            &running,
            &generation,
        )?;
        "applied"
    };
    Ok(
        json!({"ok":true,"phase":phase,"runningVersion":running.to_string(),"availableVersion":signed.version,
        "updateAvailable":update,"targetId":target,"verifiedKeyIds":key_ids,"publicMetadataOnly":true}),
    )
}

fn platform_refusal(windows: bool, check: bool) -> Option<Value> {
    (windows && !check).then(|| json!({"ok": false, "errorCode": "self_update_install_unsupported",
        "error":{"code":"self_update_install_unsupported","message":"Standalone live install is not supported on this platform yet. Use --check or install the Windows release manually."},
        "publicMetadataOnly":true}))
}

#[cfg(test)]
#[test]
fn windows_refuses_live_install_but_allows_check() {
    let refusal = platform_refusal(true, false).unwrap();
    assert_eq!(refusal["error"]["code"], "self_update_install_unsupported");
    assert!(
        refusal["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not supported on this platform yet")
    );
    assert!(platform_refusal(true, true).is_none());
    assert!(platform_refusal(false, false).is_none());
}

const fn host_target_env() -> &'static str {
    if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        ""
    }
}

fn current_host_target() -> Result<manifest::CliReleaseTarget> {
    manifest::resolve_host_target(
        std::env::consts::OS,
        std::env::consts::ARCH,
        host_target_env(),
    )
}
