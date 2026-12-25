use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
#[cfg(unix)]
use flate2::{Compression, write::GzEncoder};
use rand_core::OsRng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

struct Fixture {
    root: tempfile::TempDir,
    cli: PathBuf,
    target: String,
    offline: SigningKey,
    online: SigningKey,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        licoup_foundation::platform::file_security::ensure_private_dir(root.path()).unwrap();
        let cli = root
            .path()
            .join(format!("lico{}", std::env::consts::EXE_SUFFIX));
        fs::write(
            &cli,
            format!("#!/bin/sh\necho lico {}\n", env!("CARGO_PKG_VERSION")),
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let platform = if cfg!(target_os = "macos") {
            "apple-darwin"
        } else if cfg!(windows) {
            "pc-windows-msvc"
        } else {
            "unknown-linux-gnu"
        };
        let target = format!("{}-{platform}", std::env::consts::ARCH);
        let f = Self {
            root,
            cli,
            target,
            offline: SigningKey::generate(&mut OsRng),
            online: SigningKey::generate(&mut OsRng),
        };
        f.write("keys.json",&json!({"offlineRootKeyId":"offline","onlineSigningKeyId":"online",
            "keys":{"offline":STANDARD.encode(f.offline.verifying_key().as_bytes()),"online":STANDARD.encode(f.online.verifying_key().as_bytes())}}));
        f
    }

    fn write(&self, name: &str, value: &Value) {
        fs::write(self.root.path().join(name), value.to_string()).unwrap();
    }

    fn cmd(&self, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.current_dir(self.root.path())
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("LICOUP_HOME", self.root.path().join("home"))
            .env("LICO_MOBILE_RELAY_NATIVE_SECRET_STORE", "disabled");
        cmd
    }

    fn update(&self, check: bool) -> (bool, Value) {
        let params = json!({"manifestPath":self.root.path().join("manifest.json"), "check":check});
        let trust = super::source::document(&self.root.path().join("keys.json")).unwrap();
        match super::run_pinned(&params, &self.cli, &trust) {
            Ok(v) => (true, v),
            Err(_) => (false, Value::Null),
        }
    }

    fn manifest(&self, bytes: &[u8], sequence: u64) -> Value {
        let name = format!("licoup-999.0.0-{}.tar.gz", self.target);
        fs::write(self.root.path().join(&name), bytes).unwrap();
        json!({"schemaVersion":"licoup-cli-update-1","sequence":sequence,"expiresAt":"2099-01-01T00:00:00Z",
            "version":"999.0.0","artifacts":[{"targetId":self.target,"fileName":name,"size":bytes.len(),"sha256":format!("{:x}",Sha256::digest(bytes))}]})
    }

    fn sign(&self, manifest: &Value) -> Value {
        let mut canonical = manifest.clone();
        canonical.sort_all_objects();
        let payload = canonical.to_string();
        let mut signed = manifest.clone();
        signed["signatures"]=json!([("offline",&self.offline),("online",&self.online)].map(|(id,key)|json!({
            "algorithm":"Ed25519","keyId":id,"signature":STANDARD.encode(key.sign(payload.as_bytes()).to_bytes())})));
        self.write("manifest.json", &signed);
        signed
    }
}

#[test]
fn standalone_check_rejects_replay_equivocation_expiry_tamper_and_missing_role() {
    let f = Fixture::new();
    let manifest = f.manifest(b"synthetic", 2);
    let signed = f.sign(&manifest);
    let (ok, result) = f.update(true);
    assert!(ok);
    assert_eq!(result["runningVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(result["availableVersion"], "999.0.0");
    assert_eq!(result["verifiedKeyIds"], json!(["offline", "online"]));
    assert_eq!(result["targetId"], f.target);
    assert_eq!(result["updateAvailable"], true);
    assert_eq!(result["publicMetadataOnly"], true);
    assert!(!result.to_string().contains(f.root.path().to_str().unwrap()));
    assert!(f.update(true).0);
    for (key, value) in [
        ("sequence", json!(1)),
        ("expiresAt", json!("2098-01-01T00:00:00Z")),
        ("expiresAt", json!("2000-01-01T00:00:00Z")),
    ] {
        let mut invalid = manifest.clone();
        invalid[key] = value;
        f.sign(&invalid);
        assert!(!f.update(true).0);
    }
    let mut missing = signed.clone();
    missing["signatures"].as_array_mut().unwrap().pop();
    f.write("manifest.json", &missing);
    assert!(!f.update(true).0);
    let mut tampered = signed;
    tampered["sequence"] = json!(3);
    f.write("manifest.json", &tampered);
    assert!(!f.update(true).0);
}

#[cfg(unix)]
fn archive(script: &[u8]) -> Vec<u8> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o755);
    header.set_size(script.len() as u64);
    header.set_cksum();
    archive.append_data(&mut header, "lico", script).unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

#[cfg(unix)]
#[test]
fn standalone_install_checks_digest_size_and_restores_failed_candidate() {
    let f = Fixture::new();
    let bytes = archive(
        b"#!/bin/sh\ncase \"$0\" in */.licoup-update-*/*) echo 'lico 999.0.0';; *) exit 1;; esac\n",
    );
    let manifest = f.manifest(&bytes, 1);
    f.sign(&manifest);
    let file = f
        .root
        .path()
        .join(manifest["artifacts"][0]["fileName"].as_str().unwrap());
    fs::write(&file, vec![0; bytes.len()]).unwrap();
    assert!(!f.update(false).0);
    fs::write(&file, b"short").unwrap();
    assert!(!f.update(false).0);
    fs::write(&file, bytes).unwrap();
    assert!(!f.update(false).0);
    let out = f.cmd(&f.cli).arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        format!("lico {}", env!("CARGO_PKG_VERSION"))
    );
    f.sign(&f.manifest(&archive(b"#!/bin/sh\necho 'lico 999.0.0'\n"), 2));
    assert_eq!(f.update(false).1["phase"], "applied");
    assert_eq!(
        f.cmd(&f.cli).arg("--version").output().unwrap().stdout,
        b"lico 999.0.0\n"
    );
}

#[test]
fn stale_updater_observes_the_installed_version_and_cannot_override_the_lock() {
    let f = Fixture::new();
    f.sign(&f.manifest(b"unused", 4));
    fs::write(&f.cli, b"#!/bin/sh\necho lico 1000.0.0\n").unwrap();
    let (ok, v) = f.update(false);
    assert!(ok);
    assert_eq!(v["phase"], "upToDate");
    assert_eq!(v["runningVersion"], "1000.0.0");
    let trust = super::source::document(&f.root.path().join("keys.json")).unwrap();
    let params = json!({"manifestPath": f.root.path().join("manifest.json"),"stateRoot":f.root.path().join("other")});
    assert!(super::run_pinned(&params, &f.cli, &trust).is_err());
    f.sign(&f.manifest(b"unused", 3));
    assert!(!f.update(true).0);
}

#[test]
fn local_signed_manifest_obeys_installed_track_matrix() {
    for (installed, candidate, allowed) in [
        ("0.3.4", "0.4.0-rc.1", false),
        ("0.3.4", "0.4.0", true),
        ("0.3.4-rc.1", "0.4.0-rc.1", true),
        ("0.3.4-rc.1", "0.4.0", true),
    ] {
        let f = Fixture::new();
        fs::write(&f.cli, format!("#!/bin/sh\necho lico {installed}\n")).unwrap();
        let mut doc = f.manifest(b"unused", 1);
        doc["version"] = candidate.into();
        doc["artifacts"][0]["fileName"] = format!("licoup-{candidate}-{}.tar.gz", f.target).into();
        f.sign(&doc);
        let (ok, v) = f.update(true);
        assert_eq!(ok, allowed);
        if allowed {
            assert_eq!(v["updateAvailable"], true);
        } else {
            assert!(!f.update(false).0);
            assert!(
                !f.root
                    .path()
                    .join(".licoup-self-update/checkpoint.json")
                    .exists()
            );
        }
    }
}
