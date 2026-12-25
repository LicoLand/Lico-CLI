//! Pure L0 port contracts and constants breaking custody/gateway/network cycles.
//!
//! Zero runtime, database, process, or async dependencies: L1/L2 crates depend
//! on these traits while L3 (`lico`) composes and installs the concrete answers
//! once per process.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Canonical package store subdirectory below a selected data home.
pub const PACKAGE_STORE_DIRECTORY: &str = "extension-packages";

/// Resolve the runtime executable and dispatch an Agent send for inbound
/// paired-device messages (`lico-network` -> host agent runtime).
pub trait DeviceAgentPort: Send + Sync {
    fn available_runtime_executable(&self, agent: &str) -> Option<PathBuf>;
    fn dispatch_send(&self, params: &Value) -> Result<Value, String>;
}

static DEVICE_AGENT_PORT: OnceLock<Arc<dyn DeviceAgentPort>> = OnceLock::new();

pub fn install_device_agent_port(port: Arc<dyn DeviceAgentPort>) -> Result<(), &'static str> {
    DEVICE_AGENT_PORT
        .set(port)
        .map_err(|_| "device_agent_port_already_installed")
}

pub fn device_agent_port() -> Option<Arc<dyn DeviceAgentPort>> {
    DEVICE_AGENT_PORT.get().cloned()
}

/// Read-only lookup for an installed optional extension package's version and
/// declared process entry (`lico-llm-gateway` / `lico-network` -> `extension_packages`).
pub trait InstalledPackageLookup: Send + Sync {
    /// Returns `Ok(Some((version, entry_path)))` when installed with a valid
    /// process entry, `Ok(None)` when absent, or `Err(code)` on store/manifest failure.
    fn installed_version(
        &self,
        store_root: &Path,
        package_id: &str,
    ) -> Result<Option<String>, String>;

    fn installed_process_entry(
        &self,
        store_root: &Path,
        package_id: &str,
    ) -> Result<Option<(String, PathBuf)>, String>;
}

static INSTALLED_PACKAGE_LOOKUP: OnceLock<Arc<dyn InstalledPackageLookup>> = OnceLock::new();

pub fn install_package_lookup(port: Arc<dyn InstalledPackageLookup>) -> Result<(), &'static str> {
    INSTALLED_PACKAGE_LOOKUP
        .set(port)
        .map_err(|_| "installed_package_lookup_already_installed")
}

pub fn package_lookup() -> Option<Arc<dyn InstalledPackageLookup>> {
    INSTALLED_PACKAGE_LOOKUP.get().cloned()
}
