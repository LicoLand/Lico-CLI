use super::support::*;

fn scan_agent(home: &Path, state: &Path, agent: &str, force_refresh: bool) -> Value {
    agent_usage::scan(&json!({
        "agent": agent,
        "homeDir": home.to_string_lossy(),
        "stateRoot": state.to_string_lossy(),
        "forceRefresh": force_refresh,
        "historyDays": 30,
        "now": "2026-07-15T12:00:00Z"
    }))
    .unwrap()
}

fn assert_fallback(report: &Value) {
    assert_eq!(report["agents"][0]["history"]["totalTokens"], 5);
    assert_eq!(report["agents"][0]["confidence"], "low");
}

#[test]
fn native_adapters_cache_estimates_when_native_counters_are_absent() {
    let home = temp_dir("native-adapter-estimate-home");
    let state = temp_dir("native-adapter-estimate-state");

    let antigravity_session = home.join(".gemini/antigravity-cli/brain/session");
    fs::create_dir_all(&antigravity_session).unwrap();
    fs::write(
        antigravity_session.join("conversation.json"),
        json!({
            "id": "antigravity-session",
            "createdAt": "2026-07-15T09:00:00Z",
            "messages": [
                {"role": "user", "text": "abcdefgh", "createdAt": "2026-07-15T09:00:00Z"},
                {"role": "assistant", "text": "abcdefghijkl", "createdAt": "2026-07-15T09:00:01Z"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    assert_fallback(&scan_agent(&home, &state, "antigravity", true));

    let copilot_session = home.join(".copilot/session-state/session");
    fs::create_dir_all(&copilot_session).unwrap();
    fs::write(
        copilot_session.join("events.jsonl"),
        [
            json!({
                "type": "user.message",
                "data": {"timestamp": "2026-07-15T10:00:00Z", "sessionId": "copilot-session", "content": "abcdefgh"}
            })
            .to_string(),
            json!({
                "type": "assistant.message",
                "data": {"timestamp": "2026-07-15T10:00:01Z", "sessionId": "copilot-session", "content": "abcdefghijkl"}
            })
            .to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    assert_fallback(&scan_agent(&home, &state, "copilot", true));

    // Local conversation text cannot re-enable a retired agent or yield estimates.
    let cursor = scan_agent(&home, &state, "cursor", true);
    assert_eq!(cursor["agents"], json!([]));
    assert_eq!(cursor["summary"]["totalTokens"], 0);

    let pi_sessions = home.join(".pi/agent/sessions");
    fs::create_dir_all(&pi_sessions).unwrap();
    fs::write(
        pi_sessions.join("2026-07-15_session.jsonl"),
        [
            json!({"type": "session", "id": "pi-session"}).to_string(),
            json!({
                "type": "message", "timestamp": "2026-07-15T11:00:00Z",
                "message": {"role": "user", "content": "abcdefgh"}
            })
            .to_string(),
            json!({
                "type": "message", "timestamp": "2026-07-15T11:00:01Z",
                "message": {"role": "assistant", "content": "abcdefghijkl"}
            })
            .to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    assert_fallback(&scan_agent(&home, &state, "pi", true));

    for agent in ["antigravity", "copilot", "pi"] {
        let warm = scan_agent(&home, &state, agent, false);
        assert_fallback(&warm);
        assert_eq!(warm["agents"][0]["history"]["scanCache"]["fresh"], true);
        assert_eq!(warm["agents"][0]["history"]["scanCache"]["parsedBytes"], 0);
    }

    fs::remove_dir_all(home).unwrap();
    fs::remove_dir_all(state).unwrap();
}
