//! The Agent inventory families: the target catalog and its discovery, and
//! the generic CLI registration document.

pub mod cli_registration;
pub mod targets;

/// Compatibility path for clients compiled against the inventory crate.
pub mod lico_agent {
    pub use licoup_agent_lico_core::*;

    impl From<&crate::port::AgentTargetPort> for AgentCorePort {
        fn from(port: &crate::port::AgentTargetPort) -> Self {
            Self::new(port.extract_token_usage)
        }
    }
}
