//! Conversation dispatch lane operations (open/resume, cancel, capabilities).
//!
//! Extends the existing `runtime_adapters::send_message` path without a parallel
//! executor registry. Protocol families stay selected by `RuntimeAdapter`.

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

use licoup_agent_drivers::runtime_adapters::{RuntimeAdapter, RuntimeAdapterError};

// The host's own composition of the adapter registry now lives beside this
// module rather than under the moved tree.
use super::runtime_adapters;

#[path = "../domain/client_conversation/settlement.rs"]
mod settlement;
use crate::domain::client_conversation::projection_delta;
use settlement::{
    SettlementDelta, SettlementFailureReason, SettlementOutcome, SettlementSignal,
    TurnSettlementArbiter, send_state_wire, turn_state_wire,
};

// lico-governed-orchestration:start
#[cfg(test)]
#[path = "conversation_lane_governed.rs"]
mod governed;
#[cfg(test)]
pub use governed::*;
// lico-governed-orchestration:end

// The driver inventory moved to `licoup-agent-drivers` with the registry that
// embeds it; this reads that crate's embedded copy rather than a second copy of
// the packaged JSON.
const CONVERSATION_DRIVER_INVENTORY_JSON: &str =
    licoup_agent_drivers::runtime_adapters::registry::DRIVER_INVENTORY_JSON;
static CAPABILITY_MATRIX_BY_AGENT: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    serde_json::from_str::<Value>(CONVERSATION_DRIVER_INVENTORY_JSON)
        .ok()
        .and_then(|document| document.get("drivers").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|driver| {
            let agent_id = driver.get("agentId")?.as_str()?.to_owned();
            let matrix = driver.get("capabilityMatrix")?.clone();
            Some((agent_id, matrix))
        })
        .collect()
});

/// Official lane family for an adapter (Architecture strategy key).
pub fn lane_family(adapter: RuntimeAdapter) -> &'static str {
    CAPABILITY_MATRIX_BY_AGENT
        .get(adapter.id())
        .and_then(|matrix| matrix.get("laneFamily"))
        .and_then(Value::as_str)
        .unwrap_or("unavailable")
}

/// The packaged driver inventory entry for one Agent's own lane. `None` means
/// the inventory has no readable entry for the Agent, so a fact this owner
/// owns is unknown rather than false.
fn declared_capability_matrix(adapter: RuntimeAdapter) -> Option<&'static Value> {
    CAPABILITY_MATRIX_BY_AGENT.get(adapter.id())
}

/// Read one declared driver-inventory capability flag for an Agent's own lane.
/// Every inventory-owned answer goes through this single reader, so a fact such
/// as `multimodal` has one owner instead of a second copy of the packaged JSON.
pub fn declared_capability_flag(adapter: RuntimeAdapter, flag: &str) -> Option<bool> {
    declared_capability_matrix(adapter)
        .and_then(|matrix| matrix.get(flag))
        .and_then(Value::as_bool)
}

/// Static capability matrix aligned with Evidence.md / drivers inventory.
/// Field names avoid reducer-sensitive fragments (session/path/argv/…).
/// `approvals` means an end-to-end client response bridge, not merely that the
/// native protocol can report and fail closed on an interaction request.
pub fn static_capability_matrix(adapter: RuntimeAdapter) -> Value {
    declared_capability_matrix(adapter)
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "laneFamily": "unavailable",
                "openNew": false,
                "exactResume": false,
                "streaming": false,
                "cancel": false,
                "interruptSteer": false,
                "structuredEvents": false,
                "approvals": false,
                "multimodal": false,
                "usageStatus": false,
                "officialLane": false
            })
        })
}

fn agent_id_param(params: &Value) -> Result<String> {
    runtime_adapters::text_param_public(params, &["agent", "agentId", "target"])
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("agent conversation request requires an agent identifier"))
}

fn adapter_or_err(agent_id: &str) -> Result<RuntimeAdapter> {
    runtime_adapters::install();
    runtime_adapters::adapter_for_agent_public(agent_id)
        .ok_or_else(|| anyhow!("unsupported runtime adapter: {}", agent_id))
}

fn extract_va_selector(params: &Value) -> Option<String> {
    if let Some(explicit) = runtime_adapters::text_param_public(params, &["virtualAgentSelector"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Some(explicit);
    }
    if let Some(binding) = runtime_adapters::text_param_public(params, &["virtualAgentBinding"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Some(format!(
            "{}{binding}",
            licoup_a4aa_bridge::profile_custody::VIRTUAL_BINDING_PREFIX
        ));
    }
    if let Some(profile) = runtime_adapters::text_param_public(params, &["virtualAgentProfile"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Some(format!(
            "{}{profile}",
            licoup_a4aa_bridge::profile_custody::VIRTUAL_PROFILE_PREFIX
        ));
    }
    let agent_id = runtime_adapters::text_param_public(params, &["agent", "agentId", "target"])?;
    licoup_a4aa_bridge::profile_custody::parse_virtual_selector(&agent_id)
        .is_some()
        .then_some(agent_id)
}

fn sync_virtual_agent_balance_windows() -> Vec<crate::domain::provider_quota::DepletedBalanceWindow>
{
    let (depleted, healthy) =
        crate::domain::provider_quota::current_depleted_windows_and_healthy_agents();
    if let Ok(va_root) = licoup_foundation::platform::paths::virtual_agent_home_read_only() {
        let facts: Vec<_> = depleted
            .iter()
            .map(crate::domain::provider_quota::DepletedBalanceWindow::to_bridge_fact)
            .collect();
        let _ = licoup_a4aa_bridge::profile_custody::sync_depleted_balance_windows(
            &va_root,
            licoup_a4aa_bridge::profile_custody::shared_cooldown_book(),
            &facts,
            &healthy,
        );
    }
    depleted
}

/// Open or resume a native conversation binding without sending a prompt.
pub fn open_or_resume(params: &Value) -> Result<Value> {
    if let Some(va_selector) = extract_va_selector(params) {
        use licoup_a4aa_bridge::profile_custody::{
            parse_virtual_selector, resolve_custody_chain, shared_cooldown_book, to_licoup_agent_id,
        };
        let depleted = sync_virtual_agent_balance_windows();
        let selector = parse_virtual_selector(&va_selector)
            .ok_or_else(|| anyhow!("invalid virtual-agent selector: {va_selector}"))?;
        let va_root = licoup_foundation::platform::paths::virtual_agent_home_read_only()?;
        let candidates = resolve_custody_chain(
            &va_root,
            selector,
            None,
            shared_cooldown_book(),
            |_agent_name, _profile| Some(std::path::PathBuf::from("/bin/sh")),
        )
        .map_err(|e| anyhow!(e))?;
        let selected = candidates
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("virtual_agent_no_available_candidates"))?;
        let target_id = to_licoup_agent_id(&selected.agent.profile().agent).to_owned();
        let mut delegated = params.clone();
        if let Some(obj) = delegated.as_object_mut() {
            obj.remove("virtualAgentSelector");
            obj.remove("virtualAgentBinding");
            obj.remove("virtualAgentProfile");
            obj.insert("agent".to_owned(), Value::String(target_id));
            if !depleted.is_empty() {
                obj.remove("sessionId");
                obj.remove("nativeSessionId");
            }
        }
        let mut opened = open_or_resume(&delegated)?;
        if let Some(obj) = opened.as_object_mut() {
            obj.insert(
                "custody".to_owned(),
                serde_json::to_value(&selected.custody)?,
            );
            if !depleted.is_empty() {
                obj.insert(
                    "quotaFailover".to_owned(),
                    json!({
                        "signal": "balance_window_depleted",
                        "depletedWindows": depleted,
                    }),
                );
            }
        }
        return Ok(opened);
    }
    let agent_id = agent_id_param(params)?;
    let adapter = adapter_or_err(&agent_id)?;
    let runtime_connection =
        super::virtual_machine::SshRuntimeConnection::from_params(params, adapter.id())
            .map_err(|error| anyhow!(error.code()))?;
    let native_id = runtime_adapters::text_param_public(params, &["sessionId", "nativeSessionId"])
        .unwrap_or_default();
    let uses_hermes_gateway = runtime_connection
        .as_ref()
        .is_some_and(super::virtual_machine::SshRuntimeConnection::is_hermes_tui_gateway);
    let mut matrix = static_capability_matrix(adapter);
    if uses_hermes_gateway && let Some(matrix) = matrix.as_object_mut() {
        matrix.insert("laneFamily".to_string(), json!("rpc"));
        matrix.insert("cancel".to_string(), json!(false));
        matrix.insert("interruptSteer".to_string(), json!(false));
    }
    let effective_lane_family = if uses_hermes_gateway {
        "rpc"
    } else {
        lane_family(adapter)
    };
    let effective_runtime_protocol = if uses_hermes_gateway {
        super::vendor_runtime::gateways::hermes::TUI_GATEWAY_RUNTIME_PROTOCOL
    } else {
        adapter.runtime_protocol()
    };
    let profile = runtime_adapters::runtime_driver_profile(&agent_id);
    let blocker = profile.as_ref().and_then(|p| p.blocker.clone());
    let driver_mode = profile
        .as_ref()
        .map(|p| p.driver_status.clone())
        .unwrap_or_else(|| "unknown".to_string());

    if effective_lane_family == "unavailable" {
        return Ok(json!({
            "ok": false,
            "agentId": adapter.id(),
            "laneFamily": effective_lane_family,
            "driverId": adapter.driver_id(),
            "runtimeProtocol": effective_runtime_protocol,
            "capabilities": matrix,
            "error": {
                "code": blocker.unwrap_or_else(|| "official_conversation_transport_unavailable".to_string()),
                "stage": "capability/transport",
                "message": "No official public conversation transport is available for this adapter."
            }
        }));
    }

    let mut serve_status = Value::Null;
    let mut gateway_status = Value::Null;
    if adapter == RuntimeAdapter::OpenCode {
        // Init/bootstrap owns auto-start. Open discloses serve state and may
        // refresh attach metadata, but must not fail the binding when the
        // binary is absent — send/execute still fail-closed via ensure_attach.
        serve_status = crate::platform::opencode_serve::status(&json!({}))
            .or_else(|_| crate::platform::opencode_serve::ensure(&json!({})))
            .unwrap_or_else(|_| {
                json!({
                    "ok": false,
                    "status": "unavailable",
                    "running": false,
                    "healthy": false,
                    "errorCode": "opencode_serve_unavailable"
                })
            });
        if serve_status.get("running").and_then(Value::as_bool) != Some(true)
            && let Ok(ensured) = crate::platform::opencode_serve::ensure(&json!({
                "healthTimeoutMs": 8_000
            }))
        {
            serve_status = ensured;
        }
    }
    if adapter == RuntimeAdapter::OpenClaw && runtime_connection.is_none() {
        // Prefer vendor Gateway attach/reuse (18789); never steal that port.
        // Disclose gateway state on open; send still fail-closes via ensure.
        gateway_status = crate::platform::openclaw_gateway::ensure(&json!({
            "healthTimeoutMs": 8_000
        }))
        .unwrap_or_else(|_| {
            json!({
                "ok": false,
                "status": "unavailable",
                "running": false,
                "healthy": false,
                "errorCode": "openclaw_gateway_unavailable",
                "vendorDefaultPort": crate::platform::openclaw_gateway::VENDOR_DEFAULT_PORT
            })
        });
    } else if adapter == RuntimeAdapter::OpenClaw {
        gateway_status = json!({
            "ok": true,
            "status": "deferred",
            "running": false,
            "healthy": false,
            "attachMode": "ssh-stdio",
            "hostClass": "virtual-machine"
        });
    }

    if !native_id.is_empty() {
        let exact_resume = matrix.get("exactResume").and_then(Value::as_bool) == Some(true);
        if !exact_resume {
            let code = blocker.unwrap_or_else(|| "exact_session_resume_unavailable".to_string());
            return Ok(json!({
                "ok": false,
                "agentId": adapter.id(),
                "laneFamily": effective_lane_family,
                "driverId": adapter.driver_id(),
                "runtimeProtocol": effective_runtime_protocol,
                "capabilities": matrix,
                "gateway": gateway_status,
                "error": {
                    "code": code,
                    "stage": "session/resume",
                    "message": "Exact native resume is not available on an official lane for this adapter."
                }
            }));
        }
        // Claude Code resumes a native conversation by launching a fresh
        // --resume process when no process-local live transport owns it; send
        // still fails closed on an unknown or diverged conversation.
    }

    let mut opened = json!({
        "ok": true,
        "agentId": adapter.id(),
        "laneFamily": effective_lane_family,
        "driverId": adapter.driver_id(),
        "runtimeProtocol": effective_runtime_protocol,
        "nativeSessionId": native_id,
        "sessionId": native_id,
        "threadId": native_id,
        "openMode": if native_id.is_empty() { "new" } else { "resume" },
        "driverStatus": driver_mode,
        "capabilities": matrix,
        "serve": serve_status,
        "gateway": gateway_status,
        "events": []
    });
    if let Some(win) = crate::domain::provider_quota::depleted_window_for_agent(adapter.id()) {
        opened["quotaObservation"] = win.transparent_notice_json();
    }
    Ok(opened)
}

/// Cancel an in-flight turn when the canonical driver owns a supervised,
/// process-local active-turn handle. Other adapters fail closed.
pub fn cancel_turn(params: &Value) -> Result<Value> {
    let agent_id = agent_id_param(params)?;
    let adapter = adapter_or_err(&agent_id)?;
    let matrix = static_capability_matrix(adapter);

    if lane_family(adapter) == "unavailable" {
        return Ok(json!({
            "ok": false,
            "agentId": adapter.id(),
            "laneFamily": lane_family(adapter),
            "status": "blocked",
            "error": {
                "code": "official_conversation_transport_unavailable",
                "stage": "turn/cancel",
                "message": "Cancel is unavailable because no official conversation transport exists."
            },
            "capabilities": matrix
        }));
    }

    if matches!(
        adapter,
        RuntimeAdapter::Codex
            | RuntimeAdapter::Hermes
            | RuntimeAdapter::ClaudeCode
            | RuntimeAdapter::Antigravity
            | RuntimeAdapter::OpenCode
            | RuntimeAdapter::KiloCode
            | RuntimeAdapter::OpenClaw
            | RuntimeAdapter::Copilot
            | RuntimeAdapter::KimiCode
    ) {
        let session_id =
            runtime_adapters::text_param_public(params, &["sessionId", "nativeSessionId"])
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    anyhow!("agent cancel requires an exact native session identifier")
                })?;
        let disposition = match adapter {
            RuntimeAdapter::Codex => {
                match super::vendor_runtime::codex::active_control::interrupt(&session_id) {
                    super::vendor_runtime::codex::active_control::ControlDisposition::Accepted => 0,
                    super::vendor_runtime::codex::active_control::ControlDisposition::NoActiveTurn => 1,
                    super::vendor_runtime::codex::active_control::ControlDisposition::SessionUnavailable => 2,
                    super::vendor_runtime::codex::active_control::ControlDisposition::TransportUnavailable => 3,
                }
            }
            RuntimeAdapter::ClaudeCode => {
                match super::vendor_runtime::claude_code::cancel(&session_id) {
                    super::vendor_runtime::claude_code::ControlDisposition::Accepted => 0,
                    super::vendor_runtime::claude_code::ControlDisposition::NoActiveTurn => 1,
                    super::vendor_runtime::claude_code::ControlDisposition::SessionUnavailable => 2,
                    super::vendor_runtime::claude_code::ControlDisposition::TransportUnavailable => {
                        3
                    }
                }
            }
            RuntimeAdapter::Antigravity => {
                match super::vendor_runtime::antigravity::cancel(&session_id) {
                    super::vendor_runtime::antigravity::ControlDisposition::Accepted => 0,
                    super::vendor_runtime::antigravity::ControlDisposition::NoActiveTurn => 1,
                    super::vendor_runtime::antigravity::ControlDisposition::NotPersisted
                    | super::vendor_runtime::antigravity::ControlDisposition::SessionUnavailable => {
                        2
                    }
                    super::vendor_runtime::antigravity::ControlDisposition::TransportUnavailable => {
                        3
                    }
                }
            }
            RuntimeAdapter::Hermes => {
                match super::vendor_runtime::gateways::hermes::cancel(&session_id) {
                    super::acp_session_transport::ControlDisposition::Accepted => 0,
                    super::acp_session_transport::ControlDisposition::NoActiveTurn => 1,
                    super::acp_session_transport::ControlDisposition::SessionUnavailable => 2,
                    super::acp_session_transport::ControlDisposition::TransportUnavailable => 3,
                }
            }
            RuntimeAdapter::OpenCode => {
                match super::vendor_runtime::serve_openagent::opencode::cancel(&session_id) {
                    super::local_service::turn_control::ControlDisposition::Accepted => 0,
                    super::local_service::turn_control::ControlDisposition::NoActiveTurn => 1,
                    super::local_service::turn_control::ControlDisposition::SessionUnavailable => 2,
                    super::local_service::turn_control::ControlDisposition::TransportUnavailable => {
                        3
                    }
                }
            }
            RuntimeAdapter::KiloCode => match super::kilo_code_host::cancel(&session_id) {
                super::local_service::turn_control::ControlDisposition::Accepted => 0,
                super::local_service::turn_control::ControlDisposition::NoActiveTurn => 1,
                super::local_service::turn_control::ControlDisposition::SessionUnavailable => 2,
                super::local_service::turn_control::ControlDisposition::TransportUnavailable => 3,
            },
            RuntimeAdapter::OpenClaw => {
                match super::vendor_runtime::gateways::openclaw::cancel(&session_id) {
                    super::acp_driver_runtime::ControlDisposition::Accepted => 0,
                    super::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                    super::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                    super::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
                }
            }
            RuntimeAdapter::Copilot => {
                match super::vendor_runtime::acp_standard::copilot::cancel(&session_id) {
                    super::acp_driver_runtime::ControlDisposition::Accepted => 0,
                    super::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                    super::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                    super::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
                }
            }
            RuntimeAdapter::KimiCode => {
                match super::vendor_runtime::acp_standard::kimi_code::cancel(&session_id) {
                    super::acp_driver_runtime::ControlDisposition::Accepted => 0,
                    super::acp_driver_runtime::ControlDisposition::NoActiveTurn => 1,
                    super::acp_driver_runtime::ControlDisposition::SessionUnavailable => 2,
                    super::acp_driver_runtime::ControlDisposition::TransportUnavailable => 3,
                }
            }
            _ => 3,
        };
        let prefix = match adapter {
            RuntimeAdapter::Codex => "codex",
            RuntimeAdapter::ClaudeCode => "claude_code",
            RuntimeAdapter::Antigravity => "antigravity",
            RuntimeAdapter::Hermes => "hermes",
            RuntimeAdapter::OpenCode => "opencode",
            RuntimeAdapter::KiloCode => "kilo_code",
            RuntimeAdapter::OpenClaw => "openclaw",
            RuntimeAdapter::Copilot => "copilot",
            RuntimeAdapter::KimiCode => "kimi_code",
            _ => "agent",
        };
        let label = match adapter {
            RuntimeAdapter::Codex => "Codex App Server",
            RuntimeAdapter::ClaudeCode => "Claude Code",
            RuntimeAdapter::Antigravity => "Antigravity CLI",
            RuntimeAdapter::Hermes => "Hermes ACP",
            RuntimeAdapter::OpenCode => "OpenCode Local Service",
            RuntimeAdapter::KiloCode => "Kilo Local Service",
            RuntimeAdapter::OpenClaw => "OpenClaw ACP",
            RuntimeAdapter::Copilot => "GitHub Copilot ACP",
            RuntimeAdapter::KimiCode => "Kimi Code ACP",
            _ => "Agent",
        };
        let (ok, status, code, stage, message) = match disposition {
            0 => (
                true,
                "cancel_requested",
                Value::Null,
                "turn/cancel",
                "The official lane accepted cancellation for the active native turn.",
            ),
            1 => (
                false,
                "not_active",
                json!(format!("{prefix}_turn_not_active")),
                "turn/cancel",
                "The selected native session has no active turn.",
            ),
            2 => (
                false,
                "not_found",
                json!(format!("{prefix}_session_unavailable")),
                "turn/cancel",
                "The selected native session is not bound to this client process.",
            ),
            _ if adapter == RuntimeAdapter::OpenCode => (
                false,
                "unavailable",
                json!("opencode_serve_control_failed"),
                "turn/control",
                "The OpenCode control endpoint failed while controlling the turn.",
            ),
            _ => (
                false,
                "unavailable",
                json!(format!("{prefix}_cancel_transport_unavailable")),
                "turn/cancel",
                "The supervised native cancel channel is unavailable.",
            ),
        };
        return Ok(json!({
            "ok": ok,
            "agentId": adapter.id(),
            "laneFamily": lane_family(adapter),
            "status": status,
            "transport": label,
            "error": if ok { Value::Null } else { json!({
                "code": code,
                "stage": stage,
                "message": message
            }) },
            "capabilities": matrix
        }));
    }

    Ok(json!({
        "ok": false,
        "agentId": adapter.id(),
        "laneFamily": lane_family(adapter),
        "status": "unsupported",
        "error": {
            "code": "dispatch_cancel_unsupported",
            "stage": "turn/cancel",
            "message": "This official lane does not expose a supervised product cancel channel."
        },
        "capabilities": matrix
    }))
}

/// Reclaim adapter-owned conversation resources without deleting arbitrary
/// user history. Cleanup stops only the supervised transport bound to the
/// exact native session in this client process.
pub fn cleanup_conversation(params: &Value) -> Result<Value> {
    let agent_id = agent_id_param(params)?;
    let adapter = adapter_or_err(&agent_id)?;
    let matrix = static_capability_matrix(adapter);
    if !matches!(
        adapter,
        RuntimeAdapter::Hermes
            | RuntimeAdapter::ClaudeCode
            | RuntimeAdapter::Antigravity
            | RuntimeAdapter::DeepSeekHarness
    ) {
        return Ok(json!({
            "ok": false,
            "agentId": adapter.id(),
            "laneFamily": lane_family(adapter),
            "status": "unsupported",
            "error": {
                "code": "dispatch_cleanup_unsupported",
                "stage": "session/cleanup",
                "message": "This lane has no process-local supervised cleanup channel."
            },
            "capabilities": matrix
        }));
    }
    let session_id = runtime_adapters::text_param_public(params, &["sessionId", "nativeSessionId"])
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("cleanup requires an exact native session identifier"))?;
    let disposition = match adapter {
        RuntimeAdapter::ClaudeCode => {
            match super::vendor_runtime::claude_code::cleanup_session(&session_id) {
                super::vendor_runtime::claude_code::ControlDisposition::Accepted => 0,
                super::vendor_runtime::claude_code::ControlDisposition::SessionUnavailable => 1,
                _ => 2,
            }
        }
        RuntimeAdapter::Antigravity => {
            match super::vendor_runtime::antigravity::cleanup_session(&session_id) {
                super::vendor_runtime::antigravity::ControlDisposition::Accepted => 0,
                super::vendor_runtime::antigravity::ControlDisposition::NotPersisted => 3,
                super::vendor_runtime::antigravity::ControlDisposition::SessionUnavailable => 1,
                _ => 2,
            }
        }
        RuntimeAdapter::DeepSeekHarness => {
            match super::vendor_runtime::deepseek_harness::cleanup_session(&session_id) {
                super::vendor_runtime::deepseek_harness::CleanupDisposition::Accepted => 0,
                super::vendor_runtime::deepseek_harness::CleanupDisposition::SessionUnavailable => {
                    1
                }
                super::vendor_runtime::deepseek_harness::CleanupDisposition::Unavailable => 2,
            }
        }
        _ => match super::vendor_runtime::gateways::hermes::cleanup_session(&session_id) {
            super::acp_session_transport::ControlDisposition::Accepted => 0,
            super::acp_session_transport::ControlDisposition::SessionUnavailable => 1,
            _ => 2,
        },
    };
    let prefix = match adapter {
        RuntimeAdapter::ClaudeCode => "claude_code",
        RuntimeAdapter::Antigravity => "antigravity",
        RuntimeAdapter::DeepSeekHarness => "deepseek_harness",
        _ => "hermes",
    };
    let (ok, status, code) = match disposition {
        0 => (true, "cleaned", Value::Null),
        1 => (
            false,
            "not_found",
            json!(format!("{prefix}_session_unavailable")),
        ),
        3 => (true, "not_persisted", Value::Null),
        _ => (
            false,
            "unavailable",
            json!(format!("{prefix}_cleanup_transport_unavailable")),
        ),
    };
    if adapter == RuntimeAdapter::ClaudeCode && disposition == 2 {
        return Err(anyhow!("process_local_shutdown_failed"));
    }
    Ok(json!({
        "ok": ok,
        "agentId": adapter.id(),
        "laneFamily": lane_family(adapter),
        "status": status,
        "error": if ok { Value::Null } else { json!({
            "code": code,
            "stage": "session/cleanup",
            "message": "The selected supervised transport could not be cleaned."
        }) },
        "capabilities": matrix
    }))
}

/// Return a backward page from the complete transcript owned by the exact live
/// process-local Claude transport. No filesystem history discovery is performed.
pub fn process_local_history(params: &Value) -> Result<Value> {
    let agent_id = agent_id_param(params)?;
    let adapter = adapter_or_err(&agent_id)?;
    if adapter != RuntimeAdapter::ClaudeCode {
        return Ok(json!({
            "ok": false,
            "error": {
                "code": "process_local_history_unsupported",
                "stage": "session/history",
                "message": "This adapter has no process-local transcript projection."
            }
        }));
    }
    let session_id = runtime_adapters::text_param_public(params, &["sessionId", "nativeSessionId"])
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("history requires an exact native session identifier"))?;
    let before = params
        .get("before")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| anyhow!("history before cursor must be an unsigned integer"))
        })
        .transpose()?;
    let limit = params
        .get("limit")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .filter(|value| (1..=100).contains(value))
                .ok_or_else(|| anyhow!("history page limit must be between 1 and 100"))
        })
        .transpose()?
        .unwrap_or(50);
    let Some(mut history) = super::vendor_runtime::claude_code::history(&session_id, before, limit)
    else {
        return Ok(json!({
            "ok": false,
            "error": {
                "code": "claude_code_session_unavailable",
                "stage": "session/history",
                "message": "The exact process-local transcript is unavailable."
            }
        }));
    };
    if let Some(object) = history.as_object_mut() {
        object.insert("ok".to_string(), json!(true));
    }
    Ok(history)
}

/// Steer is intentionally a distinct lane operation. No packaged driver may
/// alias cancel or a second send into steer; adapters must expose a native,
/// exactly-once in-flight control channel before their inventory capability is
/// promoted.
#[cfg(test)]
fn native_steer_supported(agent_id: &str) -> bool {
    adapter_or_err(agent_id)
        .ok()
        .and_then(|adapter| {
            static_capability_matrix(adapter)
                .get("interruptSteer")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

pub fn steer_turn(params: &Value) -> Result<Value> {
    let agent_id = agent_id_param(params)?;
    let adapter = adapter_or_err(&agent_id)?;
    let matrix = static_capability_matrix(adapter);
    let supported = matrix
        .get("interruptSteer")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !supported {
        return Ok(json!({
            "ok": false,
            "agentId": adapter.id(),
            "laneFamily": lane_family(adapter),
            "status": "unsupported",
            "error": {
                "code": "dispatch_steer_unsupported",
                "stage": "turn/steer",
                "message": "This official lane does not expose a native in-flight steer channel."
            },
            "capabilities": matrix
        }));
    }
    let session_id = runtime_adapters::text_param_public(params, &["sessionId", "nativeSessionId"])
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("steer requires an exact native session identifier"))?;
    let text = runtime_adapters::text_param_public(params, &["text", "message", "prompt"])
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow!("steer requires non-empty guidance"))?;
    let disposition = match adapter {
        RuntimeAdapter::ClaudeCode => {
            match super::vendor_runtime::claude_code::steer(&session_id, &text) {
                super::vendor_runtime::claude_code::ControlDisposition::Accepted => "accepted",
                super::vendor_runtime::claude_code::ControlDisposition::NoActiveTurn => {
                    "no_active_turn"
                }
                super::vendor_runtime::claude_code::ControlDisposition::SessionUnavailable => {
                    "session_unavailable"
                }
                super::vendor_runtime::claude_code::ControlDisposition::TransportUnavailable => {
                    "unavailable"
                }
            }
        }
        RuntimeAdapter::Codex => {
            let turn_id = runtime_adapters::text_param_public(params, &["turnId"])
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow!("Codex steer requires the active native turn identifier"))?;
            match super::vendor_runtime::codex::active_control::steer(&session_id, &turn_id, &text)
            {
                super::vendor_runtime::codex::active_control::ControlDisposition::Accepted => {
                    "accepted"
                }
                super::vendor_runtime::codex::active_control::ControlDisposition::NoActiveTurn => {
                    "no_active_turn"
                }
                super::vendor_runtime::codex::active_control::ControlDisposition::SessionUnavailable => {
                    "session_unavailable"
                }
                super::vendor_runtime::codex::active_control::ControlDisposition::TransportUnavailable => {
                    "unavailable"
                }
            }
        }
        RuntimeAdapter::Pi => {
            let turn_id = runtime_adapters::text_param_public(params, &["turnId"])
                .filter(|value| !value.is_empty())
                .ok_or_else(|| anyhow!("Pi steer requires the active native turn identifier"))?;
            match super::vendor_runtime::pi::steer(&session_id, &turn_id, &text) {
                super::vendor_runtime::pi::ControlDisposition::Accepted => "accepted",
                super::vendor_runtime::pi::ControlDisposition::NoActiveTurn => "no_active_turn",
                super::vendor_runtime::pi::ControlDisposition::SessionUnavailable => {
                    "session_unavailable"
                }
                super::vendor_runtime::pi::ControlDisposition::TransportUnavailable => {
                    "unavailable"
                }
            }
        }
        _ => "unavailable",
    };
    let accepted = disposition == "accepted";
    Ok(json!({
        "ok": accepted,
        "agentId": adapter.id(),
        "laneFamily": lane_family(adapter),
        "status": disposition,
        "deliveryMode": if accepted { "native_steer" } else { "unavailable" },
        "error": if accepted { Value::Null } else { json!({
            "code": "dispatch_steer_transport_unavailable",
            "stage": "turn/steer",
            "message": "The native in-flight steer channel was not available for this turn."
        }) },
        "capabilities": matrix
    }))
}

/// Emit the per-agent capability matrix (inventory + static family matrix).
pub fn lane_capabilities(params: &Value) -> Result<Value> {
    let agent_id = agent_id_param(params)?;
    let adapter = adapter_or_err(&agent_id)?;
    let matrix = runtime_adapters::inventory_capability_matrix(&agent_id)
        .unwrap_or_else(|| static_capability_matrix(adapter));
    let profile = runtime_adapters::runtime_driver_profile(&agent_id);
    let blocker_codes: Vec<String> = profile
        .as_ref()
        .and_then(|p| p.blocker.clone())
        .into_iter()
        .collect();

    let mut payload = json!({
        "ok": true,
        "agentId": adapter.id(),
        "laneFamily": lane_family(adapter),
        "driverId": adapter.driver_id(),
        "runtimeProtocol": adapter.runtime_protocol(),
        "driverStatus": profile.as_ref().map(|p| p.driver_status.clone()).unwrap_or_default(),
        "blockerCodes": blocker_codes,
        "capabilities": matrix
    });
    // Evidence states are a debug diagnostic surface, not lane capability.
    if licoup_foundation::platform::debug::debug_enabled() {
        payload["readiness"] = json!(
            profile
                .as_ref()
                .map(|p| p.readiness.clone())
                .unwrap_or_else(|| "unverified".to_string())
        );
        payload["summaryCodes"] = json!(
            profile
                .as_ref()
                .map(|p| p.summary_codes.clone())
                .unwrap_or_default()
        );
    }
    Ok(payload)
}

/// Verified agent discovery for channel admission. Discovery is not admission:
/// callers still apply their own readiness and executable gate.
pub fn lane_target_scan() -> Result<Value> {
    crate::target_port::target_scan(&serde_json::json!({}))
}

/// Bounded conversation listing for one agent, as the lane sees it.
pub fn lane_conversation_list(params: &Value) -> Result<Value> {
    crate::domain::conversations::conversation_list(params)
}

/// Dispatch a conversation lane RPC/CLI operation by name.
pub fn dispatch_lane_operation(
    operation: &str,
    params: &Value,
) -> std::result::Result<Value, RuntimeAdapterError> {
    match operation {
        "open" | "openOrResume" | "resume" => {
            open_or_resume(params).map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)
        }
        "send" => send_and_settle(params),
        "steer" => steer_turn(params).map_err(|_| RuntimeAdapterError::ConversationDispatchFailed),
        "cancel" => {
            cancel_turn(params).map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)
        }
        "cleanup" => cleanup_conversation(params)
            .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed),
        "history" => process_local_history(params)
            .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed),
        "capabilities" | "caps" => {
            lane_capabilities(params).map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)
        }
        "stream" => Ok(json!({
            "ok": true,
            "agentId": agent_id_param(params).unwrap_or_default(),
            "events": [],
            "streamTransport": "stdio_ndjson_on_send",
            "status": "bound_on_send",
            "hint": "Pass streamEvents=true (or --stream-events true) on agent conversation send to receive progressive agent.message.chunk NDJSON lines before the final result."
        })),
        _ => Err(RuntimeAdapterError::ConversationDispatchFailed),
    }
}

/// L5 is the sole terminal decision point. Missing or zero `timeoutMs` uses
/// the writable policy, whose default is unbounded (0); a resolved zero is
/// forwarded as `timeoutUnbounded` so no lower layer reintroduces a deadline.
/// Finite deadlines come only from an explicit caller value or a configured
/// policy entry.
fn send_and_settle(params: &Value) -> std::result::Result<Value, RuntimeAdapterError> {
    let is_virtual_agent = extract_va_selector(params).is_some();
    let depleted_windows = if is_virtual_agent {
        sync_virtual_agent_balance_windows()
    } else {
        Vec::new()
    };
    let resolved_timeout = crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout(params)
        .map_err(|_| RuntimeAdapterError::InvalidRuntimeSetting { field: "timeoutMs" })?;
    let explicit_deadline = resolved_timeout > 0;
    let effective_params = params_with_resolved_timeout(params, resolved_timeout);
    let mut arbiter = TurnSettlementArbiter::new();
    if arbiter.begin_dispatch().is_err() {
        return Err(RuntimeAdapterError::ConversationDispatchFailed);
    }
    let mut projected_deltas = arbiter.drain_deltas();
    emit_settlement_deltas(&projected_deltas, "", "");

    match runtime_adapters::send_message(
        &crate::target_port::agent_target_port(),
        &effective_params,
    ) {
        Ok(mut response) => {
            let signal = settlement_signal(&response, explicit_deadline);
            let outcome = arbiter
                .settle(signal)
                .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)?;
            let deltas = arbiter.drain_deltas();
            let session_id = response
                .get("nativeSessionId")
                .or_else(|| response.get("sessionId"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let turn_id = response
                .get("turnId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            emit_settlement_deltas(&deltas, session_id, turn_id);
            emit_user_message_projection(params, &arbiter, session_id, turn_id);
            projected_deltas.extend(deltas);
            project_settlement(&mut response, outcome, &arbiter, &projected_deltas);
            if is_virtual_agent {
                if !depleted_windows.is_empty()
                    && let Some(obj) = response.as_object_mut()
                {
                    obj.insert(
                        "quotaFailover".to_owned(),
                        json!({
                            "signal": "balance_window_depleted",
                            "depletedWindows": depleted_windows,
                        }),
                    );
                }
            } else if let Ok(requested_agent) = agent_id_param(params)
                && let Some(win) =
                    crate::domain::provider_quota::depleted_window_for_agent(&requested_agent)
                && let Some(obj) = response.as_object_mut()
            {
                // Mode 1 (Interactive 1:1 chat & user-explicit model selection):
                // surface `balance_window_depleted` transparently without ever
                // swapping or mutating the user's chosen model/agent.
                obj.insert("quotaObservation".to_owned(), win.transparent_notice_json());
            }
            Ok(response)
        }
        Err(error) => {
            let outcome = arbiter
                .settle(SettlementSignal::Error)
                .map_err(|_| RuntimeAdapterError::ConversationDispatchFailed)?;
            debug_assert!(matches!(outcome, SettlementOutcome::Failed(_)));
            emit_settlement_deltas(&arbiter.drain_deltas(), "", "");
            Err(error)
        }
    }
}

fn params_with_resolved_timeout(params: &Value, timeout_ms: u64) -> Value {
    let mut effective = params.clone();
    if let Some(object) = effective.as_object_mut() {
        object.insert("timeoutMs".to_owned(), Value::from(timeout_ms));
        if timeout_ms == 0 {
            object.insert("timeoutUnbounded".to_owned(), Value::from(true));
        }
    }
    effective
}

#[cfg(test)]
#[path = "conversation_lane_tests.rs"]
mod tests;

#[path = "conversation_lane_projection.rs"]
mod projection;
use projection::{
    emit_settlement_deltas, emit_user_message_projection, project_settlement, settlement_signal,
};
