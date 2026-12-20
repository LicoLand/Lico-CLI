//! Host process supervision glue for Codex App Server (`codex app-server --stdio`).
//!
//! Wire framing, JSON-RPC handshake/turn reduction, `codexErrorInfo` failure
//! classification, and `model/list` + `supportsLunaReserve` catalog projection
//! live in `a4aa_codex::app_server`; rollout identity verification lives in
//! `acop_codex::rollout_record_identity`. This module owns only process launch,
//! bounded stdio supervision, raw-byte observation, active turn control,
//! progressive turn-event emission, open rollout observation, and the replay arm.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use a4aa_codex::app_server::{
    CodexEffect, CodexParser, CodexStreamEvent, EffectiveSettings, ProtocolConfig, ProtocolEffect,
    ProtocolFailure, ProtocolOutcome, completed_transitions, encode_message, failure_transitions,
    interrupt_request, model_list_request, parse_response_line, project_model_list_response,
    rate_limits_request, reserve_model_available, steer_request,
};
use licoup_agent_adapter_sdk::Transition;
use licoup_agent_adapter_sdk::adapters::AdapterContract;
use licoup_agent_adapter_sdk::port::{
    DurableIdentityRequest, ExecutionOutcome, ParserRegistration,
};
#[cfg(test)]
use licoup_agent_adapter_sdk::replay::{FrameReplay, RecordedFrame};
use licoup_foundation::platform::paths::selected_data_home;
use licoup_foundation::platform::process_supervisor::launch_context::McpLaunchScope;
use licoup_foundation::platform::process_supervisor::{
    BoundedStdinWriter, SupervisedChild, TransportFinishFailure, finish_protocol_transport,
    run_bounded_command_output,
};
use licoup_foundation::platform::raw_execution::{
    RawExecutionBinding, RawExecutionDirection, RawExecutionObserver, RawExecutionReader,
    RawExecutionScope,
};
use licoup_foundation::platform::turn_event_emit::{
    emit_agent_message_chunk, emit_agent_message_completed, emit_agent_processing,
    emit_agent_tool_error, emit_turn_event,
};
#[cfg(test)]
use serde_json::Map;
use serde_json::{Value, json};

/// Canonical adapter identifier for Codex.
pub(crate) const ADAPTER_ID: &str = "codex";

/// Driver identifier reported in execution records.
pub(crate) const DRIVER_ID: &str = "codex-app-server";

/// Wire framing recorded by transcripts and declared in the adapter contract.
pub(crate) const FRAMING: &str = "stdio-jsonrpc";

/// Runtime protocol identifier published by upstream `a4aa_codex::app_server`.
pub(crate) const RUNTIME_PROTOCOL: &str = a4aa_codex::app_server::RUNTIME_PROTOCOL;

/// Adapter declaration published to the adapter SDK registry.
pub(crate) const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);

/// Parser registration injected into `licoup_agent_adapter_sdk`.
pub(crate) const REGISTRATION: ParserRegistration =
    ParserRegistration::new(CONTRACT, execution_transitions, valid_identity);

const DEFAULT_CLIENT_NAME: &str = "lico-up";
const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

const MODEL_INITIALIZE_ID: i64 = 91_001;
const MODEL_LIST_ID: i64 = 91_002;
const RATE_LIMITS_ID: i64 = 91_003;
const MODEL_SCAN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MODEL_PROTOCOL_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODEL_STDERR_BYTES: usize = 256 * 1024;

#[cfg(unix)]
const ROLLOUT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const MAX_ROLLOUT_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// Normalized transitions for one Codex execution outcome.
pub(crate) fn execution_transitions(outcome: &ExecutionOutcome<'_>) -> Vec<Transition> {
    let steps = match outcome.failure {
        None => completed_transitions(outcome.output),
        Some(failure) => failure_transitions(failure.code, failure.stage, failure.message),
    };
    super::wire_steps_to_transitions(steps)
}

/// Validate whether a durable native session identity belongs to a real Codex thread.
pub(crate) fn valid_identity(request: &DurableIdentityRequest<'_>) -> bool {
    match request.location {
        Some(location) => acop_codex::rollout_record_identity(location)
            .is_ok_and(|recorded| recorded == request.session_id),
        None => valid_opaque_identity(request.session_id),
    }
}

fn valid_opaque_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

/// Host execution result returned by [`execute`] and projected by driver normalization.
#[derive(Debug)]
pub(crate) struct RunResult {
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
        status_code: Option<i32>,
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        let transitions = super::wire_steps_to_transitions(failure_transitions(
            failure.code,
            failure.stage,
            failure.message,
        ));
        Self {
            ok: false,
            output: String::new(),
            transitions,
            session_id: failure.session_id.clone().unwrap_or_default(),
            thread_id: failure.thread_id.clone().unwrap_or_default(),
            turn_id: failure.turn_id.clone().unwrap_or_default(),
            turn_status: failure.turn_status.clone().unwrap_or_default(),
            effective: EffectiveSettings::default(),
            error: Some(failure),
            status_code,
            stdout_truncated,
            stderr_truncated,
            started_at,
        }
    }
}

/// Process-local active-turn control registry for in-flight `turn/steer` and `turn/interrupt`.
pub(crate) mod active_control {
    use super::*;

    const MAX_ACTIVE_TURNS: usize = 32;
    const CONTROL_ACK_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Debug)]
    pub(super) enum ControlRequestKind {
        Steer(String),
        Interrupt,
    }

    #[derive(Debug)]
    pub(super) struct ControlRequest {
        pub(super) kind: ControlRequestKind,
        acknowledged: mpsc::SyncSender<bool>,
    }

    #[derive(Clone)]
    struct ActiveTurn {
        turn_id: String,
        token: String,
        sender: mpsc::SyncSender<ControlRequest>,
    }

    static ACTIVE: OnceLock<Mutex<HashMap<String, ActiveTurn>>> = OnceLock::new();

    fn active() -> &'static Mutex<HashMap<String, ActiveTurn>> {
        ACTIVE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) struct ActiveTurnGuard {
        thread_id: String,
        token: String,
    }

    impl Drop for ActiveTurnGuard {
        fn drop(&mut self) {
            if let Ok(mut registry) = active().lock()
                && registry
                    .get(&self.thread_id)
                    .is_some_and(|turn| turn.token == self.token)
            {
                registry.remove(&self.thread_id);
            }
        }
    }

    pub(super) fn bind(
        thread_id: &str,
        turn_id: &str,
        sender: mpsc::SyncSender<ControlRequest>,
    ) -> Option<ActiveTurnGuard> {
        if !valid_opaque_identity(thread_id) || !valid_opaque_identity(turn_id) {
            return None;
        }
        let mut registry = active().lock().ok()?;
        if registry.len() >= MAX_ACTIVE_TURNS && !registry.contains_key(thread_id) {
            return None;
        }
        let token = uuid::Uuid::new_v4().simple().to_string();
        registry.insert(
            thread_id.to_owned(),
            ActiveTurn {
                turn_id: turn_id.to_owned(),
                token: token.clone(),
                sender,
            },
        );
        Some(ActiveTurnGuard {
            thread_id: thread_id.to_owned(),
            token,
        })
    }

    /// Disposition returned by [`interrupt`] and [`steer`].
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum ControlDisposition {
        Accepted,
        NoActiveTurn,
        SessionUnavailable,
        TransportUnavailable,
    }

    /// Send an in-flight `turn/steer` request to an active Codex thread turn.
    pub(crate) fn steer(session_id: &str, turn_id: &str, text: &str) -> ControlDisposition {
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
        if turn.turn_id != turn_id {
            return ControlDisposition::NoActiveTurn;
        }
        send_control(turn.sender, ControlRequestKind::Steer(text.to_owned()))
    }

    /// Send an in-flight `turn/interrupt` request to an active Codex thread turn.
    pub(crate) fn interrupt(session_id: &str) -> ControlDisposition {
        let Some(turn) = active()
            .lock()
            .ok()
            .and_then(|registry| registry.get(session_id).cloned())
        else {
            return ControlDisposition::SessionUnavailable;
        };
        send_control(turn.sender, ControlRequestKind::Interrupt)
    }

    fn send_control(
        sender: mpsc::SyncSender<ControlRequest>,
        kind: ControlRequestKind,
    ) -> ControlDisposition {
        let (acknowledged, receiver) = mpsc::sync_channel(1);
        if sender
            .try_send(ControlRequest { kind, acknowledged })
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

    impl ControlRequest {
        pub(super) fn into_protocol(
            self,
            thread_id: &str,
            turn_id: &str,
        ) -> (String, Value, mpsc::SyncSender<bool>) {
            let (request_id, message) = match self.kind {
                ControlRequestKind::Steer(text) => steer_request(thread_id, turn_id, &text),
                ControlRequestKind::Interrupt => interrupt_request(thread_id, turn_id),
            };
            (request_id, message, self.acknowledged)
        }
    }
}

/// Spawn and supervise one `codex app-server --stdio` turn.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute(
    executable: &str,
    params: &Value,
    prompt: &str,
    session_id: &str,
    cwd: Option<&Path>,
    timeout_ms: u64,
    max_stdout: Option<usize>,
    max_stderr: usize,
    launch_env: Option<Vec<(String, String)>>,
) -> RunResult {
    let started_at = timestamp();
    let mut config = match ProtocolConfig::from_params(params, prompt, session_id, cwd) {
        Ok(config) => config,
        Err(failure) => return RunResult::failed(failure, started_at, None, false, false),
    };
    if config.client_info.is_none() {
        config = config.with_client_info(DEFAULT_CLIENT_NAME, env!("CARGO_PKG_VERSION"));
    }

    let launch = match launch_env {
        Some(environment) => LaunchSpec::new(executable, cwd).with_environment(environment),
        None => LaunchSpec::new(executable, cwd),
    };
    let mut child = match launch.spawn_with_context(Some(params)) {
        Ok(child) => child,
        Err(error) => {
            let message = match error.kind() {
                io::ErrorKind::NotFound => "The Codex executable is not available.",
                io::ErrorKind::PermissionDenied => "The Codex executable is not permitted to run.",
                _ => "Codex app-server could not be started.",
            };
            return RunResult::failed(
                ProtocolFailure::new("codex_app_server_start_failed", message, "process/start"),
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
            "Codex app-server stdout is unavailable.",
        );
    };
    let Some(stderr) = child.stderr() else {
        return pipe_failure(
            &mut child,
            started_at,
            "Codex app-server stderr is unavailable.",
        );
    };
    let Some(stdin) = child.stdin() else {
        return pipe_failure(
            &mut child,
            started_at,
            "Codex app-server stdin is unavailable.",
        );
    };
    let mut stdin = BoundedStdinWriter::new(stdin);

    let (sender, receiver) = mpsc::channel();
    let raw_observer = RawExecutionObserver::current();
    let stdout_binding = RawExecutionBinding::default();
    let _raw_stdout_scope = stdout_binding.bind(raw_observer.clone());
    let stdout_handle = thread::spawn(move || {
        let reader = RawExecutionReader::new(
            stdout,
            stdout_binding,
            DRIVER_ID,
            RawExecutionDirection::Received,
        );
        read_protocol_messages(BufReader::new(reader), max_stdout, sender)
    });
    let stderr_truncated = Arc::new(AtomicBool::new(false));
    let stderr_flag = Arc::clone(&stderr_truncated);
    let stderr_handle = thread::spawn(move || {
        let _raw_scope = RawExecutionScope::enter(raw_observer);
        drain_stderr(stderr, max_stderr, &stderr_flag)
    });

    let mut protocol = CodexParser::new(config);
    let (control_sender, control_receiver) = mpsc::sync_channel(16);
    if write_message(&mut stdin, &protocol.initial_request()).is_err() {
        let cleanup =
            finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
        let cleanup_failed = cleanup == Err(TransportFinishFailure::Lifecycle);
        return RunResult::failed(
            ProtocolFailure::new(
                if cleanup_failed {
                    "codex_app_server_cleanup_failed"
                } else {
                    "codex_app_server_write_failed"
                },
                if cleanup_failed {
                    "Codex app-server process cleanup could not be completed safely."
                } else {
                    "Codex app-server stopped accepting protocol messages."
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

    let deadline = (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
    let (outcome, failure, status_code, stdout_was_truncated) = run_protocol_loop(
        &mut stdin,
        &receiver,
        &control_sender,
        &control_receiver,
        &mut protocol,
        deadline,
    );

    let cleanup = finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
    let stderr_was_truncated = stderr_truncated.load(Ordering::Relaxed);

    if cleanup == Err(TransportFinishFailure::Lifecycle) {
        return RunResult::failed(
            protocol.contextualize(ProtocolFailure::new(
                "codex_app_server_cleanup_failed",
                "Codex app-server process cleanup could not be completed safely.",
                "process/cleanup",
            )),
            started_at,
            status_code,
            stdout_was_truncated,
            stderr_was_truncated,
        );
    }
    if outcome.is_some() && cleanup == Err(TransportFinishFailure::StdinWrite) {
        return RunResult::failed(
            protocol.contextualize(ProtocolFailure::new(
                "codex_app_server_write_failed",
                "Codex app-server stopped accepting protocol messages.",
                "protocol/write",
            )),
            started_at,
            status_code,
            stdout_was_truncated,
            stderr_was_truncated,
        );
    }

    if let Some(outcome) = outcome {
        let transitions = super::wire_steps_to_transitions(completed_transitions(&outcome.output));
        return RunResult {
            ok: true,
            output: outcome.output,
            transitions,
            error: None,
            session_id: outcome.session_id,
            thread_id: outcome.thread_id,
            turn_id: outcome.turn_id,
            turn_status: outcome.turn_status,
            effective: outcome.effective,
            status_code,
            stdout_truncated: stdout_was_truncated,
            stderr_truncated: stderr_was_truncated,
            started_at,
        };
    }

    RunResult::failed(
        failure.unwrap_or_else(|| {
            protocol.contextualize(ProtocolFailure::new(
                "codex_app_server_failed",
                "Codex app-server did not complete the request.",
                "protocol",
            ))
        }),
        started_at,
        status_code,
        stdout_was_truncated,
        stderr_was_truncated,
    )
}

/// Read the visible model directory exposed by the installed Codex App Server.
#[allow(clippy::result_unit_err)]
pub(crate) fn list_models(binary: &Path) -> Result<Value, ()> {
    let executable = binary.to_str().ok_or(())?;
    let mut child = LaunchSpec::new(executable, None).spawn().map_err(|_| ())?;
    let stdout = child.stdout().ok_or(())?;
    let stderr = child.stderr().ok_or(())?;
    let stdin = child.stdin().ok_or(())?;
    let mut stdin = BoundedStdinWriter::new(stdin);
    let (sender, receiver) = mpsc::channel();
    let stdout_handle = thread::spawn(move || {
        read_protocol_messages(
            BufReader::new(stdout),
            Some(MAX_MODEL_PROTOCOL_BYTES),
            sender,
        )
    });
    let stderr_truncated = Arc::new(AtomicBool::new(false));
    let stderr_flag = Arc::clone(&stderr_truncated);
    let stderr_handle =
        thread::spawn(move || drain_stderr(stderr, MAX_MODEL_STDERR_BYTES, &stderr_flag));

    let result = (|| {
        write_message(
            &mut stdin,
            &json!({
                "id": MODEL_INITIALIZE_ID,
                "method": "initialize",
                "params": {
                    "clientInfo": {
                        "name": "lico-up-model-catalog",
                        "title": "LicoUp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": {"experimentalApi": true}
                }
            }),
        )
        .map_err(|_| ())?;
        let deadline = Instant::now() + MODEL_SCAN_TIMEOUT;
        wait_for_response(&receiver, MODEL_INITIALIZE_ID, deadline)?;
        write_message(&mut stdin, &json!({"method": "initialized", "params": {}}))
            .map_err(|_| ())?;
        write_message(&mut stdin, &rate_limits_request(RATE_LIMITS_ID, true)).map_err(|_| ())?;
        write_message(&mut stdin, &model_list_request(MODEL_LIST_ID)).map_err(|_| ())?;
        let (response, reserve_available) = wait_for_catalog_responses(&receiver, deadline)?;
        project_model_list_response(&response, reserve_available).map_err(|_| ())
    })();

    let cleanup = finish_protocol_transport(&mut child, &mut stdin, stdout_handle, stderr_handle);
    if cleanup.is_err() {
        return Err(());
    }
    result
}

/// Capture canonicalized rollout file paths held open by running Codex processes.
pub(crate) fn open_rollout_paths() -> BTreeSet<PathBuf> {
    capture_open_rollout_paths()
        .into_iter()
        .map(|path| fs::canonicalize(&path).unwrap_or(path))
        .collect()
}

/// Build the recorded-transcript replay arm for the `codex` adapter.
#[cfg(test)]
pub(crate) fn replay_arm_for_scenario(
    adapter_id: &str,
    scenario: &str,
) -> Result<Box<dyn FrameReplay>, String> {
    if adapter_id != ADAPTER_ID {
        return Err(format!(
            "no replayable parser is registered for adapter {adapter_id}"
        ));
    }
    Ok(Box::new(Replay::for_session(
        if scenario == "native-resume" {
            "synthetic-session"
        } else {
            ""
        },
    )))
}

struct LaunchSpec {
    executable: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    environment: Option<Vec<(String, String)>>,
}

impl LaunchSpec {
    fn new(executable: &str, cwd: Option<&Path>) -> Self {
        Self {
            executable: executable.to_string(),
            args: a4aa_codex::spec().command.args,
            cwd: cwd.map(Path::to_path_buf),
            environment: None,
        }
    }

    fn with_environment(mut self, environment: Vec<(String, String)>) -> Self {
        self.environment = Some(environment);
        self
    }

    fn spawn(&self) -> io::Result<SupervisedChild> {
        self.spawn_with_context(None)
    }

    fn spawn_with_context(&self, params: Option<&Value>) -> io::Result<SupervisedChild> {
        let mut command = Command::new(&self.executable);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = self.cwd.as_ref() {
            command.current_dir(cwd);
        }
        apply_launch_environment(&mut command, params, self.environment.as_deref())?;
        SupervisedChild::spawn(&mut command)
    }
}

fn apply_launch_environment(
    command: &mut Command,
    params: Option<&Value>,
    environment: Option<&[(String, String)]>,
) -> io::Result<()> {
    let root = selected_data_home()
        .map_err(|_| io::Error::other("cannot resolve selected LicoUp data root"))?
        .path
        .into_os_string();
    if let Some(environment) = environment {
        command.env_clear();
        for (key, value) in environment {
            command.env(key, value);
        }
    }
    command.env_remove("LICOUP_HOME");
    command.env_remove("LICOUP_PORTABLE_DIR");
    if !root.is_empty() {
        command.env("LICOUP_HOME", root.clone());
        command.env("LICOUP_PORTABLE_DIR", root);
    }
    params
        .map(McpLaunchScope::from_params)
        .unwrap_or_default()
        .apply(command);
    Ok(())
}

#[derive(Debug)]
enum TransportEvent {
    Line(Vec<u8>),
    StdoutLimitExceeded,
    StdoutReadFailed,
    StdoutClosed,
}

fn write_message(stdin: &mut BoundedStdinWriter, message: &Value) -> io::Result<()> {
    let bytes = encode_message(message)?;
    if let Some(observer) = RawExecutionObserver::current() {
        observer.record_bytes(DRIVER_ID, RawExecutionDirection::Sent, &bytes);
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
            if !line.is_empty() && send_protocol_line(&line, &sender).is_err() {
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
            if !line.is_empty() && send_protocol_line(&line, &sender).is_err() {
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

fn drain_stderr<R: Read>(mut stderr: R, max_bytes: usize, truncated: &AtomicBool) {
    let raw_observer = RawExecutionObserver::current();
    let mut buffer = [0u8; 8192];
    let mut total_bytes = 0usize;
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => return,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
            Ok(read) => {
                if let Some(observer) = raw_observer.as_ref() {
                    observer.record_bytes(
                        DRIVER_ID,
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

fn run_protocol_loop(
    stdin: &mut BoundedStdinWriter,
    receiver: &Receiver<TransportEvent>,
    control_sender: &SyncSender<active_control::ControlRequest>,
    control_receiver: &Receiver<active_control::ControlRequest>,
    protocol: &mut CodexParser,
    deadline: Option<Instant>,
) -> (
    Option<ProtocolOutcome>,
    Option<ProtocolFailure>,
    Option<i32>,
    bool,
) {
    let mut active_guard: Option<active_control::ActiveTurnGuard> = None;
    let mut pending_steers = HashMap::<String, SyncSender<bool>>::new();
    loop {
        if let Some((thread_id, turn_id)) = protocol.active_turn_binding() {
            if active_guard.is_none() {
                active_guard = active_control::bind(thread_id, turn_id, control_sender.clone());
                if active_guard.is_some() {
                    emit_turn_event(
                        "dispatch.turn.bound",
                        thread_id,
                        turn_id,
                        json!({"nativeSteer": true}),
                    );
                }
            }
            while let Ok(request) = control_receiver.try_recv() {
                let (request_id, message, acknowledged) = request.into_protocol(thread_id, turn_id);
                if write_message(stdin, &message).is_err() {
                    let _ = acknowledged.send(false);
                    return (
                        None,
                        Some(protocol.contextualize(ProtocolFailure::new(
                            "codex_app_server_write_failed",
                            "Codex app-server stopped accepting turn guidance.",
                            "turn/steer",
                        ))),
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
                Some(protocol.contextualize(ProtocolFailure::new(
                    "codex_app_server_write_failed",
                    "Codex app-server stopped accepting protocol messages.",
                    "protocol/write",
                ))),
                None,
                false,
            );
        }
        let now = Instant::now();
        if deadline.is_some_and(|limit| now >= limit) {
            return (
                None,
                Some(protocol.contextualize(ProtocolFailure::new(
                    "codex_app_server_timeout",
                    "Codex app-server timed out before the turn completed.",
                    "turn/wait",
                ))),
                None,
                false,
            );
        }
        let wait = deadline
            .map(|limit| (limit - now).min(PROCESS_POLL_INTERVAL))
            .unwrap_or(PROCESS_POLL_INTERVAL);
        match receiver.recv_timeout(wait) {
            Ok(TransportEvent::Line(line)) => {
                let parsed = protocol.parse_line(&line);
                emit_codex_stream_events(protocol);
                let effects = match parsed {
                    Ok(effects) => effects,
                    Err(failure) => return (None, Some(failure), None, false),
                };
                for effect in effects {
                    let CodexEffect::Protocol(effect) = effect else {
                        if let CodexEffect::SteerResponse {
                            request_id,
                            accepted,
                        } = effect
                            && let Some(acknowledged) = pending_steers.remove(&request_id)
                        {
                            let _ = acknowledged.send(accepted);
                            if accepted && request_id.starts_with("a4aa-interrupt-") {
                                if let Some((thread_id, turn_id)) = protocol.active_turn_binding() {
                                    emit_turn_event(
                                        "dispatch.turn.failed",
                                        thread_id,
                                        turn_id,
                                        json!({
                                            "turnStatus": "cancelled",
                                            "code": "codex_turn_cancelled",
                                        }),
                                    );
                                }
                                let mut failure = protocol.contextualize(ProtocolFailure::new(
                                    "codex_turn_cancelled",
                                    "Codex cancelled the requested turn.",
                                    "turn/interrupt",
                                ));
                                failure.turn_status = Some("cancelled".to_owned());
                                return (None, Some(failure), None, false);
                            }
                        }
                        continue;
                    };
                    match effect {
                        ProtocolEffect::Send(message) => {
                            if write_message(stdin, &message).is_err() {
                                return (
                                    None,
                                    Some(protocol.contextualize(ProtocolFailure::new(
                                        "codex_app_server_write_failed",
                                        "Codex app-server stopped accepting protocol messages.",
                                        "protocol/write",
                                    ))),
                                    None,
                                    false,
                                );
                            }
                        }
                        ProtocolEffect::Complete(outcome) => {
                            return (Some(*outcome), None, None, false);
                        }
                        ProtocolEffect::Fail(failure) => {
                            return (None, Some(protocol.contextualize(failure)), None, false);
                        }
                    }
                }
            }
            Ok(TransportEvent::StdoutLimitExceeded) => {
                return read_failure(
                    protocol,
                    "codex_app_server_output_limit",
                    "Codex app-server exceeded the configured protocol output limit.",
                    true,
                );
            }
            Ok(TransportEvent::StdoutReadFailed) => {
                return read_failure(
                    protocol,
                    "codex_app_server_read_failed",
                    "Codex app-server protocol output could not be read.",
                    false,
                );
            }
            Ok(TransportEvent::StdoutClosed) | Err(RecvTimeoutError::Disconnected) => {
                return (
                    None,
                    Some(protocol.contextualize(ProtocolFailure::new(
                        "codex_app_server_exited",
                        "Codex app-server exited before the turn completed.",
                        "process/exit",
                    ))),
                    None,
                    false,
                );
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn emit_codex_stream_events(protocol: &mut CodexParser) {
    for event in protocol.drain_stream_events() {
        match event {
            CodexStreamEvent::TurnBound { .. } => {}
            CodexStreamEvent::MessageChunk {
                thread_id,
                turn_id,
                text,
            } => emit_agent_message_chunk(&thread_id, &turn_id, &text),
            CodexStreamEvent::MessageCompleted {
                thread_id,
                turn_id,
                text,
            } => emit_agent_message_completed(&thread_id, &turn_id, &text),
            CodexStreamEvent::Processing {
                thread_id,
                turn_id,
                evidence_kind,
                tool_name,
            } => emit_agent_processing(&thread_id, &turn_id, evidence_kind, tool_name.as_deref()),
            CodexStreamEvent::ToolError {
                thread_id,
                turn_id,
                tool_name,
                error_code,
            } => emit_agent_tool_error(&thread_id, &turn_id, &tool_name, error_code),
            CodexStreamEvent::TurnFailed {
                thread_id,
                turn_id,
                turn_status,
                code,
            } => emit_turn_event(
                "dispatch.turn.failed",
                &thread_id,
                &turn_id,
                json!({
                    "turnStatus": turn_status,
                    "code": code,
                }),
            ),
            CodexStreamEvent::TurnCompleted {
                thread_id,
                turn_id,
                turn_status,
            } => emit_turn_event(
                "dispatch.turn.completed",
                &thread_id,
                &turn_id,
                json!({ "turnStatus": turn_status }),
            ),
        }
    }
}

fn read_failure(
    protocol: &CodexParser,
    code: &'static str,
    message: &'static str,
    stdout_truncated: bool,
) -> (
    Option<ProtocolOutcome>,
    Option<ProtocolFailure>,
    Option<i32>,
    bool,
) {
    (
        None,
        Some(protocol.contextualize(ProtocolFailure::new(code, message, "protocol/read"))),
        None,
        stdout_truncated,
    )
}

fn pipe_failure(
    child: &mut SupervisedChild,
    started_at: String,
    message: &'static str,
) -> RunResult {
    let failure = if child.terminate_tree().is_ok() {
        ProtocolFailure::new("codex_app_server_pipe_failed", message, "process/start")
    } else {
        ProtocolFailure::new(
            "codex_app_server_cleanup_failed",
            "Codex app-server process cleanup could not be completed safely.",
            "process/cleanup",
        )
    };
    RunResult::failed(failure, started_at, None, false, false)
}

fn wait_for_response(
    receiver: &mpsc::Receiver<TransportEvent>,
    request_id: i64,
    deadline: Instant,
) -> Result<Value, ()> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(());
        }
        match receiver.recv_timeout(deadline - now) {
            Ok(TransportEvent::Line(line)) => {
                if let Some(result) = parse_response_line(&line, request_id)? {
                    return Ok(result);
                }
            }
            Ok(_) | Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => {
                return Err(());
            }
        }
    }
}

fn wait_for_catalog_responses(
    receiver: &mpsc::Receiver<TransportEvent>,
    deadline: Instant,
) -> Result<(Value, bool), ()> {
    let mut model_list = None::<Value>;
    let mut reserve_available = false;
    let mut rate_limits_received = false;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(());
        }
        match receiver.recv_timeout(deadline - now) {
            Ok(TransportEvent::Line(line)) => {
                let message: Value = serde_json::from_slice(&line).map_err(|_| ())?;
                let Some(id) = message.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                if id == RATE_LIMITS_ID {
                    if let Some(result) = message.get("result") {
                        reserve_available = reserve_model_available(result);
                    }
                    rate_limits_received = true;
                    if let Some(model_list) = model_list.take() {
                        return Ok((model_list, reserve_available));
                    }
                    continue;
                }
                if id == MODEL_LIST_ID {
                    let result = message.get("result").cloned().ok_or(())?;
                    model_list = Some(result);
                    if rate_limits_received && let Some(model_list) = model_list.take() {
                        return Ok((model_list, reserve_available));
                    }
                }
            }
            Ok(_) | Err(RecvTimeoutError::Disconnected | RecvTimeoutError::Timeout) => {
                return Err(());
            }
        }
    }
}

#[cfg(unix)]
fn capture_open_rollout_paths() -> BTreeSet<PathBuf> {
    let mut process_command = Command::new("ps");
    process_command.args(["-axo", "pid=,comm="]);
    let Ok(process_result) = run_bounded_command_output(
        &mut process_command,
        ROLLOUT_CAPTURE_TIMEOUT,
        MAX_ROLLOUT_CAPTURE_BYTES,
    ) else {
        return BTreeSet::new();
    };
    if process_result.timed_out
        || process_result.truncated
        || !process_result.status.is_some_and(|status| status.success())
    {
        return BTreeSet::new();
    }
    let process_ids = parse_codex_process_ids(&String::from_utf8_lossy(&process_result.stdout));
    if process_ids.is_empty() {
        return BTreeSet::new();
    }

    let mut command = Command::new("lsof");
    command.args(["-n", "-F", "n", "-a", "-p", &process_ids.join(",")]);
    let Ok(result) = run_bounded_command_output(
        &mut command,
        ROLLOUT_CAPTURE_TIMEOUT,
        MAX_ROLLOUT_CAPTURE_BYTES,
    ) else {
        return BTreeSet::new();
    };
    if result.timed_out || result.truncated || !result.status.is_some_and(|status| status.success())
    {
        return BTreeSet::new();
    }
    parse_open_rollout_paths(&String::from_utf8_lossy(&result.stdout))
}

#[cfg(windows)]
fn capture_open_rollout_paths() -> BTreeSet<PathBuf> {
    BTreeSet::new()
}

#[cfg(unix)]
fn parse_codex_process_ids(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.trim().splitn(2, char::is_whitespace);
            let process_id = fields.next()?.trim();
            let executable = fields.next()?.trim();
            if process_id.is_empty() || !process_id.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let executable = Path::new(executable)
                .file_name()
                .and_then(|name| name.to_str())?
                .to_ascii_lowercase();
            matches!(executable.as_str(), "codex" | "codex-code-mode-host")
                .then(|| process_id.to_string())
        })
        .collect()
}

#[cfg(unix)]
fn parse_open_rollout_paths(output: &str) -> BTreeSet<PathBuf> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-"))
        })
        .map(Path::to_path_buf)
        .collect()
}

#[cfg(test)]
struct Replay {
    parser: CodexParser,
}

#[cfg(test)]
impl Replay {
    fn for_session(requested_session_id: &str) -> Self {
        Self {
            parser: CodexParser::new(ProtocolConfig {
                prompt: "synthetic-user-prompt".to_owned(),
                private_instructions: None,
                requested_session_id: requested_session_id.to_owned(),
                session_path: None,
                local_images: Vec::new(),
                cwd: Some("/workspace/project".to_owned()),
                model: None,
                reasoning_effort: None,
                sandbox: None,
                approval_policy: None,
                client_info: None,
            }),
        }
    }
}

#[cfg(test)]
impl FrameReplay for Replay {
    fn feed(&mut self, frame: &RecordedFrame) -> Result<Vec<Value>, String> {
        if frame.channel != FRAMING {
            return Err(format!(
                "the codex app-server transcript records the {:?} channel; this parser speaks \
                 {FRAMING}",
                frame.channel
            ));
        }
        if frame.direction != "agent-to-client" {
            return Err(format!(
                "the codex app-server transcript records the agent's side of the session; a {:?} \
                 frame cannot be applied to a parser that has already consumed a response",
                frame.direction
            ));
        }
        match self.parser.parse_line(frame.payload.as_bytes()) {
            Ok(effects) => Ok(effects.into_iter().map(effect_json).collect()),
            Err(failure) => Ok(vec![failure_json(&failure)]),
        }
    }
}

#[cfg(test)]
fn effect_json(effect: CodexEffect) -> Value {
    match effect {
        CodexEffect::Protocol(effect) => match effect {
            ProtocolEffect::Send(message) => json!({
                "effect": "protocol",
                "send": message,
            }),
            ProtocolEffect::Complete(outcome) => json!({
                "effect": "protocol",
                "complete": outcome_json(&outcome),
            }),
            ProtocolEffect::Fail(failure) => json!({
                "effect": "protocol",
                "fail": failure_json(&failure),
            }),
        },
        CodexEffect::SteerResponse {
            request_id,
            accepted,
        } => json!({
            "effect": "steer_response",
            "requestId": request_id,
            "accepted": accepted,
        }),
    }
}

#[cfg(test)]
fn outcome_json(outcome: &ProtocolOutcome) -> Value {
    json!({
        "output": outcome.output,
        "sessionId": outcome.session_id,
        "threadId": outcome.thread_id,
        "turnId": outcome.turn_id,
        "turnStatus": outcome.turn_status,
        "effective": effective_json(&outcome.effective),
    })
}

#[cfg(test)]
fn effective_json(effective: &EffectiveSettings) -> Value {
    json!({
        "cwd": effective.cwd,
        "model": effective.model,
        "reasoningEffort": effective.reasoning_effort,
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
        ("component", failure.component),
        ("recovery", failure.recovery),
        ("requestMethod", failure.request_method.as_deref()),
        ("sessionId", failure.session_id.as_deref()),
        ("threadId", failure.thread_id.as_deref()),
        ("turnId", failure.turn_id.as_deref()),
        ("turnStatus", failure.turn_status.as_deref()),
    ] {
        if let Some(value) = value {
            entry.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(retryable) = failure.retryable {
        entry.insert("retryable".to_owned(), json!(retryable));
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
