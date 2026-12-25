use super::*;
use serde_json::json;

#[test]
fn test_settlement_missing_timeout_uses_policy_unless_unbounded() {
    crate::test_ports::ensure_installed();
    let policy = json!({
        "defaultTimeoutMs": 180_000,
        "agents": {}
    });
    let missing = crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout(&json!({
        "agent": "codex",
        "dispatchTimeoutPolicy": policy,
    }))
    .unwrap();
    assert_eq!(missing, 180_000);
    let resolved = params_with_resolved_timeout(
        &json!({"agent": "codex", "dispatchTimeoutPolicy": policy}),
        missing,
    );
    assert_eq!(resolved["timeoutMs"], 180_000);

    assert!(
        crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout(&json!({
            "agent": "codex",
            "timeoutMs": "120000",
            "dispatchTimeoutPolicy": policy,
        }))
        .is_err()
    );

    let explicit = crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout(&json!({
        "agent": "codex",
        "timeoutMs": 300_000,
        "dispatchTimeoutPolicy": policy,
    }))
    .unwrap();
    assert_eq!(explicit, 300_000);

    let unbounded = crate::domain::dispatch_timeout_policy::resolve_dispatch_timeout(&json!({
        "agent": "codex",
        "timeoutMs": 0,
        "timeoutUnbounded": true,
    }))
    .unwrap();
    assert_eq!(unbounded, 0);
}

#[test]
fn test_settlement_response_classification_uses_protocol_signals() {
    let protocol_finish = json!({
        "ok": true,
        "output": "",
        "turnStatus": "completed",
        "events": [{"kind": "lifecycle", "stage": "completed"}]
    });
    assert_eq!(
        settlement_signal(&protocol_finish, false),
        SettlementSignal::ProtocolFinish
    );

    assert_eq!(
        settlement_signal(&json!({"ok": true, "output": "content"}), false),
        SettlementSignal::Eof { has_content: true }
    );
    assert_eq!(
        settlement_signal(&json!({"ok": true, "output": ""}), false),
        SettlementSignal::Eof { has_content: false }
    );
    assert_eq!(
        settlement_signal(
            &json!({
                "ok": false,
                "turnStatus": "timeout",
                "error": {"code": "acp_protocol_timeout"}
            }),
            true,
        ),
        SettlementSignal::ExplicitDeadline
    );
    assert_eq!(
        settlement_signal(
            &json!({
                "ok": false,
                "turnStatus": "timeout",
                "error": {"code": "acp_protocol_timeout"}
            }),
            false,
        ),
        SettlementSignal::Error
    );
}

#[test]
fn test_cancel_projection_is_distinct_from_failed_projection() {
    let mut arbiter = TurnSettlementArbiter::new();
    let outcome = arbiter.settle(SettlementSignal::CancelConfirmed).unwrap();
    let deltas = arbiter.drain_deltas();
    let mut response = json!({"ok": false, "error": {"turnStatus": "cancelled"}});
    project_settlement(&mut response, outcome, &arbiter, &deltas);

    assert_eq!(response["settlement"]["outcome"], "cancelled");
    assert_eq!(response["settlement"]["turnState"], "cancelled");
    assert_eq!(response["settlement"]["sendState"], "delivered");
    assert_eq!(response["turnStatus"], "cancelled");
    assert_ne!(response["settlement"]["outcome"], "failed");
}

#[test]
fn lane_families_cover_all_packaged_adapters() {
    assert_eq!(lane_family(RuntimeAdapter::Codex), "app-server");
    assert_eq!(lane_family(RuntimeAdapter::ClaudeCode), "stream-json");
    assert_eq!(lane_family(RuntimeAdapter::OpenCode), "serve-http");
    assert_eq!(lane_family(RuntimeAdapter::KiloCode), "serve-http");
    assert_eq!(lane_family(RuntimeAdapter::Pi), "rpc");
    assert_eq!(lane_family(RuntimeAdapter::Antigravity), "cli");
}

#[test]
fn open_new_session_succeeds_for_ready_candidate_families() {
    let result = open_or_resume(&json!({"agent": "codex"})).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["openMode"], "new");
    assert_eq!(result["laneFamily"], "app-server");
    assert_eq!(result["capabilities"]["exactResume"], true);
}

#[test]
fn open_resume_accepts_claude_but_refuses_retired_cursor() {
    let claude = open_or_resume(&json!({
        "agent": "claude-code",
        "sessionId": "native-1"
    }))
    .unwrap();
    assert_eq!(claude["ok"], true);
    assert_eq!(claude["openMode"], "resume");
    assert_eq!(claude["laneFamily"], "stream-json");
    assert_eq!(claude["capabilities"]["exactResume"], true);
    assert_eq!(claude["capabilities"]["processLocalContinuation"], true);

    let error = open_or_resume(&json!({"agent": "cursor", "sessionId": "native-2"})).unwrap_err();
    assert_eq!(error.to_string(), "unsupported runtime adapter: cursor");
}

#[test]
fn antigravity_open_binds_cli_lane() {
    let fresh = open_or_resume(&json!({"agent": "antigravity"})).unwrap();
    assert_eq!(fresh["ok"], true);
    assert_eq!(fresh["openMode"], "new");
    assert_eq!(fresh["laneFamily"], "cli");
    assert_eq!(fresh["capabilities"]["exactResume"], true);

    let resumed = open_or_resume(&json!({
        "agent": "antigravity",
        "sessionId": "native-agy-1"
    }))
    .unwrap();
    assert_eq!(resumed["ok"], true);
    assert_eq!(resumed["openMode"], "resume");
    assert_eq!(resumed["laneFamily"], "cli");
}

#[test]
fn cancel_reports_structured_disposition_per_family() {
    crate::test_ports::ensure_installed();
    let acp = cancel_turn(&json!({"agent": "opencode", "sessionId": "s1"})).unwrap();
    assert_eq!(acp["ok"], false);
    assert_eq!(acp["status"], "not_active");
    assert_eq!(acp["capabilities"]["cancel"], true);
    assert_eq!(acp["error"]["code"], "opencode_turn_not_active");

    let claude = cancel_turn(&json!({"agent": "claude-code", "sessionId": "missing"})).unwrap();
    assert_eq!(claude["error"]["code"], "claude_code_session_unavailable");
}

#[test]
fn steer_uses_only_verified_native_channels_and_fails_closed_elsewhere() {
    for agent in ["opencode", "hermes"] {
        let result = steer_turn(&json!({
            "agent": agent,
            "sessionId": "native-session",
            "text": "follow-up"
        }))
        .unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["status"], "unsupported");
        assert_eq!(result["error"]["code"], "dispatch_steer_unsupported");
    }
    for agent in ["codex", "claude-code", "pi"] {
        assert!(native_steer_supported(agent));
        let result = steer_turn(&json!({
            "agent": agent,
            "sessionId": "native-session",
            "turnId": "native-turn",
            "text": "follow-up"
        }))
        .unwrap();
        assert_eq!(result["ok"], false);
        assert_ne!(result["status"], "unsupported");
        assert_eq!(
            result["error"]["code"],
            "dispatch_steer_transport_unavailable"
        );
    }
}

#[test]
fn hermes_exact_resume_is_available_on_the_persistent_acp_lane() {
    let result = open_or_resume(&json!({
        "agent": "hermes",
        "sessionId": "native-1"
    }))
    .unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["capabilities"]["exactResume"], true);
    assert_eq!(result["capabilities"]["cancel"], true);
}

#[test]
fn deepseek_cleanup_uses_exact_process_local_session_while_cancel_stays_unsupported() {
    crate::test_ports::ensure_installed();
    let cleanup = cleanup_conversation(&json!({
        "agent": "deepseek-harness",
        "sessionId": "missing-deepseek-session"
    }))
    .unwrap();
    assert_eq!(cleanup["ok"], false);
    assert_eq!(cleanup["status"], "not_found");
    assert_eq!(
        cleanup["error"]["code"],
        "deepseek_harness_session_unavailable"
    );

    let cancel = cancel_turn(&json!({
        "agent": "deepseek-harness",
        "sessionId": "missing-deepseek-session"
    }))
    .unwrap();
    assert_eq!(cancel["status"], "unsupported");
    assert_eq!(cancel["error"]["code"], "dispatch_cancel_unsupported");
}

#[test]
fn deepseek_open_preserves_separate_release_readiness_and_native_capabilities() {
    let open = open_or_resume(&json!({"agent": "deepseek-harness"})).unwrap();
    assert_eq!(open["ok"], true);
    assert_eq!(open["openMode"], "new");
    let resumed = open_or_resume(&json!({
        "agent": "deepseek-harness", "sessionId": "synthetic-sdk-session"
    }))
    .unwrap();
    assert_eq!(resumed["ok"], true);
    assert_eq!(resumed["openMode"], "resume");
    assert_eq!(resumed["nativeSessionId"], "synthetic-sdk-session");

    let capabilities = lane_capabilities(&json!({"agent": "deepseek-harness"})).unwrap();
    assert_eq!(capabilities["capabilities"]["streaming"], false);
    assert_eq!(capabilities["capabilities"]["cancel"], false);
    // Evidence stays off the normal surface; the capability matrix and
    // the structural blocker slot remain.
    assert!(capabilities.get("readiness").is_none());
    assert!(capabilities.get("summaryCodes").is_none());
    assert_eq!(capabilities["blockerCodes"], json!([]));
}

#[test]
fn lane_capabilities_surface_evidence_only_under_debug() {
    crate::test_ports::ensure_installed();
    let previous = lico_foundation::platform::debug::set_debug_diagnostics_override(Some(true));
    let capabilities = lane_capabilities(&json!({"agent": "deepseek-harness"})).unwrap();
    lico_foundation::platform::debug::set_debug_diagnostics_override(previous);
    assert_eq!(capabilities["readiness"], "unverified");
    assert_eq!(capabilities["summaryCodes"], json!(["evidence_missing"]));
    assert_eq!(capabilities["blockerCodes"], json!([]));
}

#[test]
fn capabilities_emit_matrix_and_blockers() {
    let caps = lane_capabilities(&json!({"agent": "antigravity"})).unwrap();
    assert_eq!(caps["ok"], true);
    assert_eq!(caps["laneFamily"], "cli");
    assert_eq!(caps["capabilities"]["exactResume"], true);
    assert_eq!(caps["blockerCodes"], json!([]));
    let claude = lane_capabilities(&json!({"agent": "claude-code"})).unwrap();
    assert_eq!(claude["capabilities"]["exactResume"], true);
    assert!(claude.get("readiness").is_none());
    assert_eq!(claude["blockerCodes"], json!([]));
}

#[test]
fn lane_families_are_official_protocol_labels_only() {
    for family in [
        lane_family(RuntimeAdapter::Codex),
        lane_family(RuntimeAdapter::ClaudeCode),
        lane_family(RuntimeAdapter::OpenCode),
        lane_family(RuntimeAdapter::KiloCode),
        lane_family(RuntimeAdapter::Pi),
        lane_family(RuntimeAdapter::Antigravity),
    ] {
        assert!(matches!(
            family,
            "acp" | "app-server" | "cli" | "rpc" | "serve-http" | "stream-json" | "unavailable"
        ));
    }
}
