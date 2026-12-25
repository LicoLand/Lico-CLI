use std::{
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use licoup_foundation::platform::file_security as secure;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{handoff, native_runner::plan::ApplyPlan, workspace};

#[derive(Serialize, Deserialize)]
struct Swap {
    target: PathBuf,
    old: (u64, u64),
    new: (u64, u64),
    directory: (u64, u64),
    gui_pid: i32,
    bundle_id: String,
    phase: Phase,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
enum Phase {
    Prepared,
    Restoring,
    Restored,
    Claimed,
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_dir(), "bundle directory changed");
    Ok((m.dev(), m.ino()))
}

fn install_parent(path: &Path) -> Result<PathBuf> {
    // /Applications is normally root:admin 0775. Its administrators already
    // control the live installation; no launcher or journal is staged there.
    if path == Path::new("/Applications") {
        let m = fs::symlink_metadata(path)?;
        ensure!(
            m.is_dir() && m.uid() == 0 && m.gid() == 80 && m.mode() & 0o002 == 0,
            "untrusted system installation"
        );
        workspace::mac_acl::reject_write_grants(path)?;
        return Ok(path.to_owned());
    }
    workspace::trusted_directory(path)
}

impl Swap {
    fn paths(&self, root: &Path, receipt: &Value) -> Result<(PathBuf, PathBuf)> {
        let work = workspace::workspace_path(
            root,
            receipt["workspace"]
                .as_str()
                .context("missing update workspace")?,
        )?;
        let parent = self
            .target
            .parent()
            .context("invalid update installation")?;
        ensure!(
            self.target.is_absolute()
                && install_parent(parent)? == parent
                && self.target.extension().is_some_and(|e| e == "app"),
            "invalid update installation"
        );
        let candidate = work.join("expanded").join(self.target.file_name().unwrap());
        Ok((work, candidate))
    }

    fn exchanged(&self, sibling: &Path) -> Result<bool> {
        let live = identity(&self.target)?;
        let other = identity(sibling)?;
        ensure!(
            self.old != self.new
                && ((live == self.old && other == self.new)
                    || (live == self.new && other == self.old)),
            "unrecognized update generations"
        );
        Ok(live == self.new)
    }

    fn exchange(&self, candidate: &Path) -> Result<()> {
        let a = CString::new(self.target.as_os_str().as_bytes())?;
        let b = CString::new(candidate.as_os_str().as_bytes())?;
        ensure!(
            unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0,
            "atomic bundle exchange failed"
        );
        secure::sync_directory(candidate.parent().unwrap())?;
        secure::sync_directory(self.target.parent().unwrap())
    }

    fn save(&self, root: &Path, receipt: &Value) -> Result<()> {
        let mut record = receipt.clone();
        record["macSwap"] = serde_json::to_value(self)?;
        secure::atomic_write_private_text_bounded(
            &root.join(handoff::HANDOFF),
            &record.to_string(),
            handoff::RECEIPT_LIMIT,
        )
    }

    fn finish(&self, root: &Path, receipt: &Value) -> Result<()> {
        let expected = match self.phase {
            Phase::Restored => self.old,
            Phase::Claimed => self.new,
            _ => anyhow::bail!("incomplete bundle exchange"),
        };
        ensure!(
            identity(&self.target)? == expected,
            "unexpected live bundle generation"
        );
        let (work, _) = self.paths(root, receipt)?;
        if work.try_exists()? {
            ensure!(
                identity(&work)? == self.directory,
                "update workspace changed"
            );
            workspace::cleanup(root, receipt)?;
        }
        handoff::retire_replacement(root)?;
        secure::remove_private_state_marker(&root.join(handoff::HANDOFF))?;
        Ok(())
    }

    fn restore(&mut self, root: &Path, receipt: &Value, candidate: &Path) -> Result<()> {
        self.phase = Phase::Restoring;
        self.save(root, receipt)?;
        if self.exchanged(candidate)? {
            self.exchange(candidate)?;
        }
        self.phase = Phase::Restored;
        self.save(root, receipt)?;
        self.finish(root, receipt)
    }
}

fn read_attempt(root: &Path, attempt: &str) -> Result<Option<(Value, Swap)>> {
    let Some(raw) = secure::read_existing_private_text_bounded(
        &root.join(handoff::HANDOFF),
        handoff::RECEIPT_LIMIT,
    )?
    else {
        return Ok(None);
    };
    let receipt: Value = serde_json::from_str(&raw)?;
    if receipt["attemptId"] != attempt {
        return Ok(None);
    }
    let swap = serde_json::from_value(receipt["macSwap"].clone())?;
    Ok(Some((receipt, swap)))
}

pub(super) fn dispatch(
    root: &Path,
    plan: &ApplyPlan,
    mut receipt: Value,
    work: tempfile::TempDir,
) -> Result<()> {
    let install = install_parent(&plan.install_root)?;
    let name = plan.app_dir.as_deref().context("missing bundle name")?;
    let target = install.join(name);
    let candidate = plan.expanded_dir.join(name);
    let old = identity(&target)?;
    let new = identity(&candidate)?;
    ensure!(
        old.0 == new.0 && old != new,
        "atomic bundle exchange requires one volume"
    );
    let swap = Swap {
        target,
        old,
        new,
        directory: identity(work.path())?,
        phase: Phase::Prepared,
        gui_pid: plan.gui_pid.parse()?,
        bundle_id: plan
            .bundle_id
            .clone()
            .context("missing bundle identifier")?,
    };
    let helper = work.path().join("launcher");
    fs::copy(std::env::current_exe()?, &helper)?;
    fs::File::open(&helper)?.sync_all()?;
    let lease = secure::open_private_lock_file(&work.path().join("launcher.lock"))?;
    fs2::FileExt::lock_exclusive(&lease)?;
    let attempt = uuid::Uuid::new_v4().to_string();
    receipt["attemptId"] = attempt.clone().into();
    receipt["workspace"] = work
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid workspace")?
        .into();
    secure::sync_directory(work.path())?;
    let guard = handoff::lock(root)?;
    ensure!(!handoff::pending(root)?, "another update is pending");
    swap.save(root, &receipt)?;
    let _ = work.keep();
    // stdin transfers the locked open file description across exec without
    // exposing the descriptor to unrelated children of this multithreaded host.
    let child = Command::new(helper)
        .args(["internal-update-launcher"])
        .arg(root)
        .arg(&attempt)
        .stdin(Stdio::from(lease))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(_) => {
            let mut swap = swap;
            swap.restore(root, &receipt, &candidate)?;
            anyhow::bail!("could not launch update helper");
        }
    };
    drop(guard);
    if plan.wait {
        ensure!(child.wait()?.success(), "update helper failed");
    }
    Ok(())
}

fn quit(bundle: &str) {
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", &format!("tell application id \"{bundle}\" to quit")])
        .stdin(Stdio::null())
        .status();
}

pub fn launcher_action(root: &Path, attempt: &str) -> Result<()> {
    workspace::trusted_directory(root)?;
    let (pid, bundle) = {
        let _guard = handoff::lock(root)?;
        let (receipt, swap) = read_attempt(root, attempt)?.context("update attempt unavailable")?;
        let (work, _) = swap.paths(root, &receipt)?;
        use std::os::fd::AsFd;
        let inherited = fs::File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        let descriptor = inherited.metadata()?;
        let lease = fs::symlink_metadata(work.join("launcher.lock"))?;
        ensure!(
            descriptor.is_file()
                && descriptor.dev() == lease.dev()
                && descriptor.ino() == lease.ino()
                && swap.phase == Phase::Prepared,
            "update launcher lease unavailable"
        );
        fs2::FileExt::try_lock_exclusive(&inherited)?;
        super::params::validate_bundle_id(&swap.bundle_id)?;
        ensure!(swap.gui_pid > 1, "invalid GUI process");
        (swap.gui_pid, swap.bundle_id)
    };
    quit(&bundle);
    while unsafe { libc::kill(pid, 0) } == 0 {
        std::thread::sleep(Duration::from_secs(1));
    }
    let target = {
        let _guard = handoff::lock(root)?;
        let (receipt, swap) = read_attempt(root, attempt)?.context("update attempt unavailable")?;
        let (work, candidate) = swap.paths(root, &receipt)?;
        ensure!(
            identity(&work)? == swap.directory
                && swap.phase == Phase::Prepared
                && !swap.exchanged(&candidate)?,
            "unexpected update placement"
        );
        super::native_runner::macos_integrity::verify_bundle_pair(
            &swap.target,
            &candidate,
            &bundle,
        )?;
        ensure!(!swap.exchanged(&candidate)?, "update installation changed");
        swap.exchange(&candidate)?;
        swap.target
    };
    let mut child = Command::new("/usr/bin/open")
        .arg("-W")
        .arg(&target)
        .stdin(Stdio::null())
        .spawn()
        .ok();
    loop {
        let _guard = handoff::lock(root)?;
        let Some((receipt, mut swap)) = read_attempt(root, attempt)? else {
            return Ok(());
        };
        if swap.phase == Phase::Restoring
            || child
                .as_mut()
                .map(|c| c.try_wait())
                .transpose()?
                .flatten()
                .is_some()
            || child.is_none()
        {
            if child.is_some() && swap.phase == Phase::Restoring {
                drop(_guard);
                quit(&bundle);
                if let Some(child) = &mut child {
                    child.wait()?;
                }
                child = None;
                continue;
            }
            let (_, candidate) = swap.paths(root, &receipt)?;
            swap.restore(root, &receipt, &candidate)?;
            anyhow::bail!("update candidate did not claim");
        }
        drop(_guard);
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub(super) fn recover(
    root: &Path,
    receipt: &Value,
    version: &str,
    track: crate::domain::product_identity::ReleaseTrack,
) -> Result<()> {
    recover_at(
        root,
        receipt,
        version,
        track.as_str(),
        &std::env::current_exe()?,
    )
}

fn recover_at(root: &Path, receipt: &Value, version: &str, track: &str, exe: &Path) -> Result<()> {
    let mut swap: Swap = serde_json::from_value(receipt["macSwap"].clone())?;
    let (work, candidate) = swap.paths(root, receipt)?;
    if matches!(swap.phase, Phase::Restored | Phase::Claimed) {
        return swap.finish(root, receipt);
    }
    ensure!(
        identity(&work)? == swap.directory,
        "update workspace changed"
    );
    let lease = secure::open_private_lock_file(&work.join("launcher.lock"))?;
    let active = match fs2::FileExt::try_lock_exclusive(&lease) {
        Ok(()) => false,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => true,
        Err(e) => return Err(e.into()),
    };
    let exchanged = swap.exchanged(&candidate)?;
    if swap.phase == Phase::Prepared && exchanged && exe.starts_with(&swap.target) {
        if receipt["version"] == version && receipt["targetReleaseTrack"] == track {
            swap.phase = Phase::Claimed;
            swap.save(root, receipt)?;
            return swap.finish(root, receipt);
        }
        swap.phase = Phase::Restoring;
        swap.save(root, receipt)?;
    }
    if !active {
        swap.restore(root, receipt, &candidate)?;
        if exchanged && exe.starts_with(&swap.target) {
            anyhow::bail!("update candidate restored");
        }
    } else if swap.phase == Phase::Restoring {
        anyhow::bail!("update rollback pending");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::work_admission::{MaintenanceOperation, WorkAdmission};
    use serde_json::json;

    fn interrupt(exchanged: bool, restoring: bool, reversed: bool, claim: bool) {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let owner = WorkAdmission::open(&root);
        owner
            .begin_maintenance(MaintenanceOperation::ClientReplacement)
            .unwrap();
        let work = workspace::attempt(&root).unwrap().keep();
        let live = root.join("Fixture.app");
        let sibling = work.join("expanded/Fixture.app");
        for (dir, marker) in [(&live, b"old"), (&sibling, b"new")] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("marker"), marker).unwrap();
        }
        let mut swap = Swap {
            target: live.clone(),
            old: identity(&live).unwrap(),
            new: identity(&sibling).unwrap(),
            directory: identity(&work).unwrap(),
            phase: Phase::Prepared,
            gui_pid: 2,
            bundle_id: "synthetic.app".into(),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let receipt = json!({"receiptId":super::super::canonical::sha256_hex(b"fixture"),"attemptId":id,"workspace":work.file_name().unwrap().to_str().unwrap(),
            "version":"1.0.0","targetReleaseTrack":"stable"});
        swap.save(&root, &receipt).unwrap();
        if exchanged {
            swap.exchange(&sibling).unwrap();
        }
        if restoring {
            swap.phase = Phase::Restoring;
            swap.save(&root, &receipt).unwrap();
        }
        if reversed {
            swap.exchange(&sibling).unwrap();
        }
        let (record, _) = read_attempt(&root, &id).unwrap().unwrap();
        let boot = if claim {
            live.join("Contents/MacOS/lico")
        } else {
            root.join("unrelated")
        };
        recover_at(&root, &record, "1.0.0", "stable", &boot).unwrap();
        assert_eq!(
            fs::read(live.join("marker")).unwrap(),
            if claim { b"new" } else { b"old" }
        );
        assert!(!work.exists());
        assert!(!handoff::pending(&root).unwrap());
        assert!(owner.barrier().unwrap().is_none());
        handoff::reconcile_startup_handoff(&root).unwrap();
    }

    #[test]
    fn interruption_before_exchange_reopens_original() {
        interrupt(false, false, false, false);
    }
    #[test]
    fn interruption_after_exchange_without_completion_marker_allows_candidate_claim() {
        interrupt(true, false, false, true);
    }
    #[test]
    fn interrupted_rollback_completes_before_or_after_reverse_exchange() {
        interrupt(true, true, false, false);
        interrupt(true, true, true, false);
    }
}
