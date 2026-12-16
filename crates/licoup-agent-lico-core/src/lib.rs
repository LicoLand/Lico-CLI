//! Lico Agent core: turn loop, tools, profiles, events and loopback Gateway transport.
//!
//! RPC process framing, session layout, target discovery and scheduling policy
//! remain with their owning crates. The host supplies only token-usage
//! extraction through [`AgentCorePort`].

mod agent;
mod events;
mod loop_;
mod port;
mod profiles;
mod tools;
mod transport;

pub use agent::{Agent, AgentConfig, AgentProfileKind};
pub use events::AgentEvent;
pub use port::{AgentCorePort, ExtractTokenUsage};
pub use profiles::{base_system_prompt, plan_system_prompt};
pub use tools::{Tool, ToolError, ToolRegistry, read_tool, write_plan_tool};
pub use transport::{GatewayChatTransport, LlmTransport, TransportError};
