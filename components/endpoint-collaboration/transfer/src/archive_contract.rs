//! Wire-format DTOs and canonical data-root area names consumed by the
//! standalone endpoint-collaboration transfer plugin.
//!
//! Keeping these pure data shapes inside the plugin decouples compilation of
//! `components/endpoint-collaboration/transfer` from Lico core internal crates
//! (`licoup-foundation` / `licoup-client-state`).

use serde::{Deserialize, Serialize};

/// Archive layout identifier.
pub const ARCHIVE_LAYOUT: &str = "licoup.full-data-root/v1";

/// Non-portable credential custody domain reported by archive capture.
pub const CREDENTIAL_DOMAIN: &str = "gateway-credential-custody";

/// Data-root-relative path of the non-secret credential inventory document.
pub const CREDENTIAL_INVENTORY_PATH: &str = "llm-api-key-inventory.json";

/// Canonical data-root-relative client-state directory name.
pub const CLIENT_STATE_DIR: &str = "client-state";

/// Canonical data-root-relative activity journal directory name.
pub const ACTIVITY_DIR: &str = "activity";

/// Canonical data-root-relative snapshots directory name.
pub const SNAPSHOT_DIR: &str = "snapshots";

/// One captured entry inside a full-data-root archive manifest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InventoryEntry {
    pub path: String,
    pub kind: InventoryKind,
    #[serde(default)]
    pub size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InventoryKind {
    File,
    Directory,
}

/// Recovery completeness declaration emitted by archive capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecoveryCoverage {
    Complete,
    Limited,
}

/// A domain whose secrets cannot travel inside a portable archive.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoveryLimitation {
    pub domain: String,
    pub reason: String,
}

/// Portable archive manifest produced by the host's full-data-root capture.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub layout: String,
    pub container: String,
    pub source_home: String,
    pub created_at_unix: u64,
    pub coverage: RecoveryCoverage,
    #[serde(default)]
    pub limitations: Vec<RecoveryLimitation>,
    pub entries: Vec<InventoryEntry>,
    pub total_bytes: u64,
}
