//! Host process supervision and replay glue for Pi (`pi --mode rpc --offline`)
//! over `a4aa_pi::rpc_protocol` and `acop_pi`.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use a4aa_pi::rpc_protocol::{
    self, EffectiveSettings as WireEffectiveSettings, PendingInteraction as WirePendingInteraction,
    PiProtocol, ProtocolConfig, ProtocolEffect, ProtocolOutcome, ProtocolPhase,
};
pub use acop_pi::{SessionPathError, resolve_session_path};
use lico_agent_adapter_sdk::Transition;
use lico_agent_adapter_sdk::adapters::AdapterContract;
use lico_agent_adapter_sdk::port::ParserRegistration;
#[cfg(test)]
use lico_agent_adapter_sdk::replay::{FrameReplay, RecordedFrame};
use lico_foundation::platform::native_agent_interaction::{
    self, InteractionRequest, ParkedInteraction, ResponseShape,
};
use lico_foundation::platform::process_supervisor::{
    BoundedStdinWriter, SupervisedChild, TransportFinishFailure, configure_untrusted_agent_command,
    finish_protocol_transport,
};
use lico_foundation::platform::raw_execution::{
    RawExecutionBinding, RawExecutionDirection, RawExecutionObserver, RawExecutionReader,
    RawExecutionScope,
};
use serde_json::{Value, json};

use crate::platform::{turn_event_emit, user_shell_environment};

pub const ADAPTER_ID: &str = "pi";
pub const DRIVER_ID: &str = "pi-rpc";
pub const RUNTIME_PROTOCOL: &str = "pi-rpc-stdio-jsonl";
pub const FRAMING: &str = "lf-jsonl-rpc";

pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
pub const REGISTRATION: ParserRegistration = ParserRegistration::unanswered(CONTRACT);

const LAUNCH_ARGS: &[&str] = &["--mode", "rpc", "--offline"];
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_ACTIVE_TURNS: usize = 32;
const STEER_ACK_TIMEOUT: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// Active-turn steering registry
// ---------------------------------------------------------------------------

struct SteerRequest {
    text: String,
    acknowledged: SyncSender<bool>,
}

impl SteerRequest {
    fn into_parts(self) -> (String, SyncSender<bool>) {
        (self.text, self.acknowledged)
    }
}

#[derive(Clone)]
struct ActiveTurn {
    turn_id: String,
    token: String,
    sender: SyncSender<SteerRequest>,
}

static ACTIVE: OnceLock<Mutex<HashMap<String, ActiveTurn>>> = OnceLock::new();

fn active() -> &'static Mutex<HashMap<String, ActiveTurn>> {
    ACTIVE.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ActiveTurnGuard {
    session_id: String,
    token: String,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if let Ok(mut registry) = active().lock()
            && registry
                .get(&self.session_id)
                .is_some_and(|turn| turn.token == self.token)
        {
            registry.remove(&self.session_id);
        }
    }
}

fn bind_active_turn(
    session_id: &str,
    turn_id: &str,
    sender: SyncSender<SteerRequest>,
) -> Option<ActiveTurnGuard> {
    if !valid_control_id(session_id) || !valid_control_id(turn_id) {
        return None;
    }
    let mut registry = active().lock().ok()?;
    if registry.len() >= MAX_ACTIVE_TURNS && !registry.contains_key(session_id) {
        return None;
    }
    let token = uuid::Uuid::new_v4().simple().to_string();
    registry.insert(
        session_id.to_owned(),
        ActiveTurn {
            turn_id: turn_id.to_owned(),
            token: token.clone(),
            sender,
        },
    );
    Some(ActiveTurnGuard {
        session_id: session_id.to_owned(),
        token,
    })
}

fn valid_control_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlDisposition {
    Accepted,
    NoActiveTurn,
    SessionUnavailable,
    TransportUnavailable,
}

pub fn steer(session_id: &str, expected_turn_id: &str, text: &str) -> ControlDisposition {
    if text.trim().is_empty() || text.len() > 1024 * 1024 {
        return ControlDisposition::TransportUnavailable;
    }
    let Some(turn) = active()
        .lock()
        .ok()
        .and_then(|registry| registry.get(session_id).cloned())
    else {
        return ControlDisposition::SessionUnavailable;
    };
    if turn.turn_id != expected_turn_id {
        return ControlDisposition::NoActiveTurn;
    }
    let (acknowledged, receiver) = mpsc::sync_channel(1);
    if turn
        .sender
        .try_send(SteerRequest {
            text: text.to_owned(),
            acknowledged,
        })
        .is_err()
    {
        return ControlDisposition::TransportUnavailable;
    }
    match receiver.recv_timeout(STEER_ACK_TIMEOUT) {
        Ok(true) => ControlDisposition::Accepted,
        Ok(false) => ControlDisposition::NoActiveTurn,
        Err(_) => ControlDisposition::TransportUnavailable,
    }
}

// ---------------------------------------------------------------------------
// Driver model & failures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ProtocolFailurePayload {
    pub code: &'static str,
    pub message: &'static str,
    pub stage: &'static str,
    pub user_interaction_required: bool,
    pub request_method: Option<String>,
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub turn_status: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ProtocolFailure(Box<ProtocolFailurePayload>);

impl std::ops::Deref for ProtocolFailure {
    type Target = ProtocolFailurePayload;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ProtocolFailure {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl ProtocolFailure {
    pub fn into_payload(self) -> ProtocolFailurePayload {
        *self.0
    }

    pub fn new(code: &'static str, message: &'static str, stage: &'static str) -> Self {
        Self(Box::new(ProtocolFailurePayload {
            code,
            message,
            stage,
            user_interaction_required: false,
            request_method: None,
            session_id: None,
            turn_id: None,
            turn_status: None,
        }))
    }

    pub fn with_session(mut self, session_id: Option<&str>) -> Self {
        let session_id = session_id.map(str::trim).filter(|value| !value.is_empty());
        self.session_id = session_id.map(str::to_string);
        self
    }

    pub fn with_turn(mut self, turn_id: &str) -> Self {
        if !turn_id.is_empty() {
            self.turn_id = Some(turn_id.to_string());
        }
        self
    }
}

fn host_failure_message(code: &str, upstream_message: &'static str) -> &'static str {
    if code == "pi_gateway_credentials_unavailable" {
        "Pi Agent could not call the model because the LLM Gateway has no authorized API keys. Open LicoUp → Keys and authorize credentials so they are hot-applied to the running Gateway."
    } else {
        upstream_message
    }
}

impl From<rpc_protocol::ProtocolFailure> for ProtocolFailure {
    fn from(failure: rpc_protocol::ProtocolFailure) -> Self {
        let payload = failure.into_payload();
        Self(Box::new(ProtocolFailurePayload {
            code: payload.code,
            message: host_failure_message(payload.code, payload.message),
            stage: payload.stage,
            user_interaction_required: payload.user_interaction_required,
            request_method: payload.request_method,
            session_id: payload.session_id,
            turn_id: payload.turn_id,
            turn_status: payload.turn_status,
        }))
    }
}

#[derive(Clone, Debug, Default)]
pub struct EffectiveSettings {
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub permission_mode: Option<String>,
    pub sandbox: Option<Value>,
    pub approval_policy: Option<Value>,
}

impl From<WireEffectiveSettings> for EffectiveSettings {
    fn from(effective: WireEffectiveSettings) -> Self {
        Self {
            cwd: effective.cwd,
            model: effective.model,
            reasoning_effort: effective.reasoning_effort,
            permission_mode: effective.permission_mode,
            sandbox: effective.sandbox,
            approval_policy: effective.approval_policy,
        }
    }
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
        let transitions = super::wire_steps_to_transitions(rpc_protocol::failed_transitions(
            &rpc_protocol::ProtocolFailure::new(failure.code, failure.message, failure.stage),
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

// ---------------------------------------------------------------------------
// Capability probe
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct CapabilityProbe {
    pub available: bool,
    pub supported: bool,
    pub version_command_ok: bool,
    pub help_command_ok: bool,
    pub error_code: Option<&'static str>,
}

impl CapabilityProbe {
    fn unavailable() -> Self {
        Self {
            available: false,
            supported: false,
            version_command_ok: false,
            help_command_ok: false,
            error_code: Some("pi_executable_unavailable"),
        }
    }

    fn installed(version_command_ok: bool, help_command_ok: bool) -> Self {
        Self {
            available: true,
            supported: true,
            version_command_ok,
            help_command_ok,
            error_code: None,
        }
    }
}

pub fn probe(executable: &str, timeout_ms: u64, _max_output: usize) -> CapabilityProbe {
    let version_ok = run_probe_command(executable, "--version", timeout_ms) == Some(true);
    let help_ok = run_probe_command(executable, "--help", timeout_ms) == Some(true);
    if !version_ok && !help_ok {
        CapabilityProbe::unavailable()
    } else {
        CapabilityProbe::installed(version_ok, help_ok)
    }
}

#[allow(dead_code)]
pub fn capability_probe(executable: &str, _cwd: &Path) -> Value {
    let probe = probe(executable, 2_000, 64 * 1024);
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

fn run_probe_command(executable: &str, argument: &str, timeout_ms: u64) -> Option<bool> {
    let mut command = Command::new(executable);
    command
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    user_shell_environment::apply_to_command(&mut command);
    configure_untrusted_agent_command(&mut command);
    let mut child = SupervisedChild::spawn(&mut command).ok()?;
    let status = child
        .finish_or_terminate_tree(Duration::from_millis(timeout_ms))
        .ok()?;
    Some(status.map(|value| value.success()).unwrap_or(false))
}

// ---------------------------------------------------------------------------
// Interactive extension-UI parking
// ---------------------------------------------------------------------------

enum PiInteractionRoute {
    Direct(ParkedInteraction),
    Governed(lico_agent_drivers::acp_session_transport::governance::GovernedApproval),
}

impl Drop for PiInteractionRoute {
    fn drop(&mut self) {
        if let Self::Direct(parked) = self {
            native_agent_interaction::abandon(&parked.token);
        }
    }
}

pub(crate) struct HostPendingInteraction {
    wire: WirePendingInteraction,
    route: PiInteractionRoute,
}

#[cfg(test)]
pub(crate) enum HostProtocolEffect {
    Send(Value),
    Interact(HostPendingInteraction),
    Complete(ProtocolOutcome),
    Fail,
}

#[cfg(test)]
impl HostPendingInteraction {
    pub(crate) fn exact_request(&self) -> &Value {
        &self.wire.raw_request
    }

    pub(crate) fn callback_token(&self) -> &str {
        match &self.route {
            PiInteractionRoute::Direct(parked) => &parked.token,
            PiInteractionRoute::Governed(_) => "",
        }
    }

    pub(crate) fn response(&self, protocol: &PiProtocol) -> Result<Value, ProtocolFailure> {
        let PiInteractionRoute::Direct(parked) = &self.route else {
            return Err(protocol_failure(
                protocol,
                "pi_interaction_transport_closed",
                "Pi Agent interaction transport is broker-governed.",
                "extension-ui/response",
            ));
        };
        let response = parked.response_rx.recv().map_err(|_| {
            protocol_failure(
                protocol,
                "pi_interaction_transport_closed",
                "Pi Agent interaction transport closed before the response.",
                "extension-ui/response",
            )
        })?;
        self.wire
            .encode_extension_ui_response(&response)
            .map_err(|failure| attach_ids(protocol, ProtocolFailure::from(failure)))
    }
}

#[cfg(test)]
pub(crate) fn step_and_emit(protocol: &mut PiProtocol, message: Value) -> Vec<HostProtocolEffect> {
    if protocol.phase == ProtocolPhase::AwaitSettled
        && !matches!(
            message.get("type").and_then(Value::as_str),
            Some("extension_ui_request" | "response")
        )
        && let Some(evidence_kind) = rpc_protocol::processing_evidence_kind(&message)
        && let Some(session_id) = protocol.session_id.as_deref()
    {
        turn_event_emit::emit_agent_processing(
            session_id,
            &protocol.config.turn_id,
            evidence_kind,
            None,
        );
    }
    let effects = protocol.handle_message(message);
    let deltas = protocol.drain_text_deltas();
    if let Some(session_id) = protocol.session_id.as_deref() {
        for delta in deltas {
            turn_event_emit::emit_agent_message_chunk(session_id, &protocol.config.turn_id, &delta);
        }
    }
    let mut out = Vec::with_capacity(effects.len());
    for effect in effects {
        match effect {
            ProtocolEffect::Send(payload) => out.push(HostProtocolEffect::Send(payload)),
            ProtocolEffect::Interact(interaction) => {
                match HostPendingInteraction::park(protocol, interaction) {
                    Ok(parked) => out.push(HostProtocolEffect::Interact(parked)),
                    Err(_) => out.push(HostProtocolEffect::Fail),
                }
            }
            ProtocolEffect::Complete(outcome) => {
                turn_event_emit::emit_agent_message_completed(
                    &outcome.session_id,
                    &outcome.turn_id,
                    &outcome.output,
                );
                out.push(HostProtocolEffect::Complete(outcome));
            }
            ProtocolEffect::Fail(_) => {
                out.push(HostProtocolEffect::Fail);
            }
        }
    }
    out
}

impl HostPendingInteraction {
    #[cfg(test)]
    fn park(protocol: &PiProtocol, wire: WirePendingInteraction) -> Result<Self, ProtocolFailure> {
        Self::park_with_governance(protocol, wire, None)
    }

    fn park_with_governance(
        protocol: &PiProtocol,
        wire: WirePendingInteraction,
        governed_run_id: Option<&str>,
    ) -> Result<Self, ProtocolFailure> {
        let response_shape = match wire.method.as_str() {
            "select" => ResponseShape::Select,
            "confirm" => ResponseShape::Confirm,
            "input" => ResponseShape::Input,
            "editor" => ResponseShape::Editor,
            _ => {
                return Err(protocol_failure(
                    protocol,
                    "pi_extension_ui_method_unsupported",
                    "Pi Agent requested an unsupported interaction method.",
                    "extension-ui/request",
                ));
            }
        };
        let session_id = protocol.session_id.as_deref().ok_or_else(|| {
            protocol_failure(
                protocol,
                "pi_session_id_missing",
                "Pi Agent did not bind the interaction to a session.",
                "extension-ui/request",
            )
        })?;
        let summary = wire
            .message
            .as_deref()
            .or(wire.title.as_deref())
            .unwrap_or("Pi Agent requests input.")
            .chars()
            .take(256)
            .collect::<String>();
        if let Some(run_id) = governed_run_id {
            if wire.method != "confirm" {
                return Err(protocol_failure(
                    protocol,
                    "pi_governed_interaction_unsupported",
                    "Pi Agent requested an interactive dialog unsupported in governed Prism runs.",
                    "extension-ui/request",
                ));
            }
            let governed =
                lico_agent_drivers::acp_session_transport::governance::GovernedApproval::submit(
                    run_id,
                    session_id,
                    &protocol.config.turn_id,
                    wire.id.clone(),
                    &summary,
                    Vec::new(),
                )
                .map_err(|_| {
                    protocol_failure(
                        protocol,
                        "pi_governed_approval_rejected",
                        "Pi Agent confirmation could not be registered with the Prism approval broker.",
                        "extension-ui/request",
                    )
                })?;
            return Ok(Self {
                wire,
                route: PiInteractionRoute::Governed(governed),
            });
        }
        let parked = native_agent_interaction::park(InteractionRequest {
            adapter_id: ADAPTER_ID.to_string(),
            session_id: session_id.to_string(),
            turn_id: protocol.config.turn_id.clone(),
            request_id: wire.id.clone(),
            method: wire.method.clone(),
            summary: summary.clone(),
            options: wire.options.clone(),
            response_shape,
        })
        .map_err(|_| {
            protocol_failure(
                protocol,
                "pi_interaction_park_unavailable",
                "Pi Agent interaction state is unavailable.",
                "extension-ui/request",
            )
        })?;
        turn_event_emit::emit_turn_event(
            "agent.interaction.needed",
            session_id,
            &protocol.config.turn_id,
            json!({
                "agentId": ADAPTER_ID,
                "adapterCallbackTokenRef": parked.token,
                "requestMethod": wire.method,
                "displaySummary": summary,
                "options": wire.options,
                "adapterStyle": "callback",
            }),
        );
        Ok(Self {
            wire,
            route: PiInteractionRoute::Direct(parked),
        })
    }

    fn try_response(&mut self, protocol: &PiProtocol) -> Result<Option<Value>, ProtocolFailure> {
        use lico_agent_drivers::acp_session_transport::governance::Decision;

        match &mut self.route {
            PiInteractionRoute::Direct(parked) => match parked.response_rx.try_recv() {
                Ok(response) => self
                    .wire
                    .encode_extension_ui_response(&response)
                    .map(Some)
                    .map_err(|failure| attach_ids(protocol, ProtocolFailure::from(failure))),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => Err(protocol_failure(
                    protocol,
                    "pi_interaction_transport_closed",
                    "Pi Agent interaction transport closed before the response.",
                    "extension-ui/response",
                )),
            },
            PiInteractionRoute::Governed(governed) => {
                let confirmed = match governed.poll() {
                    Decision::Defer => return Ok(None),
                    Decision::AllowOnce => true,
                    Decision::Deny => false,
                };
                self.wire
                    .encode_extension_ui_response(&json!({ "confirmed": confirmed }))
                    .map(Some)
                    .map_err(|failure| attach_ids(protocol, ProtocolFailure::from(failure)))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Host supervision & execution
// ---------------------------------------------------------------------------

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
    let started_at = timestamp();
    let config = match resolve_protocol_config(params, prompt, session_id, cwd) {
        Ok(config) => config,
        Err(failure) => return RunResult::failed(failure, started_at, None, false, false),
    };
    let mut command = Command::new(executable);
    user_shell_environment::apply_to_command(&mut command);
    lico_foundation::platform::process_supervisor::launch_context::McpLaunchScope::default()
        .apply(&mut command);
    command
        .args(LAUNCH_ARGS)
        .current_dir(&config.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match SupervisedChild::spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            let message = match error.kind() {
                io::ErrorKind::NotFound => "The Pi Agent executable is not available.",
                io::ErrorKind::PermissionDenied => {
                    "The Pi Agent executable is not permitted to run."
                }
                _ => "Pi RPC could not be started.",
            };
            return RunResult::failed(
                ProtocolFailure::new("pi_rpc_start_failed", message, "process/start"),
                started_at,
                None,
                false,
                false,
            );
        }
    };
    let Some(stdout) = child.stdout() else {
        return pipe_failure(&mut child, started_at);
    };
    let Some(stderr) = child.stderr() else {
        return pipe_failure(&mut child, started_at);
    };
    let Some(stdin) = child.stdin() else {
        return pipe_failure(&mut child, started_at);
    };
    let mut stdin = BoundedStdinWriter::new(stdin);

    let (sender, receiver) = mpsc::channel();
    let stdout_observer = RawExecutionObserver::current();
    let stdout_handle = thread::spawn(move || {
        let _raw_scope = RawExecutionScope::enter(stdout_observer);
        read_protocol_messages(stdout, max_stdout, sender);
    });
    let stderr_truncated = Arc::new(AtomicBool::new(false));
    let stderr_flag = Arc::clone(&stderr_truncated);
    let stderr_observer = RawExecutionObserver::current();
    let stderr_handle = thread::spawn(move || {
        let _raw_scope = RawExecutionScope::enter(stderr_observer);
        drain_stderr(stderr, max_stderr, &stderr_flag);
    });

    let mut protocol = PiProtocol::new(config).with_request_id_prefix("lico-pi");
    let (control_sender, control_receiver) = mpsc::sync_channel(16);
    let initial = protocol.initial_request();
    if write_message(&mut stdin, &initial).is_err() {
        let cleanup =
            finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
        let cleanup_failed = cleanup == Err(TransportFinishFailure::Lifecycle);
        return RunResult::failed(
            ProtocolFailure::new(
                if cleanup_failed {
                    "pi_rpc_cleanup_failed"
                } else {
                    "pi_rpc_write_failed"
                },
                if cleanup_failed {
                    "Pi RPC process cleanup could not be completed safely."
                } else {
                    "Pi RPC stopped accepting protocol messages."
                },
                if cleanup_failed {
                    "process/cleanup"
                } else {
                    "protocol/write"
                },
            ),
            started_at,
            None,
            false,
            stderr_truncated.load(Ordering::Relaxed),
        );
    }

    let governed_run =
        lico_agent_drivers::acp_session_transport::governance::governed_run_id(params);
    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    };
    let (outcome, failure, status_code, stdout_was_truncated) = run_protocol_loop(
        &mut stdin,
        &receiver,
        &control_sender,
        &control_receiver,
        &mut protocol,
        governed_run.as_deref(),
        deadline,
    );

    let cleanup = finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
    let stderr_was_truncated = stderr_truncated.load(Ordering::Relaxed);

    if cleanup == Err(TransportFinishFailure::Lifecycle) {
        return RunResult::failed(
            ProtocolFailure::new(
                "pi_rpc_cleanup_failed",
                "Pi RPC process cleanup could not be completed safely.",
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
                "pi_rpc_write_failed",
                "Pi RPC stopped accepting protocol messages.",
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
            transitions: super::wire_steps_to_transitions(outcome.transitions),
            output: outcome.output,
            error: None,
            thread_id: outcome.session_id.clone(),
            session_id: outcome.session_id,
            turn_id: outcome.turn_id,
            turn_status: outcome.turn_status,
            effective: outcome.effective.into(),
            status_code,
            stdout_truncated: stdout_was_truncated,
            stderr_truncated: stderr_was_truncated,
            started_at,
        };
    }
    RunResult::failed(
        failure.unwrap_or_else(|| {
            ProtocolFailure::new(
                "pi_rpc_failed",
                "Pi RPC did not complete the request.",
                "protocol",
            )
        }),
        started_at,
        status_code,
        stdout_was_truncated,
        stderr_was_truncated,
    )
}

fn resolve_protocol_config(
    params: &Value,
    prompt: &str,
    session_id: &str,
    cwd: Option<&Path>,
) -> Result<ProtocolConfig, ProtocolFailure> {
    let trimmed_session = session_id.trim();
    let has_explicit_path = ["resumeSessionPath", "sessionPath"].into_iter().any(|key| {
        params
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    });
    if trimmed_session.is_empty() || has_explicit_path {
        return ProtocolConfig::from_params(params, prompt, session_id, cwd)
            .map_err(ProtocolFailure::from);
    }
    let mut staged_params = match params {
        Value::Object(map) => Value::Object(map.clone()),
        _ => json!({}),
    };
    if let Some(map) = staged_params.as_object_mut() {
        map.insert(
            "resumeSessionPath".to_string(),
            Value::String("__pending_acop_resolution__".to_string()),
        );
    }
    let mut config = ProtocolConfig::from_params(&staged_params, prompt, session_id, cwd)
        .map_err(ProtocolFailure::from)?;
    let resolved = resolve_session_path(trimmed_session)
        .map_err(|err| session_path_error_to_failure(err, trimmed_session))?;
    config.resume_session_path = Some(resolved);
    Ok(config)
}

fn session_path_error_to_failure(error: SessionPathError, session_id: &str) -> ProtocolFailure {
    match error {
        SessionPathError::MissingId => ProtocolFailure::new(
            "pi_session_id_missing",
            "Pi Agent resume requires a native session identifier.",
            "session/resume",
        ),
        SessionPathError::HeaderTooLarge => ProtocolFailure::new(
            "pi_session_header_line_too_large",
            "Pi Agent session header exceeds the supported line size.",
            "session/header",
        )
        .with_session(Some(session_id)),
        SessionPathError::Ambiguous => ProtocolFailure::new(
            "pi_session_identity_ambiguous",
            "Pi Agent found more than one session with the requested identity.",
            "session/resume",
        )
        .with_session(Some(session_id)),
        SessionPathError::NotFound => ProtocolFailure::new(
            "pi_session_not_found",
            "Pi Agent could not resolve the requested session without placing identity on argv.",
            "session/resume",
        )
        .with_session(Some(session_id)),
    }
}

fn run_protocol_loop(
    stdin: &mut BoundedStdinWriter,
    receiver: &Receiver<TransportEvent>,
    control_sender: &SyncSender<SteerRequest>,
    control_receiver: &Receiver<SteerRequest>,
    protocol: &mut PiProtocol,
    governed_run_id: Option<&str>,
    mut deadline: Option<Instant>,
) -> (
    Option<ProtocolOutcome>,
    Option<ProtocolFailure>,
    Option<i32>,
    bool,
) {
    let mut active_guard: Option<ActiveTurnGuard> = None;
    let mut pending_steers = HashMap::<String, SyncSender<bool>>::new();
    let mut pending_interaction: Option<(HostPendingInteraction, Instant)> = None;
    loop {
        if let Some((session_id, turn_id)) = protocol.active_turn_binding() {
            if active_guard.is_none() {
                active_guard = bind_active_turn(session_id, turn_id, control_sender.clone());
                if active_guard.is_some() {
                    turn_event_emit::emit_turn_event(
                        "dispatch.turn.bound",
                        session_id,
                        turn_id,
                        json!({"nativeSteer": true}),
                    );
                }
            }
            while let Ok(request) = control_receiver.try_recv() {
                let (text, acknowledged) = request.into_parts();
                let request_id = format!("lico-pi-steer-{}", uuid::Uuid::new_v4().simple());
                let message = rpc_protocol::encode_steer(&request_id, &text);
                if write_message(stdin, &message).is_err() {
                    let _ = acknowledged.send(false);
                    return (
                        None,
                        Some(protocol_failure(
                            protocol,
                            "pi_rpc_write_failed",
                            "Pi RPC stopped accepting turn guidance.",
                            "turn/steer",
                        )),
                        None,
                        false,
                    );
                }
                pending_steers.insert(request_id, acknowledged);
            }
        }
        if stdin.check_health().is_err() {
            return (
                None,
                Some(protocol_failure(
                    protocol,
                    "pi_rpc_write_failed",
                    "Pi RPC stopped accepting protocol messages.",
                    "protocol/write",
                )),
                None,
                false,
            );
        }
        let resolved_interaction = match pending_interaction.as_mut() {
            Some((interaction, parked_at)) => match interaction.try_response(protocol) {
                Ok(Some(response)) => Some((response, *parked_at)),
                Ok(None) => None,
                Err(failure) => return (None, Some(failure), None, false),
            },
            None => None,
        };
        if let Some((response, parked_at)) = resolved_interaction {
            deadline = extend_deadline_for_pause(deadline, parked_at, Instant::now());
            pending_interaction.take();
            if write_message(stdin, &response).is_err() {
                return (
                    None,
                    Some(protocol_failure(
                        protocol,
                        "pi_rpc_write_failed",
                        "Pi RPC stopped accepting the interaction response.",
                        "extension-ui/response",
                    )),
                    None,
                    false,
                );
            }
        }
        let received = match receiver.try_recv() {
            Ok(event) => Ok(event),
            Err(TryRecvError::Disconnected) => Err(RecvTimeoutError::Disconnected),
            Err(TryRecvError::Empty) => {
                let now = Instant::now();
                if pending_interaction.is_none() && deadline.is_some_and(|deadline| now >= deadline)
                {
                    return (
                        None,
                        Some(protocol_failure(
                            protocol,
                            "pi_rpc_timeout",
                            "Pi RPC timed out before the turn completed.",
                            "turn/wait",
                        )),
                        None,
                        false,
                    );
                }
                let wait = if pending_interaction.is_some() {
                    PROCESS_POLL_INTERVAL
                } else {
                    deadline
                        .map(|deadline| {
                            deadline
                                .saturating_duration_since(now)
                                .min(PROCESS_POLL_INTERVAL)
                        })
                        .unwrap_or(PROCESS_POLL_INTERVAL)
                };
                receiver.recv_timeout(wait)
            }
        };
        match received {
            Ok(TransportEvent::Line { line, received_at }) => {
                let message = match rpc_protocol::decode_jsonl_line(&line) {
                    Ok(Some(message)) => message,
                    Ok(None) => continue,
                    Err(_) => {
                        return (
                            None,
                            Some(protocol_failure(
                                protocol,
                                "pi_rpc_invalid_json",
                                "Pi RPC returned an invalid protocol frame.",
                                "protocol/read",
                            )),
                            None,
                            false,
                        );
                    }
                };
                if let Some(request_id) = message.get("id").and_then(Value::as_str)
                    && pending_steers.contains_key(request_id)
                    && let Some(outcome) =
                        rpc_protocol::classify_steer_response(&message, request_id)
                    && let Some(acknowledged) = pending_steers.remove(request_id)
                {
                    let _ = acknowledged.send(outcome.is_ok());
                    continue;
                }
                if protocol.phase == ProtocolPhase::AwaitSettled
                    && !matches!(
                        message.get("type").and_then(Value::as_str),
                        Some("extension_ui_request" | "response")
                    )
                    && let Some(evidence_kind) = rpc_protocol::processing_evidence_kind(&message)
                    && let Some(session_id) = protocol.session_id.as_deref()
                {
                    turn_event_emit::emit_agent_processing(
                        session_id,
                        &protocol.config.turn_id,
                        evidence_kind,
                        None,
                    );
                }
                let effects = protocol.handle_message(message);
                let deltas = protocol.drain_text_deltas();
                if let Some(session_id) = protocol.session_id.as_deref() {
                    for delta in deltas {
                        turn_event_emit::emit_agent_message_chunk(
                            session_id,
                            &protocol.config.turn_id,
                            &delta,
                        );
                    }
                }
                for effect in effects {
                    match effect {
                        ProtocolEffect::Send(payload) => {
                            if write_message(stdin, &payload).is_err() {
                                return (
                                    None,
                                    Some(protocol_failure(
                                        protocol,
                                        "pi_rpc_write_failed",
                                        "Pi RPC stopped accepting protocol messages.",
                                        "protocol/write",
                                    )),
                                    None,
                                    false,
                                );
                            }
                        }
                        ProtocolEffect::Interact(interaction) => {
                            if pending_interaction.is_some() {
                                return (
                                    None,
                                    Some(protocol_failure(
                                        protocol,
                                        "pi_interaction_concurrent_unsupported",
                                        "Pi Agent requested another dialog before the active interaction was resolved.",
                                        "extension-ui/request",
                                    )),
                                    None,
                                    false,
                                );
                            }
                            let host_pending = match HostPendingInteraction::park_with_governance(
                                protocol,
                                interaction,
                                governed_run_id,
                            ) {
                                Ok(parked) => parked,
                                Err(failure) => return (None, Some(failure), None, false),
                            };
                            pending_interaction = Some((host_pending, received_at));
                        }
                        ProtocolEffect::Complete(outcome) => {
                            turn_event_emit::emit_agent_message_completed(
                                &outcome.session_id,
                                &outcome.turn_id,
                                &outcome.output,
                            );
                            return (Some(outcome), None, None, false);
                        }
                        ProtocolEffect::Fail(failure) => {
                            return (None, Some(ProtocolFailure::from(failure)), None, false);
                        }
                    }
                }
            }
            Ok(TransportEvent::StdoutLimitExceeded) => {
                return (
                    None,
                    Some(protocol_failure(
                        protocol,
                        "pi_rpc_output_limit",
                        "Pi RPC exceeded the bounded stdout limit.",
                        "protocol/read",
                    )),
                    None,
                    true,
                );
            }
            Ok(TransportEvent::StdoutReadFailed) => {
                return (
                    None,
                    Some(protocol_failure(
                        protocol,
                        "pi_rpc_read_failed",
                        "Pi RPC stdout could not be read.",
                        "protocol/read",
                    )),
                    None,
                    false,
                );
            }
            Ok(TransportEvent::StdoutClosed) | Err(RecvTimeoutError::Disconnected) => {
                return (
                    None,
                    Some(protocol_failure(
                        protocol,
                        "pi_rpc_exited",
                        "Pi RPC exited before the turn completed.",
                        "process/exit",
                    )),
                    None,
                    false,
                );
            }
            Err(RecvTimeoutError::Timeout) => continue,
        }
    }
}

fn protocol_failure(
    protocol: &PiProtocol,
    code: &'static str,
    message: &'static str,
    stage: &'static str,
) -> ProtocolFailure {
    attach_ids(protocol, ProtocolFailure::new(code, message, stage))
}

fn attach_ids(protocol: &PiProtocol, failure: ProtocolFailure) -> ProtocolFailure {
    failure
        .with_session(
            protocol
                .session_id
                .as_deref()
                .or(Some(protocol.config.requested_session_id.as_str())),
        )
        .with_turn(&protocol.config.turn_id)
}

fn extend_deadline_for_pause(
    deadline: Option<Instant>,
    parked_at: Instant,
    resumed_at: Instant,
) -> Option<Instant> {
    let deadline = deadline?;
    Some(
        deadline
            .checked_add(resumed_at.saturating_duration_since(parked_at))
            .unwrap_or(deadline),
    )
}

fn pipe_failure(child: &mut SupervisedChild, started_at: String) -> RunResult {
    let _ = child.terminate_tree();
    RunResult::failed(
        ProtocolFailure::new(
            "pi_rpc_pipe_failed",
            "Pi RPC pipes are unavailable.",
            "process/start",
        ),
        started_at,
        None,
        false,
        false,
    )
}

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

// ---------------------------------------------------------------------------
// Bounded stdio I/O
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum TransportEvent {
    Line { line: String, received_at: Instant },
    StdoutLimitExceeded,
    StdoutReadFailed,
    StdoutClosed,
}

fn write_message(stdin: &mut BoundedStdinWriter, message: &Value) -> io::Result<()> {
    let mut payload = serde_json::to_vec(message).map_err(io::Error::other)?;
    payload.push(b'\n');
    if let Some(observer) = RawExecutionObserver::current() {
        observer.record_bytes("pi.stdin", RawExecutionDirection::Sent, &payload);
    }
    stdin
        .enqueue(payload)
        .map_err(|_| io::Error::other("native agent protocol write failed"))
}

fn read_protocol_messages<R: Read>(
    reader: R,
    max_stdout: Option<usize>,
    sender: mpsc::Sender<TransportEvent>,
) {
    let binding = RawExecutionBinding::default();
    let _raw_binding = binding.bind_current();
    let mut reader = BufReader::new(RawExecutionReader::new(
        reader,
        binding,
        "pi.stdout",
        RawExecutionDirection::Received,
    ));
    let mut total = 0usize;
    let mut line = Vec::new();
    loop {
        line.clear();
        let result = reader.read_until(b'\n', &mut line);
        match result {
            Ok(0) => {
                let _ = sender.send(TransportEvent::StdoutClosed);
                return;
            }
            Ok(read) => {
                if let Some(max_stdout) = max_stdout {
                    total = total.saturating_add(read);
                    if total > max_stdout {
                        let _ = sender.send(TransportEvent::StdoutLimitExceeded);
                        return;
                    }
                }
                let Ok(text) = String::from_utf8(std::mem::take(&mut line)) else {
                    let _ = sender.send(TransportEvent::StdoutReadFailed);
                    return;
                };
                if sender
                    .send(TransportEvent::Line {
                        line: text,
                        received_at: Instant::now(),
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(_) => {
                let _ = sender.send(TransportEvent::StdoutReadFailed);
                return;
            }
        }
    }
}

fn drain_stderr<R: Read>(reader: R, max_bytes: usize, truncated: &Arc<AtomicBool>) {
    let mut reader = reader;
    let mut buffer = [0_u8; 8 * 1024];
    let mut kept = 0usize;
    let raw_observer = RawExecutionObserver::current();
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                if let Some(observer) = raw_observer.as_ref() {
                    observer.record_bytes(
                        "pi.stderr",
                        RawExecutionDirection::Stderr,
                        &buffer[..read],
                    );
                }
                kept = kept.saturating_add(read);
                if kept > max_bytes {
                    truncated.store(true, Ordering::Relaxed);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                truncated.store(true, Ordering::Relaxed);
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Recorded-transcript replay arm
// ---------------------------------------------------------------------------

#[cfg(test)]
const SYNTHETIC_PROMPT: &str = "synthetic-pi-prompt";
#[cfg(test)]
const SYNTHETIC_CWD: &str = "synthetic-workspace";
#[cfg(test)]
const SYNTHETIC_TURN_ID: &str = "synthetic-turn";
#[cfg(test)]
const RESUMED_SESSION_ID: &str = "pi-native-resume-1";
#[cfg(test)]
const RESUMED_SESSION_PATH: &str = "synthetic-pi-native-resume.jsonl";

#[cfg(test)]
pub fn replay_arm_for_scenario(
    adapter_id: &str,
    scenario: &str,
) -> Result<Box<dyn FrameReplay>, String> {
    if adapter_id != ADAPTER_ID {
        return Err(format!(
            "no replayable parser is registered for adapter {adapter_id}"
        ));
    }
    Ok(Box::new(Replay::for_launch(matches!(
        scenario,
        "native-resume" | "user-cancel"
    ))))
}

#[cfg(test)]
pub struct Replay {
    protocol: PiProtocol,
}

#[cfg(test)]
impl Replay {
    pub fn new() -> Self {
        Self::for_launch(false)
    }

    fn for_launch(resuming: bool) -> Self {
        Self {
            protocol: PiProtocol::new(replay_configuration(resuming))
                .with_request_id_prefix("lico-pi"),
        }
    }
}

#[cfg(test)]
impl Default for Replay {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl FrameReplay for Replay {
    fn feed(&mut self, frame: &RecordedFrame) -> Result<Vec<Value>, String> {
        if frame.channel != FRAMING {
            return Err(format!(
                "the pi transcript records the {:?} channel; this parser speaks {FRAMING}",
                frame.channel
            ));
        }
        if frame.direction != "agent-to-client" {
            return Err(format!(
                "the pi transcript records the agent's side of the session; a {:?} frame cannot \
                 be applied to a parser that has already consumed a response",
                frame.direction
            ));
        }
        let message = match rpc_protocol::decode_jsonl_line(&frame.payload) {
            Ok(Some(message)) => message,
            Ok(None) => return Ok(Vec::new()),
            Err(_) => return Ok(vec![json!({"error": "invalid_json"})]),
        };
        Ok(self
            .protocol
            .handle_message(message)
            .iter()
            .map(effect_fact)
            .collect())
    }
}

#[cfg(test)]
fn replay_configuration(resuming: bool) -> ProtocolConfig {
    ProtocolConfig {
        prompt: SYNTHETIC_PROMPT.to_string(),
        requested_session_id: if resuming {
            RESUMED_SESSION_ID.to_string()
        } else {
            String::new()
        },
        resume_session_path: resuming.then(|| PathBuf::from(RESUMED_SESSION_PATH)),
        cwd: SYNTHETIC_CWD.to_string(),
        model: None,
        model_provider: None,
        model_id: None,
        thinking_level: None,
        turn_id: SYNTHETIC_TURN_ID.to_string(),
    }
}

#[cfg(test)]
fn effect_fact(effect: &ProtocolEffect) -> Value {
    match effect {
        ProtocolEffect::Send(request) => {
            let mut fact = request.clone();
            fact["effect"] = json!("send");
            fact
        }
        ProtocolEffect::Interact(_) => json!({"effect": "interact"}),
        ProtocolEffect::Complete(outcome) => json!({
            "effect": "complete",
            "output": outcome.output,
            "sessionId": outcome.session_id,
            "turnId": outcome.turn_id,
            "turnStatus": outcome.turn_status,
            "effective": effective_settings(&outcome.effective),
        }),
        ProtocolEffect::Fail(failure) => json!({
            "effect": "fail",
            "code": failure.code,
            "message": host_failure_message(failure.code, failure.message),
            "stage": failure.stage,
            "userInteractionRequired": failure.user_interaction_required,
            "requestMethod": failure.request_method,
            "sessionId": failure.session_id,
            "turnId": failure.turn_id,
            "turnStatus": failure.turn_status,
        }),
    }
}

#[cfg(test)]
fn effective_settings(effective: &WireEffectiveSettings) -> Value {
    json!({
        "cwd": effective.cwd,
        "model": effective.model,
        "reasoningEffort": effective.reasoning_effort,
        "permissionMode": effective.permission_mode,
        "sandbox": effective.sandbox,
        "approvalPolicy": effective.approval_policy,
    })
}
