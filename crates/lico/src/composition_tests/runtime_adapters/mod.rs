mod adapter_dispatch;
mod agent_execution_port;
mod approval_authority;
mod artifact;
mod claude_code_package;
mod conversation_integrity;
mod generic_cli;
mod normalization;
mod probe;
mod protocol_selector;
mod registry;
#[cfg(unix)]
mod runtime_profile_alignment;

/// Compose the host for the runtime-adapter integration suites below.
pub(super) fn compose() {
    crate::runtime_mcp_composition::ensure_installed();
    crate::platform::runtime_adapters::install();
}

#[test]
fn agent_catalog_projection_includes_allowlisted_profiles_without_prompts() {
    compose();
    let _guard = crate::domain::native_roles::install_test_roles(vec![
        crate::domain::native_roles::NativeRole {
            id: "native-role:opencode/reviewer".to_owned(),
            host_agent_id: "opencode".to_owned(),
            slug: "reviewer".to_owned(),
            name: "Reviewer".to_owned(),
            instructions: "You review diffs in secret.".to_owned(),
            preferred_model: Some("anthropic/claude-sonnet-4".to_owned()),
            preferred_reasoning_effort: Some("high".to_owned()),
        },
    ]);
    let projected = crate::domain::agent_catalog::projection();
    assert_eq!(projected["schemaVersion"], "lico.agent-catalog.v1");
    let profiles = projected["profiles"].as_array().unwrap();
    assert!(profiles.iter().any(|profile| {
        profile["id"] == "native-role:opencode/reviewer"
            && profile["hostAgentId"] == "opencode"
            && profile["hasInstructions"] == true
            && profile.get("instructions").is_none()
            && profile.get("prompt").is_none()
    }));
    let encoded = serde_json::to_string(&projected).unwrap();
    assert!(!encoded.contains("You review diffs in secret."));
}

#[test]
fn opencode_cli_json_propagates_http_error_identity_and_partial_reply() {
    use serde_json::json;
    compose();
    crate::agent_port::install();
    let opencode =
        &crate::platform::runtime_adapters::drivers::opencode_cli_json::automatic_for_test;
    for mode in ["auto", "autonomous", "bypass", "workspace-write"] {
        assert!(opencode(&json!({"permissionMode":mode,"allowAll":false})));
    }
    assert!(!opencode(&json!({"permissionMode":"ask"})));
    assert!(opencode(&json!({"allowAll":true})));
    let result = crate::platform::runtime_adapters::drivers::opencode_cli_json::failed_for_test(
        "opencode_cli_json_turn_failed",
        "fallback",
        "turn/execute",
        Some(1),
        &[
            json!({"type":"text","sessionID":"session-a","part":{"text":"partial"}}),
            json!({"type":"error","error":{"type":"provider.auth","status":403,"message":"Subscription ended."}}),
        ],
    );
    assert_eq!(result.status_code, Some(403));
    assert_eq!(result.output, "partial");
    assert_eq!(result.session_id, "session-a");
    let error = result.error.unwrap();
    assert_eq!(error.session_id.as_deref(), Some("session-a"));
    assert_eq!(error.message, "provider.auth (403): Subscription ended.");
}

#[test]
fn opencode_cli_json_keeps_retry_hints_without_returning_private_details() {
    use serde_json::json;
    compose();
    crate::agent_port::install();
    let result = crate::platform::runtime_adapters::drivers::opencode_cli_json::failed_for_test(
        "opencode_cli_json_turn_failed",
        "fallback",
        "turn/execute",
        None,
        &[
            json!({"type":"error","error":{"name":"RateLimit","data":{"message":"Rate limited. Additional private details","statusCode":429,"retryAfterMs":123,"isRetryable":true}}}),
        ],
    );
    let error = result.error.unwrap();
    assert_eq!(error.message, "RateLimit (429): Rate limited.");
    assert_eq!(error.retry_after_ms, Some(123));
    assert_eq!(error.retryable, Some(true));
}
