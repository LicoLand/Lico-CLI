//! The private handoff receipt is published before the old GUI exits. An empty
//! backup is preparation, not evidence that the process reading it is new.

use anyhow::{Context, Result, bail, ensure};
use lico_foundation::platform::file_security::{
    atomic_write_private_text_bounded, open_private_lock_file, read_existing_private_text_bounded,
    remove_private_state_marker,
};
use serde_json::Value;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use super::{constants::MAX_UPDATE_METADATA_BYTES, release::is_sha256};
use crate::domain::{
    product_identity::{ReleaseTrack, running_product_version},
    work_admission::{MaintenanceOperation, WorkAdmission},
};

pub(super) const HANDOFF: &str = ".licoup-update-handoff";
pub(super) const BACKUP: &str = ".licoup-update-backup";
const REJECTED: &str = ".licoup-update-handoff.rejected";
pub(super) const RECEIPT_LIMIT: usize = MAX_UPDATE_METADATA_BYTES as usize + 4096;

/// A candidate and its launcher race for exactly one rename/unlink of
/// this private, per-dispatch ticket. A late launcher can never restore a
/// backup belonging to a newer update, even if it missed the claim poll.
fn ticket_path(root: &Path, attempt: uuid::Uuid) -> PathBuf {
    root.join(format!(".licoup-update-ticket-{attempt}"))
}

#[cfg(any(test, not(target_os = "macos")))]
pub(super) fn prepare(root: &Path, mut receipt: Value) -> Result<PathBuf> {
    let attempt = uuid::Uuid::new_v4();
    let ticket = ticket_path(root, attempt);
    receipt["attemptId"] = attempt.to_string().into();
    let mut claimed = serde_json::json!({ "state":"claimed", "receiptId": receipt["receiptId"],
        "version":receipt["version"], "targetReleaseTrack":receipt["targetReleaseTrack"] });
    if let Some(workspace) = receipt.get("workspace") {
        claimed["workspace"] = workspace.clone();
    }
    atomic_write_private_text_bounded(&ticket, &claimed.to_string(), RECEIPT_LIMIT)?;
    if let Err(err) =
        atomic_write_private_text_bounded(&root.join(HANDOFF), &receipt.to_string(), RECEIPT_LIMIT)
    {
        remove_private_state_marker(&ticket)?;
        return Err(err);
    }
    Ok(ticket)
}

pub(super) fn lock(root: &Path) -> Result<fs::File> {
    let file = open_private_lock_file(&root.join("client-state/client-replacement.lock"))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

pub(super) fn pending(root: &Path) -> Result<bool> {
    Ok(root.join(HANDOFF).try_exists()? || root.join(REJECTED).try_exists()?)
}

fn backup_populated(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_dir(), "invalid client update backup directory");
            Ok(fs::read_dir(path)?.next().transpose()?.is_some())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Normal boots do not create a store, acquire a lock or resolve product
/// metadata unless there is an actual replacement to reconcile.
pub fn reconcile_startup_handoff(root: &Path) -> Result<()> {
    if !pending(root)? {
        return Ok(());
    }
    super::workspace::trusted_directory(root)?;
    let _lock = lock(root)?;
    reconcile(root, running_product_version()?, ReleaseTrack::running()?)
}

fn reconcile(root: &Path, version: &str, track: ReleaseTrack) -> Result<()> {
    let handoff = root.join(HANDOFF);
    let rejected = root.join(REJECTED);
    let backup = root.join(BACKUP);
    // Older launchers wrote the receipt with fs::write (usually 0644).
    // Adopt only an owned, regular, singly linked file without another writer.
    #[cfg(unix)]
    if let Ok(meta) = fs::symlink_metadata(&handoff) {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o777 != 0o600 {
            ensure!(
                meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o022 == 0,
                "unsafe client update handoff file"
            );
            lico_foundation::platform::file_security::validate_path_owner(&meta)?;
            lico_foundation::platform::file_security::harden_private_path(&handoff)?;
        }
    }
    let Some(raw) = read_existing_private_text_bounded(&handoff, RECEIPT_LIMIT)? else {
        // A rollback atomically renames the handoff to .rejected *after*
        // restoring the installation. No marker is not evidence of rollback:
        // another apply might just have acquired its barrier.
        if let Some(raw) = read_existing_private_text_bounded(&rejected, RECEIPT_LIMIT)?
            && !backup_populated(&backup)?
        {
            super::workspace::cleanup(root, &serde_json::from_str(&raw)?)?;
            super::tree::remove_generated_directory(&backup)?;
            retire_replacement(root)?;
            remove_private_state_marker(&rejected)?;
        }
        return Ok(());
    };
    let mut receipt: Value = serde_json::from_str(&raw).context("invalid client update handoff")?;
    ensure!(
        receipt["receiptId"].as_str().is_some_and(is_sha256)
            && receipt["version"]
                .as_str()
                .is_some_and(|v| semver::Version::parse(v).is_ok())
            && matches!(
                receipt["targetReleaseTrack"].as_str(),
                Some("stable" | "nightly")
            ),
        "invalid client update handoff receipt"
    );
    #[cfg(target_os = "macos")]
    if receipt.get("macSwap").is_some() {
        return super::mac_swap::recover(root, &receipt, version, track);
    }
    if receipt["state"] != "claimed" {
        if !backup_populated(&backup)? {
            return Ok(());
        }
        if rejected.try_exists()? {
            bail!("client update rollback pending");
        }
        if receipt["version"] != version || receipt["targetReleaseTrack"] != track.as_str() {
            atomic_write_private_text_bounded(&rejected, &raw, RECEIPT_LIMIT)?;
            bail!("client update candidate identity mismatch");
        }
        if let Some(attempt) = receipt.get("attemptId") {
            let attempt = attempt
                .as_str()
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .context("invalid client update handoff attempt")?;
            // The launcher must unlink this same ticket before rollback.
            // If it won, no installed bytes or admission records change here.
            fs::rename(ticket_path(root, attempt), &handoff)
                .context("client update claim unavailable")?;
            lico_foundation::platform::file_security::sync_directory(root)?;
        } else {
            // An already-dispatched older launcher waits on the receipt alone.
            receipt["state"] = "claimed".into();
            atomic_write_private_text_bounded(&handoff, &receipt.to_string(), RECEIPT_LIMIT)?;
        }
    }
    super::tree::remove_generated_directory(&backup)?;
    super::workspace::cleanup(root, &receipt)?;
    remove_private_state_marker(&rejected)?;
    retire_replacement(root)?;
    remove_private_state_marker(&handoff)?;
    Ok(())
}

pub(super) fn retire_replacement(root: &Path) -> Result<()> {
    let owner = WorkAdmission::open(root);
    if owner
        .barrier()?
        .is_some_and(|b| b.operation == MaintenanceOperation::ClientReplacement)
    {
        owner.release_admission()?;
    }
    Ok(())
}
