use anyhow::{Context, Result, ensure};
use lico_foundation::platform::file_security as secure;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[cfg(target_os = "macos")]
pub(super) mod mac_acl;

pub(super) fn trusted_directory(path: &Path) -> Result<PathBuf> {
    secure::validate_private_path_ancestors(path)?;
    #[cfg(windows)]
    crate::platform::windows_update_security::trusted_path(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Validate the lexical chain root-first: canonicalization alone can hide a
        // replaceable parent behind an otherwise acceptable system symlink.
        let mut current = PathBuf::new();
        for component in std::path::absolute(path)?.components() {
            current.push(component);
            let meta = fs::symlink_metadata(&current)?;
            if meta.is_symlink() {
                ensure!(meta.uid() == 0, "untrusted update symlink");
                continue;
            }
            check_unix_directory(&current, &meta, current == path)?;
        }
    }
    let path = fs::canonicalize(path).context("update directory unavailable")?;
    #[cfg(unix)]
    for dir in path.ancestors() {
        check_unix_directory(dir, &fs::symlink_metadata(dir)?, dir == path)?;
    }
    Ok(path)
}

#[cfg(unix)]
fn check_unix_directory(path: &Path, meta: &fs::Metadata, leaf: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        meta.is_dir()
            && (meta.uid() == 0 || meta.uid() == nix::unistd::Uid::effective().as_raw())
            && (meta.mode() & 0o022 == 0 || (!leaf && meta.mode() & 0o1000 != 0)),
        "update directory has untrusted ancestors"
    );
    #[cfg(target_os = "macos")]
    mac_acl::reject_write_grants(path)?;
    #[cfg(not(target_os = "macos"))]
    let _ = path;
    Ok(())
}

pub(super) fn validate_root_location(path: &Path) -> Result<()> {
    let existing = path
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .context("missing update root")?;
    trusted_directory(existing)?;
    secure::validate_private_path_ancestors(path)?;
    Ok(())
}

pub(super) fn private_child(parent: &Path, name: &str) -> Result<PathBuf> {
    let dir = trusted_directory(parent)?.join(name);
    #[cfg(windows)]
    crate::platform::windows_update_security::private_directory(&dir)?;
    #[cfg(unix)]
    {
        let mut builder = fs::DirBuilder::new();
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
        match builder.create(&dir) {
            Ok(()) => secure::sync_directory(parent)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(meta.is_dir(), "invalid update workspace");
    secure::validate_path_owner(&meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o777 == 0o700,
            "insecure update workspace"
        );
    }
    trusted_directory(&dir)
}

pub(super) fn attempt(root: &Path) -> Result<tempfile::TempDir> {
    let parent = private_child(root, ".licoup-update-attempts")?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("attempt-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let work = builder.tempdir_in(&parent)?;
    trusted_directory(work.path())?;
    secure::sync_directory(&parent)?;
    Ok(work)
}

pub(super) fn workspace_path(root: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        name.strip_prefix("attempt-").is_some_and(|s| !s.is_empty()
            && s.len() <= 64
            && s.bytes().all(|c| c.is_ascii_alphanumeric())),
        "invalid update workspace"
    );
    Ok(trusted_directory(root)?
        .join(".licoup-update-attempts")
        .join(name))
}

pub(super) fn cleanup(root: &Path, receipt: &serde_json::Value) -> Result<()> {
    if let Some(name) = receipt.get("workspace") {
        let dir = workspace_path(root, name.as_str().context("invalid update workspace")?)?;
        if dir.try_exists()? {
            trusted_directory(&dir)?;
            super::tree::remove_generated_directory(&dir)?;
            secure::sync_directory(dir.parent().unwrap())?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[cfg(target_os = "macos")]
    #[test]
    fn attempt_rejects_extended_acl_write_grants_on_an_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("nested");
        fs::create_dir(&root).unwrap();
        assert!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow delete_child"])
                .arg(tmp.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(attempt(&root).is_err());
        assert!(!root.join(".licoup-update-attempts").exists());
    }

    #[test]
    fn attempt_rejects_replaceable_ancestors_and_is_private_and_unique() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(attempt(&nested).is_err());
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let a = attempt(&nested).unwrap();
        let b = attempt(&nested).unwrap();
        assert_ne!(a.path(), b.path());
        assert_eq!(
            fs::metadata(a.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}
