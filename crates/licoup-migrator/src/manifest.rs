//! `.licomig` bundle format, manifest schema, and safe archive extraction.

use anyhow::{Context, Result, anyhow, ensure};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path};
use tar::{Archive, Builder, EntryType, Header};

pub const MANIFEST_SCHEMA: &str = "licoup.migrator-manifest.v1";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const WASM_FILE: &str = "migrator.wasm";

pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
pub const MAX_WASM_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_ARCHIVE_BYTES: u64 = MAX_WASM_BYTES + MAX_MANIFEST_BYTES + 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigratorManifest {
    pub schema: String,
    pub patch_version: String,
    pub min_client_version: String,
    pub domains: Vec<String>,
    pub wasm_sha256: String,
    pub ed25519_public_key_id: String,
    pub ed25519_signature: String,
    pub ml_dsa87_public_key_id: String,
    pub ml_dsa87_signature: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedBundle {
    pub manifest: MigratorManifest,
    pub wasm_bytes: Vec<u8>,
}

/// Canonical deterministic bytes covered by both Ed25519 and ML-DSA-87 signatures.
pub fn canonical_signing_payload(manifest: &MigratorManifest) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct SigningPayload<'a> {
        domains: &'a [String],
        ed25519_public_key_id: &'a str,
        min_client_version: &'a str,
        ml_dsa87_public_key_id: &'a str,
        patch_version: &'a str,
        schema: &'a str,
        wasm_sha256: &'a str,
    }

    let payload = SigningPayload {
        domains: &manifest.domains,
        ed25519_public_key_id: &manifest.ed25519_public_key_id,
        min_client_version: &manifest.min_client_version,
        ml_dsa87_public_key_id: &manifest.ml_dsa87_public_key_id,
        patch_version: &manifest.patch_version,
        schema: &manifest.schema,
        wasm_sha256: &manifest.wasm_sha256,
    };
    serde_json::to_vec(&payload).context("serialize canonical signing payload")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn validate_patch_version(version: &str) -> Result<()> {
    ensure!(!version.is_empty(), "patchVersion must not be empty");
    ensure!(version.len() <= 64, "patchVersion exceeds 64 characters");
    ensure!(
        !version.contains("..")
            && !version.contains('/')
            && !version.contains('\\')
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')),
        "patchVersion contains invalid path characters: {version}"
    );
    Ok(())
}

/// Load a `.licomig` bundle from either a directory or a `.tar.gz` archive path,
/// or fetch a `.tar.gz` archive from an `http://` or `https://` URL.
pub fn load_bundle(source: &str) -> Result<LoadedBundle> {
    if is_http_url(source) {
        let bytes = fetch_url_bounded(source, MAX_ARCHIVE_BYTES)?;
        return extract_tar_gz_bundle(&bytes);
    }
    let path = Path::new(source);
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect bundle source {}", path.display()))?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "bundle source must not be a symlink"
    );
    if metadata.is_dir() {
        load_directory_bundle(path)
    } else if metadata.is_file() {
        let file = File::open(path)?;
        let mut bytes = Vec::new();
        file.take(MAX_ARCHIVE_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            (bytes.len() as u64) <= MAX_ARCHIVE_BYTES,
            "bundle archive exceeds maximum allowed size"
        );
        extract_tar_gz_bundle(&bytes)
    } else {
        Err(anyhow!("bundle source must be a regular file or directory"))
    }
}

pub fn load_manifest_only(source: &str) -> Result<MigratorManifest> {
    let bytes = if is_http_url(source) {
        fetch_url_bounded(source, MAX_MANIFEST_BYTES)?
    } else {
        let path = Path::new(source);
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "manifest source must be a regular file"
        );
        read_file_bounded(path, MAX_MANIFEST_BYTES)?
    };
    serde_json::from_slice(&bytes).context("parse migrator manifest JSON")
}

fn load_directory_bundle(dir: &Path) -> Result<LoadedBundle> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let wasm_path = dir.join(WASM_FILE);

    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .with_context(|| format!("missing {}", manifest_path.display()))?;
    ensure!(
        manifest_meta.is_file() && !manifest_meta.file_type().is_symlink(),
        "manifest.json must be a regular file"
    );
    let wasm_meta = fs::symlink_metadata(&wasm_path)
        .with_context(|| format!("missing {}", wasm_path.display()))?;
    ensure!(
        wasm_meta.is_file() && !wasm_meta.file_type().is_symlink(),
        "migrator.wasm must be a regular file"
    );

    let manifest_bytes = read_file_bounded(&manifest_path, MAX_MANIFEST_BYTES)?;
    let wasm_bytes = read_file_bounded(&wasm_path, MAX_WASM_BYTES)?;
    let manifest: MigratorManifest =
        serde_json::from_slice(&manifest_bytes).context("parse manifest.json")?;
    Ok(LoadedBundle {
        manifest,
        wasm_bytes,
    })
}

pub fn extract_tar_gz_bundle(archive_bytes: &[u8]) -> Result<LoadedBundle> {
    ensure!(
        (archive_bytes.len() as u64) <= MAX_ARCHIVE_BYTES,
        "bundle archive exceeds maximum allowed size"
    );
    let decoder = GzDecoder::new(archive_bytes);
    let mut archive = Archive::new(decoder);
    let mut seen = BTreeSet::new();
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut wasm_bytes: Option<Vec<u8>> = None;

    for entry in archive.entries().context("read .licomig tar entries")? {
        let entry = entry.context("read .licomig tar entry")?;
        let entry_type = entry.header().entry_type();
        ensure!(
            entry_type == EntryType::Regular,
            "unsupported tar entry type in .licomig bundle: {entry_type:?}"
        );
        let rel_path = entry.path().context("read tar entry path")?.into_owned();
        let file_name = validate_single_filename(&rel_path)?;
        ensure!(
            seen.insert(file_name.clone()),
            "duplicate entry in .licomig bundle: {file_name}"
        );

        match file_name.as_str() {
            MANIFEST_FILE => {
                let mut buf = Vec::new();
                entry
                    .take(MAX_MANIFEST_BYTES + 1)
                    .read_to_end(&mut buf)
                    .context("read manifest.json from bundle")?;
                ensure!(
                    (buf.len() as u64) <= MAX_MANIFEST_BYTES,
                    "manifest.json exceeds maximum allowed size"
                );
                manifest_bytes = Some(buf);
            }
            WASM_FILE => {
                let mut buf = Vec::new();
                entry
                    .take(MAX_WASM_BYTES + 1)
                    .read_to_end(&mut buf)
                    .context("read migrator.wasm from bundle")?;
                ensure!(
                    (buf.len() as u64) <= MAX_WASM_BYTES,
                    "migrator.wasm exceeds maximum allowed size"
                );
                wasm_bytes = Some(buf);
            }
            other => {
                return Err(anyhow!("unexpected file in .licomig bundle: {other}"));
            }
        }
    }

    let manifest_bytes =
        manifest_bytes.ok_or_else(|| anyhow!(".licomig bundle missing {MANIFEST_FILE}"))?;
    let wasm_bytes = wasm_bytes.ok_or_else(|| anyhow!(".licomig bundle missing {WASM_FILE}"))?;
    let manifest: MigratorManifest =
        serde_json::from_slice(&manifest_bytes).context("parse manifest.json from bundle")?;
    Ok(LoadedBundle {
        manifest,
        wasm_bytes,
    })
}

/// Pack a manifest and Wasm module into a `.licomig` `.tar.gz` byte archive.
pub fn pack_tar_gz_bundle(manifest: &MigratorManifest, wasm_bytes: &[u8]) -> Result<Vec<u8>> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest)?;
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);

    for (name, bytes) in [
        (MANIFEST_FILE, manifest_bytes.as_slice()),
        (WASM_FILE, wasm_bytes),
    ] {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        builder.append_data(&mut header, name, bytes)?;
    }

    let encoder = builder.into_inner()?;
    Ok(encoder.finish()?)
}

fn validate_single_filename(path: &Path) -> Result<String> {
    let mut components = path.components();
    let Some(first) = components.next() else {
        return Err(anyhow!("empty tar entry path"));
    };
    let Component::Normal(name) = first else {
        return Err(anyhow!(
            "tar entry path must be a plain relative filename: {}",
            path.display()
        ));
    };
    // Allow optional leading `./` handled as CurDir by stripping above; reject anything nested.
    if components.next().is_some() {
        return Err(anyhow!(
            "nested paths are not permitted in .licomig bundles: {}",
            path.display()
        ));
    }
    name.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("tar entry name is not valid UTF-8"))
}

fn read_file_bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf)?;
    ensure!(
        (buf.len() as u64) <= limit,
        "file {} exceeds maximum allowed size",
        path.display()
    );
    Ok(buf)
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

fn fetch_url_bounded(url: &str, limit: u64) -> Result<Vec<u8>> {
    let response = ureq::get(url)
        .call()
        .map_err(|e| anyhow!("failed to fetch {url}: {e}"))?;
    let mut reader = response.into_reader().take(limit + 1);
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    ensure!(
        (buf.len() as u64) <= limit,
        "remote payload from {url} exceeds maximum allowed size"
    );
    Ok(buf)
}
