//! Host process supervision glue for Claude Code bidirectional `stream-json`.
//!
//! Wire framing, CLI argument assembly, stateful `stream_event`/`assistant`
//! deduplication, and terminal classification live in `a4aa_claude::stream_json`.
//! This module owns only the persistent supervised CLI pool, process-local turn
//! history, user-shell launch environment, bounded stdio readers, interactive
//! permission approval parking, progressive turn-event emission, capability
//! probing, and the replay arm.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use a4aa_claude::stream_json::{
    CapabilityProbe, ClaudeCodeParser, ClaudeEffect, ClaudeStreamEvent, DEFAULT_PERMISSION_MODE,
    DriverConfig, EffectiveSettings, LaunchIdentity, PermissionRequestDetails, ProtocolFailure,
    ProtocolFinishReport, completed_transitions, encode_message, failure_transitions,
    interrupt_control_request, permission_response, steer_user_frame,
};
use lico_agent_adapter_sdk::Transition;
use lico_agent_adapter_sdk::adapters::AdapterContract;
use lico_agent_adapter_sdk::port::{DurableIdentityRequest, ExecutionOutcome, ParserRegistration};
#[cfg(test)]
use lico_agent_adapter_sdk::replay::{FrameReplay, RecordedFrame};
use lico_agent_drivers::acp_session_transport::register_park_and_inbox;
use lico_agent_targets::platform::user_shell_environment;
use lico_foundation::platform::native_agent_interaction;
use lico_foundation::platform::process_supervisor::launch_context::McpLaunchScope;
use lico_foundation::platform::process_supervisor::{
    BoundedStdinWriter, IO_THREAD_EXIT_GRACE, SupervisedChild, TransportFinishFailure,
    configure_untrusted_agent_command, finish_protocol_transport, join_bounded,
};
use lico_foundation::platform::raw_execution::{
    RawExecutionBinding, RawExecutionBindingGuard, RawExecutionDirection, RawExecutionObserver,
    RawExecutionReader,
};
use lico_foundation::platform::turn_event_emit::{
    emit_agent_message_chunk_for_unit, emit_agent_message_completed_for_unit,
    emit_agent_processing, emit_turn_event,
};
#[cfg(test)]
use serde_json::Map;
use serde_json::{Value, json};
use uuid::Uuid;

/// Canonical adapter identifier for Claude Code.
pub(crate) const ADAPTER_ID: &str = "claude-code";

/// Driver identifier reported in execution records.
pub(crate) const DRIVER_ID: &str = "claude-code-stream-json";

/// Wire framing recorded by transcripts and declared in the adapter contract.
pub(crate) const FRAMING: &str = "lf-ndjson";

/// Runtime protocol identifier published by upstream `a4aa_claude::stream_json`.
pub(crate) const RUNTIME_PROTOCOL: &str = a4aa_claude::stream_json::RUNTIME_PROTOCOL;

/// Adapter declaration published to the adapter SDK registry.
pub(crate) const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);

/// Parser registration injected into `lico_agent_adapter_sdk`.
pub(crate) const REGISTRATION: ParserRegistration =
    ParserRegistration::new(CONTRACT, execution_transitions, valid_identity);

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PROTOCOL_LINE_BYTES: usize = 8 * 1024 * 1024;
const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_QUEUE_CAPACITY: usize = 4;
const MAX_POOLED_TRANSPORTS: usize = 8;
const MAX_TRACKED_SESSIONS: usize = 1024;

#[cfg(test)]
const REPLAY_TURN: &str = "synthetic-turn";
#[cfg(test)]
const REPLAY_PROMPT: &str = "synthetic-user-prompt";
#[cfg(test)]
const REPLAY_EXECUTABLE: &str = "claude";

/// Normalized transitions for one Claude Code execution outcome.
pub(crate) fn execution_transitions(outcome: &ExecutionOutcome<'_>) -> Vec<Transition> {
    let steps = match outcome.failure {
        None => completed_transitions(outcome.output),
        Some(failure) => failure_transitions(failure.code, failure.stage, failure.message),
    };
    super::wire_steps_to_transitions(steps)
}

/// Validate whether a durable native session identity has a valid Claude Code shape.
pub(crate) fn valid_identity(request: &DurableIdentityRequest<'_>) -> bool {
    valid_native_id(request.session_id) && !request.session_id.is_empty()
}

fn valid_native_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

/// Disposition returned by [`cancel`], [`steer`], and [`cleanup_session`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlDisposition {
    Accepted,
    NoActiveTurn,
    SessionUnavailable,
    TransportUnavailable,
}

/// Host execution result returned by [`execute`] and projected by driver normalization.
#[derive(Debug)]
pub struct RunResult {
    pub(crate) ok: bool,
    pub(crate) output: String,
    pub(crate) transitions: Vec<Transition>,
    pub(crate) error: Option<ProtocolFailure>,
    pub(crate) session_id: String,
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
    pub(crate) turn_status: String,
    pub(crate) effective: EffectiveSettings,
    pub(crate) status_code: Option<i32>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    pub(crate) started_at: String,
}

impl RunResult {
    fn failed(
        failure: ProtocolFailure,
        started_at: String,
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        let session_id = failure.session_id.clone().unwrap_or_default();
        let transitions = super::wire_steps_to_transitions(failure_transitions(
            failure.code,
            failure.stage,
            failure.message,
        ));
        Self {
            ok: false,
            output: String::new(),
            transitions,
            thread_id: failure
                .thread_id
                .clone()
                .unwrap_or_else(|| session_id.clone()),
            session_id,
            turn_id: failure.turn_id.clone().unwrap_or_default(),
            turn_status: failure.turn_status.clone().unwrap_or_default(),
            effective: EffectiveSettings::default(),
            error: Some(failure),
            status_code: None,
            stdout_truncated,
            stderr_truncated,
            started_at,
        }
    }
}

/// Probe the installed Claude Code CLI for `stream-json` capabilities.
pub(crate) fn probe(executable: &str, timeout_ms: u64, max_output: usize) -> CapabilityProbe {
    let version = run_probe_command(executable, "--version", timeout_ms, max_output);
    let help = run_probe_command(executable, "--help", timeout_ms, max_output);
    if version.is_none() && help.is_none() {
        CapabilityProbe::default()
    } else {
        CapabilityProbe::official(version == Some(true), help == Some(true))
    }
}

/// Cancel an active turn on a live process-local Claude Code session.
pub fn cancel(session_id: &str) -> ControlDisposition {
    let Some(managed) = lookup_session_transport(session_id) else {
        return ControlDisposition::SessionUnavailable;
    };
    if !session_is_active(&managed, session_id) {
        return ControlDisposition::NoActiveTurn;
    }
    send_turn_control(&managed, |acknowledged| ControlRequest::Cancel {
        session_id: session_id.to_string(),
        acknowledged,
    })
}

/// Steer an active turn on a live process-local Claude Code session.
pub fn steer(session_id: &str, text: &str) -> ControlDisposition {
    if text.trim().is_empty() || text.len() > 1024 * 1024 {
        return ControlDisposition::TransportUnavailable;
    }
    let Some(managed) = lookup_session_transport(session_id) else {
        return ControlDisposition::SessionUnavailable;
    };
    if !session_is_active(&managed, session_id) {
        return ControlDisposition::NoActiveTurn;
    }
    send_turn_control(&managed, |acknowledged| ControlRequest::Steer {
        session_id: session_id.to_owned(),
        text: text.to_owned(),
        acknowledged,
    })
}

/// Shut down and detach a live process-local Claude Code transport by session id.
pub fn cleanup_session(session_id: &str) -> ControlDisposition {
    let Some(managed) = lookup_session_transport(session_id) else {
        return ControlDisposition::SessionUnavailable;
    };
    if !managed.lifecycle.begin_closing() {
        return ControlDisposition::TransportUnavailable;
    }
    if let Ok(mut registry) = supervisor().lock() {
        detach_transport(&mut registry, managed.id);
    } else {
        return ControlDisposition::TransportUnavailable;
    }

    let active = managed
        .active_session
        .lock()
        .ok()
        .is_some_and(|value| value.is_some());
    if active {
        let (acknowledged, receiver) = mpsc::sync_channel(1);
        if managed
            .control_sender
            .try_send(ControlRequest::Cleanup { acknowledged })
            .is_err()
            || receiver.recv_timeout(CONTROL_ACK_TIMEOUT) != Ok(true)
        {
            return ControlDisposition::TransportUnavailable;
        }
    }
    let Ok(mut transport) = managed.transport.lock() else {
        return ControlDisposition::TransportUnavailable;
    };
    if transport.shutdown().is_err() {
        return ControlDisposition::TransportUnavailable;
    }
    clear_transcript(&managed);
    let _ = managed.lifecycle.mark_closed();
    ControlDisposition::Accepted
}

/// Read a backward page from the process-local transcript owned by `session_id`.
pub fn history(session_id: &str, before: Option<usize>, limit: usize) -> Option<Value> {
    let managed = lookup_session_transport(session_id)?;
    let transcript = managed.transcript.lock().ok()?;
    let (turns, next_before) = transcript.project_backward_page(before, limit);
    Some(json!({
        "continuityScope": "process-local",
        "nativeSessionId": session_id,
        "turnCount": transcript.turn_count(),
        "byteCount": transcript.byte_count(),
        "turns": turns,
        "nextBefore": next_before,
        "hasMore": next_before.is_some(),
    }))
}

/// Clear all pooled Claude Code transports for test isolation.
#[allow(dead_code)]
#[cfg(test)]
pub(crate) fn reset_sessions_for_test() -> ControlDisposition {
    let managed = {
        let Ok(mut registry) = supervisor().lock() else {
            return ControlDisposition::TransportUnavailable;
        };
        let transports = registry.transports.values().cloned().collect::<Vec<_>>();
        registry.transports.clear();
        registry.sessions.clear();
        transports
    };
    let mut failed = false;
    for transport in managed {
        if !transport.lifecycle.begin_closing() && transport.lifecycle.is_closed() {
            continue;
        }
        match transport.transport.lock() {
            Ok(mut inner) => {
                if inner.shutdown().is_ok() {
                    clear_transcript(&transport);
                    let _ = transport.lifecycle.mark_closed();
                } else {
                    failed = true;
                }
            }
            Err(_) => failed = true,
        }
    }
    if failed {
        ControlDisposition::TransportUnavailable
    } else {
        ControlDisposition::Accepted
    }
}

/// Execute one Claude Code `stream-json` turn over the persistent or freshly spawned CLI.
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
    let config = match DriverConfig::from_params(params, prompt, session_id, cwd) {
        Ok(config) => config,
        Err(failure) => return RunResult::failed(failure, started_at, false, false),
    };
    let scope = McpLaunchScope::from_params(params);
    let managed = match lookup_session_transport(&config.requested_session_id) {
        Some(managed) if managed.caller_scope.isolated() => {
            return RunResult::failed(
                ProtocolFailure::new(
                    "prism_session_busy",
                    "This session already has a scoped turn.",
                    "session/resume",
                ),
                started_at,
                false,
                false,
            );
        }
        Some(managed)
            if managed.caller_scope == scope
                && managed.identity.compatible_with(executable, &config, cwd) =>
        {
            managed
        }
        prior => {
            if let Some(managed) = prior {
                if managed.caller_scope != scope && managed.transport.try_lock().is_err() {
                    return RunResult::failed(
                        ProtocolFailure::new(
                            "prism_session_busy",
                            "This session already has an active turn.",
                            "session/resume",
                        ),
                        started_at,
                        false,
                        false,
                    );
                }
                remove_transport(&managed, true);
            }
            match spawn_transport(executable, &config, cwd, max_stderr, scope) {
                Ok(managed) => managed,
                Err(failure) => return RunResult::failed(failure, started_at, false, false),
            }
        }
    };
    let _lease = TurnLease(&managed);
    let mut transport = match managed.transport.lock() {
        Ok(transport) => transport,
        Err(_) => {
            remove_transport(&managed, false);
            return RunResult::failed(supervisor_failure(), started_at, false, false);
        }
    };
    let raw_execution = transport.bind_raw_execution();
    let known_session = managed
        .native_session_id
        .lock()
        .ok()
        .and_then(|value| value.clone());
    if !config.requested_session_id.is_empty()
        && known_session
            .as_deref()
            .is_some_and(|known| known != config.requested_session_id.as_str())
    {
        drop(raw_execution);
        drop(transport);
        remove_transport(&managed, true);
        return RunResult::failed(
            ProtocolFailure::new(
                "claude_code_session_mismatch",
                "The live Claude Code process is not bound to the requested conversation.",
                "session/resume",
            )
            .with_session(Some(&config.requested_session_id))
            .with_turn(&config.turn_id),
            started_at,
            false,
            false,
        );
    }

    let expected_session = known_session.clone().or_else(|| {
        (!config.requested_session_id.is_empty()).then(|| config.requested_session_id.clone())
    });
    set_active_session(&managed, expected_session.clone());
    let message = config.stdin_message();
    let initial_write = write_message(&mut transport.stdin, &message);
    let governed_run =
        lico_agent_drivers::acp_session_transport::governance::governed_run_id(params);
    let (outcome, failure, stdout_truncated) = if initial_write.is_err() {
        (
            None,
            Some(
                ProtocolFailure::new(
                    "claude_code_write_failed",
                    "Claude Code stopped accepting streamed user messages.",
                    "protocol/write",
                )
                .with_session(known_session.as_deref())
                .with_turn(&config.turn_id),
            ),
            false,
        )
    } else {
        let deadline =
            (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
        run_turn_loop(
            &mut transport,
            &managed,
            &config,
            expected_session,
            governed_run.as_deref(),
            deadline,
            max_stdout,
        )
    };
    let stderr_truncated = transport.stderr_truncated.load(Ordering::Relaxed);
    set_active_session(&managed, None);
    drop(raw_execution);
    drop(transport);

    if let Some(outcome) = outcome {
        if let Err(failure) = bind_session(&managed, &outcome.session_id) {
            remove_transport(&managed, true);
            return RunResult::failed(
                failure.with_turn(&outcome.turn_id),
                started_at,
                false,
                stderr_truncated,
            );
        }
        record_success(
            &managed,
            &outcome.turn_id,
            &config.prompt,
            outcome.events,
            &outcome.output,
        );
        let transitions = super::wire_steps_to_transitions(completed_transitions(&outcome.output));
        return RunResult {
            ok: true,
            output: outcome.output,
            transitions,
            error: None,
            thread_id: outcome.session_id.clone(),
            session_id: outcome.session_id,
            turn_id: outcome.turn_id,
            turn_status: "completed".to_string(),
            effective: outcome.effective,
            status_code: None,
            stdout_truncated,
            stderr_truncated,
            started_at,
        };
    }

    let failure = failure.unwrap_or_else(|| {
        ProtocolFailure::new(
            "claude_code_turn_failed",
            "Claude Code did not complete the requested turn.",
            "turn/completed",
        )
        .with_turn(&config.turn_id)
    });
    if requires_transport_reset(&failure) {
        remove_transport(&managed, true);
    }
    RunResult::failed(failure, started_at, stdout_truncated, stderr_truncated)
}

/// Build the recorded-transcript replay arm for the `claude-code` adapter.
#[cfg(test)]
pub(crate) fn replay_arm_for_scenario(
    adapter_id: &str,
    scenario: &str,
) -> Result<Box<dyn FrameReplay>, String> {
    if adapter_id != ADAPTER_ID {
        return Err(format!(
            "the Claude Code package carries no replayable parser for adapter {adapter_id}"
        ));
    }
    Ok(Box::new(Replay::new(scenario)))
}

fn session_is_active(managed: &ManagedTransport, session_id: &str) -> bool {
    managed
        .active_session
        .lock()
        .ok()
        .and_then(|value| value.clone())
        .as_deref()
        == Some(session_id)
}

fn send_turn_control(
    managed: &ManagedTransport,
    build: impl FnOnce(SyncSender<bool>) -> ControlRequest,
) -> ControlDisposition {
    let (acknowledged, receiver) = mpsc::sync_channel(1);
    if managed
        .control_sender
        .try_send(build(acknowledged))
        .is_err()
    {
        return ControlDisposition::TransportUnavailable;
    }
    match receiver.recv_timeout(CONTROL_ACK_TIMEOUT) {
        Ok(true) => ControlDisposition::Accepted,
        Ok(false) => ControlDisposition::NoActiveTurn,
        Err(_) => ControlDisposition::TransportUnavailable,
    }
}

#[derive(Debug)]
enum ControlRequest {
    Cancel {
        session_id: String,
        acknowledged: SyncSender<bool>,
    },
    Steer {
        session_id: String,
        text: String,
        acknowledged: SyncSender<bool>,
    },
    Cleanup {
        acknowledged: SyncSender<bool>,
    },
}

#[repr(u8)]
enum TransportState {
    Live = 0,
    Closing = 1,
    Closed = 2,
}

#[derive(Debug)]
struct TransportLifecycle {
    state: AtomicU8,
}

impl Default for TransportLifecycle {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(TransportState::Live as u8),
        }
    }
}

impl TransportLifecycle {
    fn is_live(&self) -> bool {
        self.state.load(Ordering::Acquire) == TransportState::Live as u8
    }

    #[allow(dead_code)]
    #[cfg(test)]
    fn is_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) == TransportState::Closed as u8
    }

    fn begin_closing(&self) -> bool {
        self.state
            .compare_exchange(
                TransportState::Live as u8,
                TransportState::Closing as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn mark_closed(&self) -> bool {
        self.state
            .compare_exchange(
                TransportState::Closing as u8,
                TransportState::Closed as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

#[derive(Clone, Debug)]
struct TranscriptTurn {
    turn_id: String,
    prompt: String,
    events: Vec<Value>,
    output: String,
}

#[derive(Debug)]
struct CompleteTranscript {
    turns: Vec<TranscriptTurn>,
    byte_count: usize,
}

impl CompleteTranscript {
    fn new() -> Self {
        Self {
            turns: Vec::new(),
            byte_count: 0,
        }
    }

    fn record_success(&mut self, turn_id: &str, prompt: &str, events: Vec<Value>, output: &str) {
        let output_bytes = output.len();
        if turn_id.trim().is_empty() || output.is_empty() {
            return;
        }
        self.turns.push(TranscriptTurn {
            turn_id: turn_id.to_string(),
            prompt: prompt.to_string(),
            events,
            output: output.to_string(),
        });
        self.byte_count = self.byte_count.saturating_add(output_bytes);
    }

    fn project_backward_page(
        &self,
        before: Option<usize>,
        limit: usize,
    ) -> (Vec<Value>, Option<usize>) {
        let end = before.unwrap_or(self.turns.len()).min(self.turns.len());
        let start = end.saturating_sub(limit);
        let turns = self.turns[start..end]
            .iter()
            .map(|turn| {
                json!({
                    "turnId": turn.turn_id,
                    "prompt": turn.prompt,
                    "events": turn.events,
                    "output": turn.output
                })
            })
            .collect();
        (turns, (start > 0).then_some(start))
    }

    fn turn_count(&self) -> usize {
        self.turns.len()
    }

    fn byte_count(&self) -> usize {
        self.byte_count
    }

    fn clear(&mut self) {
        self.turns.clear();
        self.byte_count = 0;
    }
}

#[derive(Debug, Default)]
struct SupervisorRegistry {
    transports: HashMap<u64, Arc<ManagedTransport>>,
    sessions: HashMap<String, Weak<ManagedTransport>>,
}

#[derive(Debug)]
struct ManagedTransport {
    id: u64,
    identity: LaunchIdentity,
    caller_scope: McpLaunchScope,
    transport: Mutex<PersistentTransport>,
    control_sender: SyncSender<ControlRequest>,
    native_session_id: Mutex<Option<String>>,
    active_session: Mutex<Option<String>>,
    lifecycle: TransportLifecycle,
    transcript: Mutex<CompleteTranscript>,
}

static NEXT_TRANSPORT_ID: AtomicU64 = AtomicU64::new(1);
static SUPERVISOR: OnceLock<Mutex<SupervisorRegistry>> = OnceLock::new();

fn supervisor() -> &'static Mutex<SupervisorRegistry> {
    SUPERVISOR.get_or_init(|| Mutex::new(SupervisorRegistry::default()))
}

fn supervisor_failure() -> ProtocolFailure {
    ProtocolFailure::new(
        "claude_code_supervisor_unavailable",
        "Claude Code supervisor state is unavailable.",
        "process/supervisor",
    )
}

fn pipe_failure() -> ProtocolFailure {
    ProtocolFailure::new(
        "claude_code_pipe_failed",
        "Claude Code standard I/O is unavailable.",
        "process/start",
    )
}

fn launch_command(identity: &LaunchIdentity) -> Command {
    let mut command = Command::new(&identity.executable);
    user_shell_environment::apply_to_command(&mut command);
    command
        .args(identity.args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = executable_augmented_path(
        &identity.executable,
        user_shell_environment::get("PATH").map(OsStr::new),
    ) {
        command.env("PATH", path);
    }
    if let Some(cwd) = identity.cwd.as_ref() {
        command.current_dir(cwd);
    }
    command
}

fn executable_augmented_path(executable: &str, inherited: Option<&OsStr>) -> Option<OsString> {
    let parent = Path::new(executable).parent()?.as_os_str();
    if parent.is_empty() {
        return None;
    }
    let mut paths = vec![PathBuf::from(parent)];
    if let Some(inherited) = inherited {
        paths.extend(std::env::split_paths(inherited));
    }
    std::env::join_paths(paths).ok()
}

fn spawn_transport(
    executable: &str,
    config: &DriverConfig,
    cwd: Option<&Path>,
    max_stderr: usize,
    caller_scope: McpLaunchScope,
) -> Result<Arc<ManagedTransport>, ProtocolFailure> {
    let identity = LaunchIdentity::new(executable, config, cwd)
        .with_default_permission_mode(DEFAULT_PERMISSION_MODE);
    let mut command = launch_command(&identity);
    caller_scope.apply(&mut command);
    let mut registry = supervisor().lock().map_err(|_| supervisor_failure())?;
    if registry.transports.len() >= MAX_POOLED_TRANSPORTS {
        return Err(ProtocolFailure::new(
            "claude_code_transport_capacity",
            "Claude Code reached the bounded persistent transport capacity.",
            "process/supervisor",
        ));
    }
    let (control_sender, control_receiver) = mpsc::sync_channel(CONTROL_QUEUE_CAPACITY);
    let transport = PersistentTransport::spawn(command, control_receiver, max_stderr)?;
    let id = NEXT_TRANSPORT_ID.fetch_add(1, Ordering::Relaxed);
    let managed = Arc::new(ManagedTransport {
        id,
        identity,
        caller_scope,
        transport: Mutex::new(transport),
        control_sender,
        native_session_id: Mutex::new(None),
        active_session: Mutex::new(None),
        lifecycle: TransportLifecycle::default(),
        transcript: Mutex::new(CompleteTranscript::new()),
    });
    registry.transports.insert(id, Arc::clone(&managed));
    Ok(managed)
}

struct TurnLease<'a>(&'a Arc<ManagedTransport>);

impl Drop for TurnLease<'_> {
    fn drop(&mut self) {
        if self.0.caller_scope.isolated() {
            remove_transport(self.0, true);
        }
    }
}

fn bind_session(managed: &Arc<ManagedTransport>, session_id: &str) -> Result<(), ProtocolFailure> {
    if !valid_native_id(session_id) || !managed.lifecycle.is_live() {
        return Err(ProtocolFailure::new(
            "claude_code_session_id_invalid",
            "Claude Code returned an invalid native conversation identifier.",
            "session/open",
        ));
    }
    let mut registry = supervisor().lock().map_err(|_| supervisor_failure())?;
    registry
        .sessions
        .retain(|_, transport| transport.strong_count() > 0);
    if !registry.transports.contains_key(&managed.id)
        || registry.sessions.get(session_id).is_some_and(|existing| {
            existing
                .upgrade()
                .is_some_and(|owner| owner.id != managed.id)
        })
        || (registry.sessions.len() >= MAX_TRACKED_SESSIONS
            && !registry.sessions.contains_key(session_id))
    {
        return Err(ProtocolFailure::new(
            "claude_code_session_capacity",
            "Claude Code could not bind the native conversation safely.",
            "process/supervisor",
        ));
    }
    let mut native = managed
        .native_session_id
        .lock()
        .map_err(|_| supervisor_failure())?;
    if native
        .as_deref()
        .is_some_and(|existing| existing != session_id)
    {
        return Err(ProtocolFailure::new(
            "claude_code_session_mismatch",
            "Claude Code returned a different conversation than requested.",
            "session/open",
        ));
    }
    *native = Some(session_id.to_string());
    registry
        .sessions
        .insert(session_id.to_string(), Arc::downgrade(managed));
    Ok(())
}

fn detach_transport(registry: &mut SupervisorRegistry, transport_id: u64) {
    registry.transports.remove(&transport_id);
    registry.sessions.retain(|_, transport| {
        transport
            .upgrade()
            .is_some_and(|managed| managed.id != transport_id)
    });
}

fn lookup_session_transport(session_id: &str) -> Option<Arc<ManagedTransport>> {
    if !valid_native_id(session_id) {
        return None;
    }
    let registry = supervisor().lock().ok()?;
    let managed = registry.sessions.get(session_id)?.upgrade()?;
    managed.lifecycle.is_live().then_some(managed)
}

fn remove_transport(managed: &Arc<ManagedTransport>, cleanup: bool) {
    if let Ok(mut registry) = supervisor().lock() {
        detach_transport(&mut registry, managed.id);
    }
    if cleanup
        && managed.lifecycle.begin_closing()
        && let Ok(mut transport) = managed.transport.lock()
        && transport.shutdown().is_ok()
    {
        clear_transcript(managed);
        let _ = managed.lifecycle.mark_closed();
    }
}

fn set_active_session(managed: &ManagedTransport, session_id: Option<String>) {
    if let Ok(mut active) = managed.active_session.lock() {
        *active = session_id;
    }
}

fn record_success(
    managed: &ManagedTransport,
    turn_id: &str,
    prompt: &str,
    events: Vec<Value>,
    output: &str,
) {
    if managed.lifecycle.is_live()
        && let Ok(mut transcript) = managed.transcript.lock()
    {
        transcript.record_success(turn_id, prompt, events, output);
    }
}

fn clear_transcript(managed: &ManagedTransport) {
    if let Ok(mut transcript) = managed.transcript.lock() {
        transcript.clear();
    }
}

fn requires_transport_reset(failure: &ProtocolFailure) -> bool {
    matches!(
        failure.code,
        "claude_code_write_failed"
            | "claude_code_timeout"
            | "claude_code_invalid_json"
            | "claude_code_output_limit"
            | "claude_code_read_failed"
            | "claude_code_exited"
            | "claude_code_cleanup_requested"
            | "claude_code_session_mismatch"
            | "claude_code_session_id_invalid"
            | "claude_code_authentication_required"
    )
}

#[derive(Debug)]
enum TransportEvent {
    Line(Vec<u8>),
    LineLimitExceeded,
    StdoutReadFailed,
    StdoutClosed,
}

#[derive(Debug)]
struct PersistentTransport {
    child: SupervisedChild,
    stdin: BoundedStdinWriter,
    receiver: Receiver<TransportEvent>,
    control_receiver: Receiver<ControlRequest>,
    stdout_handle: Option<thread::JoinHandle<()>>,
    stderr_handle: Option<thread::JoinHandle<()>>,
    stderr_truncated: Arc<AtomicBool>,
    raw_execution: RawExecutionBinding,
    initial_raw_execution: Option<RawExecutionBindingGuard>,
    closed: bool,
}

impl PersistentTransport {
    fn spawn(
        mut command: Command,
        control_receiver: Receiver<ControlRequest>,
        max_stderr: usize,
    ) -> Result<Self, ProtocolFailure> {
        let mut child = SupervisedChild::spawn(&mut command).map_err(|error| {
            let message = match error.kind() {
                io::ErrorKind::NotFound => "The Claude Code executable is not available.",
                io::ErrorKind::PermissionDenied => {
                    "The Claude Code executable is not permitted to run."
                }
                _ => "Claude Code could not be started.",
            };
            ProtocolFailure::new("claude_code_start_failed", message, "process/start")
        })?;
        let stdout = child.stdout().ok_or_else(pipe_failure)?;
        let stderr = child.stderr().ok_or_else(pipe_failure)?;
        let stdin = child.stdin().ok_or_else(pipe_failure)?;
        let raw_execution = RawExecutionBinding::default();
        let initial_raw_execution = Some(raw_execution.bind_current());
        let (sender, receiver) = mpsc::channel();
        let stdout = RawExecutionReader::new(
            stdout,
            raw_execution.clone(),
            ADAPTER_ID,
            RawExecutionDirection::Received,
        );
        let stdout_handle =
            thread::spawn(move || read_protocol_messages(BufReader::new(stdout), sender));
        let stderr_truncated = Arc::new(AtomicBool::new(false));
        let stderr_flag = Arc::clone(&stderr_truncated);
        let stderr_observer = raw_execution.clone();
        let stderr_handle =
            thread::spawn(move || drain_stderr(stderr, max_stderr, &stderr_flag, &stderr_observer));
        Ok(Self {
            child,
            stdin: BoundedStdinWriter::new(stdin),
            receiver,
            control_receiver,
            stdout_handle: Some(stdout_handle),
            stderr_handle: Some(stderr_handle),
            stderr_truncated,
            raw_execution,
            initial_raw_execution,
            closed: false,
        })
    }

    fn bind_raw_execution(&mut self) -> RawExecutionBindingGuard {
        match self.initial_raw_execution.take() {
            Some(guard) => guard.rebind_current(),
            None => self.raw_execution.bind_current(),
        }
    }

    fn shutdown(&mut self) -> Result<(), TransportFinishFailure> {
        if self.closed {
            return Ok(());
        }
        let stdout = self
            .stdout_handle
            .take()
            .ok_or(TransportFinishFailure::Lifecycle)?;
        let stderr = self
            .stderr_handle
            .take()
            .ok_or(TransportFinishFailure::Lifecycle)?;
        finish_protocol_transport(&mut self.child, &mut self.stdin, stdout, stderr)?;
        self.closed = true;
        Ok(())
    }
}

impl Drop for PersistentTransport {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn write_message(stdin: &mut BoundedStdinWriter, message: &Value) -> io::Result<()> {
    let bytes = encode_message(message)?;
    if let Some(observer) = RawExecutionObserver::current() {
        observer.record_bytes(ADAPTER_ID, RawExecutionDirection::Sent, &bytes);
    }
    stdin
        .enqueue(bytes)
        .map_err(|_| io::Error::other("Claude Code protocol write failed"))
}

fn read_protocol_messages<R: BufRead>(mut reader: R, sender: Sender<TransportEvent>) {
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
            if !line.is_empty() && send_protocol_line(&line, &sender).is_err() {
                return;
            }
            let _ = sender.send(TransportEvent::StdoutClosed);
            return;
        }
        let consumed = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len().saturating_add(consumed) > MAX_PROTOCOL_LINE_BYTES {
            let _ = sender.send(TransportEvent::LineLimitExceeded);
            return;
        }
        line.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if line.last() == Some(&b'\n') {
            if send_protocol_line(&line, &sender).is_err() {
                return;
            }
            line.clear();
        }
    }
}

fn send_protocol_line(line: &[u8], sender: &Sender<TransportEvent>) -> Result<(), ()> {
    sender
        .send(TransportEvent::Line(line.to_vec()))
        .map_err(|_| ())
}

fn drain_stderr(
    mut stderr: impl Read,
    max_bytes: usize,
    truncated: &AtomicBool,
    observer: &RawExecutionBinding,
) {
    let mut retained = 0usize;
    let mut buffer = [0u8; 8192];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                observer.record_bytes(ADAPTER_ID, RawExecutionDirection::Stderr, &buffer[..read]);
                let keep = max_bytes.saturating_sub(retained).min(read);
                retained = retained.saturating_add(keep);
                if keep < read {
                    truncated.store(true, Ordering::Relaxed);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

enum ApprovalRoute {
    Direct {
        token: String,
        decision_rx: Receiver<bool>,
    },
    Governed(lico_agent_drivers::acp_session_transport::governance::GovernedApproval),
}

impl Drop for ApprovalRoute {
    fn drop(&mut self) {
        if let Self::Direct { token, .. } = self {
            native_agent_interaction::abandon(token);
        }
    }
}

struct PendingApproval {
    request_id: String,
    tool_use_id: Option<String>,
    route: ApprovalRoute,
}

impl PendingApproval {
    fn try_resolve(
        &mut self,
        transport: &mut PersistentTransport,
    ) -> Result<Option<bool>, ProtocolFailure> {
        use lico_agent_drivers::acp_session_transport::governance::Decision;

        let allow = match &mut self.route {
            ApprovalRoute::Direct { decision_rx, .. } => match decision_rx.try_recv() {
                Ok(allow) => allow,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => {
                    return Err(ProtocolFailure::new(
                        "claude_code_approval_park_disconnected",
                        "Claude Code approval park channel disconnected.",
                        "server/request",
                    ));
                }
            },
            ApprovalRoute::Governed(governed) => match governed.poll() {
                Decision::Defer => return Ok(None),
                Decision::AllowOnce => true,
                Decision::Deny => false,
            },
        };
        write_message(
            &mut transport.stdin,
            &permission_response(&self.request_id, self.tool_use_id.as_deref(), allow),
        )
        .map_err(|_| {
            ProtocolFailure::new(
                "claude_code_write_failed",
                "Claude Code stopped accepting the approval response.",
                "protocol/write",
            )
        })?;
        Ok(Some(allow))
    }
}

fn park_external_approval(
    session_id: &str,
    turn_id: &str,
    governed_run_id: Option<&str>,
    request: &PermissionRequestDetails,
) -> Result<PendingApproval, ProtocolFailure> {
    let tools = request.tool_name.clone().into_iter().collect::<Vec<_>>();
    if let Some(run_id) = governed_run_id {
        let governed =
            lico_agent_drivers::acp_session_transport::governance::GovernedApproval::submit(
                run_id,
                session_id,
                turn_id,
                json!(request.request_id),
                &request.summary,
                tools,
            )
            .map_err(|_| {
                ProtocolFailure::new(
                    "claude_code_governed_approval_rejected",
                    "Claude Code permission request could not be registered with the Prism approval broker.",
                    "server/request",
                )
                .with_session((!session_id.is_empty()).then_some(session_id))
                .with_turn(turn_id)
            })?;
        return Ok(PendingApproval {
            request_id: request.request_id.clone(),
            tool_use_id: request.tool_use_id.clone(),
            route: ApprovalRoute::Governed(governed),
        });
    }
    let (decision_tx, decision_rx) = mpsc::sync_channel(1);
    let token = Uuid::new_v4().to_string();
    if let Err(failure) = register_park_and_inbox(
        &token,
        session_id,
        turn_id,
        ADAPTER_ID,
        &json!({ "request_id": request.request_id }),
        &request.summary,
        None,
        &tools,
        decision_tx,
    ) {
        let mut converted = ProtocolFailure::new(failure.code, failure.message, failure.stage);
        if let Some(turn_id) = failure.turn_id.as_deref() {
            converted = converted.with_turn(turn_id);
        }
        return Err(converted);
    }
    Ok(PendingApproval {
        request_id: request.request_id.clone(),
        tool_use_id: request.tool_use_id.clone(),
        route: ApprovalRoute::Direct { token, decision_rx },
    })
}

fn run_turn_loop(
    transport: &mut PersistentTransport,
    managed: &Arc<ManagedTransport>,
    config: &DriverConfig,
    known_session: Option<String>,
    governed_run_id: Option<&str>,
    mut deadline: Option<Instant>,
    max_stdout: Option<usize>,
) -> (Option<ProtocolFinishReport>, Option<ProtocolFailure>, bool) {
    let mut state = ClaudeCodeParser::new(config, &managed.identity, known_session);
    let mut observed_bytes = 0usize;
    let mut pending_approval: Option<(PendingApproval, Instant)> = None;
    loop {
        if let Some(failure) = handle_control_requests(transport, &mut state) {
            return (None, Some(failure), false);
        }
        if transport.stdin.check_health().is_err() {
            return (
                None,
                Some(state.failure(
                    "claude_code_write_failed",
                    "Claude Code stopped accepting streamed messages.",
                    "protocol/write",
                )),
                false,
            );
        }
        let resolved_approval = match pending_approval.as_mut() {
            Some((approval, parked_at)) => match approval.try_resolve(transport) {
                Ok(Some(_allow)) => Some(*parked_at),
                Ok(None) => None,
                Err(failure) => return (None, Some(failure), false),
            },
            None => None,
        };
        if let Some(parked_at) = resolved_approval {
            if let Some(current) = deadline {
                deadline = current.checked_add(parked_at.elapsed()).or(Some(current));
            }
            pending_approval.take();
        }
        let now = Instant::now();
        if pending_approval.is_none() && deadline.is_some_and(|limit| now >= limit) {
            let mut failure = state.failure(
                "claude_code_timeout",
                "Claude Code timed out before the turn completed.",
                "turn/wait",
            );
            failure.turn_status = Some("timeout".to_string());
            return (None, Some(failure), false);
        }
        let wait = if pending_approval.is_some() {
            PROCESS_POLL_INTERVAL
        } else {
            deadline
                .map(|limit| (limit - now).min(PROCESS_POLL_INTERVAL))
                .unwrap_or(PROCESS_POLL_INTERVAL)
        };
        match transport.receiver.recv_timeout(wait) {
            Ok(TransportEvent::Line(line)) => {
                let bytes = line.len();
                if let Some(max_stdout) = max_stdout {
                    observed_bytes = observed_bytes.saturating_add(bytes);
                    if observed_bytes > max_stdout {
                        return (
                            None,
                            Some(state.failure(
                                "claude_code_output_limit",
                                "Claude Code exceeded the configured structured output limit.",
                                "protocol/read",
                            )),
                            true,
                        );
                    }
                }
                let parsed = state.parse_line(&line);
                emit_claude_stream_events(&mut state);
                let effect = match parsed {
                    Ok(Some(effect)) => effect,
                    Ok(None) => continue,
                    Err(failure) => return (None, Some(failure), false),
                };
                match effect {
                    ClaudeEffect::Permission(request) => {
                        if pending_approval.is_some() {
                            return (
                                None,
                                Some(state.failure(
                                    "claude_code_interaction_concurrent_unsupported",
                                    "Claude Code requested another permission before the active interaction was resolved.",
                                    "server/request",
                                )),
                                false,
                            );
                        }
                        let session_id = state
                            .state()
                            .observed_session_id
                            .as_deref()
                            .or(state.state().expected_session_id.as_deref())
                            .unwrap_or_default();
                        let approval = match park_external_approval(
                            session_id,
                            &config.turn_id,
                            governed_run_id,
                            &request,
                        ) {
                            Ok(approval) => approval,
                            Err(failure) => return (None, Some(failure), false),
                        };
                        pending_approval = Some((approval, Instant::now()));
                    }
                    ClaudeEffect::Control { response } => {
                        if !response.is_null()
                            && write_message(&mut transport.stdin, &response).is_err()
                        {
                            return (
                                None,
                                Some(state.failure(
                                    "claude_code_write_failed",
                                    "Claude Code stopped accepting control responses.",
                                    "permission/response",
                                )),
                                false,
                            );
                        }
                    }
                    ClaudeEffect::ProtocolFinished(report) => return (Some(report), None, false),
                    ClaudeEffect::Progress { session_id } => {
                        if !session_id.is_empty() {
                            if let Err(failure) = bind_session(managed, &session_id) {
                                return (None, Some(failure.with_turn(&config.turn_id)), false);
                            }
                            set_active_session(managed, Some(session_id.clone()));
                            emit_turn_event(
                                "dispatch.turn.bound",
                                &session_id,
                                &config.turn_id,
                                json!({"nativeSteer": true}),
                            );
                        }
                    }
                }
            }
            Ok(TransportEvent::LineLimitExceeded) => {
                return (
                    None,
                    Some(state.failure(
                        "claude_code_output_limit",
                        "Claude Code exceeded the hard structured-event limit.",
                        "protocol/read",
                    )),
                    true,
                );
            }
            Ok(TransportEvent::StdoutReadFailed) => {
                return (
                    None,
                    Some(state.failure(
                        "claude_code_read_failed",
                        "Claude Code structured output could not be read.",
                        "protocol/read",
                    )),
                    false,
                );
            }
            Ok(TransportEvent::StdoutClosed) | Err(RecvTimeoutError::Disconnected) => {
                if state.cancel_was_requested() {
                    let mut failure = state.failure(
                        "claude_code_turn_cancelled",
                        "Claude Code turn was cancelled by the user.",
                        "turn/cancelled",
                    );
                    failure.turn_status = Some("cancelled".to_string());
                    return (None, Some(failure), false);
                }
                return (
                    None,
                    Some(state.failure(
                        "claude_code_exited",
                        "Claude Code exited before the turn completed.",
                        "process/exit",
                    )),
                    false,
                );
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn emit_claude_stream_events(parser: &mut ClaudeCodeParser) {
    for event in parser.drain_stream_events() {
        match event {
            ClaudeStreamEvent::TurnAccepted {
                session_id,
                turn_id,
            } => emit_turn_event(
                "agent.turn.accepted",
                &session_id,
                &turn_id,
                json!({"evidenceKind": "stream-init"}),
            ),
            ClaudeStreamEvent::MessageChunk {
                session_id,
                turn_id,
                message_unit,
                text,
            } => emit_agent_message_chunk_for_unit(&session_id, &turn_id, &message_unit, &text),
            ClaudeStreamEvent::MessageCompleted {
                session_id,
                turn_id,
                message_unit,
                text,
            } => emit_agent_message_completed_for_unit(&session_id, &turn_id, &message_unit, &text),
            ClaudeStreamEvent::Processing {
                session_id,
                turn_id,
                evidence_kind,
                tool_name,
            } => emit_agent_processing(&session_id, &turn_id, evidence_kind, tool_name.as_deref()),
            ClaudeStreamEvent::PermissionDenied {
                session_id,
                turn_id,
                tool_name,
                tool_use_id,
            } => {
                let payload = match (tool_name.as_deref(), tool_use_id.as_deref()) {
                    (None, None) => json!({"text": "Claude Code reported a permission denial."}),
                    _ => {
                        let tool = tool_name.as_deref().unwrap_or("tool");
                        let use_id = tool_use_id.as_deref().unwrap_or_default();
                        json!({
                            "toolName": tool,
                            "toolUseId": use_id,
                            "text": format!("{tool} was denied permission."),
                        })
                    }
                };
                emit_turn_event("permission.denied", &session_id, &turn_id, payload);
            }
            ClaudeStreamEvent::UnsupportedControl {
                session_id,
                turn_id,
                request_method,
            } => emit_turn_event(
                "agent.interaction.unsupported",
                &session_id,
                &turn_id,
                json!({"requestMethod": request_method}),
            ),
            ClaudeStreamEvent::TurnCompleted {
                session_id,
                turn_id,
                output,
            } => emit_turn_event(
                "dispatch.turn.completed",
                &session_id,
                &turn_id,
                json!({"output": output}),
            ),
        }
    }
}

fn handle_control_requests(
    transport: &mut PersistentTransport,
    state: &mut ClaudeCodeParser,
) -> Option<ProtocolFailure> {
    loop {
        match transport.control_receiver.try_recv() {
            Ok(ControlRequest::Cancel {
                session_id,
                acknowledged,
            }) => {
                let matches = current_session_matches(state, &session_id);
                if matches {
                    state.mark_cancel_requested();
                }
                let written = matches
                    && write_message(&mut transport.stdin, &interrupt_control_request()).is_ok();
                let _ = acknowledged.send(written);
                if matches && !written {
                    return Some(state.failure(
                        "claude_code_write_failed",
                        "Claude Code stopped accepting an interrupt request.",
                        "turn/cancel",
                    ));
                }
            }
            Ok(ControlRequest::Steer {
                session_id,
                text,
                acknowledged,
            }) => {
                let matches = current_session_matches(state, &session_id);
                let written = matches
                    && steer_user_frame(&text).is_some_and(|message| {
                        write_message(&mut transport.stdin, &message).is_ok()
                    });
                let _ = acknowledged.send(written);
                if matches && !written {
                    return Some(state.failure(
                        "claude_code_write_failed",
                        "Claude Code stopped accepting streamed guidance.",
                        "turn/steer",
                    ));
                }
            }
            Ok(ControlRequest::Cleanup { acknowledged }) => {
                let _ = write_message(&mut transport.stdin, &interrupt_control_request());
                let _ = acknowledged.send(true);
                return Some(state.failure(
                    "claude_code_cleanup_requested",
                    "Claude Code transport cleanup was requested.",
                    "process/cleanup",
                ));
            }
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                return Some(state.failure(
                    "claude_code_supervisor_unavailable",
                    "Claude Code supervisor control channel is unavailable.",
                    "process/supervisor",
                ));
            }
        }
    }
}

fn current_session_matches(state: &ClaudeCodeParser, session_id: &str) -> bool {
    let current = state
        .state()
        .observed_session_id
        .as_deref()
        .or(state.state().expected_session_id.as_deref());
    current == Some(session_id)
}

fn run_probe_command(
    executable: &str,
    argument: &str,
    timeout_ms: u64,
    max_output: usize,
) -> Option<bool> {
    let mut command = Command::new(executable);
    command
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    user_shell_environment::apply_to_command(&mut command);
    configure_untrusted_agent_command(&mut command);
    let mut child = SupervisedChild::spawn(&mut command).ok()?;
    let stdout = child.stdout()?;
    let stderr = child.stderr()?;
    let stdout_handle = thread::spawn(move || read_bounded(stdout, max_output));
    let stderr_handle = thread::spawn(move || read_bounded(stderr, max_output));
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while (!stdout_handle.is_finished() || !stderr_handle.is_finished())
        && Instant::now() < deadline
    {
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    let timed_out = !stdout_handle.is_finished() || !stderr_handle.is_finished();
    let status = child.terminate_tree().ok().flatten();
    let stdout_truncated = join_bounded(stdout_handle, IO_THREAD_EXIT_GRACE).ok()?;
    let stderr_truncated = join_bounded(stderr_handle, IO_THREAD_EXIT_GRACE).ok()?;
    Some(
        !timed_out
            && status.is_some_and(|value| value.success())
            && !stdout_truncated
            && !stderr_truncated,
    )
}

fn read_bounded(mut reader: impl Read, max_bytes: usize) -> bool {
    let mut observed = 0usize;
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return truncated,
            Ok(read) => {
                observed = observed.saturating_add(read);
                truncated |= observed > max_bytes;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return true,
        }
    }
}

#[cfg(test)]
struct Replay {
    config: DriverConfig,
    identity: LaunchIdentity,
    parser: Option<ClaudeCodeParser>,
}

#[cfg(test)]
impl Replay {
    fn new(scenario: &str) -> Self {
        let resume = (scenario == "native-resume").then(|| "synthetic-session".to_owned());
        Self {
            config: DriverConfig {
                prompt: REPLAY_PROMPT.to_owned(),
                requested_session_id: resume.clone().unwrap_or_default(),
                model: None,
                reasoning_effort: None,
                permission_mode: None,
                allowed_tools: None,
                private_instructions: None,
                turn_id: REPLAY_TURN.to_owned(),
            },
            identity: LaunchIdentity {
                executable: REPLAY_EXECUTABLE.to_owned(),
                cwd: None,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
                allowed_tools: None,
                private_instructions: None,
                resume_session_id: resume,
            },
            parser: None,
        }
    }
}

#[cfg(test)]
impl FrameReplay for Replay {
    fn feed(&mut self, frame: &RecordedFrame) -> Result<Vec<Value>, String> {
        if frame.direction != "agent-to-client" {
            return Err(format!(
                "a claude-code transcript records the CLI's agent-to-client frames; a {:?} frame \
                 is not consumed by this boundary",
                frame.direction
            ));
        }
        let parser = match self.parser.as_mut() {
            Some(parser) => parser,
            None => {
                let known_session = self
                    .identity
                    .resume_session_id
                    .clone()
                    .or_else(|| known_session(&frame.payload));
                self.parser = Some(ClaudeCodeParser::new(
                    &self.config,
                    &self.identity,
                    known_session,
                ));
                self.parser
                    .as_mut()
                    .expect("the parser was just constructed")
            }
        };
        match parser.parse_line(frame.payload.as_bytes()) {
            Ok(Some(effect)) => Ok(vec![effect_json(effect)]),
            Ok(None) => Ok(Vec::new()),
            Err(failure) => Ok(vec![failure_json(&failure)]),
        }
    }
}

#[cfg(test)]
fn known_session(payload: &str) -> Option<String> {
    let message: Value = serde_json::from_str(payload).ok()?;
    message
        .get("session_id")
        .or_else(|| message.get("sessionId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
fn effect_json(effect: ClaudeEffect) -> Value {
    match effect {
        ClaudeEffect::Permission(request) => json!({
            "effect": "permission",
            "requestId": request.request_id,
            "toolUseId": request.tool_use_id,
            "toolName": request.tool_name,
            "summary": request.summary,
        }),
        ClaudeEffect::Control { response } => json!({
            "effect": "control",
            "response": response,
        }),
        ClaudeEffect::Progress { session_id } => json!({
            "effect": "progress",
            "sessionId": (!session_id.is_empty()).then_some(session_id),
        }),
        ClaudeEffect::ProtocolFinished(report) => finished_json(&report),
    }
}

#[cfg(test)]
fn finished_json(report: &ProtocolFinishReport) -> Value {
    json!({
        "effect": "protocol_finished",
        "output": report.output,
        "sessionId": report.session_id,
        "turnId": report.turn_id,
        "effective": effective_json(&report.effective),
        "events": report.events,
    })
}

#[cfg(test)]
fn effective_json(effective: &EffectiveSettings) -> Value {
    json!({
        "cwd": effective.cwd,
        "model": effective.model,
        "reasoningEffort": effective.reasoning_effort,
        "permissionMode": effective.permission_mode,
        "sandbox": effective.sandbox,
        "approvalPolicy": effective.approval_policy,
    })
}

#[cfg(test)]
fn failure_json(failure: &ProtocolFailure) -> Value {
    let mut entry = Map::new();
    entry.insert("error".to_owned(), json!(failure.code));
    entry.insert("message".to_owned(), json!(failure.message));
    entry.insert("stage".to_owned(), json!(failure.stage));
    entry.insert(
        "userInteractionRequired".to_owned(),
        json!(failure.user_interaction_required),
    );
    for (key, value) in [
        ("requestMethod", &failure.request_method),
        ("sessionId", &failure.session_id),
        ("threadId", &failure.thread_id),
        ("turnId", &failure.turn_id),
        ("turnStatus", &failure.turn_status),
    ] {
        if let Some(value) = value {
            entry.insert(key.to_owned(), json!(value));
        }
    }
    Value::Object(entry)
}

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}
