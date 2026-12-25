//! Real-implementation port bindings strictly for `lico-conversation-host`
//! unit tests (`#[cfg(test)]`). Zero production defaults are altered; these
//! bindings use `dev-dependencies` (`lico-runtime-adapters` and `lico-sandbox`)
//! so every standalone test runs against the real adapters and policies.

use std::path::Path;
use std::sync::{Arc, Once};

use anyhow::{Result, anyhow};
use lico_agent_drivers::acp_session_transport::governance::ApprovalKey;
use lico_agent_drivers::runtime_adapters::RuntimeAdapterError;
use lico_agent_drivers::runtime_adapters::model::RuntimeDriverProfile;
use lico_agent_targets::port::AgentTargetPort;
use lico_contracts::errors::{
    ClientError, ClientErrorCode, ClientErrorComponent, ClientErrorRecovery, ClientErrorStage,
};
use lico_contracts::ports_conv_host::LocalServiceEnsurePort;
use serde_json::{Value, json};

use crate::ports::{
    CatalogEntryDto, CatalogFactsPort, CliBridgePort, DepletedWindowDto, DispatchTimeoutPort,
    HostCliOutcome, HostCliOutputMode, ProviderQuotaPort, RemoteAcpHistoryPort,
    RuntimeAdapterHostPort, TargetCompositionPort, install_catalog_facts_port,
    install_cli_bridge_port, install_dispatch_timeout_port, install_env_ports_init,
    install_local_service_port, install_provider_quota_port, install_remote_acp_history_port,
    install_runtime_adapter_host_port, install_strategy_script_command,
    install_target_composition_port,
};

static INIT: Once = Once::new();

pub(crate) fn ensure_installed() {
    INIT.call_once(|| {
        let _ = install_env_ports_init(|| {
            ensure_installed();
            Ok(())
        });
        let _ = install_target_composition_port(Arc::new(TestTargetComposition));
        let _ = install_runtime_adapter_host_port(Arc::new(TestRuntimeAdapters));
        let _ = install_catalog_facts_port(Arc::new(TestCatalogFacts));
        let _ = install_provider_quota_port(Arc::new(TestProviderQuota));
        let _ = install_dispatch_timeout_port(Arc::new(TestDispatchTimeout));
        let _ = install_remote_acp_history_port(Arc::new(TestRemoteAcpHistory));
        let _ = install_local_service_port(Arc::new(TestLocalServices));
        let _ = crate::ports::install_vendor_lane_control_port(Arc::new(TestVendorLaneControl));
        let _ = install_strategy_script_command(lico_sandbox::strategy_script_command);
        let _ = install_cli_bridge_port(Arc::new(TestCliBridge));
        let _ = lico_runtime_adapters::ports::install(lico_runtime_adapters::ports::HostPorts {
            admits_agent_execution: || true,
            agent_target_port: AgentTargetPort::unavailable,
            selection_matrix_port: || lico_model_catalog::selection_matrix::SelectionMatrixPort {
                agent_scope_admission: |_agent, _scope, _params| {
                    lico_model_catalog::selection_matrix::ScopeAdmissionFacts::undetermined()
                },
            },
            conversation_host: || {
                lico_agent_drivers::runtime_adapters::port::ConversationHostPort {
                    execute: |method, params| {
                        crate::platform::conversation_host_client::execute(method, params)
                            .map_err(|error| error.to_string())
                    },
                    execute_read_only: |method, params| {
                        crate::platform::conversation_host_client::execute_read_only(method, params)
                            .map_err(|error| error.to_string())
                    },
                }
            },
            generic_cli: || lico_agent_drivers::runtime_adapters::port::GenericCliPort {
                driver_id: lico_runtime_adapters::platform::generic_cli_driver::DRIVER_ID,
                resolve_executable: |_port, registration, params| {
                    lico_runtime_adapters::platform::generic_cli_driver::resolve_executable(
                        registration,
                        params,
                    )
                },
                execute: |registration, executable, params, text, cwd, timeout_ms, max_stdout| {
                    let result = lico_runtime_adapters::platform::generic_cli_driver::execute(
                        registration,
                        executable,
                        params,
                        text,
                        cwd,
                        timeout_ms,
                        max_stdout,
                    )?;
                    Ok(lico_agent_drivers::runtime_adapters::port::GenericCliRun {
                        ok: result.ok,
                        timed_out: result.timed_out,
                        output: result.output,
                        status_code: result.status_code,
                        stdout_truncated: result.stdout_truncated,
                        started_at: result.started_at,
                        runtime_protocol: result.runtime_protocol,
                    })
                },
            },
            collaboration_mcp: || {
                lico_agent_drivers::runtime_adapters::port::CollaborationMcpPort {
                    acp_servers_for_runtime: |_runtime_id| Ok(Vec::new()),
                }
            },
            caller_config: || lico_agent_drivers::runtime_adapters::port::CallerConfigPort {
                default_connector: || None,
                ready: |_kind, _connector| false,
                plan_digest: |_kind, _connector| Err(()),
                apply: |_kind, _connector, _digest, _remove| Err(()),
            },
            declared_capability_flag: crate::platform::conversation_lane::declared_capability_flag,
            cleanup_conversation: |_params| Err("test_cleanup_unavailable".to_owned()),
            codex_app_server_environment: Vec::new,
            diagnostic_summary: crate::domain::client_conversation::diagnostic_summary,
            native_role_projections: || {
                crate::domain::native_roles::list()
                    .into_iter()
                    .map(|r| r.public_projection())
                    .collect()
            },
            skill_list: crate::domain::skill_hub::skill_list,
            sandbox_port: || lico_agent_lico_agent::port::sandbox::SandboxPort {
                profile_literal: |path| {
                    lico_sandbox::seatbelt_literal(path).map_err(|_| {
                        lico_agent_lico_agent::port::sandbox::SandboxPrimitiveFailure::PathInvalid
                    })
                },
                sandboxed_command: |profile, runner, extra_args| {
                    lico_sandbox::sandboxed_command(profile, runner, extra_args).map_err(|_| {
                        lico_agent_lico_agent::port::sandbox::SandboxPrimitiveFailure::Unavailable
                    })
                },
            },
        });
        let _ = crate::domain::agent_usage::host::install();
    });
}

struct TestTargetComposition;

impl TargetCompositionPort for TestTargetComposition {
    fn agent_target_port(&self) -> AgentTargetPort {
        AgentTargetPort::unavailable()
    }

    fn target_scan(&self, _params: &Value) -> Result<Value> {
        Ok(json!({ "targets": [] }))
    }

    fn model_selection_matrix_document(&self, target: &str, params: &Value) -> Result<Value> {
        lico_runtime_adapters::domain::targets::model_selection_matrix_document(target, params)
    }
}

struct TestRuntimeAdapters;

impl RuntimeAdapterHostPort for TestRuntimeAdapters {
    fn install(&self) {
        lico_runtime_adapters::platform::runtime_adapters::install();
    }

    fn runtime_driver_profile(&self, target: &str) -> Option<RuntimeDriverProfile> {
        lico_runtime_adapters::platform::runtime_adapters::runtime_driver_profile(target)
    }

    fn send_message(
        &self,
        port: &AgentTargetPort,
        params: &Value,
    ) -> std::result::Result<Value, RuntimeAdapterError> {
        lico_runtime_adapters::platform::runtime_adapters::send_message(port, params)
    }

    fn publish_prism_approval(&self, key: &ApprovalKey, payload: Value) -> bool {
        lico_runtime_adapters::platform::runtime_adapters::publish_prism_approval(key, payload)
    }

    fn remove_prism_approval(&self, key: &ApprovalKey, expected_token: Option<&str>) {
        lico_runtime_adapters::platform::runtime_adapters::remove_prism_approval(
            key,
            expected_token,
        );
    }

    fn pending_prism_approvals(&self, room: &str, seat: &str, run: &str) -> Vec<Value> {
        lico_runtime_adapters::platform::runtime_adapters::pending_prism_approvals(room, seat, run)
    }

    fn reviewable_prism_approvals(&self, room: &str, seat: &str, run: &str) -> Vec<Value> {
        lico_runtime_adapters::platform::runtime_adapters::reviewable_prism_approvals(
            room, seat, run,
        )
    }

    fn client_error(&self, error: &RuntimeAdapterError) -> ClientError {
        lico_runtime_adapters::platform::runtime_adapters::client_error::client_error(error)
    }
}

struct TestCatalogFacts;

fn map_entry(
    entry: lico_runtime_adapters::domain::agent_catalog::AgentCatalogEntry,
) -> CatalogEntryDto {
    CatalogEntryDto {
        id: entry.id,
        label: entry.label,
        kind: entry.kind,
        summary: entry.summary,
        has_adapter: entry.has_adapter,
    }
}

impl CatalogFactsPort for TestCatalogFacts {
    fn agent_catalog_entries(&self) -> Vec<CatalogEntryDto> {
        lico_runtime_adapters::domain::agent_catalog::entries()
            .into_iter()
            .map(map_entry)
            .collect()
    }

    fn agent_catalog_supported_membership(&self, extra_ids: &[String]) -> Vec<CatalogEntryDto> {
        lico_runtime_adapters::domain::agent_catalog::supported_membership(extra_ids)
            .into_iter()
            .map(map_entry)
            .collect()
    }

    fn extra_ids_from_params(&self, params: &Value) -> Vec<String> {
        lico_runtime_adapters::domain::agent_catalog::extra_ids_from_params(params)
    }

    fn agent_model_max_intelligence(&self, agent_id: &str, model_id: &str) -> Option<i64> {
        lico_runtime_adapters::domain::agent_intelligence_catalog::agent_model_max_intelligence(
            agent_id, model_id,
        )
    }

    fn merged_agent_model_score(&self, agent_id: &str, model_id: &str) -> Option<i64> {
        lico_runtime_adapters::domain::agent_intelligence_catalog::merged_agent_model_score(
            agent_id, model_id,
        )
    }

    fn project_harness_catalog(&self, agent_id: &str, limit: usize) -> Value {
        lico_runtime_adapters::domain::agent_intelligence_catalog::project_harness_catalog(
            agent_id, limit,
        )
    }

    fn project_allowlisted_model(&self, model_id: &str) -> Option<Value> {
        lico_runtime_adapters::domain::agent_intelligence_catalog::project_allowlisted_model(
            model_id,
        )
    }

    fn task_tags_for_model(&self, model_id: &str) -> Vec<String> {
        lico_runtime_adapters::domain::agent_intelligence_catalog::task_tags_for_model(model_id)
    }
}

struct TestProviderQuota;

fn map_depleted(
    w: lico_runtime_adapters::domain::provider_quota::DepletedBalanceWindow,
) -> DepletedWindowDto {
    DepletedWindowDto {
        agent_id: w.agent_id,
        provider_ref: w.provider_ref,
        window: w.window,
        resets_at: w.resets_at,
        retry_after_ms: w.retry_after_ms,
    }
}

impl ProviderQuotaPort for TestProviderQuota {
    fn cached_snapshots(&self) -> std::collections::BTreeMap<&'static str, Value> {
        lico_runtime_adapters::domain::provider_quota::cached_snapshots()
    }

    fn current_depleted_windows_and_healthy_agents(&self) -> (Vec<DepletedWindowDto>, Vec<String>) {
        let (depleted, healthy) = lico_runtime_adapters::domain::provider_quota::current_depleted_windows_and_healthy_agents();
        (depleted.into_iter().map(map_depleted).collect(), healthy)
    }

    fn depleted_window_for_agent(&self, agent_id: &str) -> Option<DepletedWindowDto> {
        lico_runtime_adapters::domain::provider_quota::depleted_window_for_agent(agent_id)
            .map(map_depleted)
    }
}

struct TestDispatchTimeout;

impl DispatchTimeoutPort for TestDispatchTimeout {
    fn resolve_dispatch_timeout(&self, params: &Value) -> Result<u64> {
        lico_runtime_adapters::domain::dispatch_timeout_policy::resolve_dispatch_timeout(params)
            .map_err(|()| anyhow!("dispatch_timeout_invalid"))
    }

    fn load_or_default_json(&self) -> Value {
        serde_json::to_value(
            lico_runtime_adapters::domain::dispatch_timeout_policy::load_or_default(),
        )
        .unwrap_or_else(|_| json!({}))
    }

    fn policy_envelope_from_json(&self, policy: &Value) -> Value {
        let parsed: lico_runtime_adapters::domain::dispatch_timeout_policy::DispatchTimeoutPolicy =
            serde_json::from_value(policy.clone()).unwrap_or_default();
        lico_runtime_adapters::domain::dispatch_timeout_policy::policy_envelope(&parsed)
    }

    fn store_policy_json(&self, policy: &Value) -> Result<Value> {
        let parsed: lico_runtime_adapters::domain::dispatch_timeout_policy::DispatchTimeoutPolicy =
            serde_json::from_value(policy.clone())?;
        let stored = lico_runtime_adapters::domain::dispatch_timeout_policy::store(&parsed)
            .map_err(|e| anyhow!(e))?;
        Ok(serde_json::to_value(stored)?)
    }
}

struct TestRemoteAcpHistory;

impl RemoteAcpHistoryPort for TestRemoteAcpHistory {
    fn conversation_list(&self, params: &Value) -> Result<Value> {
        lico_runtime_adapters::platform::remote_acp_history::conversation_list(params)
    }

    fn has_runtime_connection(&self, params: &Value) -> bool {
        lico_runtime_adapters::platform::remote_acp_history::has_runtime_connection(params)
    }
}

struct TestLocalServices;

impl LocalServiceEnsurePort for TestLocalServices {
    fn opencode_serve_status(&self, params: &Value) -> std::result::Result<Value, String> {
        lico_runtime_adapters::platform::opencode_serve::status(params).map_err(|e| e.to_string())
    }

    fn opencode_serve_ensure(&self, params: &Value) -> std::result::Result<Value, String> {
        lico_runtime_adapters::platform::opencode_serve::ensure(params).map_err(|e| e.to_string())
    }

    fn openclaw_gateway_ensure(&self, params: &Value) -> std::result::Result<Value, String> {
        lico_runtime_adapters::platform::openclaw_gateway::ensure(params).map_err(|e| e.to_string())
    }

    fn openclaw_vendor_default_port(&self) -> u16 {
        lico_runtime_adapters::platform::openclaw_gateway::VENDOR_DEFAULT_PORT
    }
}

struct TestVendorLaneControl;

impl crate::ports::VendorLaneControlPort for TestVendorLaneControl {
    fn cancel_turn(&self, adapter_id: &str, session_id: &str) -> u8 {
        use lico_runtime_adapters::platform::vendor_runtime as vr;
        match adapter_id {
            "codex" => match vr::codex::active_control::interrupt(session_id) {
                vr::codex::active_control::ControlDisposition::Accepted => 0,
                vr::codex::active_control::ControlDisposition::NoActiveTurn => 1,
                vr::codex::active_control::ControlDisposition::SessionUnavailable => 2,
                vr::codex::active_control::ControlDisposition::TransportUnavailable => 3,
            },
            "claude-code" => match vr::claude_code::cancel(session_id) {
                vr::claude_code::ControlDisposition::Accepted => 0,
                vr::claude_code::ControlDisposition::NoActiveTurn => 1,
                vr::claude_code::ControlDisposition::SessionUnavailable => 2,
                vr::claude_code::ControlDisposition::TransportUnavailable => 3,
            },
            "antigravity" => match vr::antigravity::cancel(session_id) {
                vr::antigravity::ControlDisposition::Accepted => 0,
                vr::antigravity::ControlDisposition::NoActiveTurn => 1,
                vr::antigravity::ControlDisposition::NotPersisted
                | vr::antigravity::ControlDisposition::SessionUnavailable => 2,
                vr::antigravity::ControlDisposition::TransportUnavailable => 3,
            },
            "hermes" => match vr::gateways::hermes::cancel(session_id) {
                lico_agent_drivers::acp_session_transport::ControlDisposition::Accepted => 0,
                lico_agent_drivers::acp_session_transport::ControlDisposition::NoActiveTurn => 1,
                lico_agent_drivers::acp_session_transport::ControlDisposition::SessionUnavailable => 2,
                lico_agent_drivers::acp_session_transport::ControlDisposition::TransportUnavailable => 3,
            },
            "opencode" => match vr::serve_openagent::opencode::cancel(session_id) {
                lico_agent_drivers::local_service::turn_control::ControlDisposition::Accepted => 0,
                lico_agent_drivers::local_service::turn_control::ControlDisposition::NoActiveTurn => 1,
                lico_agent_drivers::local_service::turn_control::ControlDisposition::SessionUnavailable => 2,
                lico_agent_drivers::local_service::turn_control::ControlDisposition::TransportUnavailable => 3,
            },
            "kilo-code" => match lico_runtime_adapters::platform::kilo_code_host::cancel(session_id) {
                lico_agent_drivers::local_service::turn_control::ControlDisposition::Accepted => 0,
                lico_agent_drivers::local_service::turn_control::ControlDisposition::NoActiveTurn => 1,
                lico_agent_drivers::local_service::turn_control::ControlDisposition::SessionUnavailable => 2,
                lico_agent_drivers::local_service::turn_control::ControlDisposition::TransportUnavailable => 3,
            },
            "openclaw" => match vr::gateways::openclaw::cancel(session_id) {
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::Accepted => 0,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
            },
            "copilot" => match vr::acp_standard::copilot::cancel(session_id) {
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::Accepted => 0,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
            },
            "kimi-code" => match vr::acp_standard::kimi_code::cancel(session_id) {
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::Accepted => 0,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                lico_agent_drivers::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
            },
            _ => 3,
        }
    }

    fn cleanup_session(&self, adapter_id: &str, session_id: &str) -> u8 {
        use lico_runtime_adapters::platform::vendor_runtime as vr;
        match adapter_id {
            "claude-code" => match vr::claude_code::cleanup_session(session_id) {
                vr::claude_code::ControlDisposition::Accepted => 0,
                vr::claude_code::ControlDisposition::SessionUnavailable => 1,
                _ => 2,
            },
            "antigravity" => match vr::antigravity::cleanup_session(session_id) {
                vr::antigravity::ControlDisposition::Accepted => 0,
                vr::antigravity::ControlDisposition::NotPersisted => 3,
                vr::antigravity::ControlDisposition::SessionUnavailable => 1,
                _ => 2,
            },
            "deepseek-harness" => match vr::deepseek_harness::cleanup_session(session_id) {
                vr::deepseek_harness::CleanupDisposition::Accepted => 0,
                vr::deepseek_harness::CleanupDisposition::SessionUnavailable => 1,
                vr::deepseek_harness::CleanupDisposition::Unavailable => 2,
            },
            _ => match vr::gateways::hermes::cleanup_session(session_id) {
                lico_agent_drivers::acp_session_transport::ControlDisposition::Accepted => 0,
                lico_agent_drivers::acp_session_transport::ControlDisposition::SessionUnavailable => 1,
                _ => 2,
            },
        }
    }

    fn steer_turn(
        &self,
        _adapter_id: &str,
        _session_id: &str,
        _turn_id: Option<&str>,
        _text: &str,
    ) -> &'static str {
        "unavailable"
    }

    fn claude_code_history(
        &self,
        session_id: &str,
        before: Option<usize>,
        limit: usize,
    ) -> Option<Value> {
        lico_runtime_adapters::platform::vendor_runtime::claude_code::history(
            session_id, before, limit,
        )
    }

    fn runtime_connection_flags(&self, _params: &Value, _agent_id: &str) -> Result<(bool, bool)> {
        Ok((false, false))
    }

    fn hermes_tui_gateway_runtime_protocol(&self) -> &'static str {
        lico_runtime_adapters::platform::vendor_runtime::gateways::hermes::TUI_GATEWAY_RUNTIME_PROTOCOL
    }

    fn owned_serve_specs(&self) -> Vec<lico_agent_drivers::local_service::ServeSpec> {
        vec![
            lico_runtime_adapters::platform::opencode_serve::CONTROL_SPEC,
            lico_runtime_adapters::platform::kilo_code_host::CONTROL_SPEC,
        ]
    }
}

struct TestCliBridge;

impl CliBridgePort for TestCliBridge {
    fn normalize_args(&self, args: Vec<String>) -> Result<Vec<String>> {
        let (trimmed, _) = lico_contracts::domains::strip_trailing_json(&args);
        Ok(trimmed.to_vec())
    }

    fn admit_cli_path(&self, args: Vec<String>) -> Result<Vec<String>> {
        let (trimmed, _) = lico_contracts::domains::strip_trailing_json(&args);
        let parts: Vec<&str> = trimmed.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["resource-usage", "scan"] => Ok(vec!["resource-usage".into(), "scan".into()]),
            ["provider-quota", "snapshot"] => Ok(vec!["provider-quota".into(), "snapshot".into()]),
            ["llm-gateway", "credentials", "migrate"] => Ok(vec![
                "llm-gateway".into(),
                "credentials".into(),
                "migrate".into(),
            ]),
            ["llm-gateway", "credentials", "migrate", ..] => {
                Err(anyhow!("cli_argument_unexpected"))
            }
            ["targets", "scan", rest @ ..] => {
                let mut i = 0;
                while i < rest.len() {
                    match rest[i] {
                        "--include-accessible-environments" => {
                            i += 2;
                        }
                        "--stdin-json" => {
                            let val = rest.get(i + 1).ok_or_else(|| anyhow!("missing"))?;
                            let _: Value = serde_json::from_str(val)?;
                            i += 2;
                        }
                        other => return Err(anyhow!("cli_option_unknown: {other}")),
                    }
                }
                Ok(vec!["targets".into(), "scan".into()])
            }
            ["agent-hub", "catalog", ..] => Ok(vec!["agent-hub".into(), "catalog".into()]),
            ["agent-usage", "report", ..] => Ok(vec!["agent-usage".into(), "report".into()]),
            ["update", "check", ..] => Ok(vec!["update".into(), "check".into()]),
            ["update", "download", ..] => Ok(vec!["update".into(), "download".into()]),
            ["update", "verify", ..] => Ok(vec!["update".into(), "verify".into()]),
            ["update", "apply", ..] => Ok(vec!["update".into(), "apply".into()]),
            _ => Ok(trimmed.to_vec()),
        }
    }

    fn execute_cli(&self, _args: Vec<String>) -> Result<HostCliOutcome> {
        Ok(HostCliOutcome::Json(json!({ "ok": true })))
    }

    fn admit_and_build_host_request(
        &self,
        args: Vec<String>,
    ) -> Result<Option<(Value, HostCliOutputMode)>> {
        if args.len() >= 4
            && args[0] == "conversation"
            && args[1] == "execute"
            && args[2] == "--stdin-json"
        {
            let params: Value = serde_json::from_str(&args[3])?;
            return Ok(Some((
                json!({
                    "jsonrpc": "2.0",
                    "id": "1",
                    "method": "client.conversation.execute",
                    "params": params,
                }),
                HostCliOutputMode::Result,
            )));
        }
        Ok(None)
    }

    fn classify_command_error_code(&self, _error: &anyhow::Error) -> String {
        let _ = (
            ClientErrorCode::CommandFailed,
            ClientErrorStage::StdioRpcResponse,
            ClientErrorComponent::NativeCli,
            ClientErrorRecovery::RetryOrReviewRequest,
            ClientError::new,
            Path::new("."),
        );
        "command_failed".to_owned()
    }

    fn state_get(&self, _collection: &str) -> Result<Value> {
        Err(anyhow!("test_cli_bridge_state_unavailable"))
    }

    fn state_set(&self, _collection: &str, _document: Value) -> Result<Value> {
        Err(anyhow!("test_cli_bridge_state_unavailable"))
    }

    fn catalog_dispatch(&self, _operation: &str, _params: &Value) -> Result<Value> {
        Err(anyhow!("test_cli_bridge_catalog_unavailable"))
    }

    fn is_conversation_protocol_method(&self, method: &str) -> bool {
        matches!(
            method,
            "cli.execute"
                | "client.conversation.execute"
                | "agent.conversation.attach"
                | "catalog.status"
        )
    }
}
