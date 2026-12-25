//! Typed host-port registries installed once by the thin `lico` assembly shell.
//!
//! `lico-conversation-host` owns persistent conversations, continuity, roles,
//! subagents, skills, agent hub, usage analytics, workflow runtime adapters,
//! conversation lane, stop control, data-home relocation, prism hook, and the
//! stdio RPC server. Every remaining dependency on sibling modules that still
//! sit inside `crates/lico` (`runtime_adapters`, `agent_intelligence_catalog`,
//! `agent_catalog`, `provider_quota`, `dispatch_timeout_policy`, `targets`
//! matrix, `remote_acp_history`, `opencode_serve`, `openclaw_gateway`,
//! `vendor_runtime`, `process_sandbox`, `mcp_service_process`,
//! `gateway_runtime`, `llm_gateway_service`, `extension_host`,
//! `windows_update_security`, `ffi::commands`, `client_state` ops) crosses a
//! fail-closed port installed here at startup.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow};
use lico_a4aa_bridge::profile_custody::DepletedWindowFact;
use lico_agent_drivers::acp_session_transport::governance::ApprovalKey;
use lico_agent_drivers::runtime_adapters::RuntimeAdapterError;
use lico_agent_drivers::runtime_adapters::model::RuntimeDriverProfile;
use lico_agent_targets::port::AgentTargetPort;
use lico_contracts::errors::{
    ClientError, ClientErrorCode, ClientErrorComponent, ClientErrorRecovery, ClientErrorStage,
};
use lico_contracts::ports_conv_host::{
    DataHomeTransitionPort, LocalServiceEnsurePort, ResidentPluginReconciler,
};
use serde_json::Value;

// ---------------------------------------------------------------------------
// 1. Target inventory port (composed by `crates/lico::target_port`)
// ---------------------------------------------------------------------------

pub trait TargetCompositionPort: Send + Sync {
    fn agent_target_port(&self) -> AgentTargetPort;
    fn target_scan(&self, params: &Value) -> Result<Value>;
    fn model_selection_matrix_document(&self, target: &str, params: &Value) -> Result<Value>;
}

static TARGET_PORT: OnceLock<Arc<dyn TargetCompositionPort>> = OnceLock::new();

pub fn install_target_composition_port(
    port: Arc<dyn TargetCompositionPort>,
) -> std::result::Result<(), &'static str> {
    let _ = TARGET_PORT.set(port);
    Ok(())
}

pub fn target_composition_port() -> Result<&'static Arc<dyn TargetCompositionPort>> {
    TARGET_PORT
        .get()
        .ok_or_else(|| anyhow!("target_composition_port_unavailable"))
}

pub fn agent_target_port() -> AgentTargetPort {
    TARGET_PORT
        .get()
        .map(|p| p.agent_target_port())
        .unwrap_or_else(AgentTargetPort::unavailable)
}

pub fn target_scan(params: &Value) -> Result<Value> {
    target_composition_port()?.target_scan(params)
}

pub fn model_selection_matrix_document(target: &str, params: &Value) -> Result<Value> {
    target_composition_port()?.model_selection_matrix_document(target, params)
}

// ---------------------------------------------------------------------------
// 2. Runtime adapter host bridge (composed by `crates/lico::platform::runtime_adapters`)
// ---------------------------------------------------------------------------

pub trait RuntimeAdapterHostPort: Send + Sync {
    fn install(&self);
    fn runtime_driver_profile(&self, target: &str) -> Option<RuntimeDriverProfile>;
    fn send_message(
        &self,
        port: &AgentTargetPort,
        params: &Value,
    ) -> std::result::Result<Value, RuntimeAdapterError>;
    fn publish_prism_approval(&self, key: &ApprovalKey, payload: Value) -> bool;
    fn remove_prism_approval(&self, key: &ApprovalKey, expected_token: Option<&str>);
    fn pending_prism_approvals(&self, room: &str, seat: &str, run: &str) -> Vec<Value>;
    fn reviewable_prism_approvals(&self, room: &str, seat: &str, run: &str) -> Vec<Value>;
    fn client_error(&self, error: &RuntimeAdapterError) -> ClientError;
}

static RUNTIME_ADAPTER_PORT: OnceLock<Arc<dyn RuntimeAdapterHostPort>> = OnceLock::new();

pub fn install_runtime_adapter_host_port(
    port: Arc<dyn RuntimeAdapterHostPort>,
) -> std::result::Result<(), &'static str> {
    let _ = RUNTIME_ADAPTER_PORT.set(port);
    Ok(())
}

pub fn runtime_adapter_host() -> Option<&'static Arc<dyn RuntimeAdapterHostPort>> {
    RUNTIME_ADAPTER_PORT.get()
}

pub fn install_runtime_adapters() {
    if let Some(port) = RUNTIME_ADAPTER_PORT.get() {
        port.install();
    }
}

pub fn runtime_driver_profile(target: &str) -> Option<RuntimeDriverProfile> {
    RUNTIME_ADAPTER_PORT.get()?.runtime_driver_profile(target)
}

pub fn runtime_send_message(
    target_port: &AgentTargetPort,
    params: &Value,
) -> std::result::Result<Value, RuntimeAdapterError> {
    let Some(port) = RUNTIME_ADAPTER_PORT.get() else {
        return Err(RuntimeAdapterError::RuntimeProfileUnavailable);
    };
    port.send_message(target_port, params)
}

pub fn publish_prism_approval(key: &ApprovalKey, payload: Value) -> bool {
    RUNTIME_ADAPTER_PORT
        .get()
        .is_some_and(|p| p.publish_prism_approval(key, payload))
}

pub fn remove_prism_approval(key: &ApprovalKey, expected_token: Option<&str>) {
    if let Some(port) = RUNTIME_ADAPTER_PORT.get() {
        port.remove_prism_approval(key, expected_token);
    }
}

pub fn pending_prism_approvals(room: &str, seat: &str, run: &str) -> Vec<Value> {
    RUNTIME_ADAPTER_PORT
        .get()
        .map(|p| p.pending_prism_approvals(room, seat, run))
        .unwrap_or_default()
}

pub fn reviewable_prism_approvals(room: &str, seat: &str, run: &str) -> Vec<Value> {
    RUNTIME_ADAPTER_PORT
        .get()
        .map(|p| p.reviewable_prism_approvals(room, seat, run))
        .unwrap_or_default()
}

pub fn runtime_client_error(error: &RuntimeAdapterError) -> ClientError {
    if let Some(port) = RUNTIME_ADAPTER_PORT.get() {
        return port.client_error(error);
    }
    ClientError::new(
        ClientErrorCode::AgentConversationDispatchFailed,
        ClientErrorStage::ConversationDispatch,
        ClientErrorComponent::ConversationRuntime,
        true,
        ClientErrorRecovery::PreserveDraftAndRetry,
    )
}

// ---------------------------------------------------------------------------
// 3. Agent catalog + intelligence catalog bridge
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogEntryDto {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub summary: String,
    pub has_adapter: bool,
}

pub trait CatalogFactsPort: Send + Sync {
    fn agent_catalog_entries(&self) -> Vec<CatalogEntryDto>;
    fn agent_catalog_supported_membership(&self, extra_ids: &[String]) -> Vec<CatalogEntryDto>;
    fn extra_ids_from_params(&self, params: &Value) -> Vec<String>;
    fn agent_model_max_intelligence(&self, agent_id: &str, model_id: &str) -> Option<i64>;
    fn merged_agent_model_score(&self, agent_id: &str, model_id: &str) -> Option<i64>;
    fn project_harness_catalog(&self, agent_id: &str, limit: usize) -> Value;
    fn project_allowlisted_model(&self, model_id: &str) -> Option<Value>;
    fn task_tags_for_model(&self, model_id: &str) -> Vec<String>;
}

static CATALOG_FACTS_PORT: OnceLock<Arc<dyn CatalogFactsPort>> = OnceLock::new();

pub fn install_catalog_facts_port(
    port: Arc<dyn CatalogFactsPort>,
) -> std::result::Result<(), &'static str> {
    let _ = CATALOG_FACTS_PORT.set(port);
    Ok(())
}

pub fn catalog_facts() -> Option<&'static Arc<dyn CatalogFactsPort>> {
    CATALOG_FACTS_PORT.get()
}

// ---------------------------------------------------------------------------
// 4. Provider quota bridge
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepletedWindowDto {
    pub agent_id: String,
    pub provider_ref: String,
    pub window: String,
    pub resets_at: Option<String>,
    pub retry_after_ms: Option<u64>,
}

impl DepletedWindowDto {
    pub fn transparent_notice_json(&self) -> Value {
        serde_json::json!({
            "signal": "balance_window_depleted",
            "agentId": self.agent_id,
            "providerRef": self.provider_ref,
            "window": self.window,
            "resetsAt": self.resets_at,
            "retryAfterMs": self.retry_after_ms,
            "action": "transparent_notice_only",
        })
    }

    pub fn to_bridge_fact(&self) -> DepletedWindowFact {
        DepletedWindowFact {
            agent_id: self.agent_id.clone(),
            window: self.window.clone(),
            resets_at: self.resets_at.clone(),
            retry_after_ms: self.retry_after_ms,
        }
    }
}

pub trait ProviderQuotaPort: Send + Sync {
    fn cached_snapshots(&self) -> std::collections::BTreeMap<&'static str, Value>;
    fn current_depleted_windows_and_healthy_agents(&self) -> (Vec<DepletedWindowDto>, Vec<String>);
    fn depleted_window_for_agent(&self, agent_id: &str) -> Option<DepletedWindowDto>;
}

static PROVIDER_QUOTA_PORT: OnceLock<Arc<dyn ProviderQuotaPort>> = OnceLock::new();

pub fn install_provider_quota_port(
    port: Arc<dyn ProviderQuotaPort>,
) -> std::result::Result<(), &'static str> {
    let _ = PROVIDER_QUOTA_PORT.set(port);
    Ok(())
}

pub fn provider_quota() -> Option<&'static Arc<dyn ProviderQuotaPort>> {
    PROVIDER_QUOTA_PORT.get()
}

// ---------------------------------------------------------------------------
// 5. Dispatch timeout policy bridge
// ---------------------------------------------------------------------------

pub trait DispatchTimeoutPort: Send + Sync {
    fn resolve_dispatch_timeout(&self, params: &Value) -> Result<u64>;
    fn load_or_default_json(&self) -> Value;
    fn policy_envelope_from_json(&self, policy: &Value) -> Value;
    fn store_policy_json(&self, policy: &Value) -> Result<Value>;
}

static DISPATCH_TIMEOUT_PORT: OnceLock<Arc<dyn DispatchTimeoutPort>> = OnceLock::new();

pub fn install_dispatch_timeout_port(
    port: Arc<dyn DispatchTimeoutPort>,
) -> std::result::Result<(), &'static str> {
    let _ = DISPATCH_TIMEOUT_PORT.set(port);
    Ok(())
}

pub fn dispatch_timeout() -> Option<&'static Arc<dyn DispatchTimeoutPort>> {
    DISPATCH_TIMEOUT_PORT.get()
}

// ---------------------------------------------------------------------------
// 6. Remote ACP history + vendor runtime + sandbox + local service bridge
// ---------------------------------------------------------------------------

pub trait RemoteAcpHistoryPort: Send + Sync {
    fn conversation_list(&self, params: &Value) -> Result<Value>;
    fn has_runtime_connection(&self, params: &Value) -> bool;
}

static REMOTE_ACP_HISTORY_PORT: OnceLock<Arc<dyn RemoteAcpHistoryPort>> = OnceLock::new();

pub fn install_remote_acp_history_port(
    port: Arc<dyn RemoteAcpHistoryPort>,
) -> std::result::Result<(), &'static str> {
    let _ = REMOTE_ACP_HISTORY_PORT.set(port);
    Ok(())
}

pub fn remote_acp_history() -> Option<&'static Arc<dyn RemoteAcpHistoryPort>> {
    REMOTE_ACP_HISTORY_PORT.get()
}

pub trait LocalServicePort: LocalServiceEnsurePort {}
impl<T: LocalServiceEnsurePort + ?Sized> LocalServicePort for T {}

static LOCAL_SERVICE_PORT: OnceLock<Arc<dyn LocalServiceEnsurePort>> = OnceLock::new();

pub fn install_local_service_port(
    port: Arc<dyn LocalServiceEnsurePort>,
) -> std::result::Result<(), &'static str> {
    let _ = LOCAL_SERVICE_PORT.set(port);
    Ok(())
}

pub fn local_service_port() -> Option<&'static Arc<dyn LocalServiceEnsurePort>> {
    LOCAL_SERVICE_PORT.get()
}

pub trait DataHomePort: DataHomeTransitionPort {}
impl<T: DataHomeTransitionPort + ?Sized> DataHomePort for T {}

static DATA_HOME_PORT: OnceLock<Arc<dyn DataHomeTransitionPort>> = OnceLock::new();

pub fn install_data_home_transition_port(
    port: Arc<dyn DataHomeTransitionPort>,
) -> std::result::Result<(), &'static str> {
    let _ = DATA_HOME_PORT.set(port);
    Ok(())
}

pub fn data_home_transition_port() -> Option<&'static Arc<dyn DataHomeTransitionPort>> {
    DATA_HOME_PORT.get()
}

static RESIDENT_PLUGIN_RECONCILER: OnceLock<Arc<dyn ResidentPluginReconciler>> = OnceLock::new();

pub fn install_resident_plugin_reconciler(
    port: Arc<dyn ResidentPluginReconciler>,
) -> std::result::Result<(), &'static str> {
    let _ = RESIDENT_PLUGIN_RECONCILER.set(port);
    Ok(())
}

pub fn resident_plugin_reconciler() -> Option<&'static Arc<dyn ResidentPluginReconciler>> {
    RESIDENT_PLUGIN_RECONCILER.get()
}

// ---------------------------------------------------------------------------
// 7. Vendor driver execution + strategy sandbox + codex app-server env
// ---------------------------------------------------------------------------

pub trait VendorWorkContextPort: Send + Sync {
    fn codex_execute(
        &self,
        invocation: &lico_agent_drivers::DriverInvocation<'_>,
    ) -> lico_agent_drivers::DriverExecution;

    fn pi_execute(
        &self,
        invocation: &lico_agent_drivers::DriverInvocation<'_>,
    ) -> lico_agent_drivers::DriverExecution;

    fn codex_app_server_environment(&self) -> Vec<(String, String)>;
}

pub trait VendorLaneControlPort: Send + Sync {
    /// 0=accepted, 1=no_active_turn, 2=session_unavailable, 3=transport_unavailable
    fn cancel_turn(&self, adapter_id: &str, session_id: &str) -> u8;
    /// 0=accepted, 1=session_unavailable, 2=unavailable, 3=not_persisted
    fn cleanup_session(&self, adapter_id: &str, session_id: &str) -> u8;
    fn steer_turn(
        &self,
        adapter_id: &str,
        session_id: &str,
        turn_id: Option<&str>,
        text: &str,
    ) -> &'static str;
    fn claude_code_history(
        &self,
        session_id: &str,
        before: Option<usize>,
        limit: usize,
    ) -> Option<Value>;
    /// Returns `(has_runtime_connection, uses_hermes_tui_gateway)`.
    fn runtime_connection_flags(&self, params: &Value, agent_id: &str) -> Result<(bool, bool)>;
    fn hermes_tui_gateway_runtime_protocol(&self) -> &'static str;
    fn owned_serve_specs(&self) -> Vec<lico_agent_drivers::local_service::ServeSpec>;
}

static VENDOR_LANE_CONTROL_PORT: OnceLock<Arc<dyn VendorLaneControlPort>> = OnceLock::new();

pub fn install_vendor_lane_control_port(
    port: Arc<dyn VendorLaneControlPort>,
) -> std::result::Result<(), &'static str> {
    let _ = VENDOR_LANE_CONTROL_PORT.set(port);
    Ok(())
}

pub fn vendor_lane_control() -> Option<&'static Arc<dyn VendorLaneControlPort>> {
    VENDOR_LANE_CONTROL_PORT.get()
}

static VENDOR_WORK_CONTEXT_PORT: OnceLock<Arc<dyn VendorWorkContextPort>> = OnceLock::new();

pub fn install_vendor_work_context_port(
    port: Arc<dyn VendorWorkContextPort>,
) -> std::result::Result<(), &'static str> {
    let _ = VENDOR_WORK_CONTEXT_PORT.set(port);
    Ok(())
}

pub fn vendor_work_context() -> Option<&'static Arc<dyn VendorWorkContextPort>> {
    VENDOR_WORK_CONTEXT_PORT.get()
}

pub type StrategyScriptCommandFn = fn(&Path, &Path, &Path, &Path, &Path) -> Result<Command>;

static STRATEGY_SCRIPT_COMMAND: OnceLock<StrategyScriptCommandFn> = OnceLock::new();

pub fn install_strategy_script_command(
    f: StrategyScriptCommandFn,
) -> std::result::Result<(), &'static str> {
    let _ = STRATEGY_SCRIPT_COMMAND.set(f);
    Ok(())
}

pub fn strategy_script_command(
    executable: &Path,
    runtime_root: &Path,
    script: &Path,
    revision_root: &Path,
    scratch: &Path,
) -> Result<Command> {
    let f = STRATEGY_SCRIPT_COMMAND
        .get()
        .ok_or_else(|| anyhow!("strategy_sandbox_unavailable"))?;
    f(executable, runtime_root, script, revision_root, scratch)
}

#[cfg(windows)]
pub type WindowsListenerOptionsFn =
    fn() -> std::io::Result<interprocess::local_socket::ListenerOptions<'static>>;

#[cfg(windows)]
static WINDOWS_LISTENER_OPTIONS: OnceLock<WindowsListenerOptionsFn> = OnceLock::new();

#[cfg(windows)]
pub fn install_windows_listener_options(
    f: WindowsListenerOptionsFn,
) -> std::result::Result<(), &'static str> {
    let _ = WINDOWS_LISTENER_OPTIONS.set(f);
    Ok(())
}

#[cfg(windows)]
pub fn windows_listener_options()
-> std::io::Result<interprocess::local_socket::ListenerOptions<'static>> {
    match WINDOWS_LISTENER_OPTIONS.get() {
        Some(f) => f(),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "windows_listener_options_unavailable",
        )),
    }
}

// ---------------------------------------------------------------------------
// 8. CLI / State / Catalog / Protocol bridge for stdio_rpc & conversation_host
// ---------------------------------------------------------------------------

/// Outcome of executing an admitted CLI command via the host CLI dispatcher.
#[derive(Debug)]
pub enum HostCliOutcome {
    Usage,
    Json(Value),
    Streamed,
}

pub trait CliBridgePort: Send + Sync {
    fn normalize_args(&self, args: Vec<String>) -> Result<Vec<String>>;
    fn admit_cli_path(&self, args: Vec<String>) -> Result<Vec<String>>;
    fn execute_cli(&self, args: Vec<String>) -> Result<HostCliOutcome>;
    fn admit_and_build_host_request(
        &self,
        args: Vec<String>,
    ) -> Result<Option<(Value, HostCliOutputMode)>>;
    fn classify_command_error_code(&self, error: &anyhow::Error) -> String;
    fn state_get(&self, collection: &str) -> Result<Value>;
    fn state_set(&self, collection: &str, document: Value) -> Result<Value>;
    fn catalog_dispatch(&self, operation: &str, params: &Value) -> Result<Value>;
    fn is_conversation_protocol_method(&self, method: &str) -> bool;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostCliOutputMode {
    Result,
    Stream,
}

static CLI_BRIDGE_PORT: OnceLock<Arc<dyn CliBridgePort>> = OnceLock::new();

pub fn install_cli_bridge_port(
    port: Arc<dyn CliBridgePort>,
) -> std::result::Result<(), &'static str> {
    let _ = CLI_BRIDGE_PORT.set(port);
    Ok(())
}

pub fn cli_bridge() -> Result<&'static Arc<dyn CliBridgePort>> {
    CLI_BRIDGE_PORT
        .get()
        .ok_or_else(|| anyhow!("cli_bridge_port_unavailable"))
}

// ---------------------------------------------------------------------------
// 9. Environment ports installer callback (for tests / standalone host bins)
// ---------------------------------------------------------------------------

pub type EnvPortsInitFn = fn() -> std::result::Result<(), &'static str>;

static ENV_PORTS_INIT: OnceLock<EnvPortsInitFn> = OnceLock::new();

pub fn install_env_ports_init(f: EnvPortsInitFn) -> std::result::Result<(), &'static str> {
    let _ = ENV_PORTS_INIT.set(f);
    Ok(())
}

pub fn ensure_environment_ports() {
    if let Some(f) = ENV_PORTS_INIT.get() {
        let _ = f();
    }
}
