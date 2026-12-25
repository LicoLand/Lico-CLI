pub mod adapter;
pub mod artifact;
pub mod dispatch;
pub mod error;
pub mod live_status;
pub mod model;
pub mod normalization;
pub mod operational;
pub mod params;
pub mod port;
pub mod probe;
// The protocol-selector vocabulary is a re-export of `lico-agent-runtime`,
// not a behaviour of this crate, and the host's own lane reads it in its test
// build. It is therefore gated on a FEATURE rather than on `cfg(test)`: a
// `cfg(test)` seam is compiled out of every crate that is a dependency, and
// `licoup` is exactly such a consumer.
#[cfg(any(test, feature = "test-support"))]
pub mod protocol_selector {
    pub use lico_agent_runtime::protocol_selector::*;
}
pub mod registry;
pub mod root_cause;
pub mod subagent_mesh;

// Public host-neutral L4/L5 contracts. Concrete drivers remain composed in
// this native host until their individually owned modules can move without
// crossing concurrent ownership boundaries.
pub use lico_agent_runtime::{PersistentTurnRuntime, RuntimeDriver, RuntimeDriverRegistry};

pub const RUNTIME_SCHEMA_VERSION: u32 = 3;
const DEFAULT_MAX_STDERR_BYTES: usize = 512 * 1024;
// Keep the native dispatch clamp identical to the public subagent MCP bound.
// A lower hidden clamp turns an accepted budget into a misleading early
// output-limit failure and prevents exact native-session continuation.
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Dispatch implementations must stay in one-to-one correspondence with the
/// canonical target-adapters packaging registry. This is implementation
/// dispatch, not a readiness claim; release readiness is reduced separately.
pub const PACKAGED_RUNTIME_ADAPTER_IDS: &[&str] = &[
    "openclaw",
    "claude-code",
    "codex",
    "antigravity",
    "opencode",
    "copilot",
    "kilo-code",
    "hermes",
    "kimi-code",
    "pi",
    "deepseek-harness",
    "devin",
    "factory",
];

// Every name the former `platform::runtime_adapters` path exposed to the host
// is exposed here at the widest visibility. The host's own callers are in
// another crate now, and a `pub(crate)` item that was reachable inside one
// crate is not reachable from the crate above it.
pub use adapter::{RuntimeAdapter, adapter_for_agent_public, text_param_public};
pub use dispatch::send_message;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeLane {
    Dedicated(RuntimeAdapter),
    GenericCli(lico_agent_targets::domain::cli_registration::CliRegistration),
}

pub fn runtime_lane_for_agent(agent_id: &str) -> Option<RuntimeLane> {
    if let Some(adapter) = adapter::adapter_for_agent(agent_id) {
        return Some(RuntimeLane::Dedicated(adapter));
    }
    lico_agent_targets::domain::cli_registration::registration_for(agent_id)
        .map(RuntimeLane::GenericCli)
}

pub fn has_runtime_lane(agent_id: &str) -> bool {
    runtime_lane_for_agent(agent_id).is_some()
}
pub use error::RuntimeAdapterError;
pub use params::{
    MAX_IMAGE_ATTACHMENT_BYTES_PER_FILE, MAX_IMAGE_ATTACHMENT_BYTES_TOTAL, MAX_IMAGE_ATTACHMENTS,
    attachment_media_type_supported,
};
pub use probe::probe_runtime_driver;
pub use registry::{
    adapter_management_catalog, inventory_capability_matrix, native_capabilities_for_agent,
    runtime_driver_profile,
};
pub use registry::{
    reload_conversation_readiness_document, reload_conversation_readiness_from_path,
};
pub use subagent_mesh::{apply_subagent_caller_context, production_subagent_registry};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedInstructionDelivery {
    pub text: String,
    pub field: Option<&'static str>,
    pub guidance: Option<String>,
}

/// Compose generated guidance for one explicitly declared adapter policy.
/// The canonical Event text is supplied separately and remains unchanged.
pub fn compose_generated_instruction_delivery(
    agent_id: &str,
    user_text: &str,
    guidance: Option<&str>,
) -> Result<GeneratedInstructionDelivery, &'static str> {
    let Some(guidance) = guidance else {
        return Ok(GeneratedInstructionDelivery {
            text: user_text.to_owned(),
            field: None,
            guidance: None,
        });
    };
    let Some(adapter) = adapter_for_agent_public(agent_id) else {
        if lico_agent_targets::domain::cli_registration::registration_for(agent_id).is_some() {
            return Ok(GeneratedInstructionDelivery {
                text: format!("{guidance}\n\n{user_text}"),
                field: None,
                guidance: None,
            });
        }
        // An Agent with no declared instruction policy still receives group
        // guidance: the composed prefix is ordinary wire text for every
        // transport, so an unregistered or custom Agent never fails a send.
        return Ok(GeneratedInstructionDelivery {
            text: format!("{guidance}\n\n{user_text}"),
            field: None,
            guidance: None,
        });
    };
    let policy = match adapter {
        RuntimeAdapter::Codex => lico_agent_runtime::InstructionPolicy::NativeDeveloperInstructions,
        RuntimeAdapter::Antigravity | RuntimeAdapter::DeepSeekHarness => {
            lico_agent_runtime::InstructionPolicy::OrdinaryWirePrefix
        }
        RuntimeAdapter::ClaudeCode | RuntimeAdapter::KiloCode | RuntimeAdapter::OpenCode => {
            lico_agent_runtime::InstructionPolicy::NativePrivateInstructions
        }
        RuntimeAdapter::Copilot
        | RuntimeAdapter::Hermes
        | RuntimeAdapter::KimiCode
        | RuntimeAdapter::OpenClaw
        | RuntimeAdapter::Pi
        | RuntimeAdapter::LicoAgent
        | RuntimeAdapter::Devin
        | RuntimeAdapter::Factory => lico_agent_runtime::InstructionPolicy::OrdinaryWirePrefix,
    };
    Ok(match policy {
        lico_agent_runtime::InstructionPolicy::NativeDeveloperInstructions => {
            GeneratedInstructionDelivery {
                text: user_text.to_owned(),
                field: Some("developerInstructions"),
                guidance: Some(guidance.to_owned()),
            }
        }
        lico_agent_runtime::InstructionPolicy::NativePrivateInstructions => {
            GeneratedInstructionDelivery {
                text: user_text.to_owned(),
                field: Some("privateInstructions"),
                guidance: Some(guidance.to_owned()),
            }
        }
        lico_agent_runtime::InstructionPolicy::OrdinaryWirePrefix => GeneratedInstructionDelivery {
            text: format!("{guidance}\n\n{user_text}"),
            field: None,
            guidance: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{RuntimeAdapter, adapter_for_agent_public, compose_generated_instruction_delivery};

    #[test]
    fn acp_and_non_native_adapters_never_receive_private_instructions() {
        let ids = [
            "antigravity",
            "claude-code",
            "codex",
            "copilot",
            "hermes",
            "kilo-code",
            "kimi-code",
            "openclaw",
            "opencode",
            "pi",
            "lico-agent",
            "deepseek-harness",
            "devin",
            "factory",
        ];
        for id in ids {
            assert!(adapter_for_agent_public(id).is_some(), "{id}");
        }
        let forbidden = [
            RuntimeAdapter::Copilot,
            RuntimeAdapter::Hermes,
            RuntimeAdapter::KimiCode,
            RuntimeAdapter::OpenClaw,
            RuntimeAdapter::Pi,
            RuntimeAdapter::LicoAgent,
            RuntimeAdapter::Antigravity,
            RuntimeAdapter::DeepSeekHarness,
            RuntimeAdapter::Devin,
            RuntimeAdapter::Factory,
        ];
        for adapter in forbidden {
            let id = adapter.id();
            let delivery =
                compose_generated_instruction_delivery(id, "do the work", Some("guidance"))
                    .expect("every declared adapter delivers guidance");
            assert_ne!(
                delivery.field,
                Some("privateInstructions"),
                "{id} must not claim a privateInstructions channel"
            );
            assert_eq!(delivery.field, None, "{id} delivers an ordinary prefix");
            assert_eq!(delivery.text, "guidance\n\ndo the work", "{id}");
        }
        for (id, field) in [
            ("claude-code", Some("privateInstructions")),
            ("kilo-code", Some("privateInstructions")),
            ("opencode", Some("privateInstructions")),
            ("codex", Some("developerInstructions")),
        ] {
            let delivery =
                compose_generated_instruction_delivery(id, "do the work", Some("guidance"))
                    .expect("native instruction adapters deliver guidance");
            assert_eq!(delivery.field, field, "{id}");
        }
    }

    #[test]
    fn unknown_and_custom_agents_receive_an_ordinary_wire_prefix() {
        for id in ["devin", "custom-unregistered-agent"] {
            let delivery =
                compose_generated_instruction_delivery(id, "do the work", Some("guidance"))
                    .expect("unknown agents must not crash on group guidance");
            assert_eq!(delivery.field, None);
            assert_eq!(delivery.text, "guidance\n\ndo the work");
        }
        let plain = compose_generated_instruction_delivery("codex", "do the work", None)
            .expect("missing guidance passes text through");
        assert_eq!(plain.text, "do the work");
        assert_eq!(plain.field, None);
    }
}
