//! Host composition bindings for the extracted L2a `lico-runtime-adapters`
//! and `lico-mcp` crates.
//!
//! Each crate defines its own narrow port surface and fails closed when
//! uninstalled. This module joins them once with the concrete `lico` host
//! implementations — target port, host lanes, sandbox primitive, package store,
//! admitted callers, and domain projections.

use lico_agent_lico_agent::port::sandbox::{SandboxPort, SandboxPrimitiveFailure};
use lico_application::ApplicationFailure;
use lico_mcp::ports::{McpGenerationSelection, McpInstalledGeneration, McpPackageStorePort};
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

struct HostMcpPackageStore;

impl McpPackageStorePort for HostMcpPackageStore {
    fn select_generation(
        &self,
        store_root: &Path,
        package_id: &str,
    ) -> Result<McpGenerationSelection, ApplicationFailure> {
        let store = crate::platform::extension_packages::PackageStore::open(store_root)?;
        let selected = crate::platform::extension_packages::select_generation(&store, package_id)?;
        Ok(match selected {
            crate::platform::extension_packages::GenerationSelection::Absent => {
                McpGenerationSelection::Absent
            }
            crate::platform::extension_packages::GenerationSelection::Disabled {
                installed_versions,
            } => McpGenerationSelection::Disabled { installed_versions },
            crate::platform::extension_packages::GenerationSelection::Selected(generation) => {
                McpGenerationSelection::Selected(McpInstalledGeneration {
                    package_id: generation.package_id().to_owned(),
                    version: generation.version().to_owned(),
                    generation_id: generation.generation_id().to_owned(),
                    entry: generation.entry().to_owned(),
                    entry_path: generation.entry_path().to_path_buf(),
                    approved_digest: generation.approved_digest().to_owned(),
                    payload_digest: generation.payload_digest().to_owned(),
                })
            }
        })
    }
}

fn admitted_callers() -> Vec<String> {
    lico_runtime_adapters::platform::runtime_adapters::production_subagent_registry(
        crate::agent_target_port(),
    )
    .caller_providers()
    .map(|provider| provider.as_str().to_owned())
    .collect()
}

fn primitive_failure(
    failure: crate::platform::process_sandbox::SandboxError,
) -> SandboxPrimitiveFailure {
    match failure {
        crate::platform::process_sandbox::SandboxError::Unavailable => {
            SandboxPrimitiveFailure::Unavailable
        }
        crate::platform::process_sandbox::SandboxError::PathInvalid => {
            SandboxPrimitiveFailure::PathInvalid
        }
    }
}

fn profile_literal(path: &Path) -> Result<String, SandboxPrimitiveFailure> {
    crate::platform::process_sandbox::seatbelt_literal(path).map_err(primitive_failure)
}

fn sandboxed_command(
    profile: &str,
    runner: &Path,
    extra_args: &[String],
) -> Result<Command, SandboxPrimitiveFailure> {
    crate::platform::process_sandbox::sandboxed_command(profile, runner, extra_args)
        .map_err(primitive_failure)
}

fn sandbox_port() -> SandboxPort {
    SandboxPort {
        profile_literal,
        sandboxed_command,
    }
}

fn native_role_projections() -> Vec<Value> {
    crate::domain::native_roles::list()
        .into_iter()
        .map(|role| role.public_projection())
        .collect()
}

/// Install host ports for both `lico-runtime-adapters` and `lico-mcp`.
/// Idempotent: safe to call from `install_environment_ports()` or lazily.
pub fn ensure_installed() {
    let _ = lico_runtime_adapters::ports::install(lico_runtime_adapters::ports::HostPorts {
        admits_agent_execution: crate::admits_agent_execution,
        agent_target_port: crate::target_port::agent_target_port,
        selection_matrix_port: crate::model_catalog_port::selection_matrix_port,
        conversation_host: crate::host_lane::conversation_host,
        generic_cli: crate::host_lane::generic_cli,
        collaboration_mcp: crate::host_lane::collaboration_mcp,
        caller_config: crate::host_lane::caller_config,
        declared_capability_flag: crate::platform::conversation_lane::declared_capability_flag,
        cleanup_conversation: crate::host_lane::cleanup_conversation,
        codex_app_server_environment: crate::platform::codex_app_server_environment,
        diagnostic_summary: crate::domain::client_conversation::diagnostic_summary,
        native_role_projections,
        skill_list: crate::domain::skill_hub::skill_list,
        sandbox_port,
    });
    let _ = lico_mcp::ports::install_package_store_port(Arc::new(HostMcpPackageStore));
    let _ = lico_mcp::ports::install_admitted_callers(admitted_callers);
}

/// Register lazy initializers so tests or direct subcommand callers that did
/// not invoke `install_environment_ports()` still resolve composed host ports.
pub fn register_lazy_initializers() {
    lico_runtime_adapters::ports::install_lazy_initializer(ensure_installed);
    lico_mcp::ports::install_lazy_initializer(ensure_installed);
}
