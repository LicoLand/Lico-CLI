use super::*;

pub(super) fn probe_antigravity(executable: &str, _cwd: &Path) -> Value {
    let probe = antigravity_driver::probe(executable, 2_000, 64 * 1024);
    json!({
        "available": probe.available,
        "supported": probe.supported,
        "stdinPrompt": probe.stdin_prompt,
        "structuredStream": probe.structured_stream,
        "newSession": probe.new_session,
        "resumeSession": probe.resume_session,
        "model": probe.model,
        "reasoningEffort": probe.reasoning_effort,
        "permissionMode": probe.permission_mode,
        "interactiveApprovalEvents": probe.interactive_approval_events,
        "versionCommandOk": probe.version_command_ok,
        "helpCommandOk": probe.help_command_ok,
        "errorCode": probe.error_code
    })
}

pub(super) fn probe_claude_code(executable: &str, _cwd: &Path) -> Value {
    let probe = claude_code_driver::probe(executable, 2_000, 64 * 1024);
    json!({
        "available": probe.available,
        "supported": probe.available,
        "stdinPrompt": probe.stdin_prompt,
        "structuredStream": probe.structured_stream,
        "newSession": probe.new_session,
        "resumeSession": probe.resume_session,
        "model": probe.model,
        "reasoningEffort": probe.reasoning_effort,
        "permissionMode": probe.permission_mode,
        "interactiveApprovalEvents": probe.interactive_approval_events
    })
}

pub(super) fn probe_codex(executable: &str, _cwd: &Path) -> Value {
    json!({
        "available": !executable.is_empty(),
        "supported": true,
        "stdinPrompt": true,
        "structuredStream": true,
        "newSession": true,
        "resumeSession": true,
        "interactiveApprovalEvents": false
    })
}

pub(super) fn probe_copilot(executable: &str, cwd: &Path) -> Value {
    probe_acp_runtime(copilot_driver::capability_probe(
        executable,
        cwd,
        2_000,
        Some(64 * 1024),
        16 * 1024,
    ))
}

pub(super) fn probe_hermes(executable: &str, _cwd: &Path) -> Value {
    let probe = hermes_driver::probe(executable, 2_000, 64 * 1024);
    json!({
        "available": probe.available,
        "supported": probe.supported,
        "newSession": probe.supported,
        "resumeSession": probe.supported,
        "structuredStream": probe.supports_streaming,
        "tools": probe.supports_tools,
        "approvals": probe.supports_approvals,
        "modelOverride": probe.supports_model_override,
        "reasoningOverride": probe.supports_reasoning_override,
        "versionDetected": probe.version.is_some(),
        "errorCode": probe.error_code
    })
}

pub(super) fn probe_kilo_code(executable: &str, cwd: &Path) -> Value {
    probe_acp_runtime(kilo_code_driver::capability_probe(
        executable,
        cwd,
        2_000,
        Some(64 * 1024),
        16 * 1024,
    ))
}

pub(super) fn probe_kimi_code(executable: &str, cwd: &Path) -> Value {
    probe_acp_runtime(kimi_code_driver::capability_probe(
        executable,
        cwd,
        2_000,
        Some(64 * 1024),
        16 * 1024,
    ))
}

pub(super) fn probe_devin(executable: &str, cwd: &Path) -> Value {
    probe_acp_runtime(devin_driver::capability_probe(
        executable,
        cwd,
        2_000,
        Some(64 * 1024),
        16 * 1024,
    ))
}

pub(super) fn probe_factory(executable: &str, cwd: &Path) -> Value {
    probe_acp_runtime(factory_driver::capability_probe(
        executable,
        cwd,
        2_000,
        Some(64 * 1024),
        16 * 1024,
    ))
}

pub(super) fn probe_openclaw(executable: &str, _cwd: &Path) -> Value {
    let probe = openclaw_driver::probe(executable, 2_000, 64 * 1024);
    json!({
        "available": probe.available,
        "supported": probe.supported,
        "newSession": probe.supported,
        "resumeSession": probe.supported,
        "structuredStream": probe.supports_streaming,
        "tools": probe.supports_tools,
        "approvals": probe.supports_approvals,
        "reasoning": probe.supports_reasoning,
        "modelOverride": probe.supports_model_override,
        "versionDetected": probe.version.is_some(),
        "errorCode": probe.error_code
    })
}

pub(super) fn probe_opencode(executable: &str, cwd: &Path) -> Value {
    if super::opencode_cli_json::supports_cli_json(executable) == Some(true) {
        return super::opencode_cli_json::probe();
    }
    probe_acp_runtime(opencode_driver::capability_probe(
        executable,
        cwd,
        2_000,
        Some(64 * 1024),
        16 * 1024,
    ))
}

pub(super) fn probe_pi(executable: &str, _cwd: &Path) -> Value {
    let probe = pi_driver::probe(executable, 2_000, 64 * 1024);
    json!({
        "available": probe.available,
        "supported": probe.supported,
        "newSession": probe.supported,
        "resumeSession": probe.supported,
        "structuredStream": probe.supported,
        "versionCommandOk": probe.version_command_ok,
        "helpCommandOk": probe.help_command_ok,
        "errorCode": probe.error_code
    })
}

pub(super) fn probe_lico_agent(executable: &str, _cwd: &Path) -> Value {
    let probe = lico_agent_driver::probe(Path::new(executable));
    json!({
        "available": probe.available,
        "supported": probe.supported,
        "newSession": probe.supported,
        "resumeSession": probe.supported,
        "structuredStream": probe.supported,
        "versionCommandOk": probe.version_command_ok,
        "helpCommandOk": probe.help_command_ok,
        "errorCode": probe.error_code
    })
}

pub(super) fn probe_deepseek_harness(executable: &str, _cwd: &Path) -> Value {
    let available = !executable.is_empty();
    // Discovery has no selected route or authentication handshake. The
    // actual SDK initialize validates both when the user sends a turn.
    json!({
        "available": available,
        "supported": false,
        "newSession": false,
        "resumeSession": false,
        "structuredStream": false,
        "cancel": false,
        "interruptSteer": false,
        "history": false,
        "errorCode": if available {
            "deepseek_harness_initialize_required"
        } else {
            "runtime_not_detected"
        }
    })
}

pub(super) fn probe_acp_runtime(
    result: std::result::Result<
        acp_driver_runtime::CapabilityProbe,
        acp_driver_runtime::ProtocolFailure,
    >,
) -> Value {
    match result {
        Ok(probe) => json!({
            "available": true,
            "supported": probe.protocol_version == Some(1),
            "protocolVersion": probe.protocol_version,
            "loadSession": probe.load_session,
            "resumeSession": probe.resume_session,
            "closeSession": probe.close_session,
            "listSessions": probe.list_sessions,
            "deleteSession": probe.delete_session,
            "imagePrompts": probe.image_prompts,
            "audioPrompts": probe.audio_prompts,
            "embeddedContext": probe.embedded_context
        }),
        Err(failure) => json!({
            "available": false,
            "supported": false,
            "errorCode": failure.code
        }),
    }
}
