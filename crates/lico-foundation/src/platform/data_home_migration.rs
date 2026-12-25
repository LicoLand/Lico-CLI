//! Safe atomic one-time migration from legacy `~/.lico-up` / `LicoUp/data-home`
//! to canonical `~/.lico` / `Lico/data-home`.
//!
//! Runs strictly on default data-home resolution (never when an explicit
//! `--data-home`, `LICO_HOME`, `LICO_PORTABLE_DIR`, or test override is set).
//! Skips destructive moves whenever an active OS file lock or live legacy PID
//! lock is detected in the legacy directory or locator area.

use anyhow::{Result, anyhow};
use fs2::FileExt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// Summary of what a one-time migration check did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MigrationOutcome {
    /// New target already exists; nothing migrated.
    AlreadyPresent,
    /// Legacy source did not exist; clean first start.
    NoLegacySource,
    /// Legacy source exists, but an active lock or live process owns it; left untouched.
    SkippedActiveLock,
    /// Legacy source was atomically migrated to the new destination.
    Migrated,
}

/// Check whether an active OS flock or live legacy PID lock appears to hold `legacy_root`.
pub fn legacy_root_has_active_lock(legacy_root: &Path, legacy_locator_dir: Option<&Path>) -> bool {
    if let Some(locator_dir) = legacy_locator_dir {
        let access_lock = locator_dir.join("data-home-access.lock");
        if access_lock.is_file()
            && let Ok(file) = File::options().read(true).write(true).open(&access_lock)
        {
            match FileExt::try_lock_exclusive(&file) {
                Ok(()) => {
                    let _ = FileExt::unlock(&file);
                }
                Err(err) if is_lock_contended(&err) => return true,
                Err(_) => return true,
            }
        }
    }

    // Check common lock/pid markers inside legacy root (unified with Desktop
    // `portable_data_root.dart` and real legacy `~/.lico-up` lock files).
    for rel in [
        ".licoup-workspace.json.lock",
        "client.instance.lock",
        "client-state/client.instance.lock",
        "client-state/conversation-runtime/host-owner.lock",
        "host-owner.lock",
        "daemon.lock",
        "runtime/conversation-host.lock",
        "conversation-host.lock",
        "data-home-access.lock",
    ] {
        let lock_path = legacy_root.join(rel);
        if lock_path.is_file()
            && let Ok(file) = File::options().read(true).write(true).open(&lock_path)
        {
            match FileExt::try_lock_exclusive(&file) {
                Ok(()) => {
                    let _ = FileExt::unlock(&file);
                }
                Err(err) if is_lock_contended(&err) => return true,
                Err(_) => return true,
            }
        }
    }

    // Check for live PID recorded in legacy pid files.
    for rel in [
        "runtime/conversation-host.pid",
        "conversation-host.pid",
        "telegram-gateway/channel.pid",
    ] {
        let pid_path = legacy_root.join(rel);
        if let Ok(content) = fs::read_to_string(&pid_path)
            && let Some(pid) = parse_pid(&content)
            && pid_is_alive(pid)
        {
            return true;
        }
    }

    false
}

fn is_lock_contended(err: &io::Error) -> bool {
    let expected = fs2::lock_contended_error();
    err.raw_os_error().is_some() && err.raw_os_error() == expected.raw_os_error()
}

fn parse_pid(content: &str) -> Option<u32> {
    let trimmed = content.trim();
    if let Ok(pid) = trimmed.parse::<u32>() {
        return (pid > 0).then_some(pid);
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    value
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&pid| pid > 0)
}

fn pid_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return false;
        }
        // kill(pid, 0) checks existence; EPERM means it exists and belongs to another user.
        let rc = unsafe { libc::kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Migrate a legacy data-home directory to `target` if `target` does not exist
/// and `legacy` exists without an active lock.
///
/// Uses atomic `fs::rename` on the same volume, falling back to recursive
/// copy + file-count/size verification + atomic rename + legacy removal across
/// volumes (`EXDEV`).
pub fn migrate_data_dir_once(
    legacy: &Path,
    target: &Path,
    legacy_locator_dir: Option<&Path>,
) -> Result<MigrationOutcome> {
    if target.exists() || fs::symlink_metadata(target).is_ok() {
        return Ok(MigrationOutcome::AlreadyPresent);
    }
    if !legacy.exists() || !legacy.is_dir() {
        return Ok(MigrationOutcome::NoLegacySource);
    }
    if legacy_root_has_active_lock(legacy, legacy_locator_dir) {
        return Ok(MigrationOutcome::SkippedActiveLock);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(legacy, target) {
        Ok(()) => Ok(MigrationOutcome::Migrated),
        Err(err) if is_cross_device(&err) => {
            copy_verify_swap(legacy, target)?;
            Ok(MigrationOutcome::Migrated)
        }
        Err(err) => Err(err.into()),
    }
}

/// Migrate a legacy boot locator file (`LicoUp/data-home`) to `new_locator`
/// (`Lico/data-home`). If the saved path inside the legacy locator points
/// directly at `legacy_default_dir` (`~/.lico-up`), rewrite it to
/// `new_default_dir` (`~/.lico`).
pub fn migrate_locator_file_once(
    legacy_locator: &Path,
    new_locator: &Path,
    legacy_default_dir: &Path,
    new_default_dir: &Path,
) -> Result<MigrationOutcome> {
    if new_locator.exists() || fs::symlink_metadata(new_locator).is_ok() {
        return Ok(MigrationOutcome::AlreadyPresent);
    }
    if !legacy_locator.is_file() {
        return Ok(MigrationOutcome::NoLegacySource);
    }
    if legacy_root_has_active_lock(legacy_default_dir, legacy_locator.parent()) {
        return Ok(MigrationOutcome::SkippedActiveLock);
    }
    let raw = fs::read_to_string(legacy_locator)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(MigrationOutcome::NoLegacySource);
    }
    let saved_path = PathBuf::from(trimmed);
    let updated_path = if saved_path == legacy_default_dir {
        new_default_dir.to_path_buf()
    } else {
        saved_path
    };
    if let Some(parent) = new_locator.parent() {
        crate::platform::file_security::ensure_private_dir(parent)?;
    }
    let payload = format!("{}\n", updated_path.display());
    crate::platform::file_security::atomic_write_private_text_bounded(
        new_locator,
        &payload,
        32 * 1024,
    )?;
    let _ = fs::remove_file(legacy_locator);
    if let Some(old_parent) = legacy_locator.parent() {
        // Best-effort cleanup of empty legacy locator dir (no-op if non-empty).
        let _ = fs::remove_dir(old_parent);
    }
    Ok(MigrationOutcome::Migrated)
}

fn is_cross_device(err: &io::Error) -> bool {
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::EXDEV) {
        return true;
    }
    err.kind() == io::ErrorKind::CrossesDevices
}

#[derive(Default, Debug, Eq, PartialEq)]
struct TreeStats {
    files: u64,
    bytes: u64,
}

fn copy_verify_swap(legacy: &Path, target: &Path) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow!("target data home has no parent directory"))?;
    let staging = parent.join(format!(".lico-migrate-{}", uuid::Uuid::new_v4()));
    let copy_result = (|| -> Result<()> {
        let src_stats = copy_dir_recursive(legacy, &staging)?;
        let dst_stats = compute_tree_stats(&staging)?;
        if src_stats != dst_stats {
            return Err(anyhow!(
                "data-home migration verification mismatch: source={src_stats:?} dest={dst_stats:?}"
            ));
        }
        fs::rename(&staging, target)?;
        fs::remove_dir_all(legacy)?;
        Ok(())
    })();
    if copy_result.is_err() && staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    copy_result
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<TreeStats> {
    let meta = fs::symlink_metadata(src)?;
    fs::create_dir_all(dst)?;
    fs::set_permissions(dst, meta.permissions())?;
    let mut stats = TreeStats::default();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let src_path = entry.path();
        let dst_path = dst.join(name);
        let entry_meta = fs::symlink_metadata(&src_path)?;
        let ft = entry_meta.file_type();
        if ft.is_dir() {
            let child = copy_dir_recursive(&src_path, &dst_path)?;
            stats.files += child.files;
            stats.bytes += child.bytes;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path)?;
            fs::set_permissions(&dst_path, entry_meta.permissions())?;
            stats.files += 1;
            stats.bytes += entry_meta.len();
        } else if ft.is_symlink() {
            let link_target = fs::read_link(&src_path)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link_target, &dst_path)?;
            #[cfg(not(unix))]
            let _ = link_target;
        }
    }
    Ok(stats)
}

fn compute_tree_stats(root: &Path) -> Result<TreeStats> {
    let mut stats = TreeStats::default();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        let ft = meta.file_type();
        if ft.is_dir() {
            let child = compute_tree_stats(&path)?;
            stats.files += child.files;
            stats.bytes += child.bytes;
        } else if ft.is_file() {
            stats.files += 1;
            stats.bytes += meta.len();
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lico-migrate-test-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn migrates_legacy_dir_atomically_and_is_idempotent() {
        let home = temp_home("basic");
        let legacy = home.join(".lico-up");
        let target = home.join(".lico");
        fs::create_dir_all(legacy.join("state")).unwrap();
        fs::write(legacy.join("state/settings.json"), b"{\"ok\":true}").unwrap();

        let first = migrate_data_dir_once(&legacy, &target, None).unwrap();
        assert_eq!(first, MigrationOutcome::Migrated);
        assert!(!legacy.exists());
        assert_eq!(
            fs::read(target.join("state/settings.json")).unwrap(),
            b"{\"ok\":true}"
        );

        let second = migrate_data_dir_once(&legacy, &target, None).unwrap();
        assert_eq!(second, MigrationOutcome::AlreadyPresent);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn skips_migration_when_new_target_already_exists() {
        let home = temp_home("exists");
        let legacy = home.join(".lico-up");
        let target = home.join(".lico");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(legacy.join("old.txt"), b"old").unwrap();
        fs::write(target.join("new.txt"), b"new").unwrap();

        let outcome = migrate_data_dir_once(&legacy, &target, None).unwrap();
        assert_eq!(outcome, MigrationOutcome::AlreadyPresent);
        assert!(legacy.join("old.txt").exists());
        assert!(target.join("new.txt").exists());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn skips_migration_when_active_flock_holds_workspace_lock() {
        let home = temp_home("workspace-flock");
        let legacy = home.join(".lico-up");
        let target = home.join(".lico");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("state.db"), b"live").unwrap();

        let lock_file = File::create(legacy.join(".licoup-workspace.json.lock")).unwrap();
        FileExt::lock_exclusive(&lock_file).unwrap();

        let outcome = migrate_data_dir_once(&legacy, &target, None).unwrap();
        assert_eq!(outcome, MigrationOutcome::SkippedActiveLock);
        assert!(legacy.exists());
        assert!(!target.exists());

        FileExt::unlock(&lock_file).unwrap();
        drop(lock_file);
        let after = migrate_data_dir_once(&legacy, &target, None).unwrap();
        assert_eq!(after, MigrationOutcome::Migrated);
        assert!(target.join("state.db").exists());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn skips_migration_when_active_flock_holds_legacy_locator() {
        let home = temp_home("flock");
        let legacy = home.join(".lico-up");
        let target = home.join(".lico");
        let locator_dir = home.join("Library/Application Support/LicoUp");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&locator_dir).unwrap();
        fs::write(legacy.join("state.db"), b"live").unwrap();

        let lock_file = File::create(locator_dir.join("data-home-access.lock")).unwrap();
        FileExt::lock_exclusive(&lock_file).unwrap();

        let outcome = migrate_data_dir_once(&legacy, &target, Some(&locator_dir)).unwrap();
        assert_eq!(outcome, MigrationOutcome::SkippedActiveLock);
        assert!(legacy.exists());
        assert!(!target.exists());

        FileExt::unlock(&lock_file).unwrap();
        drop(lock_file);
        let after = migrate_data_dir_once(&legacy, &target, Some(&locator_dir)).unwrap();
        assert_eq!(after, MigrationOutcome::Migrated);
        assert!(target.join("state.db").exists());
        let _ = fs::remove_dir_all(home);
    }

    #[cfg(unix)]
    #[test]
    fn skips_migration_when_live_pid_lock_exists() {
        let home = temp_home("pid");
        let legacy = home.join(".lico-up");
        let target = home.join(".lico");
        fs::create_dir_all(legacy.join("runtime")).unwrap();
        fs::write(
            legacy.join("runtime/conversation-host.pid"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();

        let outcome = migrate_data_dir_once(&legacy, &target, None).unwrap();
        assert_eq!(outcome, MigrationOutcome::SkippedActiveLock);
        assert!(legacy.exists());
        assert!(!target.exists());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn migrates_locator_file_and_rewrites_default_legacy_path() {
        let home = temp_home("locator");
        let legacy_default = home.join(".lico-up");
        let new_default = home.join(".lico");
        let legacy_locator = home.join("Library/Application Support/LicoUp/data-home");
        let new_locator = home.join("Library/Application Support/Lico/data-home");
        fs::create_dir_all(legacy_locator.parent().unwrap()).unwrap();
        fs::write(&legacy_locator, format!("{}\n", legacy_default.display())).unwrap();

        let outcome =
            migrate_locator_file_once(&legacy_locator, &new_locator, &legacy_default, &new_default)
                .unwrap();
        assert_eq!(outcome, MigrationOutcome::Migrated);
        assert!(!legacy_locator.exists());
        assert_eq!(
            fs::read_to_string(&new_locator).unwrap().trim(),
            new_default.display().to_string()
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn copy_verify_swap_preserves_nested_files_and_removes_legacy() {
        let home = temp_home("copy-swap");
        let legacy = home.join(".lico-up");
        let target = home.join(".lico");
        fs::create_dir_all(legacy.join("a/b")).unwrap();
        fs::write(legacy.join("a/one.bin"), b"hello").unwrap();
        fs::write(legacy.join("a/b/two.bin"), b"world!").unwrap();

        copy_verify_swap(&legacy, &target).unwrap();
        assert!(!legacy.exists());
        assert_eq!(fs::read(target.join("a/one.bin")).unwrap(), b"hello");
        assert_eq!(fs::read(target.join("a/b/two.bin")).unwrap(), b"world!");
        let _ = fs::remove_dir_all(home);
    }
}
