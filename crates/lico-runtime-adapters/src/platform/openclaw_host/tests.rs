use crate::platform::vendor_runtime::gateways::openclaw::handle_message_and_emit;
use a4aa_open_claw::gateway::{
    INITIALIZE_REQUEST_ID, OpenClawProtocol, ProtocolConfig, ProtocolPhase, SESSION_REQUEST_ID,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[test]
fn fresh_openclaw_session_streams_chunks_with_bound_gateway_identity() {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink_target = Arc::clone(&captured);
    crate::platform::turn_event_emit::install_stream_sink(Box::new(move |event| {
        sink_target.lock().unwrap().push(event);
    }));
    let _sink = crate::platform::turn_event_emit::StreamSinkGuard;

    let cwd = std::env::current_dir().unwrap();
    let config =
        ProtocolConfig::from_params_without_local_mcp(&json!({}), "private prompt", "", Some(&cwd))
            .unwrap();
    assert!(config.native_session_key.is_none());
    let mut protocol = OpenClawProtocol::new(config);
    handle_message_and_emit(
        &mut protocol,
        json!({
            "jsonrpc":"2.0","id":INITIALIZE_REQUEST_ID,
            "result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}
        }),
    );
    handle_message_and_emit(
        &mut protocol,
        json!({
            "jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"protocol-session","update":{
                    "sessionUpdate":"session_info_update","_meta":{"sessionKey":"agent:main:acp:native-session"}
                }
            }
        }),
    );
    handle_message_and_emit(
        &mut protocol,
        json!({
            "jsonrpc":"2.0","id":SESSION_REQUEST_ID,"result":{"sessionId":"protocol-session"}
        }),
    );
    assert_eq!(protocol.phase, ProtocolPhase::AwaitPrompt);
    assert!(captured.lock().unwrap().is_empty());
    handle_message_and_emit(
        &mut protocol,
        json!({
            "jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":"protocol-session","update":{
                    "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answer"}
                }
            }
        }),
    );
    let events = captured.lock().unwrap();
    assert!(events.iter().any(
        |event| event["event"] == "agent.message.chunk" && event["payload"]["text"] == "answer"
    ));
    assert!(!protocol.config.turn_id.is_empty());
    for event in events.iter() {
        assert_eq!(event["sessionId"], "agent:main:acp:native-session");
        assert_eq!(event["turnId"], protocol.config.turn_id);
        assert!(event["event"].as_str().is_some_and(|kind| !kind.is_empty()));
    }
}
