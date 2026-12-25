use super::*;

fn park_approval(
    token: &str,
    session: &str,
    turn: &str,
) -> crate::platform::native_agent_interaction::ParkedInteraction {
    crate::platform::native_agent_interaction::park_with_token(
        token.to_owned(),
        crate::platform::native_agent_interaction::InteractionRequest {
            adapter_id: "devin".to_owned(),
            session_id: session.to_owned(),
            turn_id: turn.to_owned(),
            request_id: json!("request-native-steer"),
            method: "session/request_permission".to_owned(),
            summary: "Approve one bounded local effect".to_owned(),
            options: vec!["allow".to_owned()],
            response_shape: crate::platform::native_agent_interaction::ResponseShape::Approval,
        },
    )
    .unwrap()
}

fn steer_request(id: &str, token: &str, session: &str, turn: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "agent.conversation.steer",
        "params": {
            "agent": "devin",
            "sessionId": session,
            "turnId": turn,
            "adapterCallbackTokenRef": token,
            "interactionResponse": {"allow": true},
        },
    })
}

fn passthrough_executor(
    args: Vec<String>,
    _root: Option<std::path::PathBuf>,
) -> std::result::Result<crate::ports::HostCliOutcome, anyhow::Error> {
    let _ = args;
    Ok(crate::ports::HostCliOutcome::Json(json!({"ok": true})))
}

fn frames_of(output: Vec<u8>) -> Vec<Value> {
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn native_interaction_steer_without_turn_handle_resolves_one_shot_and_replay_keeps_the_connection()
{
    let token = format!("steer-native-{}", uuid::Uuid::new_v4());
    let parked = park_approval(&token, "steer-native-session", "steer-native-turn");
    let mut input = Vec::new();
    for frame in [
        steer_request(
            "steer-native",
            &token,
            "steer-native-session",
            "steer-native-turn",
        ),
        // One-shot replay of the consumed token: a structured error frame on
        // the same connection, never a torn-down frame loop.
        steer_request(
            "steer-replay",
            &token,
            "steer-native-session",
            "steer-native-turn",
        ),
        json!({"jsonrpc": "2.0", "id": "still-alive", "method": "rpc.ping", "params": {}}),
    ] {
        input.extend_from_slice(&serde_json::to_vec(&frame).unwrap());
        input.push(b'\n');
    }
    let output = super::super::super::serve_stdio_rpc_with_runtime(
        std::io::Cursor::new(input),
        Vec::new(),
        passthrough_executor,
        runtime(DEFAULT_TURN_CACHE_BYTES),
    )
    .unwrap();
    let frames = frames_of(output);
    assert_eq!(frames.len(), 3, "{frames:?}");
    assert_eq!(frames[0]["id"], "steer-native");
    assert_eq!(frames[0]["result"]["ok"], true);
    assert_eq!(frames[0]["result"]["signal"], "in-process-one-shot");
    assert_eq!(
        parked
            .response_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap(),
        json!({"allow": true}),
        "the parked transport generation receives the structured decision"
    );
    assert_eq!(frames[1]["id"], "steer-replay");
    assert!(
        frames[1].get("error").is_some() && frames[1].get("result").is_none(),
        "a replayed token must answer with a structured error frame: {:#}",
        frames[1]
    );
    assert_eq!(
        frames[1]["error"]["data"]["code"],
        "native_interaction_route_consumed"
    );
    assert_eq!(frames[2]["id"], "still-alive");
    assert_eq!(frames[2]["result"]["ok"], true);
}

#[test]
fn native_interaction_steer_with_mismatched_scope_fails_structured_and_keeps_serving() {
    let token = format!("steer-native-{}", uuid::Uuid::new_v4());
    let _parked = park_approval(&token, "steer-native-session", "steer-native-turn");
    let mut input = Vec::new();
    for frame in [
        steer_request(
            "steer-mismatch",
            &token,
            "foreign-session",
            "steer-native-turn",
        ),
        json!({"jsonrpc": "2.0", "id": "still-alive", "method": "rpc.ping", "params": {}}),
    ] {
        input.extend_from_slice(&serde_json::to_vec(&frame).unwrap());
        input.push(b'\n');
    }
    let output = super::super::super::serve_stdio_rpc_with_runtime(
        std::io::Cursor::new(input),
        Vec::new(),
        passthrough_executor,
        runtime(DEFAULT_TURN_CACHE_BYTES),
    )
    .unwrap();
    let frames = frames_of(output);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["id"], "steer-mismatch");
    assert!(
        frames[0].get("error").is_some() && frames[0].get("result").is_none(),
        "a scope-mismatched steer must answer with a structured error frame: {:#}",
        frames[0]
    );
    assert_eq!(
        frames[0]["error"]["data"]["code"],
        "native_interaction_scope_mismatch"
    );
    assert_eq!(frames[1]["id"], "still-alive");
    assert_eq!(frames[1]["result"]["ok"], true);
}

#[test]
fn native_interaction_steer_with_unknown_token_preserves_route_missing_error_code() {
    let mut input = Vec::new();
    for frame in [
        steer_request(
            "steer-missing",
            "absent-callback-token",
            "steer-native-session",
            "steer-native-turn",
        ),
        json!({"jsonrpc": "2.0", "id": "still-alive", "method": "rpc.ping", "params": {}}),
    ] {
        input.extend_from_slice(&serde_json::to_vec(&frame).unwrap());
        input.push(b'\n');
    }
    let output = super::super::super::serve_stdio_rpc_with_runtime(
        std::io::Cursor::new(input),
        Vec::new(),
        passthrough_executor,
        runtime(DEFAULT_TURN_CACHE_BYTES),
    )
    .unwrap();
    let frames = frames_of(output);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert_eq!(frames[0]["id"], "steer-missing");
    assert_eq!(
        frames[0]["error"]["data"]["code"],
        "native_interaction_route_missing"
    );
    assert_eq!(frames[1]["id"], "still-alive");
    assert_eq!(frames[1]["result"]["ok"], true);
}
