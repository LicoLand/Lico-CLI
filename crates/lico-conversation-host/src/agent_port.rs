//! The agent-execution port every caller above the platform layer reaches.

use std::sync::Arc;

use lico_agent_drivers::AdapterTransport;
use lico_agent_drivers::runtime_adapters::RuntimeAdapterError;
use lico_agent_runtime::work_context::{
    HermeticProtocol, ProtocolFamily, WorkContextConfig, WorkContextRuntime,
};
use lico_conversation::ConversationStore;
use serde_json::{Value, json};

pub fn install() {
    crate::platform::runtime_adapters::install();
}

pub fn dispatch(operation: &str, params: &Value) -> Result<Value, RuntimeAdapterError> {
    install();
    crate::platform::conversation_lane::dispatch_lane_operation(operation, params)
}

pub fn send(params: &Value) -> Result<Value, RuntimeAdapterError> {
    dispatch("send", params)
}

pub fn steer(params: &Value) -> Result<Value, RuntimeAdapterError> {
    dispatch("steer", params)
}

pub fn cancel(params: &Value) -> Result<Value, RuntimeAdapterError> {
    dispatch("cancel", params)
}

pub fn cleanup(params: &Value) -> Result<Value, RuntimeAdapterError> {
    dispatch("cleanup", params)
}

pub fn history(params: &Value) -> Result<Value, RuntimeAdapterError> {
    dispatch("history", params)
}

pub fn open_or_resume(params: &Value) -> anyhow::Result<Value> {
    crate::platform::conversation_lane::open_or_resume(params)
}

pub fn capabilities(agent_id: &str) -> Result<Value, RuntimeAdapterError> {
    dispatch("capabilities", &json!({ "agent": agent_id }))
}

pub fn scan_targets() -> anyhow::Result<Value> {
    crate::platform::conversation_lane::lane_target_scan()
}

pub fn conversation_list(params: &Value) -> anyhow::Result<Value> {
    crate::platform::conversation_lane::lane_conversation_list(params)
}

pub fn work_context_transport(family: ProtocolFamily) -> Arc<dyn AdapterTransport> {
    Arc::new(crate::platform::work_context_ports::host_driver_transport(
        family,
    ))
}

pub fn bind_work_context(
    family: ProtocolFamily,
    config: WorkContextConfig,
    transport: Arc<dyn AdapterTransport>,
    store: Option<ConversationStore>,
) -> WorkContextRuntime {
    crate::platform::work_context_ports::bind_adapter_work_context(family, config, transport, store)
}

pub fn bind_hermetic_work_context(
    protocol: HermeticProtocol,
    config: WorkContextConfig,
) -> WorkContextRuntime {
    crate::platform::work_context_ports::bind_host_work_context(protocol, config)
}
