//! Host-provided ports for `lico-runtime-adapters`.
//!
//! Keeps `lico-runtime-adapters` strictly below `lico` and
//! `lico-conversation-host` with zero upward back-edges. The `lico` host
//! composition layer installs concrete answers once at startup. Every port
//! fails closed when uninstalled.

use lico_agent_drivers::runtime_adapters::RuntimeAdapter;
use lico_agent_drivers::runtime_adapters::port::{
    CallerConfigPort, CollaborationMcpPort, ConversationHostPort, GenericCliPort,
};
use lico_agent_lico_agent::port::sandbox::{SandboxPort, SandboxPrimitiveFailure};
use lico_agent_targets::port::AgentTargetPort;
use lico_model_catalog::selection_matrix::{ScopeAdmissionFacts, SelectionMatrixPort};
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// Concrete host answers required by `lico-runtime-adapters`.
#[derive(Clone, Copy)]
pub struct HostPorts {
    pub admits_agent_execution: fn() -> bool,
    pub agent_target_port: fn() -> AgentTargetPort,
    pub selection_matrix_port: fn() -> SelectionMatrixPort,
    pub conversation_host: fn() -> ConversationHostPort,
    pub generic_cli: fn() -> GenericCliPort,
    pub collaboration_mcp: fn() -> CollaborationMcpPort,
    pub caller_config: fn() -> CallerConfigPort,
    pub declared_capability_flag: fn(RuntimeAdapter, &str) -> Option<bool>,
    pub cleanup_conversation: fn(&Value) -> Result<Value, String>,
    pub codex_app_server_environment: fn() -> Vec<(String, String)>,
    pub diagnostic_summary: fn(&str) -> Option<&str>,
    pub native_role_projections: fn() -> Vec<Value>,
    pub skill_list: fn(&Value) -> anyhow::Result<Value>,
    pub sandbox_port: fn() -> SandboxPort,
}

static HOST_PORTS: OnceLock<HostPorts> = OnceLock::new();
static LAZY_INIT: OnceLock<fn()> = OnceLock::new();

/// Register a lazy initializer that the `lico` host uses to install ports on
/// first access when a caller did not call `install_environment_ports()` first.
pub fn install_lazy_initializer(init: fn()) {
    let _ = LAZY_INIT.set(init);
}

/// Install the host's concrete answers. First call wins.
pub fn install(ports: HostPorts) -> Result<(), &'static str> {
    HOST_PORTS
        .set(ports)
        .map_err(|_| "runtime_adapter_host_ports_already_installed")
}

pub(crate) fn get() -> Option<&'static HostPorts> {
    if let Some(ports) = HOST_PORTS.get() {
        return Some(ports);
    }
    if let Some(init) = LAZY_INIT.get() {
        init();
    }
    HOST_PORTS.get()
}

/// Whether the host currently admits a new Agent execution. Fails closed (`false`).
pub fn admits_agent_execution() -> bool {
    get().is_some_and(|ports| (ports.admits_agent_execution)())
}

/// Return the composed `AgentTargetPort`, if the host installed one.
pub fn agent_target_port() -> Option<AgentTargetPort> {
    get().map(|ports| (ports.agent_target_port)())
}

/// Return the composed `SelectionMatrixPort`, falling back to undetermined.
pub fn selection_matrix_port() -> SelectionMatrixPort {
    get()
        .map(|ports| (ports.selection_matrix_port)())
        .unwrap_or(SelectionMatrixPort {
            agent_scope_admission: |_agent, _scope, _params| ScopeAdmissionFacts::undetermined(),
        })
}

pub(crate) fn conversation_host() -> Option<ConversationHostPort> {
    get().map(|ports| (ports.conversation_host)())
}

pub(crate) fn generic_cli() -> Option<GenericCliPort> {
    get().map(|ports| (ports.generic_cli)())
}

pub(crate) fn collaboration_mcp() -> Option<CollaborationMcpPort> {
    get().map(|ports| (ports.collaboration_mcp)())
}

pub(crate) fn caller_config() -> Option<CallerConfigPort> {
    get().map(|ports| (ports.caller_config)())
}

pub(crate) fn declared_capability_flag(adapter: RuntimeAdapter, flag: &str) -> Option<bool> {
    get().and_then(|ports| (ports.declared_capability_flag)(adapter, flag))
}

pub(crate) fn cleanup_conversation(params: &Value) -> Result<Value, String> {
    let Some(ports) = get() else {
        return Err("runtime_adapter_host_ports_unavailable".to_owned());
    };
    (ports.cleanup_conversation)(params)
}

pub(crate) fn codex_app_server_environment() -> Vec<(String, String)> {
    get()
        .map(|ports| (ports.codex_app_server_environment)())
        .unwrap_or_default()
}

pub(crate) fn diagnostic_summary(raw: &str) -> Option<&str> {
    get().and_then(|ports| (ports.diagnostic_summary)(raw))
}

pub(crate) fn native_role_projections() -> Vec<Value> {
    get()
        .map(|ports| (ports.native_role_projections)())
        .unwrap_or_default()
}

#[allow(dead_code)]
pub(crate) fn skill_list(params: &Value) -> anyhow::Result<Value> {
    let Some(ports) = get() else {
        anyhow::bail!("skill_hub_port_unavailable");
    };
    (ports.skill_list)(params)
}

fn fail_closed_profile_literal(_path: &Path) -> Result<String, SandboxPrimitiveFailure> {
    Err(SandboxPrimitiveFailure::Unavailable)
}

fn fail_closed_sandboxed_command(
    _profile: &str,
    _runner: &Path,
    _extra_args: &[String],
) -> Result<Command, SandboxPrimitiveFailure> {
    Err(SandboxPrimitiveFailure::Unavailable)
}

pub(crate) fn sandbox_port() -> SandboxPort {
    get()
        .map(|ports| (ports.sandbox_port)())
        .unwrap_or(SandboxPort {
            profile_literal: fail_closed_profile_literal,
            sandboxed_command: fail_closed_sandboxed_command,
        })
}
