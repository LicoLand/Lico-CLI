//! Standalone L2 Extension Host & Unified Plugin Marketplace for Lico.
//!
//! Owns:
//! - [`extension_packages`]: `.licopkg` package verification, install journal,
//!   compatibility gating, lifecycle state machines, and safe extraction.
//! - [`process_sandbox`]: OS-level process confinement primitives (macOS Seatbelt).
//! - [`extension_host`]: runtime catalog, two-phase activation, Option-2 strict
//!   `Restricted` sandbox runner (`HOME == write_root`), C14 `host.custody.*` /
//!   `host.peer.*` risk-tiered consent brokers, and `HostBridgeSupervisor`.
//! - [`marketplace`]: Unified Plugin Marketplace catalog fetching/verification,
//!   isolated generation install, C14 capability-delta gate on update, atomic
//!   hot-update swap, rollback, uninstall, and per-plugin fault isolation.
//!
//! Depends strictly downward on L0/L1 contracts (`lico-extension-contracts`,
//! `lico-application`, `lico-foundation`, `lico-conversation`,
//! `lico-a4aa-bridge`). Zero dependency on top-level `lico` / `licoup` or any
//! external plugin under `components/`.

use std::sync::{Arc, OnceLock};

use lico_application::ApplicationFailure;

#[allow(clippy::enum_variant_names)]
pub(crate) mod state_machines {
    include!(concat!(env!("OUT_DIR"), "/state_machines.rs"));
}

pub mod extension_host;
pub mod extension_packages;
pub mod marketplace;

/// Compatibility module alias so moved code referencing `crate::platform::*`
/// resolves inside this crate without re-parenting every internal import.
pub mod platform {
    pub use crate::extension_host;
    pub use crate::extension_packages;
    pub use lico_foundation::platform::process_supervisor;
}

static CLIENT_VERSION_PROVIDER: OnceLock<fn() -> Result<String, &'static str>> = OnceLock::new();
static DEFAULT_AGENT_EXECUTOR: OnceLock<Arc<dyn extension_host::HostAgentExecutor>> =
    OnceLock::new();

/// Install the host's running product version provider (called once by `lico` core).
pub fn install_client_version_provider(
    provider: fn() -> Result<String, &'static str>,
) -> Result<(), &'static str> {
    CLIENT_VERSION_PROVIDER
        .set(provider)
        .map_err(|_| "client_version_provider_already_installed")
}

/// Read the running client product version, falling back to the build/crate version
/// when running standalone (e.g. in isolated crate tests).
pub(crate) fn running_product_version() -> Result<String, ApplicationFailure> {
    if let Some(provider) = CLIENT_VERSION_PROVIDER.get() {
        return provider().map_err(|_| {
            ApplicationFailure::permanent(
                "package_client_version_unavailable",
                "extension/package-install",
            )
            .with_component("extension_packages")
            .with_field("clientVersion")
        });
    }
    if let Some(injected) = option_env!("LICO_CLIENT_PRODUCT_VERSION") {
        let trimmed = injected.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    Ok(env!("CARGO_PKG_VERSION").to_owned())
}

/// Install the default [`extension_host::HostAgentExecutor`] backing `host.agent.execute`.
pub fn install_default_agent_executor(
    executor: Arc<dyn extension_host::HostAgentExecutor>,
) -> Result<(), &'static str> {
    DEFAULT_AGENT_EXECUTOR
        .set(executor)
        .map_err(|_| "default_agent_executor_already_installed")
}

pub(crate) fn default_agent_executor() -> Option<Arc<dyn extension_host::HostAgentExecutor>> {
    DEFAULT_AGENT_EXECUTOR.get().cloned()
}
