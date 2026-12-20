//! Host history validation and approval routing for the Claude Code package.

use a4aa_claude::stream_json::{
    ClaudeCodeParser, ClaudeEffect, DriverConfig, LaunchIdentity, permission_response,
};
use licoup_agent_drivers::acp_session_transport::{
    register_park_and_inbox, resolve_interaction_approval,
};
use licoup_foundation::platform::native_agent_interaction;
use serde_json::{Value, json};
use std::sync::mpsc;
use std::time::Duration;

fn history(params: Value) -> Value {
    crate::platform::conversation_lane::process_local_history(&params).unwrap()
}

#[test]
fn the_history_entry_refuses_what_it_does_not_compose() {
    super::compose();
    let other = history(json!({"agent": "codex", "sessionId": "native-1"}));
    assert_eq!(other["ok"], false);
    assert_eq!(other["error"]["code"], "process_local_history_unsupported");
    assert_eq!(other["error"]["stage"], "session/history");

    assert!(
        crate::platform::conversation_lane::process_local_history(&json!({
            "agent": "claude-code"
        }))
        .is_err(),
        "a history read without an exact native session identifier is refused"
    );

    let unbound = history(json!({
        "agent": "claude-code",
        "sessionId": "claude-code-session-that-is-not-registered"
    }));
    assert_eq!(unbound["ok"], false);
    assert_eq!(unbound["error"]["code"], "claude_code_session_unavailable");
    assert_eq!(unbound["error"]["stage"], "session/history");
}

#[test]
fn history_validates_page_bounds_before_looking_up_the_native_session() {
    super::compose();
    for (before, limit) in [(-1, 1), (0, 0), (1, 101)] {
        assert!(
            crate::platform::conversation_lane::process_local_history(&json!({
                "agent":"claude-code", "nativeSessionId":"unbound", "before":before, "limit":limit
            }))
            .is_err()
        );
    }
    for limit in [1, 100] {
        let page = history(json!({
            "agent":"claude-code", "nativeSessionId":"unbound", "before":1, "limit":limit
        }));
        assert_eq!(page["error"]["code"], "claude_code_session_unavailable");
    }
}

#[test]
fn the_host_resolves_or_abandons_a_parsed_permission_request_once() {
    super::compose();
    let config = DriverConfig::from_params(&json!({}), "hello", "session", None).unwrap();
    let identity = LaunchIdentity::new("claude", &config, None);
    let mut parser = ClaudeCodeParser::new(&config, &identity, Some("session".into()));
    let Some(ClaudeEffect::Permission(request)) = parser.parse_line(
        br#"{"type":"control_request","request_id":"request-1","session_id":"session","request":{"subtype":"permission_request","toolUse":{"name":"Bash","id":"tool-1","input":"private"}}}"#
    ).unwrap() else {
        panic!("permission request not classified");
    };
    assert_eq!(request.tool_name.as_deref(), Some("Bash"));
    assert!(!request.summary.contains("private"));
    let tools = request.tool_name.clone().into_iter().collect::<Vec<_>>();
    for decision in [Some(true), Some(false), None] {
        let token = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = mpsc::sync_channel(1);
        register_park_and_inbox(
            &token,
            parser.observed_session_id().unwrap(),
            &config.turn_id,
            "claude-code",
            &json!({"request_id": request.request_id}),
            &request.summary,
            None,
            &tools,
            sender,
        )
        .unwrap();
        assert_eq!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
        let Some(allow) = decision else {
            native_agent_interaction::abandon(&token);
            assert_eq!(
                resolve_interaction_approval(&token, true),
                Err("native_interaction_route_missing")
            );
            assert_eq!(
                receiver.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
            continue;
        };
        let resolved = resolve_interaction_approval(&token, allow).unwrap();
        assert_eq!(resolved["adapterId"], "claude-code");
        assert_eq!(resolved["sessionId"], "session");
        assert_eq!(resolved["turnId"], config.turn_id);
        let received = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(received, allow);
        let response = permission_response(
            &request.request_id,
            request.tool_use_id.as_deref(),
            received,
        );
        assert_eq!(response["response"]["request_id"], "request-1");
        assert_eq!(response["response"]["tool_use_id"], "tool-1");
        assert_eq!(
            response["response"]["response"],
            if allow { "allow" } else { "deny" }
        );
        assert_eq!(
            resolve_interaction_approval(&token, !allow),
            Err("native_interaction_route_consumed")
        );
    }
}
