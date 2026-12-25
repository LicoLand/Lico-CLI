extern crate self as lico_conversation_host;

pub mod agent_port;
pub mod conversation_host;
pub mod domain;
pub mod platform;
pub mod ports;
pub mod prism_hook;
pub mod private_stdin_json;
pub mod stdio_rpc;
#[cfg(test)]
pub(crate) mod test_ports;
pub mod workflow_host;

pub use agent_port::{
    cancel as cancel_agent_turn, dispatch as dispatch_agent_operation, send as send_agent_turn,
    steer as steer_agent_turn,
};
pub use workflow_host::install_workflow_host_ports;

/// Compatibility view so moved modules calling `crate::target_port::*` keep
/// resolving cleanly through the host-installed port.
pub(crate) mod target_port {
    pub use crate::ports::{agent_target_port, target_scan};
}

/// Compatibility view for `crate::contracts::conversation_protocol`.
pub(crate) mod contracts {
    pub mod conversation_protocol {
        pub use lico_contracts::ports_conv_host::{
            CONVERSATION_HOST_MAX_FRAME_BYTES as CONVERSATION_PROTOCOL_MAX_FRAME_BYTES,
            CONVERSATION_HOST_MAX_RESPONSE_BYTES as CONVERSATION_PROTOCOL_MAX_RESPONSE_BYTES,
        };

        /// Lightweight method discriminator matching `lico`'s generated
        /// `ConversationProtocolMethod` without coupling to `crates/lico`.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum ConversationProtocolMethod {
            Execute,
            ClientConversationExecute,
            AgentConversationAttach,
            CatalogStatus,
        }

        impl ConversationProtocolMethod {
            pub const fn as_str(self) -> &'static str {
                match self {
                    Self::Execute => "cli.execute",
                    Self::ClientConversationExecute => "client.conversation.execute",
                    Self::AgentConversationAttach => "agent.conversation.attach",
                    Self::CatalogStatus => "catalog.status",
                }
            }

            pub fn is_valid(method: &str) -> bool {
                crate::ports::cli_bridge()
                    .map(|b| b.is_conversation_protocol_method(method))
                    .unwrap_or(false)
            }
        }
    }
}
