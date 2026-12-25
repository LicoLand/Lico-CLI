//! Standalone L2a MCP layer for Lico.
//!
//! Owns the MCP protocol adapter, streamable HTTP client, approval plan store,
//! caller registration managers, and package-bound MCP service lifecycle.
//! Host-specific package-store lookup and admitted-caller enumeration enter
//! exclusively through [`ports`].

pub mod ports;

pub mod core {
    pub mod mcp;
}

pub mod domain {
    pub mod mcp_adapter;
}

pub mod platform {
    pub mod antigravity_subagent_mcp_manager;
    pub mod claude_code_subagent_mcp_manager;
    pub mod mcp_approval_plan_store;
    pub mod mcp_service_process;
    pub mod mcp_streamable_http;
    pub mod provider_mcp_registration;
    pub mod subagent_mcp_ensure;
}

// Convenience top-level re-exports mirroring the original `lico` module paths.
pub use core::mcp;
pub use domain::mcp_adapter;
pub use platform::{
    antigravity_subagent_mcp_manager, claude_code_subagent_mcp_manager, mcp_approval_plan_store,
    mcp_service_process, mcp_streamable_http, provider_mcp_registration, subagent_mcp_ensure,
};
