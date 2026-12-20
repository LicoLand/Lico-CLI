//! Host runtime bridges over `a4aa` / `acop` / `ahe` wire protocol reducers.
//!
//! Vendor wire framing, JSON field names, and state-machine reducers live in
//! the upstream `a4aa-*` and `acop-*` crates. This module tree owns only host
//! process supervision (`SupervisedChild` / PTY / loopback socket), host
//! execution-admission checks (`crate::admits_agent_execution`), progressive
//! turn-event emission (`turn_event_emit`), interactive approval parking
//! (`native_agent_interaction`), and the test replay arms over the upstream
//! protocol state machines.

use a4aa::proto::wire_step::{WireStage, WireStep};
use licoup_agent_adapter_sdk::{LifecycleStage, Transition};

pub(crate) mod acp_standard;
pub mod antigravity;
pub(crate) mod claude_code;
pub(crate) mod codex;
pub(crate) mod deepseek_harness;
pub(crate) mod gateways;
pub(crate) mod pi;
pub(crate) mod serve_openagent;

/// Convert one upstream [`WireStep`] into LicoUp's adapter SDK [`Transition`].
pub(crate) fn wire_step_to_transition(step: WireStep) -> Transition {
    match step {
        WireStep::Lifecycle(stage) => Transition::Lifecycle(match stage {
            WireStage::Submitted => LifecycleStage::Submitted,
            WireStage::Accepted => LifecycleStage::Accepted,
            WireStage::Processing => LifecycleStage::Processing,
            WireStage::Responding => LifecycleStage::Responding,
            WireStage::Completed => LifecycleStage::Completed,
        }),
        WireStep::Text { unit_id, text } => Transition::Text { unit_id, text },
        WireStep::Control { method, summary } => Transition::Control { method, summary },
        WireStep::Failed {
            code,
            stage,
            message,
        } => Transition::Failed {
            code,
            stage,
            message,
        },
    }
}

/// Convert an ordered vector of [`WireStep`]s into [`Transition`]s.
pub(crate) fn wire_steps_to_transitions(steps: Vec<WireStep>) -> Vec<Transition> {
    steps.into_iter().map(wire_step_to_transition).collect()
}
