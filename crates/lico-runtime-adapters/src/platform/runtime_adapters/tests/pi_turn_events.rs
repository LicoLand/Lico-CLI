//! Delivery from the Pi protocol reducer through the host's turn-event bus.

use super::super::super::native_agent_interaction;
use super::super::super::turn_event_emit::{self, StreamSinkGuard};
use crate::platform::vendor_runtime::pi::{HostProtocolEffect, step_and_emit};
use a4aa_pi::rpc_protocol::{PiProtocol, ProtocolConfig};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn capture_events() -> (Arc<Mutex<Vec<Value>>>, StreamSinkGuard) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let target = Arc::clone(&captured);
    turn_event_emit::install_stream_sink(Box::new(move |event| {
        target.lock().unwrap().push(event);
    }));
    (captured, StreamSinkGuard)
}

fn accepted_turn(session_id: &str) -> PiProtocol {
    let config =
        ProtocolConfig::from_params(&json!({}), "hello", "", Some(&std::env::temp_dir())).unwrap();
    let mut protocol = PiProtocol::new(config);
    assert_eq!(protocol.initial_request()["type"], "get_state");
    let prompt = step_and_emit(
        &mut protocol,
        json!({
            "type":"response","command":"get_state","success":true,"data":{"sessionId":session_id}
        }),
    );
    assert!(
        matches!(prompt.as_slice(), [HostProtocolEffect::Send(request)] if request["type"] == "prompt")
    );
    assert_eq!(protocol.active_turn_binding(), None);
    assert!(
        step_and_emit(
            &mut protocol,
            json!({
                "type":"response","command":"prompt","success":true
            }),
        )
        .is_empty()
    );
    assert_eq!(
        protocol.active_turn_binding(),
        Some((session_id, protocol.config.turn_id.as_str()))
    );
    protocol
}

#[test]
fn the_consumer_receives_each_streamed_pi_chunk_with_its_bound_session() {
    let (captured, _guard) = capture_events();
    let mut protocol = accepted_turn("pi-native-stream-1");
    for delta in ["one", "-two"] {
        assert!(
            step_and_emit(
                &mut protocol,
                json!({
                    "type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":delta}
                }),
            )
            .is_empty()
        );
        let events = captured.lock().unwrap();
        let chunk = events.last().unwrap();
        assert_eq!(chunk["event"], "agent.message.chunk");
        assert_eq!(chunk["sessionId"], "pi-native-stream-1");
        assert_eq!(chunk["turnId"], protocol.config.turn_id);
        assert_eq!(chunk["payload"]["text"], delta);
    }
    step_and_emit(&mut protocol, json!({"type":"agent_settled"}));
    assert_eq!(protocol.active_turn_binding(), None);
    step_and_emit(
        &mut protocol,
        json!({
            "type":"response","command":"get_last_assistant_text","success":true,"data":{"text":null}
        }),
    );
    let finished = step_and_emit(
        &mut protocol,
        json!({
            "type":"response","command":"get_state","success":true,"data":{"sessionId":"pi-native-stream-1"}
        }),
    );
    assert!(
        matches!(finished.as_slice(), [HostProtocolEffect::Complete(outcome)] if outcome.output == "one-two")
    );
    let events = captured.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "agent.message.chunk")
            .count(),
        2
    );
    let completed = events.last().unwrap();
    assert_eq!(completed["event"], "agent.message.completed");
    assert_eq!(completed["sessionId"], "pi-native-stream-1");
    assert_eq!(completed["turnId"], protocol.config.turn_id);
    assert_eq!(completed["payload"]["text"], "one-two");
}

#[test]
fn the_consumer_receives_one_parked_pi_interaction_and_resolves_it_once() {
    let (captured, _guard) = capture_events();
    let mut protocol = accepted_turn("synthetic-session");
    let effects = step_and_emit(
        &mut protocol,
        json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "confirm",
            "title": "Synthetic confirmation"
        }),
    );
    let HostProtocolEffect::Interact(interaction) = effects.into_iter().next().unwrap() else {
        panic!("dialog request must park");
    };
    assert_eq!(interaction.exact_request()["id"], "ui-1");
    assert_eq!(interaction.exact_request()["method"], "confirm");
    let events = captured.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "agent.interaction.needed");
    assert_eq!(events[0]["sessionId"], "synthetic-session");
    assert_eq!(events[0]["turnId"], protocol.config.turn_id);
    assert_eq!(events[0]["payload"]["agentId"], "pi");
    assert_eq!(
        events[0]["payload"]["adapterCallbackTokenRef"],
        interaction.callback_token()
    );
    drop(events);
    native_agent_interaction::resolve_scoped(
        interaction.callback_token(),
        Some("synthetic-session"),
        Some(&protocol.config.turn_id),
        json!({"confirmed": true}),
    )
    .unwrap();
    assert_eq!(
        interaction.response(&protocol).unwrap(),
        json!({
            "type": "extension_ui_response",
            "id": "ui-1",
            "confirmed": true,
        })
    );
}
