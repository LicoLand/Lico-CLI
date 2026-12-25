use super::*;
#[cfg(unix)]
use lico_foundation::platform::file_security::atomic_write_private_text;
use lico_foundation::platform::{
    file_security::ensure_private_dir, paths::set_portable_data_dir_override,
};
use std::collections::BTreeMap;

struct Fixture {
    temp: tempfile::TempDir,
    previous: Option<PathBuf>,
    home: PathBuf,
    repo: PathBuf,
    tree: PathBuf,
    request: Value,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        set_portable_data_dir_override(self.previous.take());
    }
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let repo = base.join("repo");
        let home = base.join("home");
        ensure_private_dir(&home).unwrap();
        fs::create_dir(&repo).unwrap();
        run(git(&repo).args(["init", "--quiet", "--template="])).unwrap();
        for (key, value) in [
            ("user.name", "Fixture"),
            ("user.email", "fixture@example.invalid"),
            ("core.hooksPath", ".disabled-hooks"),
        ] {
            run(git(&repo).args(["config", key, value])).unwrap();
        }
        fs::write(repo.join("file"), "baseline\n").unwrap();
        run(git(&repo).args(["add", "file"])).unwrap();
        run(git(&repo).args(["commit", "--no-gpg-sign", "-m", "fixture"])).unwrap();
        let previous = set_portable_data_dir_override(Some(home.clone()));
        let prepared =
            handle_sandbox_prepare(json!({"sourceDirectory":repo}).as_object().unwrap()).unwrap();
        let tree = PathBuf::from(prepared["workingDirectory"].as_str().unwrap());
        Self {
            temp,
            previous,
            home,
            repo,
            tree,
            request: json!({"sandboxId":prepared["sandboxId"]}),
        }
    }

    fn manifest(&self) -> PathBuf {
        self.tree.parent().unwrap().join("manifest.json")
    }

    fn promote(&self) -> Result<Value> {
        handle_sandbox_promote(
            &ConversationStore::open_in_memory()?,
            self.request.as_object().unwrap(),
        )
    }

    #[cfg(unix)]
    fn with_profile(&self, argv: Value) -> Value {
        atomic_write_private_text(
            &self.home.join("prism-verify-profiles.json"),
            &json!({"check":argv}).to_string(),
        )
        .unwrap();
        let mut request = self.request.clone();
        request["verifyProfile"] = json!("check");
        request
    }
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                result.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    result
}

#[test]
fn inspect_is_repeatable_without_writing_checkout_objects_indexes_or_manifest() {
    let f = Fixture::new();
    fs::rename(f.tree.join("file"), f.tree.join("moved")).unwrap();
    fs::write(f.tree.join("new"), [0, 1, 255]).unwrap();
    let before = contents(f.temp.path());
    let report = inspect(&f.request).unwrap();
    assert_eq!(report["changedFiles"], json!(["file", "moved", "new"]));
    assert!(
        report["patch"]
            .as_str()
            .unwrap()
            .contains("GIT binary patch")
    );
    assert_eq!(inspect(&f.request).unwrap(), report);
    let mut stale = f.request.clone();
    stale["verifyArgs"] = json!(["git", "status"]);
    assert!(inspect(&stale).is_err());
    assert!(verify(&f.request).is_err());
    assert_eq!(contents(f.temp.path()), before);
    assert!(f.manifest().starts_with(&f.home));
    f.promote().unwrap();
    assert_eq!(fs::read(f.repo.join("new")).unwrap(), [0, 1, 255]);
}

#[cfg(unix)]
#[test]
fn attribute_filter_and_hooks_are_not_observer_effects() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let hooks = f.repo.join("hooks");
    fs::create_dir(&hooks).unwrap();
    let marker = f.home.join("ran");
    let hook = hooks.join("post-index-change");
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    run(git(&f.tree).args(["config", "core.hooksPath"]).arg(&hooks)).unwrap();
    run(git(&f.tree).args(["config", "core.fsmonitor"]).arg(&hook)).unwrap();
    run(git(&f.tree)
        .args(["config", "filter.probe.clean"])
        .arg(format!("touch '{}'; cat", marker.display())))
    .unwrap();
    fs::write(f.tree.join("file"), "edit\n").unwrap();
    assert_eq!(
        inspect(&f.request).unwrap()["changedFiles"],
        json!(["file"])
    );
    fs::write(f.tree.join(".gitattributes"), "file filter=probe\n").unwrap();
    let before = contents(f.temp.path());
    assert_eq!(
        inspect(&f.request).unwrap_err().to_string(),
        "sandbox_verify_required"
    );
    assert!(!marker.exists());
    assert_eq!(contents(f.temp.path()), before);
}

#[cfg(unix)]
#[test]
fn bounded_verification_rejects_mutating_success_and_preserves_stderr() {
    let f = Fixture::new();
    let mut request = f.request.clone();
    request["verifyCommand"] = json!(["/bin/sh", "-c", "echo edit > file; echo diagnostic >&2"]);
    let result = verify(&request).unwrap();
    assert_eq!(result["verification"]["exitCode"], 0);
    assert_eq!(result["verification"]["ok"], false);
    assert_eq!(result["verification"]["output"], "diagnostic\n");
    assert_eq!(
        f.promote().unwrap_err().to_string(),
        "sandbox_verification_failed"
    );
    request["verifyCommand"] = json!(["/bin/sh", "-c", "head -c 70000 /dev/zero"]);
    let result = verify(&request).unwrap();
    assert_eq!(result["verification"]["ok"], true);
    assert_eq!(result["verification"]["truncated"], true);
    assert_eq!(
        result["verification"]["output"].as_str().unwrap().len(),
        65536
    );
}

#[cfg(unix)]
#[test]
fn required_check_is_bound_at_admission_and_stop_reuses_the_lock_and_receipt() {
    let f = Fixture::new();
    let request = f.with_profile(json!([
        "/bin/sh",
        "-c",
        "test -z \"${LICOUP_HOME+x}\" && echo ran >> \"$1\"",
        "verify",
        f.home.join("count")
    ]));
    let mut lease = for_summon(request.as_object().unwrap()).unwrap();
    fs::write(f.tree.join("file"), "checked\n").unwrap();
    assert_eq!(inspect_lease(&lease).unwrap()["promotable"], false);
    assert_eq!(inspect(&f.request).unwrap_err().to_string(), "sandbox_busy");
    let manifest: Value = serde_json::from_slice(&fs::read(f.manifest()).unwrap()).unwrap();
    assert_eq!(manifest["verifiedTree"], "");
    assert!(!manifest.to_string().contains("/bin/sh"));
    f.with_profile(json!(["/usr/bin/false"]));
    assert_eq!(verify_stop(&mut lease).unwrap()["promotable"], true);
    assert_eq!(verify_stop(&mut lease).unwrap()["promotable"], true);
    assert_eq!(fs::read_to_string(f.home.join("count")).unwrap(), "ran\n");
    drop(lease);
    fs::write(f.tree.join("file"), "drift\n").unwrap();
    assert_eq!(
        f.promote().unwrap_err().to_string(),
        "sandbox_verify_required"
    );
    fs::write(f.tree.join("file"), "checked\n").unwrap();
    assert_eq!(
        f.promote().unwrap_err().to_string(),
        "sandbox_verify_required"
    );
    assert_eq!(
        fs::read_to_string(f.repo.join("file")).unwrap(),
        "baseline\n"
    );
}

#[cfg(unix)]
#[test]
fn failed_or_missing_profile_receipt_cannot_be_bypassed_with_an_ad_hoc_success() {
    let f = Fixture::new();
    let request = f.with_profile(json!([
        "/bin/sh",
        "-c",
        "echo run >> \"$1\"; exit 1",
        "verify",
        f.home.join("count")
    ]));
    let mut lease = for_summon(request.as_object().unwrap()).unwrap();
    fs::write(f.tree.join("file"), "edit\n").unwrap();
    for _ in 0..2 {
        assert_eq!(
            verify_stop(&mut lease).unwrap_err().to_string(),
            "sandbox_verify_required"
        );
    }
    assert_eq!(fs::read_to_string(f.home.join("count")).unwrap(), "run\n");
    drop(lease);
    let mut manifest: Value = serde_json::from_slice(&fs::read(f.manifest()).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("verifiedTree");
    fs::write(f.manifest(), manifest.to_string()).unwrap();
    let mut ad_hoc = f.request.clone();
    ad_hoc["verifyArgs"] = json!(["/usr/bin/true"]);
    assert_eq!(
        verify(&ad_hoc).unwrap_err().to_string(),
        "sandbox_verify_required"
    );
    assert_eq!(inspect(&f.request).unwrap()["promotable"], false);
    assert_eq!(
        f.promote().unwrap_err().to_string(),
        "sandbox_verify_required"
    );
}
