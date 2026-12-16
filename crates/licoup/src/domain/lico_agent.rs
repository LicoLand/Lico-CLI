// The core owns the loop, tools, profiles, events and Gateway transport. The
// host keeps this compatibility re-export for its `agent run` process entry and
// adapts the inventory port to the core's narrow token-usage port.
pub use licoup_agent_lico_core::*;
