//! Host runtime bridges for standard ACP v1 stdio vendors (`copilot`, `devin`,
//! `factory`, `kimi-code`) over `a4aa-*::ACP_LAUNCH` and `licoup_agent_drivers`.

use a4aa::AcpLaunchProfile;
use licoup_agent_adapter_sdk::{LifecycleStage, Transition, TransitionReducer};
use licoup_agent_drivers::acp_driver_runtime::{
    AcpDriverSpec, CapabilityProbe, ProtocolFailure, RunResult, execute_acp, probe_acp, timestamp,
};
use licoup_agent_drivers::{
    AcpParserRegistration, ProtocolClientRequest, ProtocolPermissionRequest,
};
use licoup_foundation::core::acp::{self, AcpInitializeResponse, AcpSessionUpdate, AcpStopReason};
use serde_json::Value;
use std::path::Path;

const FRAMING: &str = "lf-ndjson-acp";

const fn acp_driver_from_launch(
    driver_id: &'static str,
    error_prefix: &'static str,
    runtime_protocol: &'static str,
    launch: AcpLaunchProfile,
) -> AcpDriverSpec {
    let mut spec = AcpDriverSpec::new(runtime_protocol, launch.spawn_args)
        .with_identity(driver_id, error_prefix);
    if launch.settings_after_spawn_args {
        spec = spec.with_settings_after_launch_args();
    }
    if let Some(model_arg) = launch.model_arg {
        spec = spec.with_model_argument(model_arg);
    }
    if let Some(thinking_env) = launch.thinking_effort_env {
        spec.launch_reasoning_env = Some(thinking_env);
        spec.launch_reasoning_values = launch.supported_thinking_efforts;
    }
    if let Some(allow_all_arg) = launch.allow_all_arg {
        spec = spec.with_allow_all_argument(allow_all_arg);
    }
    if let Some(mode_arg) = launch.mode_arg {
        spec = spec.with_mode_argument(mode_arg, launch.ignored_modes);
    }
    if let Some(mode_env) = launch.mode_env {
        spec = spec.with_mode_environment(mode_env, launch.ignored_modes);
    }
    spec
}

const fn standard_acp_dialect(
    driver_id: &'static str,
    completed_transitions: fn(&str) -> Vec<Transition>,
    failed_transitions: fn(&str, &str, &str) -> Vec<Transition>,
) -> AcpParserRegistration {
    AcpParserRegistration {
        driver_id,
        decode_frame,
        is_notification,
        response_id_matches,
        response_is_error,
        session_update,
        prompt_stop_reason,
        initialize_response,
        client_request,
        permission_request: no_permission_request,
        completed_transitions,
        failed_transitions,
    }
}

fn decode_frame(line: &[u8]) -> Result<Value, acp::AcpError> {
    acp::decode_json_line(line)
}

fn is_notification(message: &Value) -> bool {
    message.get("method").is_some() && message.get("id").is_none()
}

fn response_id_matches(message: &Value, expected: i64) -> bool {
    message.get("id").and_then(Value::as_i64) == Some(expected)
}

fn response_is_error(message: &Value) -> bool {
    message.get("error").is_some()
}

fn session_update(
    message: &Value,
    expected_session_id: Option<&str>,
) -> Result<AcpSessionUpdate, acp::AcpError> {
    acp::validate_session_update(message, expected_session_id)
}

fn prompt_stop_reason(message: &Value, request_id: i64) -> Result<AcpStopReason, acp::AcpError> {
    acp::validate_prompt_response(message, request_id).map(|response| response.stop_reason)
}

fn initialize_response(
    line: &[u8],
    request_id: i64,
) -> Result<Option<AcpInitializeResponse>, acp::AcpError> {
    let frame = decode_frame(line)?;
    if !response_id_matches(&frame, request_id) {
        return Ok(None);
    }
    acp::validate_initialize_response(&frame, request_id).map(Some)
}

fn client_request(message: &Value) -> Option<ProtocolClientRequest> {
    let id = message.get("id")?.clone();
    let method = message.get("method")?.as_str()?.to_owned();
    if message.get("result").is_some() || message.get("error").is_some() {
        return None;
    }
    let params = message.get("params");
    Some(ProtocolClientRequest {
        id,
        method,
        session_id: params
            .and_then(|params| params.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        allow_once_option: params
            .and_then(|params| params.get("options"))
            .and_then(Value::as_array)
            .and_then(|options| {
                ["allow_once", "allow"].into_iter().find_map(|expected| {
                    options.iter().find_map(|option| {
                        let kind = option.get("kind")?.as_str()?;
                        let id = option.get("optionId")?.as_str()?.trim();
                        (kind == expected
                            && !id.is_empty()
                            && id.len() <= 256
                            && !id.contains('\0'))
                        .then(|| id.to_owned())
                    })
                })
            }),
    })
}

fn no_permission_request(_: &Value) -> Option<ProtocolPermissionRequest> {
    None
}

fn build_completed_transitions(
    unit_id: &str,
    output: &str,
    emit_empty_text: bool,
) -> Vec<Transition> {
    let mut reducer = TransitionReducer::default();
    let mut transitions = reducer.advance(LifecycleStage::Accepted);
    if emit_empty_text || !output.is_empty() {
        transitions.extend(reducer.advance(LifecycleStage::Processing));
        transitions.extend(reducer.advance(LifecycleStage::Responding));
        transitions.push(Transition::Text {
            unit_id: unit_id.to_owned(),
            text: output.to_owned(),
        });
    }
    transitions.extend(reducer.advance(LifecycleStage::Completed));
    transitions
}

fn build_failed_transitions(code: &str, stage: &str, message: &str) -> Vec<Transition> {
    let mut reducer = TransitionReducer::default();
    let mut transitions = reducer.advance(LifecycleStage::Accepted);
    if let Some(failure) = reducer.fail(code, stage, message) {
        transitions.push(failure);
    }
    transitions
}

fn admitted_capability_probe(
    driver: AcpDriverSpec,
    refusal_code: &'static str,
    executable: &str,
    cwd: &Path,
    timeout_ms: u64,
    max_stdout: Option<usize>,
    max_stderr: usize,
) -> Result<CapabilityProbe, ProtocolFailure> {
    if !crate::admits_agent_execution() {
        return Err(ProtocolFailure::new(
            refusal_code,
            "The host admits no new Agent execution on this process.",
            "dispatch",
        ));
    }
    probe_acp(driver, executable, cwd, timeout_ms, max_stdout, max_stderr)
}

#[allow(clippy::too_many_arguments)]
fn admitted_execute(
    driver: AcpDriverSpec,
    refusal_code: &'static str,
    executable: &str,
    params: &Value,
    prompt: &str,
    session_id: &str,
    cwd: Option<&Path>,
    timeout_ms: u64,
    max_stdout: Option<usize>,
    max_stderr: usize,
) -> RunResult {
    if !crate::admits_agent_execution() {
        return RunResult::failed(
            driver,
            ProtocolFailure::new(
                refusal_code,
                "The host admits no new Agent execution on this process.",
                "dispatch",
            ),
            timestamp(),
            None,
            false,
            false,
            CapabilityProbe::default(),
            Vec::new(),
        );
    }
    execute_acp(
        driver, executable, params, prompt, session_id, cwd, timeout_ms, max_stdout, max_stderr,
    )
}

#[cfg(test)]
fn replay_arm_with_dialect(
    expected_adapter_id: &str,
    dialect: AcpParserRegistration,
    adapter_id: &str,
    scenario: &str,
) -> Result<Box<dyn licoup_agent_adapter_sdk::replay::FrameReplay>, String> {
    if adapter_id != expected_adapter_id {
        return Err(format!(
            "no replayable parser is registered for adapter {adapter_id}"
        ));
    }
    Ok(Box::new(
        licoup_agent_drivers::acp_driver_runtime::replay::Replay::with_dialect_for_scenario(
            dialect, scenario,
        ),
    ))
}

pub(crate) mod copilot {
    use super::*;
    use licoup_agent_adapter_sdk::adapters::AdapterContract;
    use licoup_agent_adapter_sdk::port::ParserRegistration;
    use licoup_agent_drivers::acp_driver_runtime::{ControlDisposition, cancel_active_turn};

    pub const ADAPTER_ID: &str = "copilot";
    pub const DRIVER_ID: &str = "copilot-acp";
    pub const ERROR_PREFIX: &str = "copilot_acp";
    pub const RUNTIME_PROTOCOL: &str = "copilot-acp-v1-stdio-ndjson";
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = "copilot.acp.v1";
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);

    pub const DRIVER: AcpDriverSpec = acp_driver_from_launch(
        DRIVER_ID,
        ERROR_PREFIX,
        RUNTIME_PROTOCOL,
        a4aa_copilot::ACP_LAUNCH,
    );

    pub const DIALECT: AcpParserRegistration = dialect_registration();

    fn completed_transitions(output: &str) -> Vec<Transition> {
        build_completed_transitions("copilot:reply", output, false)
    }

    pub const fn dialect_registration() -> AcpParserRegistration {
        standard_acp_dialect(DRIVER_ID, completed_transitions, build_failed_transitions)
    }

    pub fn capability_probe(
        executable: &str,
        cwd: &Path,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> Result<CapabilityProbe, ProtocolFailure> {
        probe_acp(DRIVER, executable, cwd, timeout_ms, max_stdout, max_stderr)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        executable: &str,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        execute_acp(
            DRIVER, executable, params, prompt, session_id, cwd, timeout_ms, max_stdout, max_stderr,
        )
    }

    pub fn cancel(session_id: &str) -> ControlDisposition {
        cancel_active_turn(DRIVER_ID, session_id)
    }

    #[cfg(test)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn licoup_agent_adapter_sdk::replay::FrameReplay>, String> {
        replay_arm_with_dialect(ADAPTER_ID, DIALECT, adapter_id, scenario)
    }
}

pub(crate) mod devin {
    use super::*;
    use licoup_agent_adapter_sdk::adapters::AdapterContract;
    use licoup_agent_adapter_sdk::port::ParserRegistration;
    use licoup_agent_drivers::acp_driver_runtime::{ControlDisposition, cancel_active_turn};

    pub const ADAPTER_ID: &str = "devin";
    pub const DRIVER_ID: &str = "devin-acp";
    pub const ERROR_PREFIX: &str = "devin_acp";
    pub const RUNTIME_PROTOCOL: &str = "devin-acp-v1-stdio-ndjson";
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = "devin.acp.v1";
    const ADMISSION_REFUSAL_CODE: &str = "devin_acp_execution_not_admitted";
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);

    pub const DRIVER: AcpDriverSpec = acp_driver_from_launch(
        DRIVER_ID,
        ERROR_PREFIX,
        RUNTIME_PROTOCOL,
        a4aa_devin::ACP_LAUNCH,
    );

    fn completed_transitions(output: &str) -> Vec<Transition> {
        build_completed_transitions("devin:reply", output, true)
    }

    pub const fn dialect_registration() -> AcpParserRegistration {
        standard_acp_dialect(DRIVER_ID, completed_transitions, build_failed_transitions)
    }

    pub fn capability_probe(
        executable: &str,
        cwd: &Path,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> Result<CapabilityProbe, ProtocolFailure> {
        admitted_capability_probe(
            DRIVER,
            ADMISSION_REFUSAL_CODE,
            executable,
            cwd,
            timeout_ms,
            max_stdout,
            max_stderr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        executable: &str,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        admitted_execute(
            DRIVER,
            ADMISSION_REFUSAL_CODE,
            executable,
            params,
            prompt,
            session_id,
            cwd,
            timeout_ms,
            max_stdout,
            max_stderr,
        )
    }

    #[allow(dead_code)]
    pub fn cancel(session_id: &str) -> ControlDisposition {
        cancel_active_turn(DRIVER_ID, session_id)
    }

    #[cfg(test)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn licoup_agent_adapter_sdk::replay::FrameReplay>, String> {
        replay_arm_with_dialect(ADAPTER_ID, dialect_registration(), adapter_id, scenario)
    }
}

pub(crate) mod factory {
    use super::*;
    use licoup_agent_adapter_sdk::adapters::AdapterContract;
    use licoup_agent_adapter_sdk::port::ParserRegistration;
    use licoup_agent_drivers::acp_driver_runtime::{ControlDisposition, cancel_active_turn};

    pub const ADAPTER_ID: &str = "factory";
    pub const DRIVER_ID: &str = "factory-acp";
    pub const ERROR_PREFIX: &str = "factory_acp";
    pub const RUNTIME_PROTOCOL: &str = "factory-acp-v1-stdio-ndjson";
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = "factory.acp.v1";
    const ADMISSION_REFUSAL_CODE: &str = "factory_acp_execution_not_admitted";
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);

    pub const DRIVER: AcpDriverSpec = acp_driver_from_launch(
        DRIVER_ID,
        ERROR_PREFIX,
        RUNTIME_PROTOCOL,
        a4aa_factory::ACP_LAUNCH,
    );

    fn completed_transitions(output: &str) -> Vec<Transition> {
        build_completed_transitions("factory:reply", output, true)
    }

    pub const fn dialect_registration() -> AcpParserRegistration {
        standard_acp_dialect(DRIVER_ID, completed_transitions, build_failed_transitions)
    }

    pub fn capability_probe(
        executable: &str,
        cwd: &Path,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> Result<CapabilityProbe, ProtocolFailure> {
        admitted_capability_probe(
            DRIVER,
            ADMISSION_REFUSAL_CODE,
            executable,
            cwd,
            timeout_ms,
            max_stdout,
            max_stderr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        executable: &str,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        admitted_execute(
            DRIVER,
            ADMISSION_REFUSAL_CODE,
            executable,
            params,
            prompt,
            session_id,
            cwd,
            timeout_ms,
            max_stdout,
            max_stderr,
        )
    }

    #[allow(dead_code)]
    pub fn cancel(session_id: &str) -> ControlDisposition {
        cancel_active_turn(DRIVER_ID, session_id)
    }

    #[cfg(test)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn licoup_agent_adapter_sdk::replay::FrameReplay>, String> {
        replay_arm_with_dialect(ADAPTER_ID, dialect_registration(), adapter_id, scenario)
    }
}

pub(crate) mod kimi_code {
    use super::*;
    use licoup_agent_adapter_sdk::adapters::AdapterContract;
    use licoup_agent_adapter_sdk::port::ParserRegistration;
    use licoup_agent_drivers::acp_driver_runtime::{ControlDisposition, cancel_active_turn};

    pub const ADAPTER_ID: &str = "kimi-code";
    pub const DRIVER_ID: &str = "kimi-code-acp";
    pub const ERROR_PREFIX: &str = "kimi_code_acp";
    pub const RUNTIME_PROTOCOL: &str = "kimi-code-acp-v1-stdio-ndjson";
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = "kimi-code.acp.v1";
    const ADMISSION_REFUSAL_CODE: &str = "kimi_code_acp_execution_not_admitted";
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);

    pub const DRIVER: AcpDriverSpec = acp_driver_from_launch(
        DRIVER_ID,
        ERROR_PREFIX,
        RUNTIME_PROTOCOL,
        a4aa_kimi_code::ACP_LAUNCH,
    );

    fn completed_transitions(output: &str) -> Vec<Transition> {
        build_completed_transitions("kimi-code:reply", output, true)
    }

    pub const fn dialect_registration() -> AcpParserRegistration {
        standard_acp_dialect(DRIVER_ID, completed_transitions, build_failed_transitions)
    }

    pub fn capability_probe(
        executable: &str,
        cwd: &Path,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> Result<CapabilityProbe, ProtocolFailure> {
        admitted_capability_probe(
            DRIVER,
            ADMISSION_REFUSAL_CODE,
            executable,
            cwd,
            timeout_ms,
            max_stdout,
            max_stderr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        executable: &str,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        admitted_execute(
            DRIVER,
            ADMISSION_REFUSAL_CODE,
            executable,
            params,
            prompt,
            session_id,
            cwd,
            timeout_ms,
            max_stdout,
            max_stderr,
        )
    }

    pub fn cancel(session_id: &str) -> ControlDisposition {
        cancel_active_turn(DRIVER_ID, session_id)
    }

    #[cfg(test)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn licoup_agent_adapter_sdk::replay::FrameReplay>, String> {
        replay_arm_with_dialect(ADAPTER_ID, dialect_registration(), adapter_id, scenario)
    }
}
