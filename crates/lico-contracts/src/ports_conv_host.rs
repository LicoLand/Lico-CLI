//! Pure L0 port contracts and wire DTOs shared between `lico-conversation-host`
//! and the thin `lico` assembly shell.
//!
//! This module carries zero database, process, filesystem, or network runtime
//! logic. It keeps only pure `serde`-serializable data transfer shapes and
//! minimal trait seams so `lico-conversation-host` never depends back on
//! `crates/lico`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// Maximum JSON-RPC frame size accepted by the conversation host transport.
pub const CONVERSATION_HOST_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum JSON-RPC response size returned by the conversation host transport.
pub const CONVERSATION_HOST_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Pure wire shape for a depleted balance window reported by provider quota
/// snapshots into conversation lane and strategy admission checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepletedBalanceFact {
    pub agent_id: String,
    pub payload: Value,
}

/// Pure host hook for stopping sibling services during a data-home transition
/// (relocation / recovery / cleanup) without coupling `lico-conversation-host`
/// to `lico-mcp`, `lico-network`, or `lico-llm-gateway`.
pub trait DataHomeTransitionPort: Send + Sync {
    /// Stop any managed MCP service process before swapping the data home.
    fn stop_mcp_for_transition(&self) -> Result<Value, String>;

    /// Stop any managed LLM gateway service process before swapping the data home.
    fn stop_gateway_managed(&self) -> Result<(), String>;

    /// Default port for the local LLM gateway service.
    fn default_llm_gateway_port(&self) -> u16;
}

/// Pure host hook for ensuring local Agent daemon services (`opencode serve`,
/// `openclaw gateway`) without coupling `lico-conversation-host` to
/// `lico-runtime-adapters`.
pub trait LocalServiceEnsurePort: Send + Sync {
    fn opencode_serve_status(&self, params: &Value) -> Result<Value, String>;
    fn opencode_serve_ensure(&self, params: &Value) -> Result<Value, String>;
    fn openclaw_gateway_ensure(&self, params: &Value) -> Result<Value, String>;
    fn openclaw_vendor_default_port(&self) -> u16;
}

/// Pure host hook for reconciling resident extension plugins from the
/// persistent conversation host without coupling to `lico-extensions-host`.
pub trait ResidentPluginReconciler: Send + Sync {
    fn reconcile(&self, data_root: &Path);
    fn shutdown(&self, data_root: &Path);
}
