//! Unified Plugin Marketplace distribution, verification, isolated install,
//! C14 capability-delta update gate, atomic generation swap, rollback, and
//! uninstall engine.
//!
//! Filesystem layout under `<data-home>/extensions/`:
//! - `marketplace/sources.json`: configured catalog sources (`https://`, `file://`,
//!   or loopback `http://` mirrors) and optional trusted Ed25519 public keys.
//! - `marketplace/catalog-cache.json`: last fetched & validated catalog cache.
//! - `staging/<plugin-id>-<nonce>/`: isolated download & verification scratch.
//! - `packages/<plugin-id>/<version>-<digest8>/`: immutable extracted generation.
//! - `active/<plugin-id>.json`: atomic swap pointer (`active` + `previous`).
//! - `data/<plugin-id>/`: isolated per-plugin sandbox state (`HOME == write_root`,
//!   `0700`), preserved across updates & rollbacks, removed only on `--purge-data`.

pub mod catalog;
pub mod installer;

pub use catalog::{
    CatalogCacheDocument, CatalogSource, MarketplaceConfig, TrustedCatalogKey, fetch_catalog_bytes,
    load_catalog_cache, load_config, parse_and_verify_catalog, save_catalog_cache, save_config,
};
pub use installer::{ActivePointerPath, InstallOptions, PluginMarketplace, UpdateOptions};

use std::path::{Path, PathBuf};

use lico_application::ApplicationFailure;

pub(crate) const STAGE: &str = "extension/marketplace";
pub(crate) const EXTENSIONS_DIR: &str = "extensions";
pub(crate) const MARKETPLACE_DIR: &str = "marketplace";
pub(crate) const STAGING_DIR: &str = "staging";
pub(crate) const PACKAGES_DIR: &str = "packages";
pub(crate) const ACTIVE_DIR: &str = "active";
pub(crate) const DATA_DIR: &str = "data";
pub(crate) const CONFIG_FILE: &str = "sources.json";
pub(crate) const CATALOG_CACHE_FILE: &str = "catalog-cache.json";

pub(crate) fn refusal(code: &str, field: Option<&str>) -> ApplicationFailure {
    let mut failure =
        ApplicationFailure::permanent(code, STAGE).with_component("extension_marketplace");
    if let Some(f) = field {
        failure = failure.with_field(f);
    }
    failure
}

/// Canonical filesystem layout helper under `<data-home>/extensions/`.
#[derive(Clone, Debug)]
pub struct MarketplaceLayout {
    data_home: PathBuf,
}

impl MarketplaceLayout {
    pub fn new(data_home: impl Into<PathBuf>) -> Self {
        Self {
            data_home: data_home.into(),
        }
    }

    pub fn data_home(&self) -> &Path {
        &self.data_home
    }

    pub fn extensions_root(&self) -> PathBuf {
        self.data_home.join(EXTENSIONS_DIR)
    }

    pub fn marketplace_dir(&self) -> PathBuf {
        self.extensions_root().join(MARKETPLACE_DIR)
    }

    pub fn config_path(&self) -> PathBuf {
        self.marketplace_dir().join(CONFIG_FILE)
    }

    pub fn catalog_cache_path(&self) -> PathBuf {
        self.marketplace_dir().join(CATALOG_CACHE_FILE)
    }

    pub fn staging_dir(&self) -> PathBuf {
        self.extensions_root().join(STAGING_DIR)
    }

    pub fn plugin_generations_root(&self, plugin_id: &str) -> PathBuf {
        self.extensions_root().join(PACKAGES_DIR).join(plugin_id)
    }

    pub fn generation_dir(&self, plugin_id: &str, version: &str, digest_hex: &str) -> PathBuf {
        let short = &digest_hex[..digest_hex.len().min(8)];
        self.plugin_generations_root(plugin_id)
            .join(format!("{version}-{short}"))
    }

    pub fn active_dir(&self) -> PathBuf {
        self.extensions_root().join(ACTIVE_DIR)
    }

    pub fn active_pointer_path(&self, plugin_id: &str) -> PathBuf {
        self.active_dir().join(format!("{plugin_id}.json"))
    }

    pub fn plugin_data_dir(&self, plugin_id: &str) -> PathBuf {
        self.extensions_root().join(DATA_DIR).join(plugin_id)
    }
}
