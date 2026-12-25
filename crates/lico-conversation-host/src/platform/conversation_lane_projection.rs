use super::*;

pub(super) fn settlement_signal(response: &Value, explicit_deadline: bool) -> SettlementSignal {
    let turn_status = response
        .get("turnStatus")
        .or_else(|| {
            response
                .get("error")
                .and_then(|error| error.get("turnStatus"))
        })
        .and_then(Value::as_str)
        .unwrap_or_default();
    if turn_status == "cancelled" {
        return SettlementSignal::CancelConfirmed;
    }
    let error_code = response
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if explicit_deadline
        && (turn_status == "timeout"
            || error_code == "deadline_exceeded"
            || error_code.ends_with("_timeout"))
    {
        return SettlementSignal::ExplicitDeadline;
    }
    if response.get("ok").and_then(Value::as_bool) == Some(false)
        || response.get("error").is_some_and(|error| !error.is_null())
    {
        return SettlementSignal::Error;
    }
    let protocol_finished = response
        .get("events")
        .and_then(Value::as_array)
        .is_some_and(|events| {
            events.iter().any(|event| {
                event.get("kind").and_then(Value::as_str) == Some("lifecycle")
                    && event.get("stage").and_then(Value::as_str) == Some("completed")
            })
        })
        || matches!(turn_status, "completed" | "end_turn" | "end-turn");
    if protocol_finished {
        SettlementSignal::ProtocolFinish
    } else {
        SettlementSignal::Eof {
            has_content: response
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|output| !output.is_empty()),
        }
    }
}

pub(super) fn emit_settlement_deltas(deltas: &[SettlementDelta], session_id: &str, turn_id: &str) {
    for delta in deltas {
        super::super::turn_event_emit::emit_turn_event(
            "conversation.state.delta",
            session_id,
            turn_id,
            delta.to_json(),
        );
    }
}

/// Project the submitted user message (with explicit interaction capability
/// flags) through the send stream. No stream identity means the client could
/// not bind the projection to a turn, so nothing is emitted; the native host
/// never projects content without a groundable scope.
pub(super) fn emit_user_message_projection(
    params: &Value,
    arbiter: &TurnSettlementArbiter,
    session_id: &str,
    turn_id: &str,
) {
    if session_id.trim().is_empty() && turn_id.trim().is_empty() {
        return;
    }
    let Some(text) = runtime_adapters::text_param_public(params, &["text", "message", "prompt"])
    else {
        return;
    };
    let cancel_supported = agent_id_param(params)
        .ok()
        .and_then(|agent_id| adapter_or_err(&agent_id).ok())
        .and_then(|adapter| {
            static_capability_matrix(adapter)
                .get("cancel")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    let Some(delta) = projection_delta::project_submitted_user_message(
        &text,
        turn_state_wire(arbiter.turn_state()),
        cancel_supported,
    ) else {
        return;
    };
    super::super::turn_event_emit::emit_turn_event(
        delta.event_kind(),
        session_id,
        turn_id,
        delta.to_event_payload(),
    );
}

pub(super) fn project_settlement(
    response: &mut Value,
    outcome: SettlementOutcome,
    arbiter: &TurnSettlementArbiter,
    deltas: &[SettlementDelta],
) {
    let Some(object) = response.as_object_mut() else {
        return;
    };
    let mut settlement = json!({
        "outcome": outcome.wire_name(),
        "turnState": turn_state_wire(arbiter.turn_state()),
        "sendState": send_state_wire(arbiter.send_state()),
    });
    if let SettlementOutcome::Failed(reason) = outcome {
        settlement["reason"] = json!(reason.wire_name());
        object.insert("ok".to_owned(), Value::Bool(false));
        if matches!(reason, SettlementFailureReason::TransportLost) {
            object.insert("turnStatus".to_owned(), json!("failed"));
            object.insert(
                "error".to_owned(),
                json!({
                    "code": "transport_lost",
                    "stage": "turn/settlement",
                    "turnStatus": "failed",
                }),
            );
        } else if matches!(reason, SettlementFailureReason::DeadlineExceeded) {
            object.insert("turnStatus".to_owned(), json!("failed"));
            object.insert(
                "error".to_owned(),
                json!({
                    "code": "deadline_exceeded",
                    "stage": "turn/deadline",
                    "turnStatus": "failed",
                }),
            );
        }
    } else if matches!(outcome, SettlementOutcome::Cancelled) {
        object.insert("ok".to_owned(), Value::Bool(false));
        object.insert("turnStatus".to_owned(), json!("cancelled"));
    }
    object.insert("settlement".to_owned(), settlement);
    object.insert(
        "stateDeltas".to_owned(),
        Value::Array(deltas.iter().map(|delta| delta.to_json()).collect()),
    );
}
