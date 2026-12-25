//! Standalone L2a runtime adapters layer for Lico.
//!
//! Owns vendor runtime bridges, driver registrations, the generic CLI driver,
//! native agent parsers, remote ACP history, OpenClaw/OpenCode/KiloCode/LicoAgent
//! hosts, agent catalog, model registry/planning, provider quota, observation
//! catalogue, catalog convergence, dispatch timeout policy, resource bounds,
//! session policy, and the `lico agent run` binary entrypoint.
//!
//! Upward host facts enter strictly through [`ports`] and fail closed when
//! uninstalled.

pub mod lico_agent_bin;
pub mod ports;

pub mod domain {
    pub mod agent_catalog;
    pub mod agent_intelligence_catalog;
    pub mod catalog_convergence;
    pub mod dispatch_timeout_policy;
    pub mod model_planning;
    pub mod model_registry;
    pub mod observation_catalogue;
    pub mod provider_quota;
    pub mod resource_bounds;
    pub mod session_policy;
    pub mod targets;

    // Compatibility re-exports used internally by moved modules.
    pub use lico_agent_targets::domain::cli_registration;
    pub use lico_model_catalog::pricing as provider_model_pricing;
}

pub mod platform {
    pub mod generic_cli_driver;
    pub mod kilo_code_host;
    pub mod lico_agent_host;
    pub mod native_agent_parser;
    pub mod openclaw_gateway;
    pub mod openclaw_host;
    pub mod opencode_serve;
    pub mod remote_acp_history;
    pub mod runtime_adapters;
    pub mod vendor_runtime;

    // Compatibility re-exports used internally by moved modules.
    pub use lico_agent_drivers::{acp_driver_runtime, acp_session_transport, local_service};
    pub use lico_agent_targets::platform::{user_shell_environment, virtual_machine};
    pub use lico_client_state as client_state;
    pub use lico_foundation::platform::process_supervisor::run_bounded_command_output;
    #[cfg(unix)]
    pub use lico_foundation::platform::pty_transport;
    pub use lico_foundation::platform::turn_event_emit::emit_turn_event;
    pub use lico_foundation::platform::{
        native_agent_interaction, process_supervisor, raw_execution, turn_event_emit,
    };
}

pub mod ffi {
    pub mod generated {
        pub use lico_contracts::errors as client_error;
    }
}
