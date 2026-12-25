//! Composition bindings answering every port declared by
//! `lico_conversation_host::ports`.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use lico_agent_drivers::acp_session_transport::governance::ApprovalKey;
use lico_agent_drivers::runtime_adapters::RuntimeAdapterError;
use lico_agent_drivers::runtime_adapters::model::RuntimeDriverProfile;
use lico_agent_targets::port::AgentTargetPort;
use lico_contracts::errors::ClientError;
use lico_contracts::ports_conv_host::{
    DataHomeTransitionPort, LocalServiceEnsurePort, ResidentPluginReconciler,
};
use lico_conversation_host::ports::{
    CatalogEntryDto, CatalogFactsPort, CliBridgePort, DepletedWindowDto, DispatchTimeoutPort,
    HostCliOutcome, HostCliOutputMode, ProviderQuotaPort, RemoteAcpHistoryPort,
    RuntimeAdapterHostPort, TargetCompositionPort, VendorLaneControlPort, VendorWorkContextPort,
    install_catalog_facts_port, install_cli_bridge_port, install_data_home_transition_port,
    install_dispatch_timeout_port, install_env_ports_init, install_local_service_port,
    install_provider_quota_port, install_remote_acp_history_port,
    install_resident_plugin_reconciler, install_runtime_adapter_host_port,
    install_strategy_script_command, install_target_composition_port,
    install_vendor_lane_control_port, install_vendor_work_context_port,
};
use serde_json::Value;

pub(crate) fn install() -> std::result::Result<(), &'static str> {
    install_env_ports_init(crate::install_environment_ports)?;
    install_target_composition_port(Arc::new(HostTargetComposition))?;
    install_runtime_adapter_host_port(Arc::new(HostRuntimeAdapters))?;
    install_catalog_facts_port(Arc::new(HostCatalogFacts))?;
    install_provider_quota_port(Arc::new(HostProviderQuota))?;
    install_dispatch_timeout_port(Arc::new(HostDispatchTimeout))?;
    install_remote_acp_history_port(Arc::new(HostRemoteAcpHistory))?;
    install_local_service_port(Arc::new(HostLocalServices))?;
    install_data_home_transition_port(Arc::new(HostDataHomeTransition))?;
    install_resident_plugin_reconciler(Arc::new(HostResidentPluginReconciler))?;
    install_vendor_work_context_port(Arc::new(HostVendorWorkContext))?;
    install_vendor_lane_control_port(Arc::new(HostVendorLaneControl))?;
    install_strategy_script_command(crate::platform::process_sandbox::strategy_script_command)?;
    #[cfg(windows)]
    lico_conversation_host::ports::install_windows_listener_options(
        crate::platform::windows_update_security::listener_options,
    )?;
    install_cli_bridge_port(Arc::new(HostCliBridge))?;
    Ok(())
}

struct HostTargetComposition;

impl TargetCompositionPort for HostTargetComposition {
    fn agent_target_port(&self) -> AgentTargetPort {
        crate::target_port::agent_target_port()
    }

    fn target_scan(&self, params: &Value) -> Result<Value> {
        crate::target_port::target_scan(params)
    }

    fn model_selection_matrix_document(&self, target: &str, params: &Value) -> Result<Value> {
        crate::domain::targets::model_selection_matrix_document(target, params)
    }
}

struct HostRuntimeAdapters;

impl RuntimeAdapterHostPort for HostRuntimeAdapters {
    fn install(&self) {
        crate::platform::runtime_adapters::install();
    }

    fn runtime_driver_profile(&self, target: &str) -> Option<RuntimeDriverProfile> {
        crate::platform::runtime_adapters::runtime_driver_profile(target)
    }

    fn send_message(
        &self,
        port: &AgentTargetPort,
        params: &Value,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        crate::platform::runtime_adapters::send_message(port, params)
    }

    fn publish_prism_approval(&self, key: &ApprovalKey, payload: Value) -> bool {
        crate::platform::runtime_adapters::publish_prism_approval(key, payload)
    }

    fn remove_prism_approval(&self, key: &ApprovalKey, expected_token: Option<&str>) {
        crate::platform::runtime_adapters::remove_prism_approval(key, expected_token);
    }

    fn pending_prism_approvals(&self, room: &str, seat: &str, run: &str) -> Vec<Value> {
        crate::platform::runtime_adapters::pending_prism_approvals(room, seat, run)
    }

    fn reviewable_prism_approvals(&self, room: &str, seat: &str, run: &str) -> Vec<Value> {
        crate::platform::runtime_adapters::reviewable_prism_approvals(room, seat, run)
    }

    fn client_error(&self, error: &RuntimeAdapterError) -> ClientError {
        crate::platform::runtime_adapters::client_error::client_error(error)
    }
}

struct HostCatalogFacts;

fn map_catalog_entry(entry: crate::domain::agent_catalog::AgentCatalogEntry) -> CatalogEntryDto {
    CatalogEntryDto {
        id: entry.id,
        label: entry.label,
        kind: entry.kind,
        summary: entry.summary,
        has_adapter: entry.has_adapter,
    }
}

impl CatalogFactsPort for HostCatalogFacts {
    fn agent_catalog_entries(&self) -> Vec<CatalogEntryDto> {
        crate::domain::agent_catalog::entries()
            .into_iter()
            .map(map_catalog_entry)
            .collect()
    }

    fn agent_catalog_supported_membership(&self, extra_ids: &[String]) -> Vec<CatalogEntryDto> {
        crate::domain::agent_catalog::supported_membership(extra_ids)
            .into_iter()
            .map(map_catalog_entry)
            .collect()
    }

    fn extra_ids_from_params(&self, params: &Value) -> Vec<String> {
        crate::domain::agent_catalog::extra_ids_from_params(params)
    }

    fn agent_model_max_intelligence(&self, agent_id: &str, model_id: &str) -> Option<i64> {
        crate::domain::agent_intelligence_catalog::agent_model_max_intelligence(agent_id, model_id)
    }

    fn merged_agent_model_score(&self, agent_id: &str, model_id: &str) -> Option<i64> {
        crate::domain::agent_intelligence_catalog::merged_agent_model_score(agent_id, model_id)
    }

    fn project_harness_catalog(&self, agent_id: &str, limit: usize) -> Value {
        crate::domain::agent_intelligence_catalog::project_harness_catalog(agent_id, limit)
    }

    fn project_allowlisted_model(&self, model_id: &str) -> Option<Value> {
        crate::domain::agent_intelligence_catalog::project_allowlisted_model(model_id)
    }

    fn task_tags_for_model(&self, model_id: &str) -> Vec<String> {
        crate::domain::agent_intelligence_catalog::task_tags_for_model(model_id)
    }
}

struct HostProviderQuota;

fn map_depleted(w: crate::domain::provider_quota::DepletedBalanceWindow) -> DepletedWindowDto {
    DepletedWindowDto {
        agent_id: w.agent_id,
        provider_ref: w.provider_ref,
        window: w.window,
        resets_at: w.resets_at,
        retry_after_ms: w.retry_after_ms,
    }
}

impl ProviderQuotaPort for HostProviderQuota {
    fn cached_snapshots(&self) -> std::collections::BTreeMap<&'static str, Value> {
        crate::domain::provider_quota::cached_snapshots()
    }

    fn current_depleted_windows_and_healthy_agents(&self) -> (Vec<DepletedWindowDto>, Vec<String>) {
        let (depleted, healthy) =
            crate::domain::provider_quota::current_depleted_windows_and_healthy_agents();
        (depleted.into_iter().map(map_depleted).collect(), healthy)
    }

    fn depleted_window_for_agent(&self, agent_id: &str) -> Option<DepletedWindowDto> {
        crate::domain::provider_quota::depleted_window_for_agent(agent_id).map(map_depleted)
    }
}

struct HostDispatchTimeout;

impl DispatchTimeoutPort for HostDispatchTimeout {
    fn resolve_dispatch_timeout(&self, params: &Value) -> Result<u64> {
        crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout(params)
            .map_err(|()| anyhow::anyhow!("dispatch_timeout_invalid"))
    }

    fn load_or_default_json(&self) -> Value {
        serde_json::to_value(crate::domain::dispatch_timeout_policy::load_or_default())
            .unwrap_or_else(|_| serde_json::json!({}))
    }

    fn policy_envelope_from_json(&self, policy: &Value) -> Value {
        let parsed: crate::domain::dispatch_timeout_policy::DispatchTimeoutPolicy =
            serde_json::from_value(policy.clone()).unwrap_or_default();
        crate::domain::dispatch_timeout_policy::policy_envelope(&parsed)
    }

    fn store_policy_json(&self, policy: &Value) -> Result<Value> {
        let parsed: crate::domain::dispatch_timeout_policy::DispatchTimeoutPolicy =
            serde_json::from_value(policy.clone())?;
        let stored = crate::domain::dispatch_timeout_policy::store(&parsed)
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(serde_json::to_value(stored)?)
    }
}

struct HostRemoteAcpHistory;

impl RemoteAcpHistoryPort for HostRemoteAcpHistory {
    fn conversation_list(&self, params: &Value) -> Result<Value> {
        crate::platform::remote_acp_history::conversation_list(params)
    }

    fn has_runtime_connection(&self, params: &Value) -> bool {
        crate::platform::remote_acp_history::has_runtime_connection(params)
    }
}

struct HostLocalServices;

impl LocalServiceEnsurePort for HostLocalServices {
    fn opencode_serve_status(&self, params: &Value) -> std::result::Result<Value, String> {
        crate::platform::opencode_serve::status(params).map_err(|e| e.to_string())
    }

    fn opencode_serve_ensure(&self, params: &Value) -> std::result::Result<Value, String> {
        crate::platform::opencode_serve::ensure(params).map_err(|e| e.to_string())
    }

    fn openclaw_gateway_ensure(&self, params: &Value) -> std::result::Result<Value, String> {
        crate::platform::openclaw_gateway::ensure(params).map_err(|e| e.to_string())
    }

    fn openclaw_vendor_default_port(&self) -> u16 {
        crate::platform::openclaw_gateway::VENDOR_DEFAULT_PORT
    }
}

struct HostDataHomeTransition;

impl DataHomeTransitionPort for HostDataHomeTransition {
    fn stop_mcp_for_transition(&self) -> std::result::Result<Value, String> {
        crate::platform::mcp_service_process::stop_for_data_home_transition()
            .map_err(|e| e.to_string())
    }

    fn stop_gateway_managed(&self) -> std::result::Result<(), String> {
        crate::platform::gateway_runtime::service_stop_managed()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn default_llm_gateway_port(&self) -> u16 {
        crate::platform::llm_gateway_service::DEFAULT_PORT
    }
}

struct HostResidentPluginReconciler;

impl ResidentPluginReconciler for HostResidentPluginReconciler {
    fn reconcile(&self, data_root: &Path) {
        if let Ok(supervisor) = crate::platform::extension_host::HostBridgeSupervisor::open(
            data_root,
            crate::platform::extension_host::isolation::IsolationMode::Restricted,
        ) {
            let _ = supervisor.reconcile_resident_plugins();
        }
    }

    fn shutdown(&self, data_root: &Path) {
        if let Ok(supervisor) = crate::platform::extension_host::HostBridgeSupervisor::open(
            data_root,
            crate::platform::extension_host::isolation::IsolationMode::Restricted,
        ) {
            supervisor.shutdown_resident_plugins();
        }
    }
}

struct HostVendorWorkContext;

impl VendorWorkContextPort for HostVendorWorkContext {
    fn codex_execute(
        &self,
        invocation: &lico_agent_drivers::DriverInvocation<'_>,
    ) -> lico_agent_drivers::DriverExecution {
        let result = crate::platform::vendor_runtime::codex::execute(
            invocation.executable,
            invocation.params,
            invocation.prompt,
            invocation.session_id,
            invocation.cwd,
            invocation.timeout_ms,
            invocation.max_stdout,
            invocation.max_stderr,
            Some(crate::platform::codex_app_server_environment()),
        );
        let failure = result
            .error
            .as_ref()
            .map(|error| lico_agent_drivers::DriverFailure {
                code: error.code,
                stage: error.stage,
                message: error.message,
                identity: error.thread_id.clone(),
            });
        lico_agent_drivers::DriverExecution {
            ok: result.ok,
            thread_id: result.thread_id,
            session_id: result.session_id,
            output: result.output,
            failure,
        }
    }

    fn pi_execute(
        &self,
        invocation: &lico_agent_drivers::DriverInvocation<'_>,
    ) -> lico_agent_drivers::DriverExecution {
        let result = crate::platform::vendor_runtime::pi::execute(
            invocation.executable,
            invocation.params,
            invocation.prompt,
            invocation.session_id,
            invocation.cwd,
            invocation.timeout_ms,
            invocation.max_stdout,
            invocation.max_stderr,
        );
        let failure = result
            .error
            .as_ref()
            .map(|error| lico_agent_drivers::DriverFailure {
                code: error.code,
                stage: error.stage,
                message: error.message,
                identity: error.session_id.clone(),
            });
        lico_agent_drivers::DriverExecution {
            ok: result.ok,
            thread_id: result.thread_id,
            session_id: result.session_id,
            output: result.output,
            failure,
        }
    }

    fn codex_app_server_environment(&self) -> Vec<(String, String)> {
        crate::platform::codex_app_server_environment()
    }
}

struct HostVendorLaneControl;

impl VendorLaneControlPort for HostVendorLaneControl {
    fn cancel_turn(&self, adapter_id: &str, session_id: &str) -> u8 {
        match adapter_id {
            "codex" => match crate::platform::vendor_runtime::codex::active_control::interrupt(
                session_id,
            ) {
                crate::platform::vendor_runtime::codex::active_control::ControlDisposition::Accepted => 0,
                crate::platform::vendor_runtime::codex::active_control::ControlDisposition::NoActiveTurn => 1,
                crate::platform::vendor_runtime::codex::active_control::ControlDisposition::SessionUnavailable => 2,
                crate::platform::vendor_runtime::codex::active_control::ControlDisposition::TransportUnavailable => 3,
            },
            "claude-code" => match crate::platform::vendor_runtime::claude_code::cancel(session_id)
            {
                crate::platform::vendor_runtime::claude_code::ControlDisposition::Accepted => 0,
                crate::platform::vendor_runtime::claude_code::ControlDisposition::NoActiveTurn => 1,
                crate::platform::vendor_runtime::claude_code::ControlDisposition::SessionUnavailable => 2,
                crate::platform::vendor_runtime::claude_code::ControlDisposition::TransportUnavailable => 3,
            },
            "antigravity" => match crate::platform::vendor_runtime::antigravity::cancel(session_id)
            {
                crate::platform::vendor_runtime::antigravity::ControlDisposition::Accepted => 0,
                crate::platform::vendor_runtime::antigravity::ControlDisposition::NoActiveTurn => 1,
                crate::platform::vendor_runtime::antigravity::ControlDisposition::NotPersisted
                | crate::platform::vendor_runtime::antigravity::ControlDisposition::SessionUnavailable => 2,
                crate::platform::vendor_runtime::antigravity::ControlDisposition::TransportUnavailable => 3,
            },
            "hermes" => match crate::platform::vendor_runtime::gateways::hermes::cancel(session_id)
            {
                crate::platform::acp_session_transport::ControlDisposition::Accepted => 0,
                crate::platform::acp_session_transport::ControlDisposition::NoActiveTurn => 1,
                crate::platform::acp_session_transport::ControlDisposition::SessionUnavailable => 2,
                crate::platform::acp_session_transport::ControlDisposition::TransportUnavailable => 3,
            },
            "opencode" => {
                match crate::platform::vendor_runtime::serve_openagent::opencode::cancel(session_id)
                {
                    crate::platform::local_service::turn_control::ControlDisposition::Accepted => 0,
                    crate::platform::local_service::turn_control::ControlDisposition::NoActiveTurn => 1,
                    crate::platform::local_service::turn_control::ControlDisposition::SessionUnavailable => 2,
                    crate::platform::local_service::turn_control::ControlDisposition::TransportUnavailable => 3,
                }
            }
            "kilo-code" => match crate::platform::kilo_code_host::cancel(session_id) {
                crate::platform::local_service::turn_control::ControlDisposition::Accepted => 0,
                crate::platform::local_service::turn_control::ControlDisposition::NoActiveTurn => 1,
                crate::platform::local_service::turn_control::ControlDisposition::SessionUnavailable => 2,
                crate::platform::local_service::turn_control::ControlDisposition::TransportUnavailable => 3,
            },
            "openclaw" => {
                match crate::platform::vendor_runtime::gateways::openclaw::cancel(session_id) {
                    crate::platform::acp_driver_runtime::ControlDisposition::Accepted => 0,
                    crate::platform::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                    crate::platform::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                    crate::platform::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
                }
            }
            "copilot" => {
                match crate::platform::vendor_runtime::acp_standard::copilot::cancel(session_id) {
                    crate::platform::acp_driver_runtime::ControlDisposition::Accepted => 0,
                    crate::platform::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                    crate::platform::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                    crate::platform::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
                }
            }
            "kimi-code" => {
                match crate::platform::vendor_runtime::acp_standard::kimi_code::cancel(session_id) {
                    crate::platform::acp_driver_runtime::ControlDisposition::Accepted => 0,
                    crate::platform::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                    crate::platform::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                    crate::platform::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
                }
            }
            _ => 3,
        }
    }

    fn cleanup_session(&self, adapter_id: &str, session_id: &str) -> u8 {
        match adapter_id {
            "claude-code" => {
                match crate::platform::vendor_runtime::claude_code::cleanup_session(session_id) {
                    crate::platform::vendor_runtime::claude_code::ControlDisposition::Accepted => 0,
                    crate::platform::vendor_runtime::claude_code::ControlDisposition::SessionUnavailable => 1,
                    _ => 2,
                }
            }
            "antigravity" => {
                match crate::platform::vendor_runtime::antigravity::cleanup_session(session_id) {
                    crate::platform::vendor_runtime::antigravity::ControlDisposition::Accepted => 0,
                    crate::platform::vendor_runtime::antigravity::ControlDisposition::NotPersisted => 3,
                    crate::platform::vendor_runtime::antigravity::ControlDisposition::SessionUnavailable => 1,
                    _ => 2,
                }
            }
            "deepseek-harness" => {
                match crate::platform::vendor_runtime::deepseek_harness::cleanup_session(session_id)
                {
                    crate::platform::vendor_runtime::deepseek_harness::CleanupDisposition::Accepted => 0,
                    crate::platform::vendor_runtime::deepseek_harness::CleanupDisposition::SessionUnavailable => 1,
                    crate::platform::vendor_runtime::deepseek_harness::CleanupDisposition::Unavailable => 2,
                }
            }
            _ => match crate::platform::vendor_runtime::gateways::hermes::cleanup_session(
                session_id,
            ) {
                crate::platform::acp_session_transport::ControlDisposition::Accepted => 0,
                crate::platform::acp_session_transport::ControlDisposition::SessionUnavailable => 1,
                _ => 2,
            },
        }
    }

    fn steer_turn(
        &self,
        adapter_id: &str,
        session_id: &str,
        turn_id: Option<&str>,
        text: &str,
    ) -> &'static str {
        match adapter_id {
            "claude-code" => {
                match crate::platform::vendor_runtime::claude_code::steer(session_id, text) {
                    crate::platform::vendor_runtime::claude_code::ControlDisposition::Accepted => {
                        "accepted"
                    }
                    crate::platform::vendor_runtime::claude_code::ControlDisposition::NoActiveTurn => {
                        "no_active_turn"
                    }
                    crate::platform::vendor_runtime::claude_code::ControlDisposition::SessionUnavailable => {
                        "session_unavailable"
                    }
                    crate::platform::vendor_runtime::claude_code::ControlDisposition::TransportUnavailable => {
                        "unavailable"
                    }
                }
            }
            "codex" => {
                let Some(turn_id) = turn_id else {
                    return "unavailable";
                };
                match crate::platform::vendor_runtime::codex::active_control::steer(
                    session_id, turn_id, text,
                ) {
                    crate::platform::vendor_runtime::codex::active_control::ControlDisposition::Accepted => "accepted",
                    crate::platform::vendor_runtime::codex::active_control::ControlDisposition::NoActiveTurn => "no_active_turn",
                    crate::platform::vendor_runtime::codex::active_control::ControlDisposition::SessionUnavailable => "session_unavailable",
                    crate::platform::vendor_runtime::codex::active_control::ControlDisposition::TransportUnavailable => "unavailable",
                }
            }
            "pi" => {
                let Some(turn_id) = turn_id else {
                    return "unavailable";
                };
                match crate::platform::vendor_runtime::pi::steer(session_id, turn_id, text) {
                    crate::platform::vendor_runtime::pi::ControlDisposition::Accepted => "accepted",
                    crate::platform::vendor_runtime::pi::ControlDisposition::NoActiveTurn => {
                        "no_active_turn"
                    }
                    crate::platform::vendor_runtime::pi::ControlDisposition::SessionUnavailable => {
                        "session_unavailable"
                    }
                    crate::platform::vendor_runtime::pi::ControlDisposition::TransportUnavailable => {
                        "unavailable"
                    }
                }
            }
            _ => "unavailable",
        }
    }

    fn claude_code_history(
        &self,
        session_id: &str,
        before: Option<usize>,
        limit: usize,
    ) -> Option<Value> {
        crate::platform::vendor_runtime::claude_code::history(session_id, before, limit)
    }

    fn runtime_connection_flags(&self, params: &Value, agent_id: &str) -> Result<(bool, bool)> {
        let conn =
            crate::platform::virtual_machine::SshRuntimeConnection::from_params(params, agent_id)
                .map_err(|error| anyhow::anyhow!(error.code()))?;
        Ok((
            conn.is_some(),
            conn.as_ref().is_some_and(
                crate::platform::virtual_machine::SshRuntimeConnection::is_hermes_tui_gateway,
            ),
        ))
    }

    fn hermes_tui_gateway_runtime_protocol(&self) -> &'static str {
        crate::platform::vendor_runtime::gateways::hermes::TUI_GATEWAY_RUNTIME_PROTOCOL
    }

    fn owned_serve_specs(&self) -> Vec<lico_agent_drivers::local_service::ServeSpec> {
        vec![
            crate::platform::opencode_serve::CONTROL_SPEC,
            crate::platform::kilo_code_host::CONTROL_SPEC,
        ]
    }
}

struct HostCliBridge;

impl CliBridgePort for HostCliBridge {
    fn normalize_args(&self, args: Vec<String>) -> Result<Vec<String>> {
        crate::ffi::commands::native_rpc::normalize(args)
    }

    fn admit_cli_path(&self, args: Vec<String>) -> Result<Vec<String>> {
        let cmd = crate::ffi::commands::admit_cli_command(args)?;
        Ok(cmd.path().iter().map(|s| (*s).to_owned()).collect())
    }

    fn execute_cli(&self, args: Vec<String>) -> Result<HostCliOutcome> {
        match crate::ffi::commands::execute_cli(args)? {
            crate::ffi::commands::CliExecution::Usage => Ok(HostCliOutcome::Usage),
            crate::ffi::commands::CliExecution::Json(v) => Ok(HostCliOutcome::Json(v)),
            crate::ffi::commands::CliExecution::Streamed => Ok(HostCliOutcome::Streamed),
        }
    }

    fn admit_and_build_host_request(
        &self,
        args: Vec<String>,
    ) -> Result<Option<(Value, HostCliOutputMode)>> {
        let admitted = crate::ffi::commands::admit_cli_command(args)?;
        let Some((req, output)) = crate::ffi::commands::native_rpc::request_for_command(&admitted)?
        else {
            return Ok(None);
        };
        let mode = match output {
            crate::ffi::commands::native_rpc::HostOutput::Result => HostCliOutputMode::Result,
            crate::ffi::commands::native_rpc::HostOutput::Frames => HostCliOutputMode::Stream,
        };
        Ok(Some((req, mode)))
    }

    fn classify_command_error_code(&self, error: &anyhow::Error) -> String {
        if let Some(presence) =
            error.downcast_ref::<crate::core::secret_store::SecretStorePresenceError>()
        {
            match presence.code() {
                "secure_mesh_authorization_required" => {
                    return "authorization_required".to_owned();
                }
                "secure_mesh_presence_native_authentication_failed" => {
                    return "authorization_failed".to_owned();
                }
                _ => {}
            }
        }
        if let Some(cmd_err) = error.downcast_ref::<crate::ffi::commands::CliCommandError>() {
            return cmd_err.code().to_owned();
        }
        "command_failed".to_owned()
    }

    fn state_get(&self, collection: &str) -> Result<Value> {
        let coll: crate::ffi::generated::client_state::ClientStateCollection =
            serde_json::from_value(Value::String(collection.to_owned()))?;
        let res = crate::platform::client_state::state_get(
            crate::ffi::generated::client_state::ClientStateGetRequest { collection: coll },
        )?;
        Ok(serde_json::to_value(res)?)
    }

    fn state_set(&self, collection: &str, document: Value) -> Result<Value> {
        let payload = serde_json::json!({
            "collection": collection,
            "document": document,
        });
        let req: crate::ffi::generated::client_state::ClientStateSetRequest =
            serde_json::from_value(payload)?;
        let res = crate::platform::client_state::state_set(req)?;
        Ok(serde_json::to_value(res)?)
    }

    fn catalog_dispatch(&self, operation: &str, params: &Value) -> Result<Value> {
        crate::domain::catalog_convergence::dispatch(
            &["catalog".to_owned(), operation.to_owned()],
            params,
        )
    }

    fn is_conversation_protocol_method(&self, method: &str) -> bool {
        crate::contracts::conversation_protocol::CONVERSATION_PROTOCOL_METHODS.contains(&method)
    }
}
