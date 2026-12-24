use std::{
    fs,
    io::{Read, Seek, Write},
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use licoup_foundation::platform::file_security::{sync_directory, validate_private_path_ancestors};
use sha2::{Digest, Sha256};

use super::{Artifact, MAX_ARCHIVE, source::Source};

pub(super) fn apply(
    exe: &Path,
    artifact: &Artifact,
    exe_name: &str,
    source: &Source,
    version: &str,
    installed: &semver::Version,
    generation: &same_file::Handle,
) -> Result<()> {
    let parent = exe.parent().context("invalid CLI installation directory")?;
    validate_private_path_ancestors(parent)?;
    let original = fs::symlink_metadata(exe)?;
    ensure!(
        original.is_file(),
        "CLI installation is not a regular executable"
    );
    let mut builder = tempfile::Builder::new();
    builder.prefix(".licoup-update-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let stage = builder
        .tempdir_in(parent.join(".licoup-self-update"))
        .map_err(|_| anyhow::anyhow!("CLI installation directory is not writable"))?;
    let file = download(
        stage.path(),
        artifact,
        source.archive(version, &artifact.file_name)?,
    )?;
    let candidate = stage.path().join(exe_name);
    unpack(file, &candidate, exe_name, &artifact.target_id, version)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = original.permissions().mode() & 0o777;
        ensure!(mode & 0o022 == 0, "unsafe CLI installation permissions");
        fs::set_permissions(&candidate, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(target_os = "macos")]
    verify_signature(&candidate)?;
    smoke(&candidate, version)?;
    let backup = stage.path().join("previous");
    fs::hard_link(exe, &backup).context("CLI rollback backup failed")?;
    sync_directory(stage.path())?;
    ensure!(
        &same_file::Handle::from_path(exe)? == generation
            && original.modified()? == fs::symlink_metadata(exe)?.modified()?
            && &installed_version(exe)? == installed
            && semver::Version::parse(version)?
                .cmp_precedence(installed)
                .is_gt(),
        "CLI installation changed"
    );
    fs::rename(&candidate, exe).context("atomic CLI replacement failed")?;
    if let Err(error) = sync_directory(parent).and_then(|()| smoke(exe, version)) {
        if fs::rename(&backup, exe).is_err() {
            // Preserve the only known-good copy when the OS refuses restoration.
            let _ = stage.keep();
            bail!("CLI rollback requires manual recovery");
        }
        sync_directory(parent)?;
        return Err(error);
    }
    Ok(())
}

fn download(dir: &Path, artifact: &Artifact, reader: impl Read) -> Result<fs::File> {
    let mut archive = tempfile::tempfile_in(dir)?;
    let mut reader = reader.take(artifact.size + 1);
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    let mut total = 0;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(total <= artifact.size, "CLI archive size mismatch");
        hash.update(&buffer[..n]);
        archive.write_all(&buffer[..n])?;
    }
    ensure!(total == artifact.size, "CLI archive size mismatch");
    ensure!(
        artifact
            .sha256
            .eq_ignore_ascii_case(&format!("{:x}", hash.finalize())),
        "CLI archive digest mismatch"
    );
    archive.rewind()?;
    Ok(archive)
}

fn unpack(
    file: impl Read,
    candidate: &Path,
    exe_name: &str,
    target: &str,
    version: &str,
) -> Result<()> {
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let mut binary = false;
    let mut contract = false;
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        ensure!(
            entry.header().entry_type() == tar::EntryType::Regular,
            "invalid CLI archive member type"
        );
        if entry.path_bytes().as_ref() == exe_name.as_bytes() {
            ensure!(
                !binary && (1..=MAX_ARCHIVE).contains(&entry.size()),
                "invalid CLI executable member"
            );
            binary = true;
            let mut out = fs::File::create_new(candidate)?;
            let size = entry.size();
            ensure!(
                std::io::copy(&mut entry, &mut out)? == size,
                "truncated CLI archive"
            );
            out.sync_all()?;
        } else if entry.path_bytes().as_ref() == b"contract.json" {
            ensure!(
                !contract && entry.size() <= 4096,
                "invalid CLI contract member"
            );
            contract = true;
            let value: serde_json::Value = serde_json::from_reader(entry)?;
            ensure!(
                value["cliVersion"] == version && value["target"] == target,
                "CLI archive contract mismatch"
            );
        } else {
            bail!("unexpected CLI archive member");
        }
    }
    ensure!(binary, "missing CLI executable");
    Ok(())
}

fn smoke(path: &Path, version: &str) -> Result<()> {
    ensure!(
        installed_version(path)?.to_string() == version,
        "CLI version check failed"
    );
    Ok(())
}

pub(super) fn installed_version(path: &Path) -> Result<semver::Version> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_file(), "invalid CLI executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (meta.uid() == 0 || meta.uid() == nix::unistd::Uid::effective().as_raw())
                && meta.mode() & 0o022 == 0,
            "untrusted CLI executable"
        );
    }
    #[cfg(target_os = "macos")]
    super::super::workspace::mac_acl::reject_write_grants(path)?;
    #[cfg(windows)]
    crate::platform::windows_update_security::trusted_path(path)?;
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("CLI version check could not start")?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .context("CLI version output unavailable")?
        .take(257)
        .read_to_end(&mut bytes)?;
    ensure!(
        child.wait()?.success() && bytes.len() <= 256,
        "CLI version check failed"
    );
    std::str::from_utf8(&bytes)?
        .trim_end()
        .strip_prefix("lico ")
        .and_then(|v| semver::Version::parse(v).ok())
        .context("CLI version check failed")
}

#[cfg(target_os = "macos")]
fn verify_signature(path: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let evidence = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(path)
        .env("LC_ALL", "C")
        .output()?;
    ensure!(
        evidence.status.success()
            || evidence.stderr.strip_prefix(path.as_os_str().as_bytes())
                == Some(b": code object is not signed at all\n".as_slice()),
        "CLI signature verification failed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    #[test]
    fn extraction_only_writes_a_single_named_regular_executable() {
        let root = tempfile::tempdir().unwrap();
        let host = super::super::current_host_target().unwrap();
        let exe = host.executable_name.as_str();
        for (name, kind) in [
            ("../escape", tar::EntryType::Regular),
            ("wrong", tar::EntryType::Regular),
            (exe, tar::EntryType::Symlink),
            (exe, tar::EntryType::Link),
            (exe, tar::EntryType::Char),
            (exe, tar::EntryType::Block),
            (exe, tar::EntryType::Fifo),
        ] {
            let mut header = tar::Header::new_ustar();
            header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            header.set_entry_type(kind);
            header.set_size(0);
            header.set_cksum();
            let mut writer = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
            writer.append(&header, std::io::empty()).unwrap();
            let bytes = writer.into_inner().unwrap().finish().unwrap();
            let candidate = root.path().join("candidate");
            assert!(unpack(bytes.as_slice(), &candidate, exe, &host.target_id, "1.0.0").is_err());
            assert!(!candidate.exists());
        }
    }
}
