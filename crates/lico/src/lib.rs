extern crate self as lico;

pub mod contracts;
mod conv_host_ports;
pub mod core;
pub mod domain;
pub mod ffi;
pub mod migrate_bridge;
pub mod platform;
pub mod platform_bridge;
pub mod runtime_mcp_composition;

/// The agent-execution port every caller above the platform layer reaches.
///
/// One port owns execution, cancellation, steering, session resume and history
/// for every Agent. `lico-agent-drivers` declares it; the platform layer
/// answers it with this host's own conversation lane; this module is the entry
/// a caller names, so no caller reaches the lane, the registry or an Agent's
/// own module directly.
///
/// It stays at the crate root, above both layers, for the same reason
/// [`target_port`] does, and the binaries and suites below reach it through the
/// facade functions re-exported here rather than through a new public module.
pub(crate) mod agent_port;

// The agent-execution port's public entries. A binary or an integration suite
// names these; every caller inside this crate names `crate::agent_port`.
pub use agent_port::{
    cancel as cancel_agent_turn, dispatch as dispatch_agent_operation, send as send_agent_turn,
    steer as steer_agent_turn,
};

/// Every declarative state machine this host compiles from
/// `resources/state-machines`. The JSON configuration is the transition
/// authority; an owner that reads a machine names it through this module.
#[allow(clippy::enum_variant_names)]
pub(crate) mod state_machines {
    include!(concat!(env!("OUT_DIR"), "/state_machines.rs"));
}

/// The Agent inventory composition: this host's answers for the port
/// `lico-agent-targets` declares.
///
/// Like the environment-port and product-version bindings below, it lives at
/// the crate root, above both layers: each fact is answered by the module that
/// owns it, and neither layer has to know the other. The public
/// [`agent_target_port`] accessor is the one path to it.
pub(crate) mod target_port;

/// The driver core's lane composition: this host's own conversation, generic
/// CLI, caller-manager and collaboration lanes, in the shape
/// `lico-agent-drivers` reads them through its port.
///
/// It lives at the crate root for the same reason [`target_port`] does: two of
/// its answers read domain facts, and the platform layer may not reach the
/// domain layer. The layer that owns each fact stays where it is; this module
/// joins them once, above both.
pub(crate) mod host_lane;
/// The model catalogue composition: this host's answers for the port
/// `lico-model-catalog` declares.
///
/// It lives at the crate root for the same reason the inventory's does: the
/// catalogue owns the selection facts, this host owns the probe, the
/// declarations and the data roots, and neither layer has to know the other.
pub(crate) mod model_catalog_port;

/// The process composition entry: installs this host's answers for the ports
/// its layers ask.
///
/// It lives at the crate root, above both layers, so neither layer has to know
/// the other: a layer declares the port it needs, the other owns the fact, and
/// this function joins them once per process. That covers the environment
/// ports the domain asks, the gateway runtime's ports, the stop control's
/// Subagent-claim dispatcher, which the domain answers, and the ports the Agent
/// adapter packages ask for — the progressive turn-event sinks Codex,
/// Antigravity, Pi, and OpenClaw emit through, the execution admission
/// the Antigravity, Kimi Code and OpenCode packages ask for, the serve engine
/// and consumer the Kilo Code package reaches through, and the launch
/// environment the DeepSeek Harness package asks for. A process that never
/// calls it keeps every port fail-closed.
pub fn install_environment_ports() -> Result<(), &'static str> {
    let _ = lico_llm_gateway::install_custody_reconcile_hook();
    let _ = lico_contracts::ports_custody_net::install_device_agent_port(std::sync::Arc::new(
        HostDeviceAgentPort,
    ));
    let _ = lico_contracts::ports_custody_net::install_package_lookup(std::sync::Arc::new(
        HostPackageLookup,
    ));
    runtime_mcp_composition::ensure_installed();
    conv_host_ports::install()?;
    install_workflow_host_ports();
    domain::conversation::history::install_open_codex_rollouts(
        platform::vendor_runtime::codex::open_rollout_paths,
    )?;
    platform::gateway_composition::install_readiness()?;
    // The statistics engine's product answers — catalog, history readers and
    // target readiness — are composed by the domain facade.
    domain::agent_usage::host::install()?;
    platform::stop_control::install_subagent_claim_stop(stop_subagent_claim)?;
    lico_model_catalog::install_model_catalog_port(model_catalog_port::model_catalog_port())?;
    // The routing policy owner is composed after the catalogue port it reads,
    // so one dispatch entry asks the policy instead of choosing ad hoc.
    model_catalog_port::install_routing_policy_owner();
    let _ = lico_extensions_host::install_default_agent_executor(std::sync::Arc::new(
        extension_host_executor::CoreHostAgentExecutor,
    ));
    let _ = lico_extensions_host::install_client_version_provider(|| {
        running_product_version()
            .map(str::to_owned)
            .map_err(|_| "client_version_unavailable")
    });
    platform::extension_packages::install_maintenance_admission(std::sync::Arc::new(
        PackageGenerationAdmission,
    ))?;
    // The Lico Agent adapter package owns the whole of one Lico Agent turn — the
    // RPC launch, the stdio JSONL exchange, the session and plan layout and the
    // sealed profile a Plan turn runs under — and this host owns the platform
    // fact it may not decide for itself: how the platform's sandbox primitive
    // turns a profile into a running command. It is answered from this client's
    // own primitive, so Plan mode cannot run unsandboxed.
    lico_agent_lico_agent::port::sandbox::install(platform::lico_agent_host::sandbox_port())
}

/// Whether this host admits a new Agent execution right now: admission is open
/// unless a maintenance switch holds the close-admission barrier.
pub(crate) fn admits_agent_execution() -> bool {
    let Ok(data_root) = lico_foundation::platform::paths::portable_data_dir() else {
        return false;
    };
    domain::work_admission::WorkAdmission::open(data_root)
        .barrier()
        .is_ok_and(|barrier| barrier.is_none())
}

/// The workflow composition: this host's answers for the ports
/// `lico-workflow-runtime` declares.
///
/// It lives at the crate root for the same reason [`target_port`] and
/// [`host_lane`] do: the extracted runtime declares the port, this host owns
/// the fact, and neither layer has to know the other. Construction of the
/// workflow service installs it, so the composition is reached from every
/// entry point and never from inside a platform module.
mod extension_host_executor;
pub(crate) mod workflow_host;

/// Install this host's answers for the workflow runtime's ports.
///
/// Idempotent: the first installation wins, and a process that never calls it
/// keeps every workflow port fail-closed.
pub fn install_workflow_host_ports() {
    workflow_host::install_workflow_host_ports();
}

/// The composition's answer for the package-generation admission port: the
/// host-wide idle decision and its barrier, which live in the domain layer.
struct PackageGenerationAdmission;

impl platform::extension_packages::MaintenanceAdmission for PackageGenerationAdmission {
    fn hold(&self, data_root: &std::path::Path) -> Result<(), &'static str> {
        domain::work_admission::hold_package_activation_admission(data_root)
    }

    fn release(&self, data_root: &std::path::Path) -> Result<(), &'static str> {
        domain::work_admission::release_maintenance_admission(data_root)
    }
}

/// The composition's answer for the stop control's Subagent-claim port: the
/// claim owner's own dispatcher, which lives in the domain layer.
fn stop_subagent_claim(
    conversation_id: &str,
    caller_membership_id: &str,
    target_membership_id: &str,
) -> Result<serde_json::Value, &'static str> {
    domain::subagents::stop_active_claim(
        conversation_id,
        caller_membership_id,
        target_membership_id,
    )
    .map_err(|error| error.code)
}

/// The product version this binary was built with.
///
/// The build script injects `LICO_CLIENT_PRODUCT_VERSION` from
/// `tools/client-version.json`; a build with no injected version is a
/// development build and reports the documented fallback. The composition owns
/// this process fact, so the platform layer answers a package's compatibility
/// admission through it instead of reaching into the domain layer.
pub fn running_product_version() -> anyhow::Result<&'static str> {
    domain::product_identity::running_product_version()
}

/// The Agent inventory port this host composes, for the `agent run` process
/// entry.
///
/// The composition itself is the crate-root [`target_port`] module; this is the
/// one public path to it, so the domain layer no longer hosts a composition
/// that reaches into the platform layer.
pub fn agent_target_port() -> lico_agent_targets::port::AgentTargetPort {
    target_port::agent_target_port()
}

// The Agent inventory port: the facts `lico-agent-targets` reads from the
// layers above it. It is declared by the inventory crate and composed by
// `target_port`; this alias keeps the two naming one path without widening the
// host's public surface.
pub(crate) use lico_agent_targets::port;

struct HostDeviceAgentPort;

impl lico_contracts::ports_custody_net::DeviceAgentPort for HostDeviceAgentPort {
    fn available_runtime_executable(&self, agent: &str) -> Option<std::path::PathBuf> {
        domain::targets::available_runtime_executable(&target_port::agent_target_port(), agent)
    }

    fn dispatch_send(&self, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        agent_port::dispatch("send", params).map_err(|err| err.to_string())
    }
}

struct HostPackageLookup;

impl lico_contracts::ports_custody_net::InstalledPackageLookup for HostPackageLookup {
    fn installed_version(
        &self,
        store_root: &std::path::Path,
        package_id: &str,
    ) -> Result<Option<String>, String> {
        let store = platform::extension_packages::PackageStore::open(store_root)
            .map_err(|_| "package_store_unavailable".to_owned())?;
        let installed = store
            .installed()
            .map_err(|_| "package_store_unavailable".to_owned())?;
        Ok(installed
            .into_iter()
            .find(|package| package.package_id == package_id)
            .map(|package| package.version))
    }

    fn installed_process_entry(
        &self,
        store_root: &std::path::Path,
        package_id: &str,
    ) -> Result<Option<(String, std::path::PathBuf)>, String> {
        let store = platform::extension_packages::PackageStore::open(store_root)
            .map_err(|_| "package_store_unavailable".to_owned())?;
        let installed = store
            .installed()
            .map_err(|_| "package_store_unavailable".to_owned())?;
        let Some(version) = installed
            .into_iter()
            .find(|package| package.package_id == package_id)
            .map(|package| package.version)
        else {
            return Ok(None);
        };
        let manifest = store
            .installed_manifest(package_id, &version)
            .map_err(|_| "package_manifest_unavailable".to_owned())?;
        let lico_extension_contracts::manifest::Runtime::Process { entry, .. } = manifest.runtime
        else {
            return Err("package_entry_missing".to_owned());
        };
        if entry.is_empty() {
            return Err("package_entry_missing".to_owned());
        }
        let program = store.installed_path(package_id, &version).join(entry);
        Ok(Some((version, program)))
    }
}

#[cfg(test)]
mod composition_tests {
    #[cfg(target_os = "macos")]
    #[path = "lico_agent_host_tests.rs"]
    mod lico_agent_host_tests;
    #[path = "runtime_adapters/mod.rs"]
    mod runtime_adapters;
}

#[cfg(test)]
mod composition_probe_tests {
    #[test]
    fn packaged_driver_registries_parse_in_the_composed_host() {
        crate::install_environment_ports().expect("ports");
        crate::platform::runtime_adapters::install();
        let inventory = lico_agent_drivers::runtime_adapters::registry::DRIVER_INVENTORY_JSON;
        let readiness = lico_agent_drivers::runtime_adapters::registry::READINESS_JSON;
        assert!(
            lico_agent_drivers::runtime_adapters::registry::parse_runtime_driver_registry(
                inventory, readiness
            )
            .is_ok(),
            "packaged driver inventory and readiness must parse in the composed host"
        );
        assert!(
            lico_agent_drivers::runtime_adapters::registry::parse_native_capability_registry(
                lico_agent_drivers::runtime_adapters::registry::NATIVE_CAPABILITY_JSON
            )
            .is_ok(),
            "packaged native capability registry must parse"
        );
        for target in ["codex", "devin", "factory"] {
            assert!(
                lico_agent_drivers::runtime_adapters::registry::runtime_driver_profile(target)
                    .is_some(),
                "runtime driver profile must resolve for {target}"
            );
        }
    }
}
