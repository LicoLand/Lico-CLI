use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signer, SigningKey};
use lico::domain::client_update::self_update::manifest::{
    self, Artifact, FILE_NAME, MAX_ARCHIVE, Manifest, SCHEMA,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use zeroize::Zeroizing;

fn read_seed(path: &Path) -> Result<SigningKey> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = opts.open(path).context("signing seed unavailable")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == 32,
        "expected a 32-byte raw Ed25519 seed"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.uid() == nix::unistd::Uid::effective().as_raw()
                && meta.mode() & 0o077 == 0
                && meta.nlink() == 1,
            "signing seed must be private"
        );
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    file.read_exact(seed.as_mut())?;
    Ok(SigningKey::from_bytes(&seed))
}

fn unsigned(version: &str, sequence: u64, expiry: &str, archives: &[PathBuf]) -> Result<Manifest> {
    semver::Version::parse(version)?;
    ensure!(
        sequence > 0 && OffsetDateTime::parse(expiry, &Rfc3339)? > OffsetDateTime::now_utc(),
        "positive sequence and future RFC3339 expiry required"
    );
    ensure!(!archives.is_empty(), "release archive required");
    let prefix = format!("licoup-{version}-");
    let mut targets = BTreeSet::new();
    let mut artifacts = Vec::new();
    for path in archives {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid archive name")?;
        let target = name
            .strip_prefix(&prefix)
            .and_then(|n| n.strip_suffix(".tar.gz"))
            .context("archive does not match release version")?;
        ensure!(
            manifest::is_supported_target(target)? && targets.insert(target),
            "unknown or duplicate release target"
        );
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && (1..=MAX_ARCHIVE).contains(&meta.len()),
            "invalid release archive"
        );
        artifacts.push(Artifact {
            target_id: target.to_owned(),
            file_name: name.to_owned(),
            size: meta.len(),
            sha256: manifest::sha256_file_exact(path, meta.len())?
                .strip_prefix("sha256:")
                .context("unexpected archive digest encoding")?
                .to_owned(),
        });
    }
    artifacts.sort_by(|a, b| a.target_id.cmp(&b.target_id));
    Ok(Manifest {
        schema_version: SCHEMA.into(),
        version: version.into(),
        sequence,
        expires_at: expiry.into(),
        artifacts,
        signatures: Vec::new(),
    })
}

fn sign(
    unsigned: Manifest,
    trust: &Value,
    offline: &SigningKey,
    online: &SigningKey,
) -> Result<Value> {
    let mut doc = serde_json::to_value(unsigned)?;
    let payload = manifest::canonical_unsigned_bytes(&doc);
    doc["signatures"] = Value::Array([("offlineRootKeyId", offline),("onlineSigningKeyId", online)].iter()
        .map(|(role, key)|json!({"keyId":trust[role],"algorithm":"Ed25519","signature":STANDARD.encode(key.sign(&payload).to_bytes())})).collect());
    manifest::verify(&doc, trust)?;
    Ok(doc)
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [
        version,
        seq,
        expiry,
        out_dir,
        offline_path,
        online_path,
        archives @ ..,
    ] = args.as_slice()
    else {
        anyhow::bail!(
            "usage: sign-cli-release VERSION SEQUENCE EXPIRES_AT OUTPUT_DIR OFFLINE_SEED_FILE ONLINE_SEED_FILE ARCHIVE..."
        );
    };
    let doc = unsigned(
        version.to_str().context("invalid version")?,
        seq.to_str().context("invalid sequence")?.parse()?,
        expiry.to_str().context("invalid expiry")?,
        &archives.iter().map(PathBuf::from).collect::<Vec<_>>(),
    )?;
    let trust = manifest::bundled_trust()?;
    let signed = sign(
        doc,
        &trust,
        &read_seed(Path::new(offline_path))?,
        &read_seed(Path::new(online_path))?,
    )?;
    let out = Path::new(out_dir);
    let mut file = tempfile::NamedTempFile::new_in(out)?;
    serde_json::to_writer_pretty(&mut file, &signed)?;
    writeln!(file)?;
    file.as_file().sync_all()?;
    file.persist(out.join(FILE_NAME))?;
    lico_foundation::platform::file_security::sync_directory(out)?;
    Ok(())
}

#[cfg(test)]
#[path = "sign-cli-release-packaged-test.rs"]
mod packaged;

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::OsRng;

    #[test]
    fn release_producer_round_trips_through_cli_verifier() {
        let root = tempfile::tempdir().unwrap();
        let paths: Vec<_> = ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]
            .iter()
            .map(|target| {
                let p = root.path().join(format!("licoup-1.0.0-{target}.tar.gz"));
                fs::write(&p, b"synthetic archive bytes").unwrap();
                p
            })
            .collect();
        let unsigned = || super::unsigned("1.0.0", 23, "2099-01-01T00:00:00Z", &paths).unwrap();
        let off = SigningKey::generate(&mut OsRng);
        let on = SigningKey::generate(&mut OsRng);
        let trust = json!({"offlineRootKeyId":"root","onlineSigningKeyId":"online","keys":{
            "root":STANDARD.encode(off.verifying_key().to_bytes()),"online":STANDARD.encode(on.verifying_key().to_bytes())}});
        let mut doc = sign(unsigned(), &trust, &off, &on).unwrap();
        let (verified, ids) = manifest::verify(&doc, &trust).unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(verified.sequence, 23);
        assert_eq!(verified.artifacts.len(), 2);
        for a in verified.artifacts {
            use sha2::{Digest, Sha256};
            assert_eq!(a.size, b"synthetic archive bytes".len() as u64);
            assert_eq!(
                a.sha256,
                format!("{:x}", Sha256::digest(b"synthetic archive bytes"))
            );
        }
        assert!(sign(unsigned(), &trust, &on, &off).is_err());
        assert!(sign(unsigned(), &trust, &off, &off).is_err());
        doc["artifacts"][0]["size"] = 1.into();
        assert!(manifest::verify(&doc, &trust).is_err());

        let mut bad_target_doc = sign(unsigned(), &trust, &off, &on).unwrap();
        bad_target_doc["artifacts"][0]["targetId"] = "sparc64-unknown-linux-gnu".into();
        bad_target_doc["artifacts"][0]["fileName"] =
            "licoup-1.0.0-sparc64-unknown-linux-gnu.tar.gz".into();
        assert!(manifest::verify(&bad_target_doc, &trust).is_err());
        assert!(!manifest::is_supported_target("sparc64-unknown-linux-gnu").unwrap());
        assert_eq!(manifest::bundled_targets().unwrap().len(), 6);
        assert_eq!(
            manifest::resolve_host_target("macos", "aarch64", "")
                .unwrap()
                .target_id,
            "aarch64-apple-darwin"
        );
    }
}
