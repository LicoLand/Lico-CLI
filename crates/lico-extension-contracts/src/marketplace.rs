//! Unified Plugin Marketplace contract (`lico.marketplace-catalog.v1`).
//!
//! Pure bounded DTOs, capability-delta evaluation, digest/URL/platform checks,
//! and outcome envelopes shared by Lico's CLI, JSON-RPC host, Desktop client,
//! and external plugin registries. Zero network, filesystem, or runtime logic.

use std::collections::BTreeSet;

use lico_application::{ApplicationFailure, CapabilityRiskTier, is_namespaced, is_semver};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::manifest::PermissionRequest;
use crate::profile;
use crate::refusal;

const STAGE: &str = "extension/marketplace";

/// Wire identifier for the signed/digest-pinned Marketplace catalog index.
pub const MARKETPLACE_CATALOG_V1: &str = "lico.marketplace-catalog.v1";

/// Maximum serialized UTF-8 size of one Marketplace catalog document (4 MiB).
pub const MAX_MARKETPLACE_CATALOG_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of plugins listed in one catalog document.
pub const MAX_MARKETPLACE_PLUGINS: usize = 2048;
/// Maximum number of releases retained per plugin entry.
pub const MAX_MARKETPLACE_RELEASES: usize = 128;
/// Maximum number of platform artifacts per release.
pub const MAX_MARKETPLACE_ARTIFACTS: usize = 16;
/// Maximum serialized `.licopkg` artifact size accepted by the Marketplace (128 MiB).
pub const MAX_MARKETPLACE_ARTIFACT_BYTES: u64 = 128 * 1024 * 1024;

/// Supported platform target tags in `marketplace-catalog.v1`.
pub const PLATFORM_ANY: &str = "any";

/// Return the canonical Marketplace platform tag for the current build target.
#[must_use]
pub const fn current_platform_tag() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    )))]
    {
        PLATFORM_ANY
    }
}

/// Optional Ed25519 detached signature envelope over canonical catalog payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogSignature {
    pub key_id: String,
    pub algorithm: String,
    pub signature_base64: String,
}

impl CatalogSignature {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if self.key_id.trim().is_empty() || self.key_id.len() > 128 {
            return Err(refusal::new("marketplace_signature_invalid", STAGE).with_field("keyId"));
        }
        if self.algorithm != "ed25519" {
            return Err(
                refusal::new("marketplace_signature_invalid", STAGE).with_field("algorithm")
            );
        }
        if self.signature_base64.trim().is_empty() || self.signature_base64.len() > 256 {
            return Err(
                refusal::new("marketplace_signature_invalid", STAGE).with_field("signatureBase64")
            );
        }
        Ok(())
    }
}

/// Top-level Marketplace catalog document (`lico.marketplace-catalog.v1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarketplaceCatalog {
    pub schema: String,
    pub catalog_id: String,
    pub display_name: String,
    pub generated_at_unix_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<CatalogSignature>,
    pub plugins: Vec<MarketplacePluginEntry>,
}

impl MarketplaceCatalog {
    /// Canonical unsigned payload bytes used for Ed25519 signing & verification.
    pub fn canonical_unsigned_bytes(&self) -> Result<Vec<u8>, ApplicationFailure> {
        let mut unsigned = self.clone();
        unsigned.signature = None;
        serde_json::to_vec(&unsigned)
            .map_err(|_| refusal::new("marketplace_catalog_invalid", STAGE).with_field("catalog"))
    }

    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if self.schema != MARKETPLACE_CATALOG_V1 {
            return Err(
                refusal::new("marketplace_catalog_schema_invalid", STAGE).with_field("schema")
            );
        }
        if !is_namespaced(&self.catalog_id) || self.catalog_id.len() > 128 {
            return Err(refusal::new("marketplace_catalog_invalid", STAGE).with_field("catalogId"));
        }
        if self.display_name.trim().is_empty() || self.display_name.len() > 200 {
            return Err(
                refusal::new("marketplace_catalog_invalid", STAGE).with_field("displayName")
            );
        }
        if self.plugins.len() > MAX_MARKETPLACE_PLUGINS {
            return Err(refusal::new("marketplace_catalog_too_large", STAGE).with_field("plugins"));
        }
        if let Some(sig) = &self.signature {
            sig.validate()?;
        }
        let mut seen_ids = BTreeSet::new();
        for plugin in &self.plugins {
            plugin.validate()?;
            if !seen_ids.insert(plugin.id.as_str()) {
                return Err(refusal::new("marketplace_catalog_duplicate_plugin", STAGE)
                    .with_field("plugins.id"));
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn find_plugin(&self, plugin_id: &str) -> Option<&MarketplacePluginEntry> {
        self.plugins.iter().find(|p| p.id == plugin_id)
    }
}

/// One plugin listing inside a Marketplace catalog.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarketplacePluginEntry {
    pub id: String,
    pub display_name: String,
    pub publisher: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub releases: Vec<MarketplaceRelease>,
}

impl MarketplacePluginEntry {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_namespaced(&self.id) || self.id.len() > 160 {
            return Err(refusal::new("marketplace_plugin_invalid", STAGE).with_field("plugins.id"));
        }
        if self.display_name.trim().is_empty() || self.display_name.len() > 200 {
            return Err(
                refusal::new("marketplace_plugin_invalid", STAGE).with_field("plugins.displayName")
            );
        }
        if self.publisher.trim().is_empty() || self.publisher.len() > 160 {
            return Err(
                refusal::new("marketplace_plugin_invalid", STAGE).with_field("plugins.publisher")
            );
        }
        if self.description.len() > 2048 {
            return Err(
                refusal::new("marketplace_plugin_invalid", STAGE).with_field("plugins.description")
            );
        }
        if let Some(homepage) = &self.homepage {
            validate_artifact_or_info_url(homepage, false)?;
        }
        if self.releases.is_empty() || self.releases.len() > MAX_MARKETPLACE_RELEASES {
            return Err(
                refusal::new("marketplace_plugin_invalid", STAGE).with_field("plugins.releases")
            );
        }
        let mut seen_versions = BTreeSet::new();
        for release in &self.releases {
            release.validate()?;
            if !seen_versions.insert(release.version.as_str()) {
                return Err(refusal::new("marketplace_duplicate_release", STAGE)
                    .with_field("plugins.releases.version"));
            }
        }
        Ok(())
    }

    /// Select the highest compatible release matching `host_contract_version` and `platform`.
    #[must_use]
    pub fn latest_compatible_release(
        &self,
        host_contract_version: &Version,
        platform: &str,
    ) -> Option<&MarketplaceRelease> {
        self.releases
            .iter()
            .filter(|r| {
                r.is_compatible_with_host(host_contract_version)
                    && r.artifact_for_platform(platform).is_some()
            })
            .max_by(|a, b| {
                let va = Version::parse(&a.version).ok();
                let vb = Version::parse(&b.version).ok();
                va.cmp(&vb)
            })
    }

    /// Find an exact release version.
    #[must_use]
    pub fn release(&self, version: &str) -> Option<&MarketplaceRelease> {
        self.releases.iter().find(|r| r.version == version)
    }
}

/// One versioned, digest-pinned plugin release.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarketplaceRelease {
    pub version: String,
    pub published_at_unix_ms: i64,
    #[serde(default)]
    pub changelog: String,
    pub min_contract_version: String,
    pub max_contract_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_range: Option<String>,
    #[serde(default)]
    pub requested_capabilities: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<PermissionRequest>,
    /// Option-2 strict isolation posture. Only `"restricted"` is accepted;
    /// `"trusted-local"` is unconditionally rejected by the Marketplace.
    #[serde(default = "default_sandbox_mode")]
    pub sandbox_mode: String,
    pub artifacts: Vec<MarketplaceArtifact>,
}

fn default_sandbox_mode() -> String {
    "restricted".to_owned()
}

impl MarketplaceRelease {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if !is_semver(&self.version) {
            return Err(
                refusal::new("marketplace_release_invalid", STAGE).with_field("releases.version")
            );
        }
        if !is_semver(&self.min_contract_version) || !is_semver(&self.max_contract_version) {
            return Err(refusal::new("marketplace_release_invalid", STAGE)
                .with_field("releases.contractVersion"));
        }
        let min_v = Version::parse(&self.min_contract_version)
            .map_err(|_| refusal::new("marketplace_release_invalid", STAGE))?;
        let max_v = Version::parse(&self.max_contract_version)
            .map_err(|_| refusal::new("marketplace_release_invalid", STAGE))?;
        if min_v > max_v {
            return Err(refusal::new("marketplace_release_invalid", STAGE)
                .with_field("releases.contractVersion"));
        }
        if let Some(range) = &self.contract_range
            && VersionReq::parse(range).is_err()
        {
            return Err(refusal::new("marketplace_release_invalid", STAGE)
                .with_field("releases.contractRange"));
        }
        if self.sandbox_mode != "restricted" {
            return Err(refusal::new("extension_isolation_mode_forbidden", STAGE)
                .with_field("releases.sandboxMode"));
        }
        for cap in &self.requested_capabilities {
            if !is_namespaced(cap) {
                return Err(refusal::new("marketplace_release_invalid", STAGE)
                    .with_field("releases.requestedCapabilities"));
            }
        }
        for perm in &self.permissions {
            perm.validate()?;
        }
        if self.artifacts.is_empty() || self.artifacts.len() > MAX_MARKETPLACE_ARTIFACTS {
            return Err(
                refusal::new("marketplace_release_invalid", STAGE).with_field("releases.artifacts")
            );
        }
        let mut seen_platforms = BTreeSet::new();
        for artifact in &self.artifacts {
            artifact.validate()?;
            if !seen_platforms.insert(artifact.platform.as_str()) {
                return Err(
                    refusal::new("marketplace_duplicate_artifact_platform", STAGE)
                        .with_field("releases.artifacts.platform"),
                );
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn is_compatible_with_host(&self, host_contract_version: &Version) -> bool {
        let Ok(min_v) = Version::parse(&self.min_contract_version) else {
            return false;
        };
        let Ok(max_v) = Version::parse(&self.max_contract_version) else {
            return false;
        };
        if host_contract_version < &min_v || host_contract_version > &max_v {
            return false;
        }
        if let Some(range) = &self.contract_range {
            let Ok(req) = VersionReq::parse(range) else {
                return false;
            };
            if !req.matches(host_contract_version) {
                return false;
            }
        }
        true
    }

    #[must_use]
    pub fn artifact_for_platform(&self, platform: &str) -> Option<&MarketplaceArtifact> {
        self.artifacts
            .iter()
            .find(|a| a.platform == platform)
            .or_else(|| self.artifacts.iter().find(|a| a.platform == PLATFORM_ANY))
    }

    /// Deduplicated union of declared C14/permission capability names.
    #[must_use]
    pub fn effective_capabilities(&self) -> BTreeSet<String> {
        let mut caps = BTreeSet::new();
        for cap in &self.requested_capabilities {
            caps.insert(cap.clone());
        }
        for perm in &self.permissions {
            caps.insert(perm.capability.clone());
        }
        caps
    }
}

/// Platform-targeted, SHA-256-pinned `.licopkg` artifact descriptor.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MarketplaceArtifact {
    pub platform: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

impl MarketplaceArtifact {
    pub fn validate(&self) -> Result<(), ApplicationFailure> {
        if self.platform.trim().is_empty()
            || self.platform.len() > 64
            || !self
                .platform
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(refusal::new("marketplace_artifact_invalid", STAGE)
                .with_field("artifacts.platform"));
        }
        validate_artifact_or_info_url(&self.url, true)?;
        if !is_sha256_hex(&self.sha256) {
            return Err(refusal::new("marketplace_artifact_digest_invalid", STAGE)
                .with_field("artifacts.sha256"));
        }
        if self.size_bytes == 0 || self.size_bytes > MAX_MARKETPLACE_ARTIFACT_BYTES {
            return Err(refusal::new("marketplace_artifact_size_invalid", STAGE)
                .with_field("artifacts.sizeBytes"));
        }
        Ok(())
    }
}

/// Strict SHA-256 hex digest validator (exact 64 lowercase ASCII hex digits).
#[must_use]
pub fn is_sha256_hex(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Validate a Marketplace URL.
///
/// Allows `https://`, `file://`, and loopback `http://` (for local mirror/test
/// servers). Plaintext `http://` to non-loopback hosts is refused.
pub fn validate_artifact_or_info_url(
    raw: &str,
    allow_file: bool,
) -> Result<(), ApplicationFailure> {
    let parsed = Url::parse(raw)
        .map_err(|_| refusal::new("marketplace_url_invalid", STAGE).with_field("url"))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "file" if allow_file => Ok(()),
        "http" => {
            let is_loopback = matches!(
                parsed.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
            );
            if is_loopback {
                Ok(())
            } else {
                Err(refusal::new("marketplace_insecure_url_forbidden", STAGE).with_field("url"))
            }
        }
        _ => Err(refusal::new("marketplace_url_scheme_forbidden", STAGE).with_field("url")),
    }
}

/// Result of comparing requested C14 capabilities between installed and candidate releases.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityDeltaReport {
    pub added_capabilities: Vec<String>,
    pub added_high_risk_capabilities: Vec<String>,
    pub removed_capabilities: Vec<String>,
    pub requires_consent: bool,
}

impl CapabilityDeltaReport {
    /// Compute capability delta between previously approved capabilities and candidate capabilities.
    ///
    /// Any newly added high-risk capability (`custody.access`, `peer.handoff`,
    /// `carrier.background`, `agent.execute`, or any unknown risk-gated capability)
    /// sets `requires_consent = true` (default-deny until explicit approval).
    #[must_use]
    pub fn compute(
        previously_approved: &BTreeSet<String>,
        candidate_requested: &BTreeSet<String>,
    ) -> Self {
        let mut added = Vec::new();
        let mut added_high_risk = Vec::new();
        for cap in candidate_requested {
            if !previously_approved.contains(cap) {
                added.push(cap.clone());
                if profile::capability_risk_tier(cap) == CapabilityRiskTier::High {
                    added_high_risk.push(cap.clone());
                }
            }
        }
        let removed: Vec<String> = previously_approved
            .iter()
            .filter(|cap| !candidate_requested.contains(*cap))
            .cloned()
            .collect();
        let requires_consent = !added_high_risk.is_empty();
        Self {
            added_capabilities: added,
            added_high_risk_capabilities: added_high_risk,
            removed_capabilities: removed,
            requires_consent,
        }
    }
}

/// Persisted state of one Marketplace-managed plugin installation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledMarketRecord {
    pub plugin_id: String,
    pub catalog_id: String,
    pub active_version: String,
    pub active_digest: String,
    pub active_generation_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_generation_dir: Option<String>,
    pub sandbox_data_dir: String,
    pub sandbox_mode: String,
    #[serde(default)]
    pub approved_capabilities: Vec<String>,
    pub installed_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
}

/// Outcome envelope for `extensions market install`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketInstallOutcome {
    pub plugin_id: String,
    pub version: String,
    pub digest: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_data_dir: Option<String>,
    pub capability_delta: CapabilityDeltaReport,
}

/// Outcome envelope for `extensions market update`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketUpdateOutcome {
    pub plugin_id: String,
    pub previous_version: String,
    pub target_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_digest: Option<String>,
    /// One of `"updated"`, `"consent_required"`, `"up_to_date"`, `"incompatible"`, `"rejected"`.
    pub status: String,
    pub seamless: bool,
    pub capability_delta: CapabilityDeltaReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Outcome envelope for `extensions rollback`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketRollbackOutcome {
    pub plugin_id: String,
    pub rolled_back_from_version: String,
    pub active_version: String,
    pub active_digest: String,
    pub active_generation_dir: String,
    pub status: String,
}

/// Outcome envelope for `extensions uninstall`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketUninstallOutcome {
    pub plugin_id: String,
    pub removed_versions: Vec<String>,
    pub data_purged: bool,
    pub status: String,
}

/// Search/list filter for Marketplace catalog queries.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketSearchFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default)]
    pub compatible_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn marketplace_catalog_rejects_trusted_local_and_plaintext_remote_urls() {
        let valid_sha = "a".repeat(64);
        let mut bad_mode: MarketplaceCatalog = serde_json::from_value(json!({
            "schema": MARKETPLACE_CATALOG_V1,
            "catalogId": "org.licoland.official",
            "displayName": "Official Lico Marketplace",
            "generatedAtUnixMs": 1_700_000_000_000_i64,
            "plugins": [{
                "id": "org.example.plugin",
                "displayName": "Example",
                "publisher": "Example",
                "releases": [{
                    "version": "1.0.0",
                    "publishedAtUnixMs": 1_700_000_000_000_i64,
                    "minContractVersion": "0.1.0",
                    "maxContractVersion": "1.9.9",
                    "sandboxMode": "trusted-local",
                    "artifacts": [{
                        "platform": "any",
                        "url": "https://plugins.lico.land/example-1.0.0.licopkg",
                        "sha256": valid_sha,
                        "sizeBytes": 128
                    }]
                }]
            }]
        }))
        .unwrap();
        assert_eq!(
            bad_mode.validate().unwrap_err().code,
            "extension_isolation_mode_forbidden"
        );

        bad_mode.plugins[0].releases[0].sandbox_mode = "restricted".to_owned();
        bad_mode.plugins[0].releases[0].artifacts[0].url =
            "http://evil.example.com/plugin.licopkg".to_owned();
        assert_eq!(
            bad_mode.validate().unwrap_err().code,
            "marketplace_insecure_url_forbidden"
        );

        bad_mode.plugins[0].releases[0].artifacts[0].url =
            "http://127.0.0.1:8080/plugin.licopkg".to_owned();
        assert!(bad_mode.validate().is_ok());
    }

    #[test]
    fn capability_delta_flags_only_new_high_risk_capabilities() {
        let prev = BTreeSet::from([
            profile::CAPABILITY_HOST_UI_PUBLISH.to_owned(),
            profile::CAPABILITY_HOST_NOTIFY_POST.to_owned(),
        ]);
        let same_caps = prev.clone();
        let non_escalating = CapabilityDeltaReport::compute(&prev, &same_caps);
        assert!(!non_escalating.requires_consent);
        assert!(non_escalating.added_high_risk_capabilities.is_empty());

        let escalated_caps = BTreeSet::from([
            profile::CAPABILITY_HOST_UI_PUBLISH.to_owned(),
            profile::CAPABILITY_HOST_CUSTODY_ACCESS.to_owned(),
        ]);
        let delta = CapabilityDeltaReport::compute(&prev, &escalated_caps);
        assert!(delta.requires_consent);
        assert_eq!(
            delta.added_high_risk_capabilities,
            vec![profile::CAPABILITY_HOST_CUSTODY_ACCESS.to_owned()]
        );
        assert_eq!(
            delta.removed_capabilities,
            vec![profile::CAPABILITY_HOST_NOTIFY_POST.to_owned()]
        );
    }
}
