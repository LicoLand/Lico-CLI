//! Unified Plugin Marketplace runtime: isolated staging, SHA-256 verification,
//! Option-2 strict `Restricted` enforcement, C14 capability-delta update gate,
//! atomic generation swap, instant rollback, uninstall, and fault isolation.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use lico_application::{ApplicationFailure, CapabilityRiskTier};
use lico_extension_contracts::deployment::PackageSource;
use lico_extension_contracts::host_bridge::is_safe_storage_id;
use lico_extension_contracts::manifest::PackageManifest;
use lico_extension_contracts::marketplace::{
    CapabilityDeltaReport, InstalledMarketRecord, MAX_MARKETPLACE_ARTIFACT_BYTES,
    MarketInstallOutcome, MarketRollbackOutcome, MarketSearchFilter, MarketUninstallOutcome,
    MarketUpdateOutcome, MarketplaceArtifact, MarketplaceCatalog, MarketplacePluginEntry,
    MarketplaceRelease, current_platform_tag,
};
use lico_extension_contracts::profile;
use semver::Version;
use sha2::{Digest, Sha256};

use crate::extension_host::isolation::IsolationMode;
use crate::extension_host::{HostBridgeSupervisor, PermissionDecisionKind};
use crate::extension_packages::artifact::{ArtifactLimits, ExpandedPackage};
use crate::extension_packages::{
    InstallRequest, PackageStore, TrustRecord, content_digest, ensure_private_directory,
    now_unix_ms, read_bounded_text, remove_managed_tree, replace_file_atomically,
    running_client_version, unique_suffix,
};

use super::catalog::{
    CatalogCacheDocument, CatalogSource, TrustedCatalogKey, fetch_bounded_bytes,
    fetch_catalog_bytes, load_catalog_cache, load_config, parse_and_verify_catalog,
    save_catalog_cache, save_config,
};
use super::{MarketplaceLayout, refusal};

const MAX_ACTIVE_POINTER_BYTES: usize = 64 * 1024;

/// Marker type for tests inspecting active pointer paths.
pub struct ActivePointerPath;

impl ActivePointerPath {
    pub fn for_plugin(data_home: &Path, plugin_id: &str) -> PathBuf {
        MarketplaceLayout::new(data_home).active_pointer_path(plugin_id)
    }
}

/// Caller options for `extensions market install`.
#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    pub version: Option<String>,
    pub platform: Option<String>,
    pub catalog_id: Option<String>,
    /// Explicit user approvals for high-risk C14 capabilities requested by the plugin.
    pub approved_capabilities: BTreeSet<String>,
    /// Enforce Option-2 `Restricted` sandbox (rejects any other mode).
    pub sandbox_mode: Option<String>,
    /// Optional SHA-256 digest pin enforced on install (prevents TOCTOU after consent prompt).
    pub expected_digest: Option<String>,
}

/// Caller options for `extensions market update`.
#[derive(Clone, Debug, Default)]
pub struct UpdateOptions {
    pub platform: Option<String>,
    /// Explicit user approval when a new release escalates C14 high-risk capabilities.
    pub approved_capabilities: BTreeSet<String>,
    /// Optional SHA-256 digest pin enforced on update (prevents TOCTOU after consent prompt).
    pub expected_digest: Option<String>,
}

/// Return tuple for [`PluginMarketplace::info`]: `(catalog_entry, installed_record)`.
pub type PluginInfoResult = (
    Option<(String, MarketplacePluginEntry)>,
    Option<InstalledMarketRecord>,
);

/// High-level Marketplace manager bound to one isolated `<data-home>`.
pub struct PluginMarketplace {
    layout: MarketplaceLayout,
}

impl PluginMarketplace {
    /// Open a Marketplace manager over `data_home` (absolute path).
    pub fn open(data_home: &Path) -> Result<Self, ApplicationFailure> {
        if !data_home.is_absolute() {
            return Err(refusal(
                "marketplace_data_home_must_be_absolute",
                Some("dataHome"),
            ));
        }
        ensure_private_directory(data_home)?;
        let canonical = fs::canonicalize(data_home)
            .map_err(|_| refusal("marketplace_data_home_unavailable", Some("dataHome")))?;
        Ok(Self {
            layout: MarketplaceLayout::new(canonical),
        })
    }

    pub fn layout(&self) -> &MarketplaceLayout {
        &self.layout
    }

    pub fn data_home(&self) -> &Path {
        self.layout.data_home()
    }

    fn package_store(&self) -> Result<PackageStore, ApplicationFailure> {
        PackageStore::open(&lico_foundation::platform::paths::package_store_root(
            self.layout.data_home(),
        ))
    }

    fn host_contract_version(&self) -> Result<Version, ApplicationFailure> {
        let raw = running_client_version()?;
        Version::parse(&raw)
            .map_err(|_| refusal("marketplace_host_version_invalid", Some("clientVersion")))
    }

    // -----------------------------------------------------------------------
    // Sources & Catalog Discovery
    // -----------------------------------------------------------------------

    pub fn add_source(
        &self,
        id: &str,
        url: &str,
        require_signature: bool,
    ) -> Result<CatalogSource, ApplicationFailure> {
        if id.trim().is_empty() || id.len() > 128 {
            return Err(refusal("marketplace_source_id_invalid", Some("id")));
        }
        lico_extension_contracts::marketplace::validate_artifact_or_info_url(url, true)?;
        let mut config = load_config(&self.layout)?;
        let source = CatalogSource {
            id: id.to_owned(),
            url: url.to_owned(),
            enabled: true,
            require_signature,
        };
        if let Some(existing) = config.sources.iter_mut().find(|s| s.id == id) {
            *existing = source.clone();
        } else {
            config.sources.push(source.clone());
        }
        save_config(&self.layout, &config)?;
        Ok(source)
    }

    pub fn add_trusted_key(
        &self,
        key_id: &str,
        public_key_base64: &str,
    ) -> Result<TrustedCatalogKey, ApplicationFailure> {
        if key_id.trim().is_empty() || key_id.len() > 128 {
            return Err(refusal("marketplace_signature_key_invalid", Some("keyId")));
        }
        let mut config = load_config(&self.layout)?;
        let key = TrustedCatalogKey {
            key_id: key_id.to_owned(),
            public_key_base64: public_key_base64.to_owned(),
        };
        if let Some(existing) = config.trusted_keys.iter_mut().find(|k| k.key_id == key_id) {
            *existing = key.clone();
        } else {
            config.trusted_keys.push(key.clone());
        }
        save_config(&self.layout, &config)?;
        Ok(key)
    }

    pub fn list_sources(&self) -> Result<Vec<CatalogSource>, ApplicationFailure> {
        Ok(load_config(&self.layout)?.sources)
    }

    /// Fetch, validate, and cache all enabled Marketplace catalog sources.
    pub fn refresh(&self) -> Result<CatalogCacheDocument, ApplicationFailure> {
        let config = load_config(&self.layout)?;
        let mut catalogs = Vec::new();
        for source in &config.sources {
            if !source.enabled {
                continue;
            }
            let bytes = fetch_catalog_bytes(&source.url)?;
            let catalog =
                parse_and_verify_catalog(&bytes, &config.trusted_keys, source.require_signature)?;
            catalogs.push(catalog);
        }
        let cache = CatalogCacheDocument {
            fetched_at_unix_ms: now_unix_ms(),
            catalogs,
        };
        save_catalog_cache(&self.layout, &cache)?;
        Ok(cache)
    }

    /// List or search cached Marketplace plugin entries.
    pub fn search(
        &self,
        filter: &MarketSearchFilter,
    ) -> Result<Vec<(String, MarketplacePluginEntry)>, ApplicationFailure> {
        let cache = load_catalog_cache(&self.layout)?;
        let host_ver = self.host_contract_version()?;
        let default_platform = current_platform_tag();
        let platform = filter.platform.as_deref().unwrap_or(default_platform);
        let query = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_ascii_lowercase);
        let tag = filter
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_ascii_lowercase);

        let mut results = Vec::new();
        for catalog in cache.catalogs {
            for plugin in catalog.plugins {
                if let Some(q) = &query {
                    let hay = format!(
                        "{} {} {} {}",
                        plugin.id, plugin.display_name, plugin.publisher, plugin.description
                    )
                    .to_ascii_lowercase();
                    let tag_match = plugin
                        .tags
                        .iter()
                        .any(|t| t.to_ascii_lowercase().contains(q));
                    if !hay.contains(q) && !tag_match {
                        continue;
                    }
                }
                if let Some(wanted_tag) = &tag
                    && !plugin
                        .tags
                        .iter()
                        .any(|t| t.to_ascii_lowercase() == *wanted_tag)
                {
                    continue;
                }
                if filter.compatible_only
                    && plugin
                        .latest_compatible_release(&host_ver, platform)
                        .is_none()
                {
                    continue;
                }
                results.push((catalog.catalog_id.clone(), plugin));
            }
        }
        Ok(results)
    }

    /// Look up one plugin listing and its installed state (if any).
    pub fn info(&self, plugin_id: &str) -> Result<PluginInfoResult, ApplicationFailure> {
        validate_plugin_id(plugin_id)?;
        let cache = load_catalog_cache(&self.layout)?;
        let entry = cache
            .catalogs
            .into_iter()
            .find_map(|c| c.find_plugin(plugin_id).cloned().map(|p| (c.catalog_id, p)));
        let installed = self.load_active_record(plugin_id)?;
        Ok((entry, installed))
    }

    pub fn installed_list(&self) -> Result<Vec<InstalledMarketRecord>, ApplicationFailure> {
        let dir = self.layout.active_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        for entry in
            fs::read_dir(&dir).map_err(|_| refusal("marketplace_storage_unavailable", None))?
        {
            let entry = entry.map_err(|_| refusal("marketplace_storage_unavailable", None))?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(text) = read_bounded_text(&path, MAX_ACTIVE_POINTER_BYTES)? {
                let record: InstalledMarketRecord = serde_json::from_str(&text)
                    .map_err(|_| refusal("marketplace_active_record_invalid", None))?;
                records.push(record);
            }
        }
        records.sort_by(|a, b| a.plugin_id.cmp(&b.plugin_id));
        Ok(records)
    }

    pub fn load_active_record(
        &self,
        plugin_id: &str,
    ) -> Result<Option<InstalledMarketRecord>, ApplicationFailure> {
        validate_plugin_id(plugin_id)?;
        let Some(text) = read_bounded_text(
            &self.layout.active_pointer_path(plugin_id),
            MAX_ACTIVE_POINTER_BYTES,
        )?
        else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| refusal("marketplace_active_record_invalid", Some("activePointer")))
    }

    fn save_active_record(&self, record: &InstalledMarketRecord) -> Result<(), ApplicationFailure> {
        ensure_private_directory(&self.layout.active_dir())?;
        let text = serde_json::to_string_pretty(record)
            .map_err(|_| refusal("marketplace_active_record_invalid", Some("activePointer")))?;
        replace_file_atomically(&self.layout.active_pointer_path(&record.plugin_id), &text)
    }

    // -----------------------------------------------------------------------
    // Install, Atomic Hot-Update, Rollback & Uninstall
    // -----------------------------------------------------------------------

    /// Install a plugin from the cached Marketplace catalog into an isolated
    /// version generation directory and sync it into `PackageStore`.
    pub fn install(
        &self,
        plugin_id: &str,
        options: &InstallOptions,
    ) -> Result<MarketInstallOutcome, ApplicationFailure> {
        validate_plugin_id(plugin_id)?;
        if let Some(mode) = options.sandbox_mode.as_deref()
            && mode != "restricted"
        {
            return Err(refusal("extension_isolation_mode_forbidden", Some("mode")));
        }

        let (catalog_id, plugin) =
            self.find_catalog_plugin(plugin_id, options.catalog_id.as_deref())?;
        let host_ver = self.host_contract_version()?;
        let default_platform = current_platform_tag();
        let platform = options.platform.as_deref().unwrap_or(default_platform);

        let release = match options.version.as_deref() {
            Some(ver) => {
                let rel = plugin
                    .release(ver)
                    .ok_or_else(|| refusal("marketplace_release_not_found", Some("version")))?;
                if !rel.is_compatible_with_host(&host_ver) {
                    return Err(refusal(
                        "marketplace_contract_incompatible",
                        Some("version"),
                    ));
                }
                rel
            }
            None => plugin
                .latest_compatible_release(&host_ver, platform)
                .ok_or_else(|| refusal("marketplace_no_compatible_release", Some("pluginId")))?,
        };

        let artifact = release
            .artifact_for_platform(platform)
            .ok_or_else(|| refusal("marketplace_platform_artifact_missing", Some("platform")))?;

        let (staged_bytes, manifest, pkg_digest, generation_dir) =
            self.stage_and_verify_release(plugin_id, release, artifact)?;
        if let Some(expected) = options.expected_digest.as_deref()
            && expected != pkg_digest
        {
            let _ = remove_managed_tree(&generation_dir);
            return Err(refusal(
                "marketplace_expected_digest_mismatch",
                Some("expectedDigest"),
            ));
        }

        let requested_caps = effective_manifest_and_release_caps(&manifest, release);
        let delta = CapabilityDeltaReport::compute(&options.approved_capabilities, &requested_caps);
        if delta.requires_consent {
            // Option-2 strict default-deny: refuse install until high-risk caps are approved,
            // leaving active state untouched.
            let _ = remove_managed_tree(&generation_dir);
            return Ok(MarketInstallOutcome {
                plugin_id: plugin_id.to_owned(),
                version: release.version.clone(),
                digest: pkg_digest,
                status: "consent_required".to_owned(),
                generation_dir: None,
                sandbox_data_dir: None,
                capability_delta: delta,
            });
        }

        // Persist isolated sandbox data directory (HOME == write_root).
        let sandbox_data_dir = self.layout.plugin_data_dir(plugin_id);
        ensure_private_directory(&sandbox_data_dir)?;

        // Sync verified artifact into PackageStore for HostBridgeSupervisor execution.
        let store = self.package_store()?;
        let trust = TrustRecord::local_approved(
            content_digest(&staged_bytes),
            manifest.permissions.clone(),
        )?;
        let install_req = InstallRequest::new(
            plugin_id,
            &release.version,
            PackageSource::OfficialDirectory,
            trust,
        );
        let store_installed = match store.install(&install_req, &staged_bytes) {
            Ok(outcome) => outcome.installed,
            Err(err) => {
                // Already installed identically is acceptable on re-install.
                if let Some(existing) = store.installed_version(plugin_id, &release.version)? {
                    if existing.digest == content_digest(&staged_bytes) {
                        existing
                    } else {
                        return Err(err);
                    }
                } else {
                    return Err(err);
                }
            }
        };

        // Record explicit user approvals for this exact (pluginId, version, digest, cap).
        let supervisor =
            HostBridgeSupervisor::open(self.layout.data_home(), IsolationMode::Restricted)?;
        for cap in &requested_caps {
            if options.approved_capabilities.contains(cap) {
                let _ = supervisor.record_permission_for_generation(
                    plugin_id,
                    &store_installed.version,
                    &store_installed.digest,
                    cap,
                    PermissionDecisionKind::AllowAlways,
                )?;
            }
        }

        let now = now_unix_ms();
        let record = InstalledMarketRecord {
            plugin_id: plugin_id.to_owned(),
            catalog_id,
            active_version: release.version.clone(),
            active_digest: pkg_digest.clone(),
            active_generation_dir: generation_dir.display().to_string(),
            previous_version: None,
            previous_digest: None,
            previous_generation_dir: None,
            sandbox_data_dir: sandbox_data_dir.display().to_string(),
            sandbox_mode: "restricted".to_owned(),
            approved_capabilities: requested_caps
                .intersection(&options.approved_capabilities)
                .cloned()
                .collect(),
            installed_at_unix_ms: now,
            updated_at_unix_ms: now,
        };
        self.save_active_record(&record)?;

        Ok(MarketInstallOutcome {
            plugin_id: plugin_id.to_owned(),
            version: release.version.clone(),
            digest: pkg_digest,
            status: "installed".to_owned(),
            generation_dir: Some(generation_dir.display().to_string()),
            sandbox_data_dir: Some(sandbox_data_dir.display().to_string()),
            capability_delta: delta,
        })
    }

    /// Update one installed plugin (or all installed plugins when `plugin_id` is `None`).
    ///
    /// - Non-escalating updates (no newly added high-risk C14 capabilities) perform an
    ///   atomic generation swap, stop ONLY that plugin's sandboxed worker process,
    ///   retain the previous generation for instant rollback, and carry forward
    ///   unchanged approved capability grants scoped to the new digest.
    /// - Capability-escalating updates return `status: "consent_required"` (default-deny)
    ///   and leave the previous version running untouched until explicitly approved.
    pub fn update_one(
        &self,
        plugin_id: &str,
        options: &UpdateOptions,
        supervisor: Option<&HostBridgeSupervisor>,
    ) -> Result<MarketUpdateOutcome, ApplicationFailure> {
        validate_plugin_id(plugin_id)?;
        let Some(current) = self.load_active_record(plugin_id)? else {
            return Err(refusal(
                "marketplace_plugin_not_installed",
                Some("pluginId"),
            ));
        };
        let (catalog_id, plugin) =
            self.find_catalog_plugin(plugin_id, Some(&current.catalog_id))?;
        let host_ver = self.host_contract_version()?;
        let default_platform = current_platform_tag();
        let platform = options.platform.as_deref().unwrap_or(default_platform);

        let Some(target) = plugin.latest_compatible_release(&host_ver, platform) else {
            return Ok(MarketUpdateOutcome {
                plugin_id: plugin_id.to_owned(),
                previous_version: current.active_version.clone(),
                target_version: current.active_version,
                target_digest: None,
                status: "incompatible".to_owned(),
                seamless: false,
                capability_delta: CapabilityDeltaReport {
                    added_capabilities: Vec::new(),
                    added_high_risk_capabilities: Vec::new(),
                    removed_capabilities: Vec::new(),
                    requires_consent: false,
                },
                error_code: Some("marketplace_no_compatible_release".to_owned()),
            });
        };

        let cur_ver = Version::parse(&current.active_version)
            .map_err(|_| refusal("marketplace_active_record_invalid", Some("activeVersion")))?;
        let tgt_ver = Version::parse(&target.version)
            .map_err(|_| refusal("marketplace_release_invalid", Some("version")))?;

        if tgt_ver <= cur_ver {
            return Ok(MarketUpdateOutcome {
                plugin_id: plugin_id.to_owned(),
                previous_version: current.active_version.clone(),
                target_version: target.version.clone(),
                target_digest: Some(current.active_digest),
                status: "up_to_date".to_owned(),
                seamless: false,
                capability_delta: CapabilityDeltaReport {
                    added_capabilities: Vec::new(),
                    added_high_risk_capabilities: Vec::new(),
                    removed_capabilities: Vec::new(),
                    requires_consent: false,
                },
                error_code: None,
            });
        }

        let artifact = target
            .artifact_for_platform(platform)
            .ok_or_else(|| refusal("marketplace_platform_artifact_missing", Some("platform")))?;

        let (staged_bytes, manifest, pkg_digest, generation_dir) =
            self.stage_and_verify_release(plugin_id, target, artifact)?;
        if let Some(expected) = options.expected_digest.as_deref()
            && expected != pkg_digest
        {
            return Err(refusal(
                "marketplace_expected_digest_mismatch",
                Some("expectedDigest"),
            ));
        }

        let prev_approved: BTreeSet<String> =
            current.approved_capabilities.iter().cloned().collect();
        let mut effective_approved = prev_approved.clone();
        for cap in &options.approved_capabilities {
            effective_approved.insert(cap.clone());
        }

        let candidate_caps = effective_manifest_and_release_caps(&manifest, target);
        // Delta against effective approved (prior + explicitly approved in this call).
        let delta = CapabilityDeltaReport::compute(&effective_approved, &candidate_caps);
        if delta.requires_consent {
            // Default-deny: keep current version running untouched!
            return Ok(MarketUpdateOutcome {
                plugin_id: plugin_id.to_owned(),
                previous_version: current.active_version,
                target_version: target.version.clone(),
                target_digest: Some(pkg_digest),
                status: "consent_required".to_owned(),
                seamless: false,
                capability_delta: delta,
                error_code: Some("extension_capability_escalation_consent_required".to_owned()),
            });
        }

        // Compute whether this update required no newly added high-risk grants vs prior.
        let delta_vs_prior = CapabilityDeltaReport::compute(&prev_approved, &candidate_caps);
        let seamless = !delta_vs_prior.requires_consent;

        // Install new generation into PackageStore while old generation stays intact.
        let store = self.package_store()?;
        let trust = TrustRecord::local_approved(
            content_digest(&staged_bytes),
            manifest.permissions.clone(),
        )?;
        let install_req = InstallRequest::new(
            plugin_id,
            &target.version,
            PackageSource::OfficialDirectory,
            trust,
        );
        let store_installed = match store.install(&install_req, &staged_bytes) {
            Ok(outcome) => outcome.installed,
            Err(err) => {
                if let Some(existing) = store.installed_version(plugin_id, &target.version)? {
                    if existing.digest == content_digest(&staged_bytes) {
                        existing
                    } else {
                        return Err(err);
                    }
                } else {
                    return Err(err);
                }
            }
        };

        // Stop ONLY this plugin's sandboxed worker process during atomic swap.
        if let Some(sup) = supervisor {
            let _ = sup.stop_resident_plugin(plugin_id);
        } else if let Ok(sup) =
            HostBridgeSupervisor::open(self.layout.data_home(), IsolationMode::Restricted)
        {
            let _ = sup.stop_resident_plugin(plugin_id);
        }

        // Re-bind unchanged previously approved grants + any newly approved grants
        // to the verified new (pluginId, version, digest, cap).
        let sup_owned;
        let sup_ref = match supervisor {
            Some(s) => s,
            None => {
                sup_owned =
                    HostBridgeSupervisor::open(self.layout.data_home(), IsolationMode::Restricted)?;
                &sup_owned
            }
        };
        let mut persisted_approved = Vec::new();
        for cap in &candidate_caps {
            let was_granted = prev_approved.contains(cap);
            let newly_approved = options.approved_capabilities.contains(cap);
            if was_granted || newly_approved {
                sup_ref.record_permission_for_generation(
                    plugin_id,
                    &store_installed.version,
                    &store_installed.digest,
                    cap,
                    PermissionDecisionKind::AllowAlways,
                )?;
                persisted_approved.push(cap.clone());
            } else if profile::capability_risk_tier(cap) == CapabilityRiskTier::Low {
                // Low-risk capabilities stay non-blocking.
                persisted_approved.push(cap.clone());
            }
        }

        // Atomic pointer swap preserving previous generation for instant rollback.
        let updated = InstalledMarketRecord {
            plugin_id: plugin_id.to_owned(),
            catalog_id,
            active_version: target.version.clone(),
            active_digest: pkg_digest.clone(),
            active_generation_dir: generation_dir.display().to_string(),
            previous_version: Some(current.active_version.clone()),
            previous_digest: Some(current.active_digest),
            previous_generation_dir: Some(current.active_generation_dir),
            sandbox_data_dir: current.sandbox_data_dir,
            sandbox_mode: "restricted".to_owned(),
            approved_capabilities: persisted_approved,
            installed_at_unix_ms: current.installed_at_unix_ms,
            updated_at_unix_ms: now_unix_ms(),
        };
        self.save_active_record(&updated)?;

        Ok(MarketUpdateOutcome {
            plugin_id: plugin_id.to_owned(),
            previous_version: current.active_version,
            target_version: target.version.clone(),
            target_digest: Some(pkg_digest),
            status: "updated".to_owned(),
            seamless,
            capability_delta: delta_vs_prior,
            error_code: None,
        })
    }

    pub fn update_all(
        &self,
        options: &UpdateOptions,
    ) -> Result<Vec<MarketUpdateOutcome>, ApplicationFailure> {
        let installed = self.installed_list()?;
        let mut outcomes = Vec::with_capacity(installed.len());
        for record in installed {
            match self.update_one(&record.plugin_id, options, None) {
                Ok(outcome) => outcomes.push(outcome),
                Err(err) => outcomes.push(MarketUpdateOutcome {
                    plugin_id: record.plugin_id,
                    previous_version: record.active_version.clone(),
                    target_version: record.active_version,
                    target_digest: None,
                    status: "rejected".to_owned(),
                    seamless: false,
                    capability_delta: CapabilityDeltaReport {
                        added_capabilities: Vec::new(),
                        added_high_risk_capabilities: Vec::new(),
                        removed_capabilities: Vec::new(),
                        requires_consent: false,
                    },
                    error_code: Some(err.code),
                }),
            }
        }
        Ok(outcomes)
    }

    /// Instantly swap back to the retained previous generation for `plugin_id`.
    pub fn rollback(
        &self,
        plugin_id: &str,
        supervisor: Option<&HostBridgeSupervisor>,
    ) -> Result<MarketRollbackOutcome, ApplicationFailure> {
        validate_plugin_id(plugin_id)?;
        let Some(current) = self.load_active_record(plugin_id)? else {
            return Err(refusal(
                "marketplace_plugin_not_installed",
                Some("pluginId"),
            ));
        };
        let (Some(prev_ver), Some(prev_digest), Some(prev_dir)) = (
            current.previous_version.clone(),
            current.previous_digest.clone(),
            current.previous_generation_dir.clone(),
        ) else {
            return Err(refusal(
                "marketplace_rollback_unavailable",
                Some("previousVersion"),
            ));
        };
        if !Path::new(&prev_dir).is_dir() {
            return Err(refusal(
                "marketplace_rollback_generation_missing",
                Some("previousGenerationDir"),
            ));
        }

        if let Some(sup) = supervisor {
            let _ = sup.stop_resident_plugin(plugin_id);
        } else if let Ok(sup) =
            HostBridgeSupervisor::open(self.layout.data_home(), IsolationMode::Restricted)
        {
            let _ = sup.stop_resident_plugin(plugin_id);
        }

        // Swap active <-> previous atomically so rollback is reversible too.
        let rolled = InstalledMarketRecord {
            plugin_id: plugin_id.to_owned(),
            catalog_id: current.catalog_id,
            active_version: prev_ver.clone(),
            active_digest: prev_digest.clone(),
            active_generation_dir: prev_dir.clone(),
            previous_version: Some(current.active_version.clone()),
            previous_digest: Some(current.active_digest),
            previous_generation_dir: Some(current.active_generation_dir),
            sandbox_data_dir: current.sandbox_data_dir,
            sandbox_mode: "restricted".to_owned(),
            approved_capabilities: current.approved_capabilities,
            installed_at_unix_ms: current.installed_at_unix_ms,
            updated_at_unix_ms: now_unix_ms(),
        };
        self.save_active_record(&rolled)?;

        Ok(MarketRollbackOutcome {
            plugin_id: plugin_id.to_owned(),
            rolled_back_from_version: current.active_version,
            active_version: prev_ver,
            active_digest: prev_digest,
            active_generation_dir: prev_dir,
            status: "rolled_back".to_owned(),
        })
    }

    /// Uninstall a Marketplace-managed plugin: stops its worker process, removes
    /// all version generation directories & active pointer, preserves
    /// `extensions/data/<plugin-id>/` unless `purge_data == true`.
    pub fn uninstall(
        &self,
        plugin_id: &str,
        purge_data: bool,
        supervisor: Option<&HostBridgeSupervisor>,
    ) -> Result<MarketUninstallOutcome, ApplicationFailure> {
        validate_plugin_id(plugin_id)?;
        let current = self.load_active_record(plugin_id)?;

        if let Some(sup) = supervisor {
            let _ = sup.stop_resident_plugin(plugin_id);
        } else if let Ok(sup) =
            HostBridgeSupervisor::open(self.layout.data_home(), IsolationMode::Restricted)
        {
            let _ = sup.stop_resident_plugin(plugin_id);
        }

        let mut removed_versions = Vec::new();
        if let Some(rec) = &current {
            removed_versions.push(rec.active_version.clone());
            if let Some(prev) = &rec.previous_version
                && prev != &rec.active_version
            {
                removed_versions.push(prev.clone());
            }
        }

        let gen_root = self.layout.plugin_generations_root(plugin_id);
        if gen_root.exists() {
            let _ = remove_managed_tree(&gen_root)?;
        }

        let ptr = self.layout.active_pointer_path(plugin_id);
        if ptr.exists() {
            fs::remove_file(&ptr)
                .map_err(|_| refusal("marketplace_storage_unavailable", Some("activePointer")))?;
        }

        // Remove package store entries for this plugin so HostBridgeSupervisor stops loading it.
        let store = self.package_store()?;
        let installed_versions = store.installed_versions(plugin_id)?;
        for inst in installed_versions {
            if !removed_versions.contains(&inst.version) {
                removed_versions.push(inst.version.clone());
            }
            let version_dir = store.installed_path(plugin_id, &inst.version);
            if let Some(parent) = version_dir.parent()
                && parent.exists()
            {
                let _ = remove_managed_tree(parent);
            }
            let _ = store.remove_installed_record_for_uninstall(plugin_id, &inst.version);
        }

        let data_dir = self.layout.plugin_data_dir(plugin_id);
        let data_purged = if purge_data && data_dir.exists() {
            let _ = remove_managed_tree(&data_dir)?;
            true
        } else {
            false
        };

        Ok(MarketUninstallOutcome {
            plugin_id: plugin_id.to_owned(),
            removed_versions,
            data_purged,
            status: "uninstalled".to_owned(),
        })
    }

    // -----------------------------------------------------------------------
    // Internal Staging & Verification
    // -----------------------------------------------------------------------

    fn find_catalog_plugin(
        &self,
        plugin_id: &str,
        preferred_catalog: Option<&str>,
    ) -> Result<(String, MarketplacePluginEntry), ApplicationFailure> {
        let cache = load_catalog_cache(&self.layout)?;
        if let Some(cat_id) = preferred_catalog
            && let Some(cat) = cache.catalogs.iter().find(|c| c.catalog_id == cat_id)
            && let Some(plugin) = cat.find_plugin(plugin_id)
        {
            return Ok((cat.catalog_id.clone(), plugin.clone()));
        }
        cache
            .catalogs
            .into_iter()
            .find_map(|c| c.find_plugin(plugin_id).cloned().map(|p| (c.catalog_id, p)))
            .ok_or_else(|| refusal("marketplace_plugin_not_found", Some("pluginId")))
    }

    fn stage_and_verify_release(
        &self,
        plugin_id: &str,
        release: &MarketplaceRelease,
        artifact: &MarketplaceArtifact,
    ) -> Result<(Vec<u8>, PackageManifest, String, PathBuf), ApplicationFailure> {
        if release.sandbox_mode != "restricted" {
            return Err(refusal(
                "extension_isolation_mode_forbidden",
                Some("sandboxMode"),
            ));
        }

        ensure_private_directory(&self.layout.staging_dir())?;
        let stage_dir = self
            .layout
            .staging_dir()
            .join(format!("{plugin_id}-{}", unique_suffix()));
        ensure_private_directory(&stage_dir)?;

        let result = (|| {
            let max_bytes = artifact.size_bytes.min(MAX_MARKETPLACE_ARTIFACT_BYTES);
            let bytes = fetch_bounded_bytes(&artifact.url, max_bytes, true)?;
            if bytes.len() as u64 != artifact.size_bytes {
                return Err(refusal(
                    "marketplace_artifact_size_mismatch",
                    Some("sizeBytes"),
                ));
            }
            let actual_sha = sha256_hex(&bytes);
            if actual_sha != artifact.sha256 {
                return Err(refusal(
                    "marketplace_artifact_digest_mismatch",
                    Some("sha256"),
                ));
            }

            let pkg_path = stage_dir.join("package.licopkg");
            fs::write(&pkg_path, &bytes)
                .map_err(|_| refusal("marketplace_stage_write_failed", None))?;

            let generation_dir =
                self.layout
                    .generation_dir(plugin_id, &release.version, &actual_sha);
            if generation_dir.exists() {
                let _ = remove_managed_tree(&generation_dir)?;
            }
            ensure_private_directory(
                generation_dir
                    .parent()
                    .ok_or_else(|| refusal("marketplace_storage_unavailable", None))?,
            )?;
            let extract_tmp = stage_dir.join("extracted");
            let expanded =
                ExpandedPackage::expand(&bytes, &extract_tmp, &ArtifactLimits::default())?;
            let manifest = expanded.manifest().clone();
            if manifest.id != plugin_id {
                return Err(refusal("marketplace_manifest_id_mismatch", Some("id")));
            }
            if manifest.version != release.version {
                return Err(refusal(
                    "marketplace_manifest_version_mismatch",
                    Some("version"),
                ));
            }

            // Atomically move verified extraction into immutable generation dir.
            fs::rename(&extract_tmp, &generation_dir)
                .map_err(|_| refusal("marketplace_generation_commit_failed", None))?;

            Ok((bytes, manifest, actual_sha, generation_dir))
        })();

        let _ = remove_managed_tree(&stage_dir);
        result
    }
}

/// Resolve the active generation's persistent sandbox data dir if Marketplace-managed.
pub fn resolve_marketplace_data_dir(data_home: &Path, plugin_id: &str) -> Option<PathBuf> {
    if !is_safe_storage_id(plugin_id) {
        return None;
    }
    let layout = MarketplaceLayout::new(data_home);
    if !layout.active_pointer_path(plugin_id).exists() {
        return None;
    }
    let dir = layout.plugin_data_dir(plugin_id);
    if ensure_private_directory(&dir).is_ok() {
        Some(dir)
    } else {
        None
    }
}

/// Resolve a catalog source list quickly for callers inspecting Marketplace catalogs.
pub fn list_cached_catalogs(
    data_home: &Path,
) -> Result<Vec<MarketplaceCatalog>, ApplicationFailure> {
    Ok(load_catalog_cache(&MarketplaceLayout::new(data_home))?.catalogs)
}

fn validate_plugin_id(plugin_id: &str) -> Result<(), ApplicationFailure> {
    if !is_safe_storage_id(plugin_id) || !lico_application::is_namespaced(plugin_id) {
        return Err(refusal("marketplace_plugin_id_invalid", Some("pluginId")));
    }
    Ok(())
}

fn effective_manifest_and_release_caps(
    manifest: &PackageManifest,
    release: &MarketplaceRelease,
) -> BTreeSet<String> {
    let mut caps = release.effective_capabilities();
    for perm in &manifest.permissions {
        caps.insert(perm.capability.clone());
    }
    caps
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}
