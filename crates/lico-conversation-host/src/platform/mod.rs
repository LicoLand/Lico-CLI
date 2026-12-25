// Foundation & driver primitives re-exported directly.
pub use lico_agent_drivers::{acp_driver_runtime, acp_session_transport, local_service};
pub use lico_agent_targets::platform::{client_autostart, user_shell_environment};
pub use lico_foundation::platform::process_supervisor::{
    run_bounded_command_input, run_bounded_command_output, run_bounded_untrusted_agent_output,
};
#[cfg(unix)]
pub use lico_foundation::platform::pty_transport;
pub use lico_foundation::platform::{
    agent_workspace, native_agent_interaction, process_supervisor, raw_execution, turn_event_emit,
};

pub use acp_session_transport::resolve_interaction_approval as resolve_native_agent_interaction_approval;
pub use native_agent_interaction::resolve as resolve_native_agent_interaction;
pub use native_agent_interaction::resolve_scoped as resolve_scoped_native_agent_interaction;
pub use turn_event_emit::{
    StreamSinkGuard, clear_stream_sink, emit_agent_message_chunk, emit_agent_message_completed,
    emit_agent_processing, emit_turn_event, install_stdout_ndjson_sink, install_stream_sink,
};

// Modules owned by `lico-conversation-host`.
pub mod conversation_host_client;
pub mod conversation_host_transport;
pub mod conversation_lane;
pub mod data_home_relocation;
pub mod diagnostics;
pub mod stop_control;
pub mod strategy_runtime;
pub mod work_context_ports;

/// Direct re-export of `lico_client_state` core types.
pub mod client_state {
    pub use lico_client_state::{ActivityLog, ClientStateStore, SnapshotRecord, SnapshotStore};
}

/// Facade over `lico_agent_drivers::runtime_adapters` + host-registered callbacks.
pub mod runtime_adapters {
    #[cfg(any(test, feature = "test-support"))]
    pub use lico_agent_drivers::runtime_adapters::protocol_selector;
    pub use lico_agent_drivers::runtime_adapters::{
        GeneratedInstructionDelivery, MAX_IMAGE_ATTACHMENT_BYTES_PER_FILE,
        MAX_IMAGE_ATTACHMENT_BYTES_TOTAL, MAX_IMAGE_ATTACHMENTS, PACKAGED_RUNTIME_ADAPTER_IDS,
        RUNTIME_SCHEMA_VERSION, RuntimeAdapter, RuntimeAdapterError, RuntimeLane, adapter,
        adapter_for_agent_public, adapter_management_catalog, artifact,
        attachment_media_type_supported, compose_generated_instruction_delivery, dispatch, error,
        has_runtime_lane, inventory_capability_matrix, live_status, model,
        native_capabilities_for_agent, normalization, operational, params, port, probe,
        production_subagent_registry, registry, reload_conversation_readiness_document,
        reload_conversation_readiness_from_path, root_cause, runtime_lane_for_agent, subagent_mesh,
        text_param_public,
    };

    pub use crate::ports::{
        install_runtime_adapters as install, pending_prism_approvals, publish_prism_approval,
        remove_prism_approval, reviewable_prism_approvals, runtime_driver_profile,
        runtime_send_message as send_message,
    };

    pub mod client_error {
        use lico_agent_drivers::runtime_adapters::RuntimeAdapterError;
        use lico_contracts::errors::ClientError;

        pub fn client_error(error: &RuntimeAdapterError) -> ClientError {
            crate::ports::runtime_client_error(error)
        }
    }
}

/// Facade over `crate::ports::remote_acp_history()`.
pub mod remote_acp_history {
    use anyhow::{Result, anyhow};
    use serde_json::Value;

    pub fn conversation_list(params: &Value) -> Result<Value> {
        crate::ports::remote_acp_history()
            .ok_or_else(|| anyhow!("remote_acp_history_unavailable"))?
            .conversation_list(params)
    }

    pub fn has_runtime_connection(params: &Value) -> bool {
        crate::ports::remote_acp_history().is_some_and(|p| p.has_runtime_connection(params))
    }
}

/// Facade over `crate::ports::local_service_port()` for `opencode_serve`.
pub mod opencode_serve {
    use anyhow::{Result, anyhow};
    use serde_json::Value;

    pub fn status(params: &Value) -> Result<Value> {
        crate::ports::local_service_port()
            .ok_or_else(|| anyhow!("local_service_port_unavailable"))?
            .opencode_serve_status(params)
            .map_err(|e| anyhow!(e))
    }

    pub fn ensure(params: &Value) -> Result<Value> {
        crate::ports::local_service_port()
            .ok_or_else(|| anyhow!("local_service_port_unavailable"))?
            .opencode_serve_ensure(params)
            .map_err(|e| anyhow!(e))
    }
}

/// Facade over `crate::ports::local_service_port()` for `openclaw_gateway`.
pub mod openclaw_gateway {
    use anyhow::{Result, anyhow};
    use serde_json::Value;

    pub const VENDOR_DEFAULT_PORT: u16 = 18789;

    pub fn ensure(params: &Value) -> Result<Value> {
        crate::ports::local_service_port()
            .ok_or_else(|| anyhow!("local_service_port_unavailable"))?
            .openclaw_gateway_ensure(params)
            .map_err(|e| anyhow!(e))
    }
}

/// Facade over `crate::ports::data_home_transition_port()` for sibling stop hooks.
pub mod mcp_service_process {
    use anyhow::{Result, anyhow};
    use serde_json::{Value, json};

    pub fn stop_for_data_home_transition() -> Result<Value> {
        match crate::ports::data_home_transition_port() {
            Some(p) => p.stop_mcp_for_transition().map_err(|e| anyhow!(e)),
            None => Ok(json!({ "stopped": false })),
        }
    }
}

pub mod gateway_runtime {
    use anyhow::{Result, anyhow};

    pub fn service_stop_managed() -> Result<()> {
        match crate::ports::data_home_transition_port() {
            Some(p) => p.stop_gateway_managed().map_err(|e| anyhow!(e)),
            None => Ok(()),
        }
    }
}

pub mod llm_gateway_service {
    pub const DEFAULT_PORT: u16 = 18788;
}

/// Facade over `crate::ports::strategy_script_command`.
pub mod process_sandbox {
    pub use crate::ports::strategy_script_command;
}

/// Facade over `crate::ports::vendor_work_context()` for `work_context_ports`.
pub mod vendor_runtime {
    use lico_agent_drivers::{DriverExecution, DriverFailure, DriverInvocation};

    pub fn codex_execute(invocation: &DriverInvocation<'_>) -> DriverExecution {
        match crate::ports::vendor_work_context() {
            Some(port) => port.codex_execute(invocation),
            None => DriverExecution {
                ok: false,
                thread_id: String::new(),
                session_id: String::new(),
                output: String::new(),
                failure: Some(DriverFailure {
                    code: "vendor_work_context_port_unavailable",
                    stage: "driver_execute",
                    message: "vendor work context port is unavailable",
                    identity: None,
                }),
            },
        }
    }

    pub fn pi_execute(invocation: &DriverInvocation<'_>) -> DriverExecution {
        match crate::ports::vendor_work_context() {
            Some(port) => port.pi_execute(invocation),
            None => DriverExecution {
                ok: false,
                thread_id: String::new(),
                session_id: String::new(),
                output: String::new(),
                failure: Some(DriverFailure {
                    code: "vendor_work_context_port_unavailable",
                    stage: "driver_execute",
                    message: "vendor work context port is unavailable",
                    identity: None,
                }),
            },
        }
    }
}

pub fn codex_app_server_environment() -> Vec<(String, String)> {
    crate::ports::vendor_work_context()
        .map(|p| p.codex_app_server_environment())
        .unwrap_or_default()
}
