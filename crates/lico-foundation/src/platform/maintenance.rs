use std::{fs::File, io::ErrorKind, path::Path};

use anyhow::{Result, bail};
use fs2::FileExt;

use super::file_security::open_private_lock_file;

pub const RECORD: &str = "client-state/maintenance-admission.json";

fn lock_file(root: &Path) -> Result<File> {
    open_private_lock_file(&root.join("client-state/work-arrival.lock"))
}

pub fn maintenance_lock(root: &Path) -> Result<File> {
    let lock = lock_file(root)?;
    FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

/// Hold through the durable arrival commit: checking the marker alone would
/// race a maintenance owner between its idle snapshot and publication.
pub fn admit_arrival(root: &Path) -> Result<File> {
    let lock = lock_file(root)?;
    FileExt::lock_shared(&lock)?;
    match std::fs::symlink_metadata(root.join(RECORD)) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(lock),
        Ok(_) => bail!("maintenance_in_progress"),
        Err(_) => bail!("maintenance_admission_unavailable"),
    }
}
