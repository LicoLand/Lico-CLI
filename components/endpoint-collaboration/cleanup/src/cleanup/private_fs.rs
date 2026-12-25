//! Self-contained bounded private-file helpers for the standalone endpoint
//! cleanup plugin. Zero compile-time dependency on Lico core internals.

use anyhow::{Context, Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// Data-root-relative path to the migration/cleanup admission lock.
pub const ADMISSION_LOCK_PATH: &str = "client-state/migrations/admission.lock";

/// Ensure a directory exists with private `0700` permissions on Unix.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("create private directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
    }
    Ok(())
}

/// Validate that no existing ancestor component of `path` is a user-owned symlink.
/// Root-owned OS symlinks (such as macOS `/var -> private/var`) are permitted.
pub fn validate_private_path_ancestors(path: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if matches!(component, Component::RootDir | Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if meta.uid() == 0 {
                            continue;
                        }
                    }
                    anyhow::bail!("symlink ancestor refused: {}", current.display());
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(err).with_context(|| format!("stat {}", current.display()));
            }
        }
    }
    Ok(())
}

/// Read a bounded private UTF-8 text file, refusing symlinks or oversized files.
pub fn read_private_text_bounded(path: &Path, max_bytes: usize) -> Result<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("stat {}", path.display())),
    };
    ensure!(!meta.file_type().is_symlink(), "symlink refused: {}", path.display());
    ensure!(meta.is_file(), "not a regular file: {}", path.display());
    ensure!(
        meta.len() <= max_bytes as u64,
        "private file exceeds limit: {}",
        path.display()
    );
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    std::io::Read::by_ref(&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("read {}", path.display()))?;
    ensure!(buf.len() <= max_bytes, "private file grew past limit");
    let text = String::from_utf8(buf).with_context(|| format!("utf8 {}", path.display()))?;
    Ok(Some(text))
}

/// Atomically write bounded UTF-8 text to a private `0600` file via temp + sync + rename.
pub fn atomic_write_private_text_bounded(
    path: &Path,
    content: &str,
    max_bytes: usize,
) -> Result<()> {
    ensure!(content.len() <= max_bytes, "private content exceeds limit");
    let parent = path
        .parent()
        .with_context(|| format!("missing parent for {}", path.display()))?;
    ensure_private_dir(parent)?;
    validate_private_path_ancestors(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("private"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .with_context(|| format!("create temp {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", tmp.display()))?;
    }
    if let Err(err) = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("write temp {}", tmp.display()));
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()));
    }
    sync_directory(parent)?;
    Ok(())
}

/// Fsync a directory handle when supported by the OS.
pub fn sync_directory(directory: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let dir = File::open(directory)
            .with_context(|| format!("open directory {}", directory.display()))?;
        dir.sync_all()
            .with_context(|| format!("sync directory {}", directory.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
    }
    Ok(())
}
