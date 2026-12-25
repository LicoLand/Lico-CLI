//! Host runtime bridges for gateway-attached vendor adapters (`hermes` and
//! `openclaw`) over `a4aa-hermes` and `a4aa-open-claw`.

use lico_agent_adapter_sdk::Transition;
use lico_agent_adapter_sdk::adapters::AdapterContract;
use lico_agent_adapter_sdk::port::{DurableIdentityRequest, ExecutionOutcome, ParserRegistration};
use lico_agent_adapter_sdk::replay::{FrameReplay, RecordedFrame};
use lico_foundation::platform::process_supervisor::{
    BoundedStdinWriter, IO_THREAD_EXIT_GRACE, SupervisedChild, TransportFinishFailure,
    configure_untrusted_agent_command, finish_protocol_transport, join_bounded,
};
use serde_json::{Value, json};
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::with_capacity(max_bytes.min(8192));
    let mut buffer = [0u8; 8192];
    let mut total = 0usize;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return (kept, total > max_bytes),
            Ok(read) => {
                let remaining = max_bytes.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..read.min(remaining)]);
                total = total.saturating_add(read);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return (kept, true),
        }
    }
}

fn first_nonempty_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn run_probe_command(
    executable: &str,
    args: &[&str],
    timeout_ms: u64,
    max_output: usize,
    drain_stderr_stream: bool,
) -> Result<Vec<u8>, ()> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if drain_stderr_stream {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    crate::platform::user_shell_environment::apply_to_command(&mut command);
    configure_untrusted_agent_command(&mut command);
    let mut child = SupervisedChild::spawn(&mut command).map_err(|_| ())?;
    let Some(stdout) = child.stdout() else {
        let _ = child.terminate_tree();
        return Err(());
    };
    let stderr_handle = if drain_stderr_stream {
        let Some(stderr) = child.stderr() else {
            let _ = child.terminate_tree();
            return Err(());
        };
        Some(thread::spawn(move || {
            crate::platform::acp_session_transport::drain_bounded(stderr, max_output)
        }))
    } else {
        None
    };
    let stdout_handle = thread::spawn(move || read_bounded(stdout, max_output));
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !stdout_handle.is_finished() && Instant::now() < deadline {
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    let timed_out = !stdout_handle.is_finished();
    let status = child.terminate_tree().map_err(|_| ())?;
    let stdout = join_bounded(stdout_handle, IO_THREAD_EXIT_GRACE).map_err(|_| ())?;
    let stderr_truncated = match stderr_handle {
        Some(handle) => join_bounded(handle, IO_THREAD_EXIT_GRACE).map_err(|_| ())?,
        None => false,
    };
    if timed_out || !status.is_some_and(|value| value.success()) || stdout.1 || stderr_truncated {
        return Err(());
    }
    Ok(stdout.0)
}

pub mod hermes {
    use super::*;
    use a4aa_hermes::tui_gateway::{
        self, GatewayEvent, GatewayFailureKind, GatewayFrame, GatewaySessionDetail,
        GatewaySessionSummary, GatewayWireError,
    };
    use anyhow::{Result, anyhow};
    use lico_agent_drivers::acp_session_transport::{
        self, AcpSessionDriverSpec, CapabilityProbe, ControlDisposition, EffectiveSettings,
        ProtocolFailure, RunResult, TransportEvent, read_protocol_messages, write_message,
    };
    use lico_agent_drivers::{
        AcpParserRegistration, ProtocolClientRequest, ProtocolPermissionRequest,
    };
    use lico_agent_targets::platform::virtual_machine::{
        SshRuntimeConnection, is_valid_guest_working_directory,
    };
    use lico_conversation::{TurnEvent as CanonicalTurnEvent, TurnState as CanonicalTurnState};
    use lico_foundation::core::acp::{
        self, AcpInitializeResponse, AcpSessionUpdate, AcpStopReason,
    };
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;
    use uuid::Uuid;

    pub const ADAPTER_ID: &str = "hermes";
    pub const FRAMING: &str = "stdio-jsonrpc-acp";
    pub const DRIVER_ID: &str = a4aa_hermes::DRIVER_ID;
    pub const RUNTIME_PROTOCOL: &str = a4aa_hermes::RUNTIME_PROTOCOL;
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = a4aa_hermes::PROTOCOL_FORMAT;
    pub const TUI_GATEWAY_RUNTIME_PROTOCOL: &str = tui_gateway::RUNTIME_PROTOCOL;
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration =
        ParserRegistration::new(CONTRACT, execution_transitions, no_identity);

    const HERMES_SESSION_DRIVER: AcpSessionDriverSpec =
        AcpSessionDriverSpec::new(DRIVER_ID, a4aa_hermes::ACP_LAUNCH.spawn_args)
            .with_runtime_id(ADAPTER_ID);

    const GATEWAY_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
    const MAX_GATEWAY_STDERR_BYTES: usize = 512 * 1024;

    pub fn execution_transitions(outcome: &ExecutionOutcome<'_>) -> Vec<Transition> {
        let steps = match outcome.failure {
            Some(failure) => {
                a4aa_hermes::failed_wire_steps(failure.code, failure.stage, failure.message)
            }
            None => a4aa_hermes::completed_wire_steps(outcome.output),
        };
        super::super::wire_steps_to_transitions(steps)
    }

    pub fn no_identity(_: &DurableIdentityRequest<'_>) -> bool {
        false
    }

    fn decode_frame(line: &[u8]) -> std::result::Result<Value, acp::AcpError> {
        acp::decode_json_line(line)
    }

    fn is_notification(message: &Value) -> bool {
        message.get("method").is_some() && message.get("id").is_none()
    }

    fn response_id_matches(message: &Value, expected: i64) -> bool {
        message.get("id").is_some_and(|id| {
            id.as_i64() == Some(expected)
                || id
                    .as_str()
                    .is_some_and(|value| value == expected.to_string())
        })
    }

    fn response_is_error(message: &Value) -> bool {
        message.get("error").is_some()
    }

    fn session_update(
        message: &Value,
        expected_session_id: Option<&str>,
    ) -> std::result::Result<AcpSessionUpdate, acp::AcpError> {
        acp::validate_session_update(message, expected_session_id)
    }

    fn prompt_stop_reason(
        message: &Value,
        request_id: i64,
    ) -> std::result::Result<AcpStopReason, acp::AcpError> {
        acp::validate_prompt_response(message, request_id).map(|response| response.stop_reason)
    }

    fn initialize_response(
        line: &[u8],
        request_id: i64,
    ) -> std::result::Result<Option<AcpInitializeResponse>, acp::AcpError> {
        let frame = decode_frame(line)?;
        if !response_id_matches(&frame, request_id) {
            return Ok(None);
        }
        acp::validate_initialize_response(&frame, request_id).map(Some)
    }

    fn no_client_request(_: &Value) -> Option<ProtocolClientRequest> {
        None
    }

    fn permission_request(message: &Value) -> Option<ProtocolPermissionRequest> {
        let parsed = a4aa_hermes::parse_permission_request(message)?;
        Some(ProtocolPermissionRequest {
            id: parsed.id,
            method: parsed.method,
            session_id: parsed.session_id,
            display_summary: parsed.display_summary,
            option_id: parsed.option_id,
            requested_tools: parsed.requested_tools,
        })
    }

    fn completed_transitions(output: &str) -> Vec<Transition> {
        super::super::wire_steps_to_transitions(a4aa_hermes::completed_wire_steps(output))
    }

    fn failed_transitions(code: &str, stage: &str, message: &str) -> Vec<Transition> {
        super::super::wire_steps_to_transitions(a4aa_hermes::failed_wire_steps(
            code, stage, message,
        ))
    }

    pub const fn dialect_registration() -> AcpParserRegistration {
        AcpParserRegistration {
            driver_id: DRIVER_ID,
            decode_frame,
            is_notification,
            response_id_matches,
            response_is_error,
            session_update,
            prompt_stop_reason,
            initialize_response,
            client_request: no_client_request,
            permission_request,
            completed_transitions,
            failed_transitions,
        }
    }

    pub fn capability_probe(
        executable: &str,
        timeout_ms: u64,
        max_output: usize,
    ) -> CapabilityProbe {
        let (check_args, expected_marker) = a4aa_hermes::ACP_LAUNCH
            .readiness_check
            .unwrap_or((&["acp", "--check"], "ACP check OK"));
        let Ok(check) = run_probe_command(executable, check_args, timeout_ms, max_output, true)
        else {
            return CapabilityProbe {
                error_code: Some("hermes_acp_probe_failed"),
                ..CapabilityProbe::default()
            };
        };
        let version = run_probe_command(
            executable,
            &["acp", "--version"],
            timeout_ms,
            max_output,
            true,
        )
        .ok();
        let supported = String::from_utf8_lossy(&check).contains(expected_marker);
        let version = version.as_deref().and_then(first_nonempty_line);
        CapabilityProbe {
            available: true,
            supported,
            version,
            error_code: (!supported).then_some("hermes_acp_capability_missing"),
            supports_streaming: true,
            supports_tools: true,
            supports_approvals: true,
            supports_model_override: true,
            supports_reasoning_override: false,
        }
    }

    pub use capability_probe as probe;

    #[allow(clippy::too_many_arguments)]
    pub fn execute_acp_with_connection(
        executable: &str,
        runtime_connection: Option<&SshRuntimeConnection>,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        acp_session_transport::execute(
            HERMES_SESSION_DRIVER,
            executable,
            runtime_connection,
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
        acp_session_transport::cancel(HERMES_SESSION_DRIVER, session_id)
    }

    pub fn cleanup_session(session_id: &str) -> ControlDisposition {
        acp_session_transport::cleanup_session(HERMES_SESSION_DRIVER, session_id)
    }

    struct GatewayClient {
        child: SupervisedChild,
        stdin: BoundedStdinWriter,
        receiver: Receiver<TransportEvent>,
        stdout_handle: Option<thread::JoinHandle<()>>,
        stderr_handle: Option<thread::JoinHandle<()>>,
        stderr_truncated: Arc<AtomicBool>,
        observed_stdout_bytes: usize,
        max_stdout_bytes: Option<usize>,
        next_request_id: i64,
        finished: bool,
    }

    impl GatewayClient {
        fn connect(
            connection: &SshRuntimeConnection,
            max_stdout_bytes: Option<usize>,
            max_stderr_bytes: usize,
        ) -> std::result::Result<Self, GatewayFailureKind> {
            let mut command = connection
                .launch_hermes_tui_gateway_command()
                .map_err(|_| GatewayFailureKind::Start)?;
            crate::platform::user_shell_environment::apply_to_command(&mut command);
            lico_foundation::platform::process_supervisor::launch_context::McpLaunchScope::default(
            )
            .apply(&mut command);
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child =
                SupervisedChild::spawn(&mut command).map_err(|_| GatewayFailureKind::Start)?;
            let stdout = child.stdout().ok_or(GatewayFailureKind::Pipe)?;
            let stderr = child.stderr().ok_or(GatewayFailureKind::Pipe)?;
            let stdin = child.stdin().ok_or(GatewayFailureKind::Pipe)?;
            let stdin = BoundedStdinWriter::new(stdin);
            let (sender, receiver) = mpsc::channel();
            let stdout_handle =
                thread::spawn(move || read_protocol_messages(BufReader::new(stdout), sender));
            let stderr_truncated = Arc::new(AtomicBool::new(false));
            let stderr_flag = Arc::clone(&stderr_truncated);
            let stderr_handle = thread::spawn(move || {
                acp_session_transport::drain_stderr(stderr, max_stderr_bytes, stderr_flag.as_ref())
            });
            Ok(Self {
                child,
                stdin,
                receiver,
                stdout_handle: Some(stdout_handle),
                stderr_handle: Some(stderr_handle),
                stderr_truncated,
                observed_stdout_bytes: 0,
                max_stdout_bytes,
                next_request_id: 1,
                finished: false,
            })
        }

        fn next_id(&mut self) -> i64 {
            let id = self.next_request_id;
            self.next_request_id = self.next_request_id.saturating_add(1);
            id
        }

        fn wait_ready(
            &mut self,
            deadline: Option<Instant>,
        ) -> std::result::Result<(), GatewayFailureKind> {
            let message = self.next_message(deadline)?;
            match tui_gateway::classify_frame(&message) {
                Ok(GatewayFrame::GatewayReady) => Ok(()),
                _ => Err(GatewayFailureKind::InvalidMessage),
            }
        }

        fn request<F>(
            &mut self,
            request_id: i64,
            envelope: Value,
            deadline: Option<Instant>,
            mut observe: F,
        ) -> std::result::Result<Value, GatewayFailureKind>
        where
            F: FnMut(&Value) -> std::result::Result<(), GatewayFailureKind>,
        {
            write_message(&mut self.stdin, &envelope).map_err(|_| GatewayFailureKind::Write)?;
            loop {
                let message = self.next_message(deadline)?;
                match tui_gateway::classify_frame(&message) {
                    Ok(GatewayFrame::Response { id, result })
                        if id.as_i64() == Some(request_id) =>
                    {
                        return Ok(result);
                    }
                    Ok(GatewayFrame::RpcError { id, .. }) if id.as_i64() == Some(request_id) => {
                        return Err(GatewayFailureKind::Rpc);
                    }
                    Ok(GatewayFrame::Response { .. } | GatewayFrame::RpcError { .. }) => {
                        return Err(GatewayFailureKind::InvalidMessage);
                    }
                    Ok(GatewayFrame::GatewayReady | GatewayFrame::Event(_)) => {
                        observe(&message)?;
                    }
                    Err(_) => return Err(GatewayFailureKind::InvalidMessage),
                }
            }
        }

        fn next_message(
            &mut self,
            deadline: Option<Instant>,
        ) -> std::result::Result<Value, GatewayFailureKind> {
            loop {
                self.stdin
                    .check_health()
                    .map_err(|_| GatewayFailureKind::Write)?;
                let wait = match deadline {
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(GatewayFailureKind::Timeout);
                        }
                        (deadline - now).min(PROCESS_POLL_INTERVAL)
                    }
                    None => PROCESS_POLL_INTERVAL,
                };
                match self.receiver.recv_timeout(wait) {
                    Ok(TransportEvent::Message { message, bytes }) => {
                        if let Some(max_stdout_bytes) = self.max_stdout_bytes {
                            self.observed_stdout_bytes =
                                self.observed_stdout_bytes.saturating_add(bytes);
                            if self.observed_stdout_bytes > max_stdout_bytes {
                                return Err(GatewayFailureKind::OutputLimit);
                            }
                        }
                        return Ok(message);
                    }
                    Ok(TransportEvent::InvalidJson) => return Err(GatewayFailureKind::InvalidJson),
                    Ok(TransportEvent::LineLimitExceeded) => {
                        return Err(GatewayFailureKind::OutputLimit);
                    }
                    Ok(TransportEvent::StdoutReadFailed) => return Err(GatewayFailureKind::Read),
                    Ok(TransportEvent::StdoutClosed) | Err(RecvTimeoutError::Disconnected) => {
                        return Err(GatewayFailureKind::Exited);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        }

        fn finish(&mut self) -> std::result::Result<(), GatewayFailureKind> {
            if self.finished {
                return Ok(());
            }
            self.finished = true;
            let stdout_handle = self
                .stdout_handle
                .take()
                .ok_or(GatewayFailureKind::Cleanup)?;
            let stderr_handle = self
                .stderr_handle
                .take()
                .ok_or(GatewayFailureKind::Cleanup)?;
            let cleanup = finish_protocol_transport(
                &mut self.child,
                &mut self.stdin,
                stdout_handle,
                stderr_handle,
            );
            if cleanup == Err(TransportFinishFailure::Lifecycle) {
                return Err(GatewayFailureKind::Cleanup);
            }
            if self.stderr_truncated.load(Ordering::Relaxed) {
                return Err(GatewayFailureKind::OutputLimit);
            }
            if cleanup == Err(TransportFinishFailure::StdinWrite) {
                return Err(GatewayFailureKind::Write);
            }
            Ok(())
        }
    }

    impl Drop for GatewayClient {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }

    struct GatewayConfig {
        prompt: String,
        requested_session_id: String,
        cwd: String,
        model: Option<String>,
        turn_id: String,
    }

    impl GatewayConfig {
        fn from_params(
            params: &Value,
            prompt: &str,
            session_id: &str,
            cwd: Option<&Path>,
        ) -> std::result::Result<Self, ProtocolFailure> {
            if prompt.trim().is_empty() {
                return Err(ProtocolFailure::new(
                    "hermes_empty_prompt",
                    "Hermes Agent requires a non-empty message.",
                    "request/validate",
                ));
            }
            if text_param(params, &["reasoningEffort", "reasoning_effort"]).is_some() {
                return Err(ProtocolFailure::new(
                    "hermes_gateway_reasoning_override_unsupported",
                    "Hermes Gateway does not expose a per-turn reasoning-effort override in LicoUp.",
                    "capability/reasoning",
                ));
            }
            if explicit_value(params, &["sandbox", "sandboxMode"]).is_some() {
                return Err(ProtocolFailure::new(
                    "hermes_gateway_sandbox_override_unsupported",
                    "Hermes Gateway inherits the native sandbox configuration.",
                    "capability/sandbox",
                ));
            }
            if explicit_value(params, &["approvalPolicy", "approval_policy"]).is_some() {
                return Err(ProtocolFailure::new(
                    "hermes_gateway_approval_override_unsupported",
                    "Hermes Gateway interaction requests require an explicit client response.",
                    "capability/approval",
                ));
            }
            let cwd = cwd
                .filter(|path| is_valid_guest_working_directory(path))
                .map(|path| path.to_string_lossy().to_string())
                .ok_or_else(|| {
                    ProtocolFailure::new(
                        "hermes_gateway_absolute_cwd_required",
                        "Hermes Gateway requires an absolute guest working directory.",
                        "request/validate",
                    )
                })?;
            Ok(Self {
                prompt: prompt.to_string(),
                requested_session_id: session_id.trim().to_string(),
                cwd,
                model: text_param(params, &["model", "modelId"]),
                turn_id: Uuid::new_v4().to_string(),
            })
        }
    }

    struct GatewayOutcome {
        output: String,
        events: Vec<Value>,
        session_id: String,
        model: Option<String>,
    }

    struct TurnObservation {
        live_session_id: String,
        durable_session_id: String,
        turn_id: String,
        output: String,
        events: Vec<Value>,
        model: Option<String>,
        max_output_bytes: Option<usize>,
        state: CanonicalTurnState,
    }

    impl TurnObservation {
        fn new(
            live_session_id: String,
            durable_session_id: String,
            turn_id: String,
            model: Option<String>,
            max_output_bytes: Option<usize>,
        ) -> Self {
            Self {
                live_session_id,
                durable_session_id,
                turn_id,
                output: String::new(),
                events: Vec::new(),
                model,
                max_output_bytes,
                state: CanonicalTurnState::Pending,
            }
        }

        fn observe(&mut self, message: &Value) -> std::result::Result<(), GatewayFailureKind> {
            let frame = tui_gateway::classify_frame(message)
                .map_err(|_| GatewayFailureKind::InvalidMessage)?;
            let GatewayFrame::Event(event) = frame else {
                return Err(GatewayFailureKind::InvalidMessage);
            };
            let event_session = match &event {
                GatewayEvent::MessageDelta { session_id, .. }
                | GatewayEvent::MessageComplete { session_id, .. }
                | GatewayEvent::TurnError { session_id, .. }
                | GatewayEvent::InteractionRequest { session_id, .. }
                | GatewayEvent::SessionInfo { session_id, .. }
                | GatewayEvent::ToolEvent { session_id, .. }
                | GatewayEvent::Other { session_id, .. } => session_id.as_deref(),
            };
            if let Some(session_id) = event_session
                && session_id != self.live_session_id
            {
                return Err(GatewayFailureKind::InvalidMessage);
            }
            match event {
                GatewayEvent::InteractionRequest { .. } => {
                    self.ensure_started()?;
                    self.report(CanonicalTurnEvent::WaitForHuman)?;
                    Err(GatewayFailureKind::Interaction)
                }
                GatewayEvent::MessageDelta { text, .. } => {
                    self.ensure_started()?;
                    if self
                        .max_output_bytes
                        .is_some_and(|limit| self.output.len().saturating_add(text.len()) > limit)
                    {
                        return Err(GatewayFailureKind::OutputLimit);
                    }
                    self.output.push_str(&text);
                    crate::platform::turn_event_emit::emit_agent_message_chunk(
                        &self.durable_session_id,
                        &self.turn_id,
                        &text,
                    );
                    Ok(())
                }
                GatewayEvent::MessageComplete { text, status, .. } => {
                    self.ensure_started()?;
                    if status.as_deref() == Some("error") {
                        self.report(CanonicalTurnEvent::Fail)?;
                        return Err(GatewayFailureKind::Rpc);
                    }
                    if let Some(text) = text
                        && !text.is_empty()
                    {
                        if self
                            .max_output_bytes
                            .is_some_and(|limit| text.len() > limit)
                        {
                            return Err(GatewayFailureKind::OutputLimit);
                        }
                        self.output = text;
                    }
                    self.report(CanonicalTurnEvent::Succeed)?;
                    Ok(())
                }
                GatewayEvent::TurnError { .. } => {
                    self.report(CanonicalTurnEvent::Fail)?;
                    Err(GatewayFailureKind::Rpc)
                }
                GatewayEvent::SessionInfo { model, .. } => {
                    if let Some(model) = model {
                        self.model = Some(model);
                    }
                    Ok(())
                }
                GatewayEvent::ToolEvent {
                    kind,
                    tool_name,
                    tool_call_id,
                    is_error,
                    ..
                } => {
                    self.events.push(json!({
                        "type": kind,
                        "toolName": tool_name,
                        "toolCallId": tool_call_id,
                        "isError": is_error,
                    }));
                    Ok(())
                }
                GatewayEvent::Other { .. } => Ok(()),
            }
        }

        fn ensure_started(&mut self) -> std::result::Result<(), GatewayFailureKind> {
            match self.state {
                CanonicalTurnState::Pending | CanonicalTurnState::Claimed => {
                    self.report(CanonicalTurnEvent::Start)
                }
                CanonicalTurnState::Running => Ok(()),
                CanonicalTurnState::WaitingForHuman => self.report(CanonicalTurnEvent::Resume),
                CanonicalTurnState::Succeeded
                | CanonicalTurnState::Failed
                | CanonicalTurnState::Interrupted
                | CanonicalTurnState::Cancelled => Ok(()),
            }
        }

        fn report(
            &mut self,
            event: CanonicalTurnEvent,
        ) -> std::result::Result<(), GatewayFailureKind> {
            self.state = self
                .state
                .transition(event)
                .map_err(|_| GatewayFailureKind::InvalidMessage)?;
            Ok(())
        }
    }

    fn wire_error_to_protocol(
        error: GatewayWireError,
        session_id: Option<&str>,
        turn_id: Option<&str>,
    ) -> ProtocolFailure {
        let mut failure = ProtocolFailure::new(error.code, error.message, error.stage);
        failure.session_id = session_id.map(str::to_owned);
        failure.turn_id = turn_id.map(str::to_owned);
        failure
    }

    fn transport_failure(
        failure: GatewayFailureKind,
        session_id: Option<&str>,
        turn_id: Option<&str>,
    ) -> ProtocolFailure {
        let (message, stage) = match failure {
            GatewayFailureKind::Start => ("Hermes Gateway could not be started.", "process/start"),
            GatewayFailureKind::Pipe => (
                "Hermes Gateway protocol pipes are unavailable.",
                "process/start",
            ),
            GatewayFailureKind::Write => (
                "Hermes Gateway stopped accepting protocol messages.",
                "protocol/write",
            ),
            GatewayFailureKind::Timeout => (
                "Hermes Gateway timed out before the operation completed.",
                "protocol/wait",
            ),
            GatewayFailureKind::InvalidJson | GatewayFailureKind::InvalidMessage => (
                "Hermes Gateway returned an invalid protocol message.",
                "protocol/read",
            ),
            GatewayFailureKind::OutputLimit => (
                "Hermes Gateway exceeded the configured protocol output limit.",
                "protocol/read",
            ),
            GatewayFailureKind::Read => (
                "Hermes Gateway protocol output could not be read.",
                "protocol/read",
            ),
            GatewayFailureKind::Exited => (
                "Hermes Gateway exited before the operation completed.",
                "process/exit",
            ),
            GatewayFailureKind::Rpc => (
                "Hermes Gateway could not complete the requested operation.",
                "protocol/rpc",
            ),
            GatewayFailureKind::Interaction => (
                "Hermes Agent requires explicit user interaction before this turn can continue.",
                "server/request",
            ),
            GatewayFailureKind::Cleanup => (
                "Hermes Gateway process cleanup could not be completed safely.",
                "process/cleanup",
            ),
        };
        let mut out = ProtocolFailure::new(failure.code(), message, stage);
        out.session_id = session_id.map(str::to_owned);
        out.turn_id = turn_id.map(str::to_owned);
        if failure == GatewayFailureKind::Timeout {
            out.turn_status = Some("timeout".to_owned());
        }
        if failure == GatewayFailureKind::Interaction {
            out.user_interaction_required = true;
            out.request_method = Some("hermes.gateway.interaction".to_owned());
        }
        out
    }

    fn run_gateway_turn(
        client: &mut GatewayClient,
        config: &GatewayConfig,
        deadline: Option<Instant>,
        max_output_bytes: Option<usize>,
    ) -> std::result::Result<GatewayOutcome, ProtocolFailure> {
        client
            .wait_ready(deadline)
            .map_err(|failure| transport_failure(failure, None, Some(&config.turn_id)))?;
        let open_id = client.next_id();
        let open_req = if config.requested_session_id.is_empty() {
            tui_gateway::session_create_request(
                open_id,
                &config.cwd,
                "desktop",
                config.model.as_deref(),
                true,
            )
        } else {
            tui_gateway::session_resume_request(
                open_id,
                &config.requested_session_id,
                "desktop",
                false,
                true,
            )
        };
        let open_res = client
            .request(
                open_id,
                open_req,
                deadline,
                |message| match tui_gateway::classify_frame(message) {
                    Ok(GatewayFrame::Event(GatewayEvent::InteractionRequest { .. })) => {
                        Err(GatewayFailureKind::Interaction)
                    }
                    Ok(GatewayFrame::Event(_)) => Ok(()),
                    _ => Err(GatewayFailureKind::InvalidMessage),
                },
            )
            .map_err(|failure| {
                transport_failure(
                    failure,
                    (!config.requested_session_id.is_empty())
                        .then_some(config.requested_session_id.as_str()),
                    Some(&config.turn_id),
                )
            })?;
        let requested = (!config.requested_session_id.is_empty())
            .then_some(config.requested_session_id.as_str());
        let opened = tui_gateway::parse_open_response(requested, &open_res)
            .map_err(|err| wire_error_to_protocol(err, requested, Some(&config.turn_id)))?;

        let mut turn = TurnObservation::new(
            opened.live_session_id,
            opened.durable_session_id,
            config.turn_id.clone(),
            opened.model,
            max_output_bytes,
        );
        crate::platform::turn_event_emit::emit_turn_event(
            "dispatch.turn.bound",
            &turn.durable_session_id,
            &turn.turn_id,
            json!({"nativeSteer": false}),
        );
        let prompt_id = client.next_id();
        let prompt_req =
            tui_gateway::prompt_submit_request(prompt_id, &turn.live_session_id, &config.prompt);
        let prompt_res = client
            .request(prompt_id, prompt_req, deadline, |message| {
                turn.observe(message)
            })
            .map_err(|failure| {
                transport_failure(failure, Some(&turn.durable_session_id), Some(&turn.turn_id))
            })?;
        tui_gateway::parse_prompt_submit_status(&prompt_res).map_err(|err| {
            wire_error_to_protocol(err, Some(&turn.durable_session_id), Some(&turn.turn_id))
        })?;
        turn.ensure_started().map_err(|failure| {
            transport_failure(failure, Some(&turn.durable_session_id), Some(&turn.turn_id))
        })?;
        while !turn.state.is_terminal() {
            let message = client.next_message(deadline).map_err(|failure| {
                transport_failure(failure, Some(&turn.durable_session_id), Some(&turn.turn_id))
            })?;
            turn.observe(&message).map_err(|failure| {
                transport_failure(failure, Some(&turn.durable_session_id), Some(&turn.turn_id))
            })?;
        }
        if turn.output.trim().is_empty() {
            let mut err = ProtocolFailure::new(
                "hermes_gateway_final_message_missing",
                "Hermes Gateway completed without a final assistant message.",
                "prompt/complete",
            );
            err.session_id = Some(turn.durable_session_id);
            err.turn_id = Some(turn.turn_id);
            return Err(err);
        }
        let close_id = client.next_id();
        let close_req = tui_gateway::session_close_request(close_id, &turn.live_session_id);
        let close_res = client
            .request(close_id, close_req, deadline, |_| Ok(()))
            .map_err(|failure| {
                transport_failure(failure, Some(&turn.durable_session_id), Some(&turn.turn_id))
            })?;
        tui_gateway::parse_session_close_result(&close_res).map_err(|err| {
            wire_error_to_protocol(err, Some(&turn.durable_session_id), Some(&turn.turn_id))
        })?;
        crate::platform::turn_event_emit::emit_agent_message_completed(
            &turn.durable_session_id,
            &turn.turn_id,
            &turn.output,
        );
        Ok(GatewayOutcome {
            output: turn.output,
            events: turn.events,
            session_id: turn.durable_session_id,
            model: turn.model,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_tui_gateway(
        connection: &SshRuntimeConnection,
        params: &Value,
        prompt: &str,
        requested_session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        let started_at = timestamp();
        let config = match GatewayConfig::from_params(params, prompt, requested_session_id, cwd) {
            Ok(config) => config,
            Err(failure) => return RunResult::failed(failure, started_at, None, false, false),
        };
        let mut client = match GatewayClient::connect(connection, max_stdout, max_stderr) {
            Ok(client) => client,
            Err(failure) => {
                return RunResult::failed(
                    transport_failure(failure, None, Some(&config.turn_id)),
                    started_at,
                    None,
                    failure == GatewayFailureKind::OutputLimit,
                    false,
                );
            }
        };
        let deadline =
            (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
        let run = run_gateway_turn(&mut client, &config, deadline, max_stdout);
        if let Err(failure) = client.finish() {
            return RunResult::failed(
                transport_failure(
                    failure,
                    run.as_ref().ok().map(|outcome| outcome.session_id.as_str()),
                    Some(&config.turn_id),
                ),
                started_at,
                None,
                failure == GatewayFailureKind::OutputLimit,
                failure == GatewayFailureKind::OutputLimit,
            );
        }
        match run {
            Ok(outcome) => RunResult {
                ok: true,
                output: outcome.output,
                events: outcome.events,
                error: None,
                thread_id: outcome.session_id.clone(),
                session_id: outcome.session_id,
                turn_id: config.turn_id,
                turn_status: "end_turn".to_owned(),
                effective: EffectiveSettings {
                    cwd: Some(config.cwd),
                    model: outcome.model.or(config.model),
                    ..EffectiveSettings::default()
                },
                status_code: None,
                stdout_truncated: false,
                stderr_truncated: false,
                started_at,
            },
            Err(failure) => {
                let output_limit = failure.code == GatewayFailureKind::OutputLimit.code();
                RunResult::failed(failure, started_at, None, output_limit, false)
            }
        }
    }

    pub fn conversation_list_with_connection(
        params: &Value,
        connection: &SshRuntimeConnection,
    ) -> Result<Value> {
        if !connection.is_hermes_tui_gateway() {
            return Err(anyhow!("hermes_gateway_connection_required"));
        }
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let offset = unsigned_param(params, "offset").unwrap_or(0);
        let limit = unsigned_param(params, "limit")
            .unwrap_or(tui_gateway::MAX_PAGE_LIMIT)
            .clamp(1, tui_gateway::MAX_PAGE_LIMIT);
        let message_before = params
            .get("messageBefore")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if message_before.is_some() && session_id.is_none() {
            return Err(anyhow!(
                "native_history_message_page_requires_exact_session"
            ));
        }
        let message_limit = unsigned_param(params, "messageLimit").unwrap_or(50);
        if !(1..=100).contains(&message_limit) {
            return Err(anyhow!("native_history_message_limit_invalid"));
        }
        let deadline = Instant::now() + GATEWAY_REQUEST_TIMEOUT;
        let mut client = GatewayClient::connect(connection, None, MAX_GATEWAY_STDERR_BYTES)
            .map_err(|failure| anyhow!(failure.code()))?;
        client
            .wait_ready(Some(deadline))
            .map_err(|failure| anyhow!(failure.code()))?;

        let (sessions, has_more) = if let Some(session_id) = session_id {
            let req_id = client.next_id();
            let req =
                tui_gateway::session_resume_request(req_id, session_id, "desktop", true, false);
            let result = client
                .request(req_id, req, Some(deadline), |_| Ok(()))
                .map_err(|failure| anyhow!(failure.code()))?;
            let detail = tui_gateway::parse_session_detail_messages(
                session_id,
                &result,
                message_before,
                message_limit,
            )
            .map_err(|err| anyhow!(err.code))?;
            (
                vec![project_session_detail(
                    detail,
                    connection.working_directory(),
                )],
                false,
            )
        } else {
            let wanted = offset.saturating_add(limit).saturating_add(1);
            let mut requested = wanted.clamp(1, tui_gateway::MAX_PAGE_LIMIT);
            let result = loop {
                let req_id = client.next_id();
                let req = tui_gateway::session_list_request(req_id, requested);
                let result = client
                    .request(req_id, req, Some(deadline), |_| Ok(()))
                    .map_err(|failure| anyhow!(failure.code()))?;
                let count = result
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .ok_or_else(|| anyhow!("hermes_gateway_session_list_invalid"))?;
                if count >= wanted || count < requested {
                    break result;
                }
                let next = requested.saturating_add(tui_gateway::MAX_PAGE_LIMIT);
                if next <= requested {
                    return Err(anyhow!("hermes_gateway_session_list_no_progress"));
                }
                requested = next;
            };
            let (items, has_more) = tui_gateway::parse_session_list(&result, offset, limit)
                .map_err(|err| anyhow!(err.code))?;
            (
                items.into_iter().map(project_session_summary).collect(),
                has_more,
            )
        };
        client.finish().map_err(|failure| anyhow!(failure.code()))?;

        let returned = sessions.len();
        let total_sessions = offset
            .saturating_add(returned)
            .saturating_add(usize::from(has_more));
        Ok(json!({
            "ok": true,
            "schemaVersion": 2,
            "mode": "native-history",
            "scanMode": "browse",
            "importMode": "precise-adapter",
            "readOnly": true,
            "agentId": "hermes",
            "adapterId": "hermes",
            "adapterLabel": "Hermes Agent - CLI",
            "sessions": sessions,
            "page": {
                "offset": offset,
                "limit": limit,
                "returned": returned,
                "totalSessions": total_sessions,
                "hasMore": has_more
            },
            "sources": {
                "transport": "ssh-stdio",
                "protocol": RUNTIME_PROTOCOL,
                "filesSeen": 0,
                "directoryEntriesSeen": 0,
                "skipped": []
            }
        }))
    }

    fn project_session_summary(summary: GatewaySessionSummary) -> Value {
        let updated_at = epoch_timestamp(summary.started_at_unix);
        session_projection(
            &summary.id,
            &summary.title,
            &updated_at,
            "",
            summary.message_count,
            Vec::new(),
            None,
        )
    }

    fn project_session_detail(detail: GatewaySessionDetail, fallback_cwd: &str) -> Value {
        let updated_at = epoch_timestamp(detail.started_at_unix);
        let cwd = detail.cwd.unwrap_or_else(|| fallback_cwd.to_owned());
        let messages = detail
            .page
            .messages
            .into_iter()
            .map(|msg| {
                json!({
                    "id": msg.id,
                    "role": msg.role,
                    "text": msg.text,
                    "createdAt": "",
                    "layer": "thread"
                })
            })
            .collect();
        session_projection(
            &detail.session_id,
            &detail.title,
            &updated_at,
            &cwd,
            detail.page.total,
            messages,
            Some((
                detail.page.start,
                detail.page.end,
                detail.page.total,
                detail.page.has_earlier,
                detail.page.next_before,
            )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn session_projection(
        native_session_id: &str,
        title: &str,
        updated_at: &str,
        working_directory: &str,
        message_count: usize,
        messages: Vec<Value>,
        message_page: Option<(usize, usize, usize, bool, Option<String>)>,
    ) -> Value {
        let mut session = json!({
            "id": native_session_id,
            "agentId": "hermes",
            "adapterId": "hermes",
            "adapterLabel": "Hermes Agent - CLI",
            "sourceTool": "hermes",
            "sourceClient": "hermes",
            "sourceClientLabel": "Hermes Agent - CLI",
            "sourceLabel": "Virtual machine Hermes gateway",
            "sourceKind": "remote-hermes-gateway",
            "sourcePath": "",
            "nativeSessionId": native_session_id,
            "importMode": "precise-adapter",
            "title": title,
            "createdAt": updated_at,
            "updatedAt": updated_at,
            "workingDirectory": working_directory,
            "native": true,
            "readOnly": true,
            "exactResume": true,
            "messageCount": messages.len(),
            "sourceMessageCount": message_count,
            "messages": messages
        });
        if let Some((start, end, total, has_earlier, next_before)) = message_page {
            session["messagePage"] = json!({
                "start": start,
                "endExclusive": end,
                "returned": end - start,
                "total": total,
                "hasEarlier": has_earlier,
                "nextBefore": next_before,
            });
        }
        session
    }

    fn epoch_timestamp(seconds: Option<f64>) -> String {
        let Some(seconds) = seconds.filter(|value| value.is_finite() && *value >= 0.0) else {
            return String::new();
        };
        OffsetDateTime::from_unix_timestamp(seconds.floor() as i64)
            .ok()
            .and_then(|ts| ts.format(&Rfc3339).ok())
            .unwrap_or_default()
    }

    fn unsigned_param(params: &Value, key: &str) -> Option<usize> {
        params.get(key).and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str()?.trim().parse().ok())
                .and_then(|value| usize::try_from(value).ok())
        })
    }

    fn explicit_value<'a>(params: &'a Value, keys: &[&str]) -> Option<&'a Value> {
        keys.iter()
            .find_map(|key| params.get(*key))
            .filter(|value| !value.is_null())
    }

    fn text_param(params: &Value, keys: &[&str]) -> Option<String> {
        keys.iter()
            .find_map(|key| params.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    #[cfg(test)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> std::result::Result<Box<dyn FrameReplay>, String> {
        if adapter_id != ADAPTER_ID {
            return Err(format!(
                "no replayable parser is registered for adapter {adapter_id}"
            ));
        }
        let resuming = matches!(
            scenario,
            "native-resume" | "agent-error" | "streaming-interruption" | "user-cancel"
        );
        Ok(Box::new(HermesReplay::new(resuming)))
    }

    #[cfg(test)]
    struct HermesReplay {
        protocol: acp_session_transport::SessionProtocol,
    }

    #[cfg(test)]
    impl HermesReplay {
        fn new(resuming: bool) -> Self {
            Self {
                protocol: acp_session_transport::SessionProtocol::with_dialect(
                    acp_session_transport::ProtocolConfig {
                        prompt: "<REDACTED_CONTENT>".to_owned(),
                        requested_session_id: if resuming { "native-session" } else { "" }
                            .to_owned(),
                        cwd: "/workspace/synthetic-project".to_owned(),
                        model: None,
                        turn_id: "synthetic-turn".to_owned(),
                        mcp_servers: Vec::new(),
                    },
                    dialect_registration(),
                ),
            }
        }
    }

    #[cfg(test)]
    impl FrameReplay for HermesReplay {
        fn feed(&mut self, frame: &RecordedFrame) -> std::result::Result<Vec<Value>, String> {
            Ok(self
                .protocol
                .handle_frame(frame.payload.as_bytes())
                .effects
                .into_iter()
                .map(hermes_effect_projection)
                .collect())
        }
    }

    #[cfg(test)]
    fn hermes_effect_projection(effect: acp_session_transport::ProtocolEffect) -> Value {
        use acp_session_transport::ProtocolEffect;
        match effect {
            ProtocolEffect::Send(message) => json!({"effect": "send", "message": message}),
            ProtocolEffect::Complete(outcome) => json!({
                "effect": "complete",
                "output": outcome.output,
                "sessionId": outcome.session_id,
                "turnStatus": outcome.turn_status,
                "effective": {
                    "cwd": outcome.effective.cwd,
                    "model": outcome.effective.model,
                    "reasoningEffort": outcome.effective.reasoning_effort,
                    "sandbox": outcome.effective.sandbox,
                    "approvalPolicy": outcome.effective.approval_policy,
                },
                "events": outcome.events,
            }),
            ProtocolEffect::Fail(failure) => {
                let mut entry = json!({
                    "error": failure.code,
                    "message": failure.message,
                    "stage": failure.stage,
                    "userInteractionRequired": failure.user_interaction_required,
                });
                let fields = entry.as_object_mut().expect("projection object");
                if let Some(session_id) = failure.session_id.as_deref() {
                    fields.insert("sessionId".into(), json!(session_id));
                }
                if let Some(method) = failure.request_method.as_deref() {
                    fields.insert("requestMethod".into(), json!(method));
                }
                if let Some(status) = failure.turn_status.as_deref() {
                    fields.insert("turnStatus".into(), json!(status));
                }
                entry
            }
            ProtocolEffect::AwaitExternalApproval {
                request_id,
                display_summary,
                option_id,
                requested_tools,
            } => json!({
                "effect": "await_external_approval",
                "requestId": request_id,
                "displaySummary": display_summary,
                "optionId": option_id,
                "requestedTools": requested_tools,
            }),
        }
    }
}

pub mod openclaw {
    use super::*;
    use a4aa_open_claw::gateway::{
        self, OpenClawProtocol, ProtocolConfig, ProtocolEffect, ProtocolOutcome, ProtocolPhase,
        StreamUpdate,
    };
    use lico_agent_drivers::acp_driver_runtime::{
        ActiveAcpControl, ControlDisposition, cancel_active_turn,
    };
    use lico_agent_targets::platform::virtual_machine::SshRuntimeConnection;
    use lico_foundation::platform::raw_execution::{
        RawExecutionBinding, RawExecutionDirection, RawExecutionObserver, RawExecutionReader,
        RawExecutionScope,
    };
    use std::io::BufRead;
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    pub const ADAPTER_ID: &str = "openclaw";
    pub const FRAMING: &str = "gateway-jsonrpc-acp";
    pub const DRIVER_ID: &str = "openclaw-acp";
    pub const RUNTIME_PROTOCOL: &str = gateway::RUNTIME_PROTOCOL;
    #[allow(dead_code)]
    pub const PROTOCOL_FORMAT: &str = gateway::PROTOCOL_FORMAT;
    pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
    pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);

    pub use gateway::{
        DEFAULT_PORT, EffectiveSettings, GatewayEndpoint, ProtocolFailure, attach_mode,
    };

    #[derive(Clone, Debug, Default)]
    pub struct CapabilityProbe {
        pub available: bool,
        pub supported: bool,
        pub version: Option<String>,
        pub error_code: Option<&'static str>,
        pub supports_streaming: bool,
        pub supports_tools: bool,
        pub supports_approvals: bool,
        pub supports_reasoning: bool,
        pub supports_model_override: bool,
    }

    #[derive(Debug)]
    pub struct RunResult {
        pub ok: bool,
        pub output: String,
        pub transitions: Vec<Transition>,
        pub error: Option<ProtocolFailure>,
        pub session_id: String,
        pub thread_id: String,
        pub turn_id: String,
        pub turn_status: String,
        pub effective: EffectiveSettings,
        pub status_code: Option<i32>,
        pub stdout_truncated: bool,
        pub stderr_truncated: bool,
        pub started_at: String,
    }

    impl RunResult {
        fn failed(
            failure: ProtocolFailure,
            started_at: String,
            status_code: Option<i32>,
            stdout_truncated: bool,
            stderr_truncated: bool,
        ) -> Self {
            let session_id = failure.session_id.clone().unwrap_or_default();
            let transitions = super::super::wire_steps_to_transitions(gateway::failed_transitions(
                failure.code,
                failure.stage,
                failure.message,
            ));
            Self {
                ok: false,
                output: String::new(),
                transitions,
                error: Some(failure.clone()),
                thread_id: session_id.clone(),
                session_id,
                turn_id: failure.turn_id.clone().unwrap_or_default(),
                turn_status: failure.turn_status.clone().unwrap_or_default(),
                effective: EffectiveSettings::default(),
                status_code,
                stdout_truncated,
                stderr_truncated,
                started_at,
            }
        }
    }

    pub fn capability_probe(
        executable: &str,
        timeout_ms: u64,
        max_output: usize,
    ) -> CapabilityProbe {
        let Ok(help) = run_probe_command(
            executable,
            &["acp", "--help"],
            timeout_ms,
            max_output,
            false,
        ) else {
            return CapabilityProbe {
                error_code: Some("openclaw_acp_probe_failed"),
                ..CapabilityProbe::default()
            };
        };
        let version =
            run_probe_command(executable, &["--version"], timeout_ms, max_output, false).ok();
        let text = String::from_utf8_lossy(&help);
        let supported = text.contains("ACP") || text.contains("Gateway");
        CapabilityProbe {
            available: true,
            supported,
            version: version.as_deref().and_then(first_nonempty_line),
            error_code: (!supported).then_some("openclaw_acp_capability_missing"),
            supports_streaming: true,
            supports_tools: true,
            supports_approvals: true,
            supports_reasoning: true,
            supports_model_override: false,
        }
    }

    pub use capability_probe as probe;

    pub fn cancel(session_id: &str) -> ControlDisposition {
        cancel_active_turn(DRIVER_ID, session_id)
    }

    enum TransportEvent {
        Frame(Vec<u8>),
        StdoutLimitExceeded,
        StdoutReadFailed,
        StdoutClosed,
    }

    struct LaunchSpec {
        executable: String,
        args: Vec<String>,
        cwd: PathBuf,
        runtime_connection: Option<SshRuntimeConnection>,
    }

    impl LaunchSpec {
        fn spawn(&self) -> io::Result<SupervisedChild> {
            let mut command = match &self.runtime_connection {
                Some(connection) => connection
                    .launch_acp_command("openclaw")
                    .map_err(io::Error::other)?,
                None => {
                    let mut command = Command::new(&self.executable);
                    crate::platform::user_shell_environment::apply_to_command(&mut command);
                    command.args(&self.args).current_dir(&self.cwd);
                    if let Ok(token) = std::env::var("OPENCLAW_GATEWAY_TOKEN")
                        && !token.trim().is_empty()
                    {
                        command.env("OPENCLAW_GATEWAY_TOKEN", token);
                    }
                    command
                }
            };
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            lico_foundation::platform::process_supervisor::launch_context::McpLaunchScope::default(
            )
            .apply(&mut command);
            SupervisedChild::spawn(&mut command)
        }
    }

    fn resolve_gateway_endpoint(
        executable: &str,
        params: &Value,
    ) -> Result<GatewayEndpoint, ProtocolFailure> {
        if let Some(ws_url) = gateway::text_param(params, &["gatewayWsUrl", "gatewayUrl", "wsUrl"])
        {
            return Ok(explicit_gateway_endpoint(&ws_url));
        }
        crate::platform::openclaw_gateway::ensure_attach_endpoint(executable)
            .map(|endpoint| GatewayEndpoint {
                host: endpoint.host,
                port: endpoint.port,
                attach_url: endpoint.attach_url,
                ws_url: endpoint.ws_url,
            })
            .map_err(|error| {
                let code = error.to_string();
                let failure_code = if code.contains("openclaw_executable_missing") {
                    "openclaw_executable_missing"
                } else if code.contains("port_exhausted") {
                    "openclaw_gateway_port_exhausted"
                } else if code.contains("health_failed") {
                    "openclaw_gateway_health_failed"
                } else {
                    "openclaw_gateway_unavailable"
                };
                ProtocolFailure::new(
                    failure_code,
                    "OpenClaw Gateway is not available for attach.",
                    "gateway/ensure",
                )
            })
    }

    fn explicit_gateway_endpoint(ws_url: &str) -> GatewayEndpoint {
        let trimmed = ws_url.trim().to_string();
        let http = if trimmed.starts_with("ws://") {
            format!("http://{}", trimmed.trim_start_matches("ws://"))
        } else if trimmed.starts_with("wss://") {
            format!("https://{}", trimmed.trim_start_matches("wss://"))
        } else {
            trimmed.replace("ws://", "http://")
        };
        let port = http
            .rsplit(':')
            .next()
            .and_then(|value| value.trim_end_matches('/').parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);
        GatewayEndpoint {
            host: "127.0.0.1".to_string(),
            port,
            attach_url: http,
            ws_url: if trimmed.starts_with("ws") {
                trimmed
            } else {
                format!("ws://{}", trimmed.trim_start_matches("http://"))
            },
        }
    }

    fn write_openclaw_message(stdin: &mut BoundedStdinWriter, message: &Value) -> io::Result<()> {
        let bytes = gateway::encode_json_line(message)
            .map_err(|_| io::Error::other("openclaw acp encode failed"))?;
        if let Some(observer) = RawExecutionObserver::current() {
            observer.record_bytes("openclaw", RawExecutionDirection::Sent, &bytes);
        }
        stdin
            .enqueue(bytes)
            .map_err(|_| io::Error::other("native agent protocol write failed"))
    }

    fn read_protocol_messages<R: BufRead>(
        mut reader: R,
        max_bytes: Option<usize>,
        sender: Sender<TransportEvent>,
    ) {
        let mut total_bytes = 0usize;
        let mut line = Vec::new();
        loop {
            let available = match reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(_) => {
                    let _ = sender.send(TransportEvent::StdoutReadFailed);
                    return;
                }
            };
            if available.is_empty() {
                if !line.is_empty() && sender.send(TransportEvent::Frame(line.clone())).is_err() {
                    return;
                }
                let _ = sender.send(TransportEvent::StdoutClosed);
                return;
            }
            let consumed = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|index| index + 1)
                .unwrap_or(available.len());
            if max_bytes.is_some_and(|max| total_bytes.saturating_add(consumed) > max) {
                let _ = sender.send(TransportEvent::StdoutLimitExceeded);
                return;
            }
            let completed_line = available.get(consumed.saturating_sub(1)) == Some(&b'\n');
            line.extend_from_slice(&available[..consumed]);
            reader.consume(consumed);
            total_bytes += consumed;
            if completed_line {
                while matches!(line.last(), Some(b'\n' | b'\r')) {
                    line.pop();
                }
                if !line.is_empty() && sender.send(TransportEvent::Frame(line.clone())).is_err() {
                    return;
                }
                line.clear();
            }
        }
    }

    fn drain_stderr<R: Read>(mut stderr: R, max_bytes: usize, truncated: &AtomicBool) {
        let mut buffer = [0u8; 8192];
        let mut total_bytes = 0usize;
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
                Ok(read) => {
                    if let Some(observer) = RawExecutionObserver::current() {
                        observer.record_bytes(
                            "openclaw",
                            RawExecutionDirection::Stderr,
                            &buffer[..read],
                        );
                    }
                    total_bytes = total_bytes.saturating_add(read);
                    if total_bytes > max_bytes {
                        truncated.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    fn pipe_failure(
        child: &mut SupervisedChild,
        started_at: String,
        message: &'static str,
    ) -> RunResult {
        let failure = if child.terminate_tree().is_ok() {
            ProtocolFailure::new("openclaw_acp_pipe_failed", message, "process/start")
        } else {
            ProtocolFailure::new(
                "openclaw_acp_cleanup_failed",
                "OpenClaw ACP process cleanup could not be completed safely.",
                "process/cleanup",
            )
        };
        RunResult::failed(failure, started_at, None, false, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_connection(
        executable: &str,
        runtime_connection: Option<&SshRuntimeConnection>,
        local_mcp: impl FnOnce() -> Result<Vec<Value>, ProtocolFailure>,
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
        timeout_ms: u64,
        max_stdout: Option<usize>,
        max_stderr: usize,
    ) -> RunResult {
        let started_at = timestamp();
        let config = match if runtime_connection.is_some() {
            ProtocolConfig::from_params_without_local_mcp(params, prompt, session_id, cwd)
        } else {
            ProtocolConfig::from_params(params, prompt, session_id, cwd, local_mcp)
        } {
            Ok(config) => config
                .with_client_info("licoup", env!("CARGO_PKG_VERSION"))
                .with_client_title("LicoUp"),
            Err(failure) => return RunResult::failed(failure, started_at, None, false, false),
        };
        let launch = if let Some(runtime_connection) = runtime_connection {
            if let Some(session_key) = config.native_session_key.as_deref() {
                crate::platform::turn_event_emit::emit_turn_event(
                    "dispatch.gateway.attached",
                    session_key,
                    &config.turn_id,
                    json!({
                        "wsUrlHostClass": "virtual-machine",
                        "attachMode": "ssh-stdio"
                    }),
                );
            }
            LaunchSpec {
                executable: "ssh".to_owned(),
                args: Vec::new(),
                cwd: PathBuf::from(&config.cwd),
                runtime_connection: Some(runtime_connection.clone()),
            }
        } else {
            let gateway_endpoint = match resolve_gateway_endpoint(executable, params) {
                Ok(endpoint) => endpoint,
                Err(failure) => return RunResult::failed(failure, started_at, None, false, false),
            };
            if let Some(session_key) = config.native_session_key.as_deref() {
                crate::platform::turn_event_emit::emit_turn_event(
                    "dispatch.gateway.attached",
                    session_key,
                    &config.turn_id,
                    json!({
                        "wsUrlHostClass": "loopback",
                        "port": gateway_endpoint.port,
                        "attachMode": attach_mode(gateway_endpoint.port)
                    }),
                );
            }
            LaunchSpec {
                executable: executable.to_owned(),
                args: gateway::acp_attach_args(&gateway_endpoint.ws_url),
                cwd: PathBuf::from(&config.cwd),
                runtime_connection: None,
            }
        };

        let mut child = match launch.spawn() {
            Ok(child) => child,
            Err(error) => {
                let message = match error.kind() {
                    io::ErrorKind::NotFound => "The OpenClaw executable is not available.",
                    io::ErrorKind::PermissionDenied => {
                        "The OpenClaw executable is not permitted to run."
                    }
                    _ => "OpenClaw ACP could not be started against the Gateway.",
                };
                return RunResult::failed(
                    ProtocolFailure::new("openclaw_acp_start_failed", message, "process/start"),
                    started_at,
                    None,
                    false,
                    false,
                );
            }
        };
        let Some(stdout) = child.stdout() else {
            return pipe_failure(
                &mut child,
                started_at,
                "OpenClaw ACP stdout is unavailable.",
            );
        };
        let Some(stderr) = child.stderr() else {
            return pipe_failure(
                &mut child,
                started_at,
                "OpenClaw ACP stderr is unavailable.",
            );
        };
        let Some(stdin) = child.stdin() else {
            return pipe_failure(&mut child, started_at, "OpenClaw ACP stdin is unavailable.");
        };
        let mut stdin = BoundedStdinWriter::new(stdin);

        let (sender, receiver) = mpsc::channel();
        let stdout_observer = RawExecutionObserver::current();
        let stdout_handle = thread::spawn(move || {
            let binding = RawExecutionBinding::default();
            let _guard = binding.bind(stdout_observer);
            let stdout = RawExecutionReader::new(
                stdout,
                binding,
                "openclaw",
                RawExecutionDirection::Received,
            );
            read_protocol_messages(BufReader::new(stdout), max_stdout, sender)
        });
        let stderr_truncated = Arc::new(AtomicBool::new(false));
        let stderr_flag = Arc::clone(&stderr_truncated);
        let stderr_observer = RawExecutionObserver::current();
        let stderr_handle = thread::spawn(move || {
            let _scope = RawExecutionScope::enter(stderr_observer);
            drain_stderr(stderr, max_stderr, &stderr_flag)
        });

        let mut protocol = OpenClawProtocol::new(config);
        let initial_request = match protocol.initial_request() {
            Ok(request) => request,
            Err(failure) => {
                let cleanup =
                    finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
                let cleanup_failed = cleanup == Err(TransportFinishFailure::Lifecycle);
                return RunResult::failed(
                    if cleanup_failed {
                        ProtocolFailure::new(
                            "openclaw_acp_cleanup_failed",
                            "OpenClaw ACP process cleanup could not be completed safely.",
                            "process/cleanup",
                        )
                    } else {
                        failure
                    },
                    started_at,
                    None,
                    false,
                    stderr_truncated.load(Ordering::Relaxed),
                );
            }
        };
        if write_openclaw_message(&mut stdin, &initial_request).is_err() {
            let cleanup =
                finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
            let cleanup_failed = cleanup == Err(TransportFinishFailure::Lifecycle);
            return RunResult::failed(
                ProtocolFailure::new(
                    if cleanup_failed {
                        "openclaw_acp_cleanup_failed"
                    } else {
                        "openclaw_acp_write_failed"
                    },
                    if cleanup_failed {
                        "OpenClaw ACP process cleanup could not be completed safely."
                    } else {
                        "OpenClaw ACP stopped accepting protocol messages."
                    },
                    if cleanup_failed {
                        "process/cleanup"
                    } else {
                        "initialize"
                    },
                ),
                started_at,
                None,
                false,
                stderr_truncated.load(Ordering::Relaxed),
            );
        }

        let deadline =
            (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
        let mut active_control = ActiveAcpControl::new(DRIVER_ID);
        let (outcome, failure, status_code, stdout_was_truncated) = run_protocol_loop(
            &mut stdin,
            &receiver,
            &mut protocol,
            &mut active_control,
            deadline,
        );

        let cleanup =
            finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
        let stderr_was_truncated = stderr_truncated.load(Ordering::Relaxed);
        if cleanup == Err(TransportFinishFailure::Lifecycle) {
            return RunResult::failed(
                ProtocolFailure::new(
                    "openclaw_acp_cleanup_failed",
                    "OpenClaw ACP process cleanup could not be completed safely.",
                    "process/cleanup",
                ),
                started_at,
                status_code,
                stdout_was_truncated,
                stderr_was_truncated,
            );
        }
        if outcome.is_some() && cleanup == Err(TransportFinishFailure::StdinWrite) {
            return RunResult::failed(
                ProtocolFailure::new(
                    "openclaw_acp_write_failed",
                    "OpenClaw ACP stopped accepting protocol messages.",
                    "protocol/write",
                ),
                started_at,
                status_code,
                stdout_was_truncated,
                stderr_was_truncated,
            );
        }

        if let Some(outcome) = outcome {
            return RunResult {
                ok: true,
                output: outcome.output,
                error: None,
                thread_id: outcome.session_id.clone(),
                session_id: outcome.session_id,
                turn_id: outcome.turn_id,
                turn_status: outcome.turn_status,
                effective: outcome.effective,
                transitions: super::super::wire_steps_to_transitions(outcome.transitions),
                status_code,
                stdout_truncated: stdout_was_truncated,
                stderr_truncated: stderr_was_truncated,
                started_at,
            };
        }
        RunResult::failed(
            failure.unwrap_or_else(|| {
                ProtocolFailure::new(
                    "openclaw_acp_failed",
                    "OpenClaw ACP did not complete the request.",
                    "protocol",
                )
            }),
            started_at,
            status_code,
            stdout_was_truncated,
            stderr_was_truncated,
        )
    }

    #[cfg(test)]
    pub(crate) fn handle_message_and_emit(protocol: &mut OpenClawProtocol, message: Value) {
        let step = protocol.handle_message(message);
        emit_stream_updates(&protocol.config.turn_id, &step.updates);
    }

    fn emit_stream_updates(turn_id: &str, updates: &[StreamUpdate]) {
        for update in updates {
            match update {
                StreamUpdate::Processing {
                    session_id,
                    evidence_kind,
                } => {
                    crate::platform::turn_event_emit::emit_agent_processing(
                        session_id,
                        turn_id,
                        evidence_kind,
                        None,
                    );
                }
                StreamUpdate::TextChunk { session_id, text } => {
                    crate::platform::turn_event_emit::emit_agent_message_chunk(
                        session_id, turn_id, text,
                    );
                }
                StreamUpdate::ProjectedEvent(_) => {}
            }
        }
    }

    fn run_protocol_loop(
        stdin: &mut BoundedStdinWriter,
        receiver: &Receiver<TransportEvent>,
        protocol: &mut OpenClawProtocol,
        active_control: &mut ActiveAcpControl,
        deadline: Option<Instant>,
    ) -> (
        Option<ProtocolOutcome>,
        Option<ProtocolFailure>,
        Option<i32>,
        bool,
    ) {
        loop {
            if active_control
                .sync_binding(protocol.binding.native_id(), protocol.binding.protocol_id())
                .is_err()
                || active_control.poll(stdin).is_err()
            {
                return (
                    None,
                    Some(protocol.failure_with_ids(
                        "openclaw_acp_control_unavailable",
                        "OpenClaw ACP active-turn control is unavailable.",
                        "turn/control",
                    )),
                    None,
                    false,
                );
            }
            if stdin.check_health().is_err() {
                return (
                    None,
                    Some(protocol.failure_with_ids(
                        "openclaw_acp_write_failed",
                        "OpenClaw ACP stopped accepting protocol messages.",
                        "protocol/write",
                    )),
                    None,
                    false,
                );
            }
            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                let mut failure = protocol.failure_with_ids(
                    "openclaw_acp_timeout",
                    "OpenClaw ACP timed out before the turn completed.",
                    "turn/wait",
                );
                failure.turn_status = Some("timeout".to_owned());
                return (None, Some(failure), None, false);
            }
            match receiver.recv_timeout(deadline.map_or(PROCESS_POLL_INTERVAL, |deadline| {
                (deadline - now).min(PROCESS_POLL_INTERVAL)
            })) {
                Ok(TransportEvent::Frame(line)) => {
                    let phase_before = protocol.phase;
                    let step = protocol.handle_frame(&line);
                    emit_stream_updates(&protocol.config.turn_id, &step.updates);
                    for effect in step.effects {
                        match effect {
                            ProtocolEffect::Send(message) => {
                                if write_openclaw_message(stdin, &message).is_err() {
                                    return (
                                        None,
                                        Some(protocol.failure_with_ids(
                                            "openclaw_acp_write_failed",
                                            "OpenClaw ACP stopped accepting protocol messages.",
                                            "protocol/write",
                                        )),
                                        None,
                                        false,
                                    );
                                }
                            }
                            ProtocolEffect::Complete(outcome) => {
                                return (Some(*outcome), None, None, false);
                            }
                            ProtocolEffect::Fail(failure) => {
                                return (None, Some(failure), None, false);
                            }
                        }
                    }
                    if phase_before != ProtocolPhase::AwaitPrompt
                        && protocol.phase == ProtocolPhase::AwaitPrompt
                        && let (Some(external_session_id), Some(protocol_session_id)) =
                            (protocol.binding.native_id(), protocol.binding.protocol_id())
                    {
                        if active_control
                            .sync_binding(Some(external_session_id), Some(protocol_session_id))
                            .is_err()
                            || active_control.poll(stdin).is_err()
                        {
                            return (
                                None,
                                Some(protocol.failure_with_ids(
                                    "openclaw_acp_control_unavailable",
                                    "OpenClaw ACP active-turn control is unavailable.",
                                    "turn/control",
                                )),
                                None,
                                false,
                            );
                        }
                        crate::platform::turn_event_emit::emit_turn_event(
                            "dispatch.turn.bound",
                            external_session_id,
                            &protocol.config.turn_id,
                            json!({}),
                        );
                    }
                }
                Ok(TransportEvent::StdoutLimitExceeded) => {
                    return (
                        None,
                        Some(ProtocolFailure::new(
                            "openclaw_acp_output_limit",
                            "OpenClaw ACP exceeded the configured protocol output limit.",
                            "protocol/read",
                        )),
                        None,
                        true,
                    );
                }
                Ok(TransportEvent::StdoutReadFailed) => {
                    return (
                        None,
                        Some(ProtocolFailure::new(
                            "openclaw_acp_read_failed",
                            "OpenClaw ACP protocol output could not be read.",
                            "protocol/read",
                        )),
                        None,
                        false,
                    );
                }
                Ok(TransportEvent::StdoutClosed) | Err(RecvTimeoutError::Disconnected) => {
                    return (
                        None,
                        Some(protocol.failure_with_ids(
                            "openclaw_acp_exited",
                            "OpenClaw ACP exited before the turn completed.",
                            "process/exit",
                        )),
                        None,
                        false,
                    );
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    #[allow(dead_code)]
    pub fn replay_arm_for_scenario(
        adapter_id: &str,
        scenario: &str,
    ) -> Result<Box<dyn FrameReplay>, String> {
        if adapter_id != ADAPTER_ID {
            return Err(format!(
                "no replayable parser is registered for adapter {adapter_id}"
            ));
        }
        let resuming = matches!(
            scenario,
            "native-resume" | "agent-error" | "streaming-interruption" | "user-cancel"
        );
        Ok(Box::new(OpenClawReplay::for_launch(resuming)))
    }

    struct OpenClawReplay {
        protocol: OpenClawProtocol,
    }

    impl OpenClawReplay {
        fn for_launch(resuming: bool) -> Self {
            const GATEWAY_SESSION_KEY: &str = "agent:main:acp:native-session";
            Self {
                protocol: OpenClawProtocol::new(ProtocolConfig {
                    prompt: "<REDACTED_CONTENT>".to_owned(),
                    requested_session_id: if resuming { GATEWAY_SESSION_KEY } else { "" }
                        .to_owned(),
                    native_session_key: Some(
                        if resuming {
                            GATEWAY_SESSION_KEY
                        } else {
                            "agent:main:acp:fresh-session"
                        }
                        .to_owned(),
                    ),
                    cwd: "/workspace/synthetic-project".to_owned(),
                    reasoning_effort: None,
                    turn_id: "synthetic-turn".to_owned(),
                    mcp_servers: Vec::new(),
                    client_name: "licoup".to_owned(),
                    client_version: env!("CARGO_PKG_VERSION").to_owned(),
                    client_title: Some("LicoUp".to_owned()),
                }),
            }
        }
    }

    impl FrameReplay for OpenClawReplay {
        fn feed(&mut self, frame: &RecordedFrame) -> Result<Vec<Value>, String> {
            Ok(self
                .protocol
                .handle_frame(frame.payload.as_bytes())
                .effects
                .into_iter()
                .map(openclaw_effect_projection)
                .collect())
        }
    }

    fn openclaw_effect_projection(effect: ProtocolEffect) -> Value {
        match effect {
            ProtocolEffect::Send(message) => json!({"effect": "send", "message": message}),
            ProtocolEffect::Complete(outcome) => {
                let outcome = *outcome;
                let transitions = super::super::wire_steps_to_transitions(outcome.transitions);
                json!({
                    "effect": "complete",
                    "output": outcome.output,
                    "sessionId": outcome.session_id,
                    "turnStatus": outcome.turn_status,
                    "effective": {
                        "cwd": outcome.effective.cwd,
                        "model": outcome.effective.model,
                        "reasoningEffort": outcome.effective.reasoning_effort,
                        "sandbox": outcome.effective.sandbox,
                        "approvalPolicy": outcome.effective.approval_policy,
                    },
                    "transitions": transitions
                        .iter()
                        .map(Transition::to_json)
                        .collect::<Vec<Value>>(),
                })
            }
            ProtocolEffect::Fail(failure) => {
                let mut entry = json!({
                    "error": failure.code,
                    "message": failure.message,
                    "stage": failure.stage,
                    "userInteractionRequired": failure.user_interaction_required,
                });
                let fields = entry.as_object_mut().expect("projection object");
                if let Some(session_id) = failure.session_id.as_deref() {
                    fields.insert("sessionId".into(), json!(session_id));
                }
                if let Some(method) = failure.request_method.as_deref() {
                    fields.insert("requestMethod".into(), json!(method));
                }
                if let Some(status) = failure.turn_status.as_deref() {
                    fields.insert("turnStatus".into(), json!(status));
                }
                entry
            }
        }
    }
}
