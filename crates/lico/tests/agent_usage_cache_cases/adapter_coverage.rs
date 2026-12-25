use super::support::*;

fn scan_agent(home: &Path, state: &Path, agent: &str) -> Value {
    agent_usage::scan(&json!({
        "agent": agent,
        "homeDir": home.to_string_lossy(),
        "stateRoot": state.to_string_lossy(),
        "forceRefresh": true,
        "historyDays": 30,
        "now": "2026-07-15T12:00:00Z"
    }))
    .unwrap()
}

#[test]
fn native_adapters_prefer_exact_metadata_from_bounded_standard_stores() {
    let home = temp_dir("native-adapter-coverage-home");
    let state = temp_dir("native-adapter-coverage-state");

    let antigravity_logs =
        home.join(".gemini/antigravity-cli/brain/session/.system_generated/logs");
    fs::create_dir_all(&antigravity_logs).unwrap();
    fs::write(
        antigravity_logs.join("transcript.jsonl"),
        json!({
            "type": "step.completed",
            "timestamp": "2026-07-15T10:00:00Z",
            "sessionId": "antigravity-session",
            "model": "gemini-test",
            "usageMetadata": {
                "promptTokenCount": 100,
                "cachedContentTokenCount": 40,
                "candidatesTokenCount": 12,
                "totalTokenCount": 112
            }
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    fs::write(
        home.join(".gemini/antigravity-cli/brain/session/conversation.json"),
        json!({
            "id": "antigravity-session",
            "createdAt": "2026-07-15T09:00:00Z",
            "messages": [
                {"role": "user", "text": "conversation fallback must not overlap native counters", "createdAt": "2026-07-15T09:00:00Z"},
                {"role": "assistant", "text": "native metadata wins for the complete calendar day", "createdAt": "2026-07-15T09:00:01Z"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let antigravity = scan_agent(&home, &state, "antigravity");
    assert_eq!(antigravity["agents"][0]["history"]["totalTokens"], 112);
    assert_eq!(antigravity["agents"][0]["confidence"], "high");
    assert_eq!(
        antigravity["agents"][0]["history"]["scanCache"]["discoveredSources"],
        2
    );

    let copilot_session = home.join(".copilot/session-state/session");
    fs::create_dir_all(&copilot_session).unwrap();
    fs::write(
        copilot_session.join("events.jsonl"),
        json!({
            "type": "assistant.message",
            "data": {
                "timestamp": "2026-07-15T10:15:00Z",
                "sessionId": "copilot-session",
                "model": "copilot-test",
                "usage": {"input_tokens": 20, "output_tokens": 5}
            }
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    let copilot = scan_agent(&home, &state, "copilot");
    assert_eq!(copilot["agents"][0]["history"]["totalTokens"], 25);
    assert_eq!(copilot["agents"][0]["confidence"], "high");

    // A retired agent's workspace bubble counters must not enter the report.
    let cursor = scan_agent(&home, &state, "cursor");
    assert_eq!(cursor["agents"], json!([]));
    assert_eq!(cursor["summary"]["totalTokens"], 0);

    fs::remove_dir_all(home).unwrap();
    fs::remove_dir_all(state).unwrap();
}
