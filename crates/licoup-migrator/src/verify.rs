//! Dual-signature (Ed25519 + ML-DSA-87) verification and atomic component activation.

use crate::manifest::{
    LoadedBundle, MANIFEST_FILE, MANIFEST_SCHEMA, MigratorManifest, WASM_FILE,
    canonical_signing_payload, sha256_hex, validate_patch_version,
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{
    Signature as Ed25519Signature, Signer as _, SigningKey as Ed25519SigningKey, Verifier as _,
    VerifyingKey as Ed25519VerifyingKey,
};
use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, MlDsa87, Seed, Signature as MlDsaSignature,
    SigningKey as MlDsaSigningKey, VerifyingKey as MlDsaVerifyingKey,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const ML_DSA_CTX: &[u8] = b"licoup.migrator.v1";

pub const COMPONENTS_DIR: &str = "components";
pub const MIGRATOR_DIR: &str = "migrator";
pub const BUNDLES_DIR: &str = "bundles";
pub const ACTIVE_FILE: &str = "active.json";
pub const DISMISSED_FILE: &str = "dismissed.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustKeySet {
    /// Key ID -> base64-encoded 32-byte raw Ed25519 verifying key.
    #[serde(default)]
    pub ed25519_keys: BTreeMap<String, String>,
    /// Key ID -> base64-encoded raw FIPS-204 ML-DSA-87 verifying key (2592 bytes).
    #[serde(default)]
    pub ml_dsa87_keys: BTreeMap<String, String>,
}

impl TrustKeySet {
    /// Compiled production root public keyset. Populated during release signing
    /// ceremonies; empty by default so unprovisioned patches fail closed unless
    /// an explicit trust root is provided.
    pub fn production_roots() -> Self {
        Self::default()
    }

    pub fn from_json_file(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)
            .with_context(|| format!("inspect trust keys file {}", path.display()))?;
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "trust keys path must be a regular file"
        );
        let bytes = fs::read(path)?;
        serde_json::from_slice(&bytes).context("parse trust keys JSON")
    }

    pub fn insert_ed25519(&mut self, key_id: impl Into<String>, key: &Ed25519VerifyingKey) {
        self.ed25519_keys
            .insert(key_id.into(), BASE64.encode(key.to_bytes()));
    }

    pub fn insert_ml_dsa87(&mut self, key_id: impl Into<String>, key: &MlDsaVerifyingKey<MlDsa87>) {
        self.ml_dsa87_keys
            .insert(key_id.into(), BASE64.encode(key.encode().as_slice()));
    }

    pub fn is_empty(&self) -> bool {
        self.ed25519_keys.is_empty() && self.ml_dsa87_keys.is_empty()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivePatchRecord {
    pub schema: String,
    pub patch_version: String,
    pub min_client_version: String,
    pub domains: Vec<String>,
    pub wasm_sha256: String,
    pub installed_at_unix_ms: i64,
}

pub fn migrator_component_dir(portable_root: &Path) -> PathBuf {
    portable_root.join(COMPONENTS_DIR).join(MIGRATOR_DIR)
}

pub fn bundles_dir(portable_root: &Path) -> PathBuf {
    migrator_component_dir(portable_root).join(BUNDLES_DIR)
}

pub fn active_record_path(portable_root: &Path) -> PathBuf {
    migrator_component_dir(portable_root).join(ACTIVE_FILE)
}

pub fn dismissed_record_path(portable_root: &Path) -> PathBuf {
    migrator_component_dir(portable_root).join(DISMISSED_FILE)
}

pub fn load_active_patch(portable_root: &Path) -> Result<Option<(ActivePatchRecord, Vec<u8>)>> {
    let active_path = active_record_path(portable_root);
    if !active_path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(&active_path).context("read active migrator patch record")?;
    let record: ActivePatchRecord =
        serde_json::from_slice(&bytes).context("parse active migrator patch record")?;
    validate_patch_version(&record.patch_version)?;
    let wasm_path = bundles_dir(portable_root)
        .join(&record.patch_version)
        .join(WASM_FILE);
    let wasm_bytes = fs::read(&wasm_path)
        .with_context(|| format!("read active migrator wasm {}", wasm_path.display()))?;
    let actual_digest = sha256_hex(&wasm_bytes);
    ensure!(
        actual_digest == record.wasm_sha256,
        "active migrator wasm digest mismatch (expected {}, got {})",
        record.wasm_sha256,
        actual_digest
    );
    Ok(Some((record, wasm_bytes)))
}

/// Verify manifest schema, client version compatibility, exact Wasm SHA-256,
/// Ed25519 signature, and ML-DSA-87 post-quantum signature. Fails closed on
/// ANY missing, malformed, unknown, or invalid field.
pub fn verify_bundle(
    bundle: &LoadedBundle,
    trust_keys: &TrustKeySet,
    current_client_version: &str,
) -> Result<()> {
    let manifest = &bundle.manifest;
    ensure!(
        manifest.schema == MANIFEST_SCHEMA,
        "unsupported migrator manifest schema: {}",
        manifest.schema
    );
    validate_patch_version(&manifest.patch_version)?;
    ensure!(
        !manifest.domains.is_empty(),
        "migrator manifest must declare at least one domain"
    );

    let min_ver = Version::parse(&manifest.min_client_version)
        .with_context(|| format!("invalid minClientVersion: {}", manifest.min_client_version))?;
    let cur_ver = Version::parse(current_client_version)
        .with_context(|| format!("invalid current client version: {current_client_version}"))?;
    ensure!(
        cur_ver >= min_ver,
        "patch {} requires client >= {min_ver}, current client is {cur_ver}",
        manifest.patch_version
    );

    let actual_sha = sha256_hex(&bundle.wasm_bytes);
    ensure!(
        actual_sha == manifest.wasm_sha256.to_ascii_lowercase(),
        "migrator.wasm SHA-256 mismatch (manifest={}, actual={actual_sha})",
        manifest.wasm_sha256
    );
    ensure!(
        bundle.wasm_bytes.starts_with(b"\0asm"),
        "migrator.wasm does not begin with WebAssembly magic header"
    );

    let signing_payload = canonical_signing_payload(manifest)?;

    // 1. Verify Ed25519 signature.
    let ed_key_b64 = trust_keys
        .ed25519_keys
        .get(&manifest.ed25519_public_key_id)
        .ok_or_else(|| {
            anyhow!(
                "untrusted or unknown ed25519PublicKeyId: {}",
                manifest.ed25519_public_key_id
            )
        })?;
    let ed_key_bytes: [u8; 32] = BASE64
        .decode(ed_key_b64.trim())
        .context("decode ed25519 public key base64")?
        .try_into()
        .map_err(|_| anyhow!("ed25519 public key must be 32 bytes"))?;
    let ed_verifying =
        Ed25519VerifyingKey::from_bytes(&ed_key_bytes).context("parse ed25519 verifying key")?;
    let ed_sig_bytes: [u8; 64] = BASE64
        .decode(manifest.ed25519_signature.trim())
        .context("decode ed25519Signature base64")?
        .try_into()
        .map_err(|_| anyhow!("ed25519Signature must be 64 bytes"))?;
    let ed_sig = Ed25519Signature::from_bytes(&ed_sig_bytes);
    ed_verifying
        .verify(&signing_payload, &ed_sig)
        .map_err(|_| anyhow!("ed25519 signature verification failed"))?;

    // 2. Verify ML-DSA-87 post-quantum signature.
    let pq_key_b64 = trust_keys
        .ml_dsa87_keys
        .get(&manifest.ml_dsa87_public_key_id)
        .ok_or_else(|| {
            anyhow!(
                "untrusted or unknown mlDsa87PublicKeyId: {}",
                manifest.ml_dsa87_public_key_id
            )
        })?;
    let pq_key_bytes = BASE64
        .decode(pq_key_b64.trim())
        .context("decode ml-dsa-87 public key base64")?;
    let pq_key_enc = EncodedVerifyingKey::<MlDsa87>::try_from(pq_key_bytes.as_slice())
        .map_err(|_| anyhow!("ml-dsa-87 public key length mismatch"))?;
    let pq_verifying = MlDsaVerifyingKey::<MlDsa87>::decode(&pq_key_enc);

    let pq_sig_bytes = BASE64
        .decode(manifest.ml_dsa87_signature.trim())
        .context("decode mlDsa87Signature base64")?;
    let pq_sig_enc = EncodedSignature::<MlDsa87>::try_from(pq_sig_bytes.as_slice())
        .map_err(|_| anyhow!("mlDsa87Signature length mismatch"))?;
    let pq_sig = MlDsaSignature::<MlDsa87>::decode(&pq_sig_enc)
        .ok_or_else(|| anyhow!("mlDsa87Signature decode failed"))?;
    ensure!(
        pq_verifying.verify_with_context(&signing_payload, ML_DSA_CTX, &pq_sig),
        "ml-dsa-87 signature verification failed"
    );

    Ok(())
}

/// Verify and atomically install + activate a `.licomig` bundle under
/// `<portable_root>/components/migrator/`.
pub fn verify_and_install_bundle(
    portable_root: &Path,
    bundle: &LoadedBundle,
    trust_keys: &TrustKeySet,
    current_client_version: &str,
) -> Result<ActivePatchRecord> {
    verify_bundle(bundle, trust_keys, current_client_version)?;

    let comp_dir = migrator_component_dir(portable_root);
    let b_dir = bundles_dir(portable_root);
    ensure_private_dir(&portable_root.join(COMPONENTS_DIR))?;
    ensure_private_dir(&comp_dir)?;
    ensure_private_dir(&b_dir)?;

    let version_dir = b_dir.join(&bundle.manifest.patch_version);
    let staging_dir = b_dir.join(format!(
        ".staging-{}-{}",
        bundle.manifest.patch_version,
        now_ms()
    ));
    ensure_private_dir(&staging_dir)?;

    let manifest_bytes = serde_json::to_vec_pretty(&bundle.manifest)?;
    let install_res = (|| -> Result<()> {
        write_private_file(&staging_dir.join(MANIFEST_FILE), &manifest_bytes)?;
        write_private_file(&staging_dir.join(WASM_FILE), &bundle.wasm_bytes)?;
        if version_dir.exists() {
            let backup_dir = b_dir.join(format!(
                ".backup-{}-{}",
                bundle.manifest.patch_version,
                now_ms()
            ));
            fs::rename(&version_dir, &backup_dir)?;
            if let Err(err) = fs::rename(&staging_dir, &version_dir) {
                let _ = fs::rename(&backup_dir, &version_dir);
                return Err(err.into());
            }
            let _ = fs::remove_dir_all(&backup_dir);
        } else {
            fs::rename(&staging_dir, &version_dir)?;
        }
        Ok(())
    })();
    if install_res.is_err() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    install_res?;

    let active = ActivePatchRecord {
        schema: MANIFEST_SCHEMA.to_owned(),
        patch_version: bundle.manifest.patch_version.clone(),
        min_client_version: bundle.manifest.min_client_version.clone(),
        domains: bundle.manifest.domains.clone(),
        wasm_sha256: sha256_hex(&bundle.wasm_bytes),
        installed_at_unix_ms: now_ms(),
    };
    let active_bytes = serde_json::to_vec_pretty(&active)?;
    atomic_write_private_file(&active_record_path(portable_root), &active_bytes)?;
    Ok(active)
}

/// Borrowed dual-signing material (Ed25519 + ML-DSA-87) used by `sign_manifest`.
pub struct DualSigningKeys<'a> {
    pub ed25519_key_id: &'a str,
    pub ed25519_signing_key: &'a Ed25519SigningKey,
    pub ml_dsa87_key_id: &'a str,
    pub ml_dsa87_seed: &'a [u8; 32],
}

/// Sign a migrator manifest with both Ed25519 and ML-DSA-87 keys over the
/// canonical manifest payload.
pub fn sign_manifest(
    patch_version: &str,
    min_client_version: &str,
    domains: Vec<String>,
    wasm_bytes: &[u8],
    keys: &DualSigningKeys<'_>,
) -> Result<MigratorManifest> {
    let mut manifest = MigratorManifest {
        schema: MANIFEST_SCHEMA.to_owned(),
        patch_version: patch_version.to_owned(),
        min_client_version: min_client_version.to_owned(),
        domains,
        wasm_sha256: sha256_hex(wasm_bytes),
        ed25519_public_key_id: keys.ed25519_key_id.to_owned(),
        ed25519_signature: String::new(),
        ml_dsa87_public_key_id: keys.ml_dsa87_key_id.to_owned(),
        ml_dsa87_signature: String::new(),
    };
    let payload = canonical_signing_payload(&manifest)?;
    let ed_sig = keys.ed25519_signing_key.sign(&payload);
    manifest.ed25519_signature = BASE64.encode(ed_sig.to_bytes());

    let seed = Seed::try_from(keys.ml_dsa87_seed.as_slice())
        .map_err(|_| anyhow!("ml-dsa-87 seed must be 32 bytes"))?;
    let ml_key = MlDsaSigningKey::<MlDsa87>::from_seed(&seed);
    let ml_sig = ml_key
        .expanded_key()
        .sign_deterministic(&payload, ML_DSA_CTX)
        .map_err(|_| anyhow!("ml-dsa-87 signing failed"))?;
    manifest.ml_dsa87_signature = BASE64.encode(ml_sig.encode().as_slice());
    Ok(manifest)
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "component path must be a regular directory: {}",
            path.display()
        );
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

pub(crate) fn atomic_write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("target path has no parent directory"))?;
    ensure_private_dir(parent)?;
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        now_ms()
    ));
    let res = (|| -> Result<()> {
        write_private_file(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
