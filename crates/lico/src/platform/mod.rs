// The ACP engines and the local-service control plane live in
// `lico-agent-drivers`; these paths stay reachable at the visibility this
// host exposed before they moved.
pub(crate) use lico_agent_drivers::{acp_driver_runtime, acp_session_transport};
// The bounded-workspace selection is a foundation primitive; this path stays
// reachable at the visibility this host exposed before it moved.
pub use lico_foundation::platform::agent_workspace;
// The turn-event bus, the raw-execution observer and the native interaction
// registry are foundation primitives; these paths stay reachable at the
// visibility this host exposed before they moved.
pub use lico_conversation_host::platform::conversation_lane;
pub use lico_conversation_host::platform::diagnostics;
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub use lico_custody::platform::authorized_secure_record;
pub use lico_extensions_host::{extension_host, extension_packages};
pub use lico_foundation::platform::native_agent_interaction;
pub use lico_foundation::platform::raw_execution;
pub use lico_foundation::platform::turn_event_emit;
pub use lico_runtime_adapters::platform::generic_cli_driver;
pub use lico_runtime_adapters::platform::kilo_code_host;
pub use lico_runtime_adapters::platform::lico_agent_host;
pub mod package_registration_release;
pub(crate) use lico_agent_drivers::local_service;
pub use lico_conversation_host::platform::stop_control;
pub use lico_conversation_host::platform::strategy_runtime;
pub use lico_custody::platform::user_presence;
pub use lico_mcp::platform::mcp_approval_plan_store;
pub use lico_mcp::platform::mcp_streamable_http;
pub use lico_mcp::platform::provider_mcp_registration;
pub use lico_runtime_adapters::platform::native_agent_parser;
pub use lico_runtime_adapters::platform::openclaw_host;
pub use lico_runtime_adapters::platform::remote_acp_history;
pub use lico_sandbox as process_sandbox;
pub mod user_shell_environment;
pub use lico_runtime_adapters::platform::vendor_runtime;
pub(crate) mod virtual_machine;
pub use lico_conversation_host::platform::work_context_ports;

pub use lico_mcp::platform::antigravity_subagent_mcp_manager;
pub mod catalog_cache_store;
pub use lico_mcp::platform::claude_code_subagent_mcp_manager;
pub mod client_autostart;
pub mod client_state;
pub use lico_conversation_host::platform::conversation_host_client;
pub use lico_conversation_host::platform::conversation_host_transport;
pub use lico_conversation_host::platform::data_home_relocation;
pub mod gateway_composition;
pub use lico_custody::platform::llm_api_key_vault;
pub use lico_custody::platform::secret_store;
#[cfg(windows)]
pub use lico_custody::platform::windows_update_security;
pub use lico_llm_gateway::autostart as llm_gateway_autostart;
pub use lico_llm_gateway::service as llm_gateway_service;
pub use lico_mcp::platform::mcp_service_process;
pub use lico_mcp::platform::subagent_mcp_ensure;
pub use lico_network::gateway_runtime;
pub use lico_network::telegram_channel_service;
pub use lico_runtime_adapters::platform::openclaw_gateway;
pub use lico_runtime_adapters::platform::opencode_serve;
pub use lico_runtime_adapters::platform::runtime_adapters;

pub use acp_session_transport::resolve_interaction_approval as resolve_native_agent_interaction_approval;
pub use native_agent_interaction::resolve as resolve_native_agent_interaction;
pub use native_agent_interaction::resolve_scoped as resolve_scoped_native_agent_interaction;
pub use turn_event_emit::{
    StreamSinkGuard, clear_stream_sink, emit_agent_message_chunk, emit_agent_message_completed,
    emit_agent_processing, emit_turn_event, install_stdout_ndjson_sink, install_stream_sink,
};

/// The environment one Codex app-server child is launched with.
///
/// Resolve tool paths and Codex credentials from the login shell, without
/// forwarding other providers' credentials or unrelated service settings.
pub(crate) fn codex_app_server_environment() -> Vec<(String, String)> {
    user_shell_environment::snapshot()
        .iter()
        .filter(|(key, _)| {
            lico_foundation::platform::launch::SYSTEM_KEYS.contains(&key.as_str())
                || matches!(
                    key.as_str(),
                    "CODEX_HOME"
                        | "CODEX_API_KEY"
                        | "OPENAI_API_KEY"
                        | "OPENAI_BASE_URL"
                        | "HTTP_PROXY"
                        | "HTTPS_PROXY"
                        | "ALL_PROXY"
                        | "NO_PROXY"
                        | "http_proxy"
                        | "https_proxy"
                        | "all_proxy"
                        | "no_proxy"
                        | "SSL_CERT_FILE"
                        | "SSL_CERT_DIR"
                        | "SSH_AUTH_SOCK"
                )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

// The bounded process owner and pseudo-terminal transport live in
// `lico-foundation` and are imported directly by the extracted crates.
