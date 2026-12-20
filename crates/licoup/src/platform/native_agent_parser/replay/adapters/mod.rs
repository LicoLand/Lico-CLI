//! One replay arm per Agent parser this host composes.

use super::FrameReplay;
use crate::platform::vendor_runtime;

pub(in crate::platform) fn replay_arm(adapter_id: &str) -> Result<Box<dyn FrameReplay>, String> {
    replay_arm_for_scenario(adapter_id, "normal-turn")
}

/// Build the replay arm for one Agent parser this host composes.
///
/// An adapter this host composes no arm for is refused rather than defaulted,
/// so a fixture can never pass against a parser that was never constructed.
pub(in crate::platform) fn replay_arm_for_scenario(
    adapter_id: &str,
    scenario: &str,
) -> Result<Box<dyn FrameReplay>, String> {
    Ok(match adapter_id {
        "antigravity" => {
            vendor_runtime::antigravity::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "claude-code" => {
            vendor_runtime::claude_code::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "codex" => vendor_runtime::codex::replay_arm_for_scenario(adapter_id, scenario)?,
        "copilot" => {
            vendor_runtime::acp_standard::copilot::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "deepseek-harness" => {
            vendor_runtime::deepseek_harness::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "hermes" => {
            vendor_runtime::gateways::hermes::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "kilo-code" => vendor_runtime::serve_openagent::kilo_code::replay_arm_for_scenario(
            adapter_id, scenario,
        )?,
        "kimi-code" => {
            vendor_runtime::acp_standard::kimi_code::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "lico-agent" => {
            licoup_agent_lico_agent::replay::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "openclaw" => {
            vendor_runtime::gateways::openclaw::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "opencode" => vendor_runtime::serve_openagent::opencode::replay_arm_for_scenario(
            adapter_id, scenario,
        )?,
        "pi" => vendor_runtime::pi::replay_arm_for_scenario(adapter_id, scenario)?,
        "devin" => {
            vendor_runtime::acp_standard::devin::replay_arm_for_scenario(adapter_id, scenario)?
        }
        "factory" => {
            vendor_runtime::acp_standard::factory::replay_arm_for_scenario(adapter_id, scenario)?
        }
        other => {
            return Err(format!(
                "no replayable parser is registered for adapter {other}"
            ));
        }
    })
}
