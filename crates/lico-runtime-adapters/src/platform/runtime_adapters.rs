//! This host's composition of the adapter registry and adapter execution.
//!
//! `lico-agent-drivers` owns the host side of Agent execution — the adapter
//! registry, the declarations as data, the dispatch admission, the execution
//! normalization, the Subagent MCP mesh and the work-context seam — and
//! declares the ports it reads every Agent and its own lanes through. This
//! module is the composition above it: it answers those ports with the
//! implementations this host has today, and it keeps every former
//! `platform::runtime_adapters` path reachable through the re-exports below.
//!
//! What it answers, and where each answer travels next:
//!
//! * the thirteen per-Agent driver halves — probe, execution and normalization
//!   — in [`drivers`], which move to `licoup-agent-<agent>` when those crates
//!   exist, exactly as `platform::work_context_ports`' two halves do;
//! * this host's own conversation lane, its generic CLI fallback lane, its
//!   Subagent caller manager and its cleanup entry point, in
//!   [`crate::host_lane`], none of which is any Agent's protocol;
//! * the approval authority an ACP park is raised and fanned out against, in
//!   [`evaluate_approval_request`] and [`evaluate_approval_fanout`], which is
//!   this host's local approval authority rather than anything the moved
//!   transport may name for itself;
//! * the endpoint layer's client-error projection, in [`client_error`], which
//!   travels with the endpoint crate when `ffi/` extracts.
//!
//! Nothing here restores a vendor branch to the moved crate: it names no Agent,
//! and every per-Agent fact is reached through the port.

pub mod client_error;
pub(crate) mod dialects;
pub mod drivers;

// The host's own suites for the adapter registry and adapter execution. They
// exercise the *composed* host — the thirteen per-Agent arms this file
// answers the moved crate's port with — so they live with the composition
// while the arms do, and they return to `lico-agent-drivers` when the arms
// move to the `licoup-agent-<agent>` crates at NODEs 038-040.
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::OnceLock;

use lico_agent_drivers::acp_session_transport::governance::ApprovalKey;
use lico_agent_targets::port::AgentTargetPort;
use serde_json::Value;

// Every former path of the host's adapter registry and adapter execution stays
// reachable here, at the visibility this host exposed before the tree moved.
pub use lico_agent_drivers::runtime_adapters::probe::probe_runtime_driver as probe_through_port;
#[cfg(any(test, feature = "test-support"))]
pub use lico_agent_drivers::runtime_adapters::protocol_selector;
pub use lico_agent_drivers::runtime_adapters::send_message as dispatch_send_message;
pub use lico_agent_drivers::runtime_adapters::subagent_mesh::apply_subagent_caller_context;
pub use lico_agent_drivers::runtime_adapters::{
    GeneratedInstructionDelivery, MAX_IMAGE_ATTACHMENT_BYTES_PER_FILE,
    MAX_IMAGE_ATTACHMENT_BYTES_TOTAL, MAX_IMAGE_ATTACHMENTS, PACKAGED_RUNTIME_ADAPTER_IDS,
    RUNTIME_SCHEMA_VERSION, RuntimeAdapter, RuntimeAdapterError, RuntimeLane, adapter,
    adapter_for_agent_public, adapter_management_catalog, artifact,
    attachment_media_type_supported, compose_generated_instruction_delivery, dispatch, error,
    has_runtime_lane, inventory_capability_matrix, live_status, model,
    native_capabilities_for_agent, normalization, operational, params, port, probe,
    production_subagent_registry, registry, reload_conversation_readiness_document,
    reload_conversation_readiness_from_path, root_cause, runtime_lane_for_agent, subagent_mesh,
    text_param_public,
};

/// One Agent's driver profile, read in the composed host.
///
/// The registry validates the packaged inventory against the composed driver
/// registrations, so this read installs the composition first, exactly like
/// `send_message` and `probe_runtime_driver`: without it a scan that is the
/// process's first adapter contact parses the registry against an empty
/// composition and every Agent reports its conversation driver as unsupported.
pub fn runtime_driver_profile(
    target: &str,
) -> Option<lico_agent_drivers::runtime_adapters::model::RuntimeDriverProfile> {
    install();
    lico_agent_drivers::runtime_adapters::runtime_driver_profile(target)
}

/// Whether one parked ACP interaction may be raised, answered by this host's
/// own approval authority.
///
/// The transport reads the authority through
/// `lico_agent_drivers::acp_session_transport::approval_port`. Approval is
/// local: the parked interaction is answered by this client through the
/// live-turn-scoped `steer` reply, so the authority admits a park that names
/// its operation and its callback token and refuses one that does not. A
/// refusal is the authority's own reason, and the transport turns it into a
/// failed registration — never into an assumed approval.
fn evaluate_approval_request(params: &Value) -> Result<Value, String> {
    for field in [
        "pendingOperationId",
        "adapterCallbackTokenRef",
        "responseNonce",
    ] {
        let present = params
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        if !present {
            return Err(format!("approval_request_{field}_missing"));
        }
    }
    Ok(serde_json::json!({
        "ok": true,
        "pendingOperationId": params["pendingOperationId"],
        "registered": true,
    }))
}

/// Which other endpoints one parked ACP operation fans out to. Approval
/// fan-out to paired devices is not offered, so the set is always empty.
fn evaluate_approval_fanout(params: &Value) -> Result<Value, String> {
    Ok(serde_json::json!({
        "ok": true,
        "pendingOperationId": params.get("pendingOperationId").cloned().unwrap_or(Value::Null),
        "targets": [],
    }))
}

// Desktop reconnects replay live cards, never a stored run result. The native
// interaction registry remains the only authority that can consume a token.
static LIVE_CARDS: std::sync::Mutex<Vec<(ApprovalKey, Value)>> = std::sync::Mutex::new(Vec::new());

pub fn publish_prism_approval(key: &ApprovalKey, payload: Value) -> bool {
    let Ok(mut cards) = LIVE_CARDS.lock() else {
        return false;
    };
    if cards.iter().any(|(other, _)| other == key) {
        return false;
    }
    cards.push((
        key.clone(),
        serde_json::json!({
            "event":"agent.approval.needed", "sessionId":key.session_id,
            "turnId":key.turn_id, "payload":payload,
        }),
    ));
    drop(cards);
    crate::platform::emit_turn_event(
        "agent.approval.needed",
        &key.session_id,
        &key.turn_id,
        payload,
    );
    true
}

pub fn remove_prism_approval(key: &ApprovalKey, expected_token: Option<&str>) {
    let event = LIVE_CARDS.lock().ok().and_then(|mut cards| {
        let index = cards.iter().position(|(other, event)| {
            other == key
                && expected_token
                    .is_none_or(|token| event["payload"]["adapterCallbackTokenRef"] == token)
        })?;
        Some(cards.swap_remove(index).1)
    });
    if let Some(event) = event
        && let Some(token) = event["payload"]["adapterCallbackTokenRef"].as_str()
    {
        crate::platform::native_agent_interaction::abandon(token);
    }
}

/// Private Desktop transport only, after authenticating the live run scope.
pub fn pending_prism_approvals(room: &str, seat: &str, run: &str) -> Vec<Value> {
    let Ok(cards) = LIVE_CARDS.lock() else {
        return Vec::new();
    };
    cards
        .iter()
        .filter(|(key, event)| {
            key.run_id == run
                && event["payload"]["conversationId"] == room
                && event["payload"]["membershipId"] == seat
        })
        .map(|(_, event)| event.clone())
        .collect()
}

/// The same requests for the designated Assistant: what is asked and how risky
/// the host finds it, without the callback and native identities that would
/// answer one past the rules of `conversation.room.run.approve`.
pub fn reviewable_prism_approvals(room: &str, seat: &str, run: &str) -> Vec<Value> {
    pending_prism_approvals(room, seat, run)
        .into_iter()
        .map(|event| {
            let payload = &event["payload"];
            let shown: serde_json::Map<String, Value> = [
                "approvalId",
                "agentId",
                "conversationId",
                "membershipId",
                "seatId",
                "runId",
                "displaySummary",
                "requestedTools",
                "risk",
            ]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), payload.get(key)?.clone())))
            .collect();
            serde_json::json!({"event": event["event"], "payload": shown})
        })
        .collect()
}

/// Install this host's composition into the moved crate, once.
///
/// The moved crate reads every Agent, its own lane, its parser set, its
/// fallback lane and the approval authority its parked interactions are
/// evaluated against through the port, so the installation happens at this
/// host's own entry points rather than at each caller. It is idempotent: the
/// first installation wins, so a running turn cannot have the answers under it
/// replaced.
pub fn install() {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        // The ACP frame dialects the transport engines read Agents through.
        // They are installed here rather than declared in the moved crate,
        // because naming which Agent speaks which dialect is this composition's
        // job and the moved crate names no Agent.
        lico_agent_drivers::acp_driver_runtime::parser_port::install(
            drivers::acp_dialects().to_vec(),
        );
        // The approval authority one ACP park is raised and fanned out
        // against. It is installed rather than named by the moved crate, so the
        // transport keeps no Secure Mesh edge and an uncomposed host refuses
        // every park instead of silently approving one.
        lico_agent_drivers::acp_session_transport::approval_port::install(
            lico_agent_drivers::ApprovalPort {
                evaluate_request: evaluate_approval_request,
                evaluate_fanout: evaluate_approval_fanout,
            },
        );
        port::install(port::HostComposition {
            target_port: crate::ports::agent_target_port,
            parser_set: crate::platform::native_agent_parser::parser_set,
            drivers: drivers::registrations(),
            conversation_host: crate::ports::conversation_host()
                .expect("lico-runtime-adapters conversation_host port must be installed"),
            generic_cli: crate::ports::generic_cli()
                .expect("lico-runtime-adapters generic_cli port must be installed"),
            collaboration_mcp: crate::ports::collaboration_mcp()
                .expect("lico-runtime-adapters collaboration_mcp port must be installed"),
            caller_config: crate::ports::caller_config()
                .expect("lico-runtime-adapters caller_config port must be installed"),
            dispatch_timeout: crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout,
            declared_capability_flag: crate::ports::declared_capability_flag,
            cleanup_conversation: crate::ports::cleanup_conversation,
        })
    });
}

/// Dispatch one Agent turn, exactly as this host dispatched it before the tree
/// moved.
pub fn send_message(port: &AgentTargetPort, params: &Value) -> Result<Value, RuntimeAdapterError> {
    install();
    if params["prismGoverned"] == true {
        let agent = ["agent", "agentId", "target"]
            .iter()
            .find_map(|field| params[*field].as_str())
            .ok_or(RuntimeAdapterError::AgentIdentifierMissing)?;
        let matrix = inventory_capability_matrix(agent.trim())
            .ok_or(RuntimeAdapterError::ConversationDispatchFailed)?;
        return dispatch_send_message(port, &governed_params(params, &matrix)?);
    }
    dispatch_send_message(port, params)
}

fn governed_params(params: &Value, matrix: &Value) -> Result<Value, RuntimeAdapterError> {
    let invalid = || RuntimeAdapterError::InvalidRuntimeSetting {
        field: "permissionMode",
    };
    let modes = matrix["permissionModes"].as_array().ok_or_else(invalid)?;
    let mut safe = params.clone();
    let object = safe.as_object_mut().ok_or_else(invalid)?;
    for key in [
        "allowAll",
        "allow_all",
        "approvalScope",
        "approvalPolicy",
        "approval_policy",
        "allowedTools",
        "allowed-tools",
        "permissionMode",
        "permission_mode",
        "runtimeMode",
        "agentMode",
        "conversationMode",
        "runtimeAgent",
        "customAgent",
    ] {
        object.remove(key);
    }
    // Omission can itself select a blanket grant. Use only interactive
    // settings in the admitted driver's published inventory.
    if let Some(mode) = ["plan", "normal", "default", "ask"]
        .into_iter()
        .find(|mode| {
            (*mode != "plan" || params["permissionMode"] == "plan")
                && modes.iter().any(|value| value.as_str() == Some(*mode))
        })
    {
        safe["permissionMode"] = Value::from(mode);
    } else if modes.iter().any(|mode| mode == "read-only") {
        let sandbox = params.get("sandbox").or_else(|| params.get("sandboxMode"));
        if sandbox
            .is_some_and(|value| !matches!(value.as_str(), Some("read-only" | "workspace-write")))
        {
            return Err(invalid());
        }
        safe["approvalPolicy"] = Value::from("on-request");
    } else if !modes.is_empty() {
        return Err(invalid());
    }
    Ok(safe)
}

#[cfg(test)]
#[test]
fn governed_launch_suppresses_blanket_grants_without_weakening_read_only() {
    use serde_json::json;
    let params = json!({"allowAll":true, "approvalScope":"turn","approvalPolicy":"never",
        "allowedTools":["shell"],"permissionMode":"bypassPermissions", "sandbox":"read-only",
        "prismGoverned":true, "prismRunId":"run"});
    let safe = governed_params(
        &params,
        &json!({"permissionModes":["default","bypassPermissions"]}),
    )
    .unwrap();
    assert_eq!(safe["permissionMode"], "default");
    for key in [
        "allowAll",
        "approvalScope",
        "approvalPolicy",
        "allowedTools",
    ] {
        assert!(safe.get(key).is_none());
    }
    let matrix = json!({"permissionModes":["read-only","workspace-write","danger-full-access"]});
    let read_only = governed_params(&params, &matrix).unwrap();
    assert_eq!(read_only["sandbox"], "read-only");
    assert_eq!(read_only["approvalPolicy"], "on-request");
    assert!(governed_params(&json!({"sandbox":"danger-full-access"}), &matrix).is_err());
    assert!(governed_params(&params, &json!({"permissionModes":["bypassPermissions"]})).is_err());
}

/// Probe one Agent's executable, exactly as this host probed it before the tree
/// moved.
pub fn probe_runtime_driver(target: &str, executable: &Path, cwd: &Path) -> Value {
    install();
    probe_through_port(target, executable, cwd)
}

/// The parser registration one Agent reports, for the composition's own use.
pub(crate) fn registrations_parser(
    agent_id: &str,
) -> lico_agent_adapter_sdk::port::ParserRegistration {
    install();
    drivers::parser_for_agent(agent_id)
}

/// This host's conversation-lane control entry point, as the Subagent mesh
/// reaches it.
pub fn cleanup_conversation(params: &Value) -> Result<Value, String> {
    install();
    crate::ports::cleanup_conversation(params)
}
