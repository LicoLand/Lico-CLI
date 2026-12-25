pub use super::super::canonical::{canonical_unsigned_bytes, sha256_file_exact};
use super::super::{github_source, keys, params, signature};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const SCHEMA: &str = "licoup-cli-update-1";
pub const TARGETS_SCHEMA: &str = "licoup-cli-release-targets-1";
pub const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
pub const FILE_NAME: &str = "licoup-update-manifest.json";

const CLI_RELEASE_TARGETS_JSON: &str =
    include_str!("../../../../resources/cli-release-targets.json");

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CliReleaseTarget {
    pub target_id: String,
    pub rust_os: String,
    pub rust_arch: String,
    pub rust_env: String,
    pub node_platform: String,
    pub node_arch: String,
    pub executable_name: String,
    pub desktop_bundled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CliReleaseTargetCatalog {
    schema_version: String,
    targets: Vec<CliReleaseTarget>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: String,
    pub sequence: u64,
    pub expires_at: String,
    pub version: String,
    pub artifacts: Vec<Artifact>,
    pub signatures: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Artifact {
    pub target_id: String,
    pub file_name: String,
    pub sha256: String,
    pub size: u64,
}

pub fn bundled_trust() -> Result<Value> {
    github_source::bundled_public_keys_document()
}

pub fn bundled_targets() -> Result<Vec<CliReleaseTarget>> {
    let catalog: CliReleaseTargetCatalog = serde_json::from_str(CLI_RELEASE_TARGETS_JSON)
        .context("invalid bundled CLI release target catalog")?;
    ensure!(
        catalog.schema_version == TARGETS_SCHEMA && !catalog.targets.is_empty(),
        "invalid bundled CLI release target catalog"
    );
    let mut seen_ids = BTreeSet::new();
    let mut seen_node_hosts = BTreeSet::new();
    for entry in &catalog.targets {
        params::validate_public_identifier(&entry.target_id, "CLI target")?;
        ensure!(
            seen_ids.insert(entry.target_id.as_str())
                && seen_node_hosts.insert((entry.node_platform.as_str(), entry.node_arch.as_str())),
            "duplicate CLI release target entry"
        );
    }
    Ok(catalog.targets)
}

pub fn is_supported_target(target_id: &str) -> Result<bool> {
    Ok(bundled_targets()?
        .iter()
        .any(|entry| entry.target_id == target_id))
}

pub fn resolve_host_target(os: &str, arch: &str, env: &str) -> Result<CliReleaseTarget> {
    bundled_targets()?
        .into_iter()
        .find(|entry| {
            entry.rust_os == os
                && entry.rust_arch == arch
                && (entry.rust_env.is_empty() || entry.rust_env == env)
        })
        .context("unsupported CLI release target")
}

pub fn verify(document: &Value, trust: &Value) -> Result<(Manifest, Vec<String>)> {
    let keys = keys::parse_public_keys_document(trust)?;
    let ids = signature::verify_manifest_role_signatures(
        document,
        &keys,
        trust["offlineRootKeyId"]
            .as_str()
            .context("missing CLI offline role")?,
        trust["onlineSigningKeyId"]
            .as_str()
            .context("missing CLI online role")?,
    )?;
    let manifest: Manifest =
        serde_json::from_value(document.clone()).context("invalid CLI update manifest")?;
    let version =
        semver::Version::parse(&manifest.version).context("invalid CLI update version")?;
    ensure!(
        manifest.schema_version == SCHEMA
            && manifest.sequence > 0
            && !manifest.artifacts.is_empty(),
        "invalid CLI update manifest"
    );
    ensure!(
        OffsetDateTime::parse(&manifest.expires_at, &Rfc3339)? > OffsetDateTime::now_utc(),
        "CLI update manifest expired"
    );
    let known_targets: BTreeSet<String> = bundled_targets()?
        .into_iter()
        .map(|entry| entry.target_id)
        .collect();
    let mut targets = BTreeSet::new();
    for artifact in &manifest.artifacts {
        let target = &artifact.target_id;
        params::validate_public_identifier(target, "CLI target")?;
        ensure!(
            known_targets.contains(target),
            "unsupported CLI release target"
        );
        ensure!(targets.insert(target), "ambiguous CLI release target");
        ensure!(
            artifact.file_name == format!("licoup-{version}-{target}.tar.gz")
                && artifact.sha256.len() == 64
                && artifact.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && (1..=MAX_ARCHIVE).contains(&artifact.size),
            "invalid signed CLI archive"
        );
    }
    Ok((manifest, ids))
}
