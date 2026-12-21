//! Host process supervision, Stop-hook lifecycle, and replay glue for
//! Antigravity (`agy --print`) over `a4aa_antigravity::cli_protocol` and
//! `acop_antigravity`.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use a4aa_antigravity::cli_protocol::PtyOutputParser;
use a4aa_antigravity::cli_protocol::{self, AUTHORIZE_ARGS, DANGEROUS_SKIP_MODE, TerminalFacts};
use acop_antigravity::{brain_conversation_dir, valid_conversation_id};
use licoup_agent_adapter_sdk::Transition;
use licoup_agent_adapter_sdk::adapters::AdapterContract;
use licoup_agent_adapter_sdk::adapters::driver_registry::{
    registry_get, registry_insert, registry_remove,
};
use licoup_agent_adapter_sdk::port::{
    DurableIdentityRequest, ExecutionOutcome, ParserRegistration,
};
use licoup_agent_adapter_sdk::replay::{FrameReplay, RecordedFrame};
use licoup_agent_drivers::runtime_adapters::{
    apply_mcp_runtime_root, apply_subagent_caller_context,
};
use licoup_foundation::platform::agent_workspace::resolve_local_agent_workspace;
use licoup_foundation::platform::file_security::atomic_write_private_text;
use licoup_foundation::platform::paths;
#[cfg(not(unix))]
use licoup_foundation::platform::process_supervisor::SupervisedChild;
use licoup_foundation::platform::process_supervisor::{
    IO_THREAD_EXIT_GRACE, SupervisedChild as ProbeChild, configure_untrusted_agent_command,
    join_bounded,
};
#[cfg(unix)]
use licoup_foundation::platform::pty_transport::{self, PtyEvent};
use licoup_foundation::platform::raw_execution::{
    RawExecutionDirection, RawExecutionObserver, RawExecutionScope,
};
use serde_json::{Value, json};

#[cfg(unix)]
use crate::platform::turn_event_emit;
use crate::platform::user_shell_environment;

pub const ADAPTER_ID: &str = "antigravity";
pub const DRIVER_ID: &str = "antigravity-cli";
pub const RUNTIME_PROTOCOL: &str = "antigravity-cli-argv-hook-v1";
pub const FRAMING: &str = "pty-hook-json";

pub const CLI_SUBCOMMAND: &str = "internal-antigravity-receipt";
pub const HOOK_NAMESPACE: &str = "lico-up-antigravity-session";
pub const RECEIPT_ENV: &str = "LICO_ANTIGRAVITY_SESSION_RECEIPT";
pub const VENDOR_CONVERSATION_ENV: &str = "ANTIGRAVITY_CONVERSATION_ID";

const RETIRED_SCRIPT_NAME: &str = "session-receipt-hook.sh";
const RECEIPT_SUBCOMMAND: &str = "receipt";
const LEGACY_PACKAGE_PROGRAM: &str = "lico-agent-antigravity";

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const AUTH_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_PROBE_OUTPUT_BYTES: usize = 8 * 1024;
const DEFAULT_EXECUTABLE: &str = "agy";
const MAX_STDERR_EXCERPT_BYTES: usize = 4096;

pub const CONTRACT: AdapterContract = AdapterContract::new(ADAPTER_ID, FRAMING);
pub const REGISTRATION: ParserRegistration =
    ParserRegistration::new(CONTRACT, execution_transitions, valid_identity);

pub fn execution_transitions(outcome: &ExecutionOutcome<'_>) -> Vec<Transition> {
    match outcome.failure {
        None => {
            super::wire_steps_to_transitions(cli_protocol::completed_transitions(outcome.output))
        }
        Some(failure) => super::wire_steps_to_transitions(cli_protocol::failure_transitions(
            failure.code,
            failure.stage,
            failure.message,
        )),
    }
}

pub fn valid_identity(request: &DurableIdentityRequest<'_>) -> bool {
    match request.location {
        Some(location) => location
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem == request.session_id && valid_conversation_id(stem)),
        None => valid_conversation_id(request.session_id),
    }
}

/// Host subagent caller-provider identity exported for child Agent processes.
#[allow(dead_code)]
pub fn subagent_caller_context() -> Option<String> {
    let provider = std::env::var("LICOUP_MCP_CALLER_PROVIDER").ok()?;
    if provider.trim().is_empty() {
        return None;
    }
    Some(provider)
}

// ---------------------------------------------------------------------------
// Internal Stop-hook receipt writer (`licoup internal-antigravity-receipt`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookOutcome {
    Recorded,
    KeptExisting,
    NoIdentity,
}

impl HookOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::KeptExisting => "kept-existing",
            Self::NoIdentity => "no-identity",
        }
    }
}

pub fn internal_receipt_main() -> io::Result<()> {
    let mut payload = String::new();
    const LIMIT: u64 = 1024 * 1024;
    if io::stdin()
        .take(LIMIT + 1)
        .read_to_string(&mut payload)
        .is_err()
        || payload.len() as u64 > LIMIT
    {
        payload.clear();
    }
    let outcome = match run_receipt_hook(&payload) {
        Ok(outcome) => outcome,
        Err(_) => {
            eprintln!("Antigravity hook receipt not written");
            HookOutcome::NoIdentity
        }
    };
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    serde_json::to_writer(&mut writer, &json!({ "receipt": outcome.as_str() }))?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn run_receipt_hook(payload: &str) -> io::Result<HookOutcome> {
    let Some(path) = receipt_path() else {
        return Ok(HookOutcome::NoIdentity);
    };
    record_receipt_with_environment(&path, payload, vendor_environment_identity().as_deref())
}

fn receipt_path() -> Option<PathBuf> {
    std::env::var_os(RECEIPT_ENV)
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
}

fn record_receipt_with_environment(
    path: &Path,
    payload: &str,
    vendor_environment_id: Option<&str>,
) -> io::Result<HookOutcome> {
    let (conversation_id, kept_existing) = match cli_protocol::parse_hook_receipt(payload) {
        Some(recovered) => (recovered, false),
        None => match vendor_environment_id
            .map(str::trim)
            .filter(|value| valid_conversation_id(value))
            .map(str::to_owned)
        {
            Some(recovered) => (recovered, false),
            None => match existing_receipt_identity(path) {
                Some(recorded) => (recorded, true),
                None => {
                    return Ok(if path.is_file() {
                        HookOutcome::KeptExisting
                    } else {
                        HookOutcome::NoIdentity
                    });
                }
            },
        },
    };
    atomic_write_private_text(
        path,
        &json!({ "conversationId": conversation_id }).to_string(),
    )
    .map_err(|_| io::Error::other("receipt could not be written"))?;
    Ok(if kept_existing {
        HookOutcome::KeptExisting
    } else {
        HookOutcome::Recorded
    })
}

fn vendor_environment_identity() -> Option<String> {
    std::env::var(VENDOR_CONVERSATION_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| valid_conversation_id(value))
}

fn existing_receipt_identity(path: &Path) -> Option<String> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(65537)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > 65536 {
        return None;
    }
    cli_protocol::parse_hook_receipt(&text)
}

// ---------------------------------------------------------------------------
// Active-turn cancellation & session cleanup
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlDisposition {
    Accepted,
    NotPersisted,
    NoActiveTurn,
    SessionUnavailable,
    TransportUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TurnClaim {
    Active { pid: u32 },
    PendingCancel,
    Interrupted,
    Exited,
}

const REGISTRY_NAMESPACE: &str = "antigravity-active-turn";
const MAX_ACTIVE_TURNS: usize = 128;

fn register_active_turn(session_id: &str, pid: u32) {
    if !valid_conversation_id(session_id) {
        return;
    }
    let pending = matches!(
        registry_get::<TurnClaim>(REGISTRY_NAMESPACE, session_id),
        Some(TurnClaim::PendingCancel)
    );
    let _ = registry_insert(
        REGISTRY_NAMESPACE,
        session_id,
        TurnClaim::Active { pid },
        MAX_ACTIVE_TURNS,
    );
    if pending {
        let _ = interrupt_active(session_id, pid);
    }
}

fn clear_active_turn(session_id: &str) {
    if let Some(TurnClaim::Active { .. }) =
        registry_get::<TurnClaim>(REGISTRY_NAMESPACE, session_id)
    {
        let _ = registry_insert(
            REGISTRY_NAMESPACE,
            session_id,
            TurnClaim::Exited,
            MAX_ACTIVE_TURNS,
        );
    }
}

pub fn cancel(session_id: &str) -> ControlDisposition {
    if !valid_conversation_id(session_id) {
        return ControlDisposition::SessionUnavailable;
    }
    match registry_get::<TurnClaim>(REGISTRY_NAMESPACE, session_id) {
        Some(TurnClaim::Active { pid }) => interrupt_active(session_id, pid),
        Some(TurnClaim::Interrupted) => ControlDisposition::Accepted,
        Some(TurnClaim::Exited) => {
            store_claim(session_id, TurnClaim::Interrupted);
            ControlDisposition::Accepted
        }
        Some(TurnClaim::PendingCancel) => ControlDisposition::NoActiveTurn,
        None => {
            store_claim(session_id, TurnClaim::PendingCancel);
            ControlDisposition::NoActiveTurn
        }
    }
}

#[cfg(unix)]
fn cancel_claimed(session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    matches!(
        registry_get::<TurnClaim>(REGISTRY_NAMESPACE, session_id),
        Some(TurnClaim::Interrupted | TurnClaim::PendingCancel)
    )
}

fn take_cancelled(session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    matches!(
        registry_remove::<TurnClaim>(REGISTRY_NAMESPACE, session_id),
        Some(TurnClaim::Interrupted | TurnClaim::PendingCancel)
    )
}

pub fn cleanup_session(session_id: &str) -> ControlDisposition {
    if !valid_conversation_id(session_id) {
        return ControlDisposition::SessionUnavailable;
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return ControlDisposition::TransportUnavailable;
    };
    let Some(brain) = brain_conversation_dir(&home, session_id) else {
        return ControlDisposition::SessionUnavailable;
    };
    if !brain.exists() {
        return ControlDisposition::NotPersisted;
    }
    match trash::delete(&brain) {
        Ok(()) => ControlDisposition::Accepted,
        Err(_) => ControlDisposition::TransportUnavailable,
    }
}

fn interrupt_active(session_id: &str, pid: u32) -> ControlDisposition {
    store_claim(session_id, TurnClaim::Interrupted);
    if interrupt_pid(pid) {
        return ControlDisposition::Accepted;
    }
    store_claim(session_id, TurnClaim::Active { pid });
    ControlDisposition::TransportUnavailable
}

fn store_claim(session_id: &str, claim: TurnClaim) {
    let _ = registry_insert(REGISTRY_NAMESPACE, session_id, claim, MAX_ACTIVE_TURNS);
}

fn interrupt_pid(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        if raw <= 0 {
            return false;
        }
        kill(Pid::from_raw(-raw), Signal::SIGTERM).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

// ---------------------------------------------------------------------------
// Driver errors & run model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ProtocolFailurePayload {
    pub code: &'static str,
    pub message: &'static str,
    pub stage: &'static str,
    pub user_interaction_required: bool,
    pub request_method: Option<String>,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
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

    fn new(code: &'static str, message: &'static str, stage: &'static str) -> Self {
        Self(Box::new(ProtocolFailurePayload {
            code,
            message,
            stage,
            user_interaction_required: false,
            request_method: None,
            session_id: None,
            thread_id: None,
            turn_id: None,
            turn_status: None,
        }))
    }

    fn with_session(mut self, session_id: Option<&str>) -> Self {
        let Some(session_id) = session_id.map(str::trim).filter(|value| !value.is_empty()) else {
            return self;
        };
        self.session_id = Some(session_id.to_string());
        self.thread_id = Some(session_id.to_string());
        self
    }

    fn with_user_interaction(mut self) -> Self {
        self.user_interaction_required = true;
        self
    }

    fn with_turn_status(mut self, turn_status: &str) -> Self {
        self.turn_status = Some(turn_status.to_string());
        self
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
        stdout_truncated: bool,
        stderr_truncated: bool,
    ) -> Self {
        let session_id = failure.session_id.clone().unwrap_or_default();
        let transitions = super::wire_steps_to_transitions(cli_protocol::failure_transitions(
            failure.code,
            failure.stage,
            failure.message,
        ));
        Self {
            ok: false,
            output: String::new(),
            transitions,
            thread_id: failure.thread_id.clone().unwrap_or_default(),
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

// ---------------------------------------------------------------------------
// Hook bridge management & OAuth authorization
// ---------------------------------------------------------------------------

fn bridge_lifecycle_error(action: &str) -> Value {
    json!({
        "ok": false,
        "adapterId": ADAPTER_ID,
        "error": {
            "code": match action {
                "install" => "adapter_plugin_install_failed",
                "uninstall" => "adapter_plugin_uninstall_failed",
                _ => "adapter_plugin_action_failed",
            },
            "stage": "adapter/lifecycle",
            "component": "managed-bridge",
            "retryable": true,
            "recovery": "retry_or_review_local_adapter_state",
        },
    })
}

pub fn hook_bridge_status() -> Value {
    let config_dir = gemini_config_dir().ok();
    let hooks_path = config_dir.as_ref().map(|path| path.join("hooks.json"));
    let hook_registered = hooks_path
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|root| root.get(HOOK_NAMESPACE).cloned())
        .is_some();
    let program = package_program_path();
    let program_installed = program.as_ref().is_some_and(|path| path.is_file());
    let installed = hook_registered && program_installed;
    json!({
        "ok": true,
        "adapterId": ADAPTER_ID,
        "driverId": DRIVER_ID,
        "runtimeProtocol": RUNTIME_PROTOCOL,
        "installed": installed,
        "hookRegistered": hook_registered,
        "scriptInstalled": program_installed,
        "hookCommand": program.as_ref().map(|path| hook_command_for(path)),
        "hookNamespace": HOOK_NAMESPACE,
    })
}

pub fn install_hook_bridge() -> Result<Value, Value> {
    ensure_hook_bridge().map_err(|_| bridge_lifecycle_error("install"))?;
    let mut status = hook_bridge_status();
    if let Some(object) = status.as_object_mut() {
        object.insert("action".to_string(), json!("install"));
    }
    Ok(status)
}

pub fn uninstall_hook_bridge_report() -> Result<Value, Value> {
    uninstall_hook_bridge().map_err(|_| bridge_lifecycle_error("uninstall"))?;
    let mut status = hook_bridge_status();
    if let Some(object) = status.as_object_mut() {
        object.insert("action".to_string(), json!("uninstall"));
    }
    Ok(status)
}

fn ensure_hook_bridge() -> Result<(), ProtocolFailure> {
    let command = hook_command()?;
    install_global_hook(&command)
}

fn uninstall_hook_bridge() -> Result<(), ProtocolFailure> {
    let config_dir = gemini_config_dir()?;
    let hooks_path = config_dir.join("hooks.json");
    if hooks_path.exists() {
        let text = fs::read_to_string(&hooks_path).map_err(|_| {
            ProtocolFailure::new(
                "antigravity_hook_bridge_unavailable",
                "Antigravity hooks configuration could not be read.",
                "capability/hooks",
            )
        })?;
        let mut root = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({}));
        if let Some(object) = root.as_object_mut() {
            object.remove(HOOK_NAMESPACE);
            if object.is_empty() {
                let _ = fs::remove_file(&hooks_path);
            } else {
                let encoded = serde_json::to_vec_pretty(&root).map_err(|_| {
                    ProtocolFailure::new(
                        "antigravity_hook_bridge_unavailable",
                        "Antigravity hooks configuration could not be encoded.",
                        "capability/hooks",
                    )
                })?;
                let temporary = hooks_path.with_extension("json.tmp");
                fs::write(&temporary, encoded).map_err(|_| {
                    ProtocolFailure::new(
                        "antigravity_hook_bridge_unavailable",
                        "Antigravity hooks configuration could not be written.",
                        "capability/hooks",
                    )
                })?;
                fs::rename(&temporary, &hooks_path).map_err(|_| {
                    ProtocolFailure::new(
                        "antigravity_hook_bridge_unavailable",
                        "Antigravity hooks configuration could not be updated.",
                        "capability/hooks",
                    )
                })?;
            }
        }
    }
    let directory = gemini_config_dir()?.join("lico-up-antigravity");
    let _ = fs::remove_file(directory.join(RETIRED_SCRIPT_NAME));
    let _ = fs::remove_dir(&directory);
    Ok(())
}

fn receipt_path_for_turn() -> Result<PathBuf, ProtocolFailure> {
    let root = receipt_root()?.join("receipts");
    fs::create_dir_all(&root).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity session receipt directory could not be created.",
            "capability/hooks",
        )
    })?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    Ok(root.join(format!("receipt-{}-{}.json", std::process::id(), nonce)))
}

fn read_conversation_id(receipt: &Path) -> Option<String> {
    let text = fs::read_to_string(receipt).ok()?;
    cli_protocol::parse_hook_receipt(&text)
}

fn hook_command() -> Result<String, ProtocolFailure> {
    package_program_path()
        .map(|path| hook_command_for(&path))
        .ok_or_else(|| {
            ProtocolFailure::new(
                "antigravity_hook_bridge_unavailable",
                "The Antigravity adapter package program could not be found next to this client.",
                "capability/hooks",
            )
        })
}

fn hook_command_for(path: &Path) -> String {
    let subcommand = if path
        .file_stem()
        .is_some_and(|name| name == LEGACY_PACKAGE_PROGRAM)
    {
        RECEIPT_SUBCOMMAND
    } else {
        CLI_SUBCOMMAND
    };
    format!("{} {subcommand}", shell_quote(path))
}

fn package_program_path() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    if executable.file_stem().is_some_and(|name| name == "licoup") {
        return Some(executable);
    }
    let licoup_name = format!("licoup{}", std::env::consts::EXE_SUFFIX);
    let legacy_name = format!("{LEGACY_PACKAGE_PROGRAM}{}", std::env::consts::EXE_SUFFIX);
    let mut candidates = Vec::new();
    if let Some(directory) = paths::packaged_binary_directory(&executable) {
        candidates.push(directory.join(&licoup_name));
        candidates.push(directory.join(&legacy_name));
    }
    #[cfg(debug_assertions)]
    if let Some(parent) = executable.parent().and_then(Path::parent) {
        candidates.push(parent.join(&licoup_name));
        candidates.push(parent.join(&legacy_name));
    }
    let macos_bundle = PathBuf::from("/Applications/LicoUp.app/Contents/MacOS");
    candidates.push(macos_bundle.join(&licoup_name));
    candidates.push(macos_bundle.join(&legacy_name));
    candidates.into_iter().find(|candidate| candidate.is_file())
}

fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn receipt_root() -> Result<PathBuf, ProtocolFailure> {
    let root = paths::portable_data_dir()
        .map_err(|_| {
            ProtocolFailure::new(
                "antigravity_hook_bridge_unavailable",
                "Antigravity hook bridge data root is unavailable.",
                "capability/hooks",
            )
        })?
        .join("antigravity");
    fs::create_dir_all(&root).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity hook bridge data root could not be created.",
            "capability/hooks",
        )
    })?;
    Ok(root)
}

fn gemini_config_dir() -> Result<PathBuf, ProtocolFailure> {
    if let Ok(override_dir) = std::env::var("LICO_ANTIGRAVITY_GEMINI_CONFIG_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME").ok_or_else(|| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity hook bridge could not resolve the user home directory.",
            "capability/hooks",
        )
    })?;
    Ok(PathBuf::from(home).join(".gemini").join("config"))
}

fn install_global_hook(command: &str) -> Result<(), ProtocolFailure> {
    let config_dir = gemini_config_dir()?;
    fs::create_dir_all(&config_dir).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity hooks configuration directory could not be created.",
            "capability/hooks",
        )
    })?;
    let hooks_path = config_dir.join("hooks.json");
    let mut root = if hooks_path.exists() {
        let text = fs::read_to_string(&hooks_path).map_err(|_| {
            ProtocolFailure::new(
                "antigravity_hook_bridge_unavailable",
                "Antigravity hooks configuration could not be read.",
                "capability/hooks",
            )
        })?;
        serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if !root.is_object() {
        root = json!({});
    }
    let entry = json!({
        "enabled": true,
        "Stop": [
            {
                "type": "command",
                "command": command,
                "timeout": 10
            }
        ]
    });
    root.as_object_mut()
        .expect("hooks root object")
        .insert(HOOK_NAMESPACE.to_string(), entry);
    let encoded = serde_json::to_vec_pretty(&root).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity hooks configuration could not be encoded.",
            "capability/hooks",
        )
    })?;
    let temporary = hooks_path.with_extension("json.tmp");
    fs::write(&temporary, encoded).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity hooks configuration could not be written.",
            "capability/hooks",
        )
    })?;
    fs::rename(&temporary, &hooks_path).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_hook_bridge_unavailable",
            "Antigravity hooks configuration could not be installed.",
            "capability/hooks",
        )
    })?;
    let directory = config_dir.join("lico-up-antigravity");
    let _ = fs::remove_file(directory.join(RETIRED_SCRIPT_NAME));
    let _ = fs::remove_dir(&directory);
    Ok(())
}

pub fn authorize(binary_path: Option<&str>) -> Result<Value, Value> {
    let executable = binary_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_EXECUTABLE);
    if matches!(probe_authorization(executable), Ok(true)) {
        return Ok(authorize_report(true));
    }
    let mut command = Command::new(executable);
    user_shell_environment::apply_to_command(&mut command);
    command
        .args(AUTHORIZE_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if run_bounded(&mut command, AUTHORIZE_TIMEOUT, MAX_PROBE_OUTPUT_BYTES).is_none() {
        return Err(bridge_lifecycle_error("authorize"));
    }
    let authorized = matches!(probe_authorization(executable), Ok(true));
    Ok(authorize_report(authorized))
}

fn authorize_report(authorized: bool) -> Value {
    json!({
        "ok": true,
        "adapterId": ADAPTER_ID,
        "driverId": DRIVER_ID,
        "action": "authorize",
        "authorized": authorized,
        "status": if authorized { "authorized" } else { "authorization_incomplete" },
        "privacy": "aggregate-only"
    })
}

fn ensure_authorized(executable: &str) -> Result<(), ProtocolFailure> {
    match probe_authorization(executable) {
        Ok(_) => Ok(()),
        Err(failure) => Err(
            ProtocolFailure::new(failure.code, failure.message, failure.stage)
                .with_user_interaction(),
        ),
    }
}

fn probe_authorization(executable: &str) -> Result<bool, cli_protocol::ProtocolFailure> {
    let mut command = Command::new(executable);
    user_shell_environment::apply_to_command(&mut command);
    command
        .arg("models")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Some((success, output)) =
        run_bounded(&mut command, AUTH_PROBE_TIMEOUT, MAX_PROBE_OUTPUT_BYTES)
    else {
        return Ok(false);
    };
    cli_protocol::classify_auth_probe(success, &output)?;
    Ok(success)
}

fn run_bounded(
    command: &mut Command,
    timeout: Duration,
    max_output: usize,
) -> Option<(bool, String)> {
    let mut child = ProbeChild::spawn(command).ok()?;
    let stdout = child.stdout()?;
    let stderr = child.stderr()?;
    let stdout_handle = thread::spawn(move || read_bounded_probe(stdout, max_output));
    let stderr_handle = thread::spawn(move || read_bounded_probe(stderr, max_output));
    let deadline = Instant::now() + timeout;
    while (!stdout_handle.is_finished() || !stderr_handle.is_finished())
        && Instant::now() < deadline
    {
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    if !stdout_handle.is_finished() || !stderr_handle.is_finished() {
        let _ = child.terminate_tree();
        let _ = join_bounded(stdout_handle, IO_THREAD_EXIT_GRACE);
        let _ = join_bounded(stderr_handle, IO_THREAD_EXIT_GRACE);
        return None;
    }
    let status = child.terminate_tree().ok().flatten();
    let stdout = join_bounded(stdout_handle, IO_THREAD_EXIT_GRACE).ok()?;
    let stderr = join_bounded(stderr_handle, IO_THREAD_EXIT_GRACE).ok()?;
    Some((
        status.is_some_and(|value| value.success()),
        format!("{}\n{}", stdout.text, stderr.text),
    ))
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
    pub stdin_prompt: bool,
    pub structured_stream: bool,
    pub new_session: bool,
    pub resume_session: bool,
    pub model: bool,
    pub reasoning_effort: bool,
    pub permission_mode: bool,
    pub interactive_approval_events: bool,
    pub error_code: Option<&'static str>,
}

impl CapabilityProbe {
    fn unavailable() -> Self {
        Self {
            available: false,
            supported: false,
            error_code: Some("antigravity_executable_unavailable"),
            ..Self::default()
        }
    }

    fn official(version_command_ok: bool, help_command_ok: bool, help_text: &str) -> Self {
        let print = help_text.contains("--print");
        let conversation = help_text.contains("--conversation");
        let model = help_text.contains("--model");
        let effort = help_text.contains("--effort");
        let supported = print && conversation;
        Self {
            available: true,
            supported,
            version_command_ok,
            help_command_ok,
            stdin_prompt: false,
            structured_stream: false,
            new_session: supported,
            resume_session: supported,
            model,
            reasoning_effort: effort,
            permission_mode: help_text.contains("--dangerously-skip-permissions"),
            interactive_approval_events: false,
            error_code: if supported {
                None
            } else {
                Some("antigravity_cli_argv_hook_surface_unavailable")
            },
        }
    }
}

pub fn probe(executable: &str, timeout_ms: u64, max_output: usize) -> CapabilityProbe {
    let version = run_probe_command_with_text(executable, "--version", timeout_ms, max_output)
        .map(|(ok, _)| ok);
    let help = run_probe_command_with_text(executable, "--help", timeout_ms, max_output);
    match (version, help) {
        (Some(version_ok), Some((help_ok, help_text))) => {
            CapabilityProbe::official(version_ok, help_ok, &help_text)
        }
        _ => CapabilityProbe::unavailable(),
    }
}

pub fn capability_probe(executable: &str, _cwd: &Path) -> Value {
    let probe = probe(executable, 2_000, 64 * 1024);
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

fn run_probe_command_with_text(
    executable: &str,
    argument: &str,
    timeout_ms: u64,
    max_output: usize,
) -> Option<(bool, String)> {
    let mut command = Command::new(executable);
    command
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    user_shell_environment::apply_to_command(&mut command);
    configure_untrusted_agent_command(&mut command);
    let mut child = ProbeChild::spawn(&mut command).ok()?;
    let stdout = child.stdout()?;
    let stderr = child.stderr()?;
    let stdout_handle = thread::spawn(move || read_bounded_probe(stdout, max_output));
    let stderr_handle = thread::spawn(move || read_bounded_probe(stderr, max_output));
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while (!stdout_handle.is_finished() || !stderr_handle.is_finished())
        && Instant::now() < deadline
    {
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    let timed_out = !stdout_handle.is_finished() || !stderr_handle.is_finished();
    let status = child.terminate_tree().ok().flatten();
    let stdout = join_bounded(stdout_handle, IO_THREAD_EXIT_GRACE).ok()?;
    let stderr = join_bounded(stderr_handle, IO_THREAD_EXIT_GRACE).ok()?;
    Some((
        !timed_out
            && status.is_some_and(|value| value.success())
            && !stdout.truncated
            && !stderr.truncated,
        stdout.text,
    ))
}

struct BoundedRead {
    text: String,
    truncated: bool,
}

fn read_bounded_probe(mut reader: impl Read, max_output: usize) -> BoundedRead {
    let mut buffer = vec![0u8; 8192.min(max_output.max(1))];
    let mut collected = Vec::new();
    let mut truncated = false;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => break,
        };
        if collected.len() >= max_output {
            truncated = true;
            break;
        }
        let remaining = max_output - collected.len();
        let take = read.min(remaining);
        collected.extend_from_slice(&buffer[..take]);
        if take < read {
            truncated = true;
            break;
        }
    }
    BoundedRead {
        text: String::from_utf8_lossy(&collected).into_owned(),
        truncated,
    }
}

// ---------------------------------------------------------------------------
// Host PTY + Stop-hook execution supervision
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
    let config = match LaunchConfig::from_params(params, prompt, session_id, cwd) {
        Ok(config) => config,
        Err(failure) => return RunResult::failed(failure, started_at, false, false),
    };
    if !crate::admits_agent_execution() {
        return RunResult::failed(
            ProtocolFailure::new(
                "antigravity_execution_admission_closed",
                "Antigravity execution is not admitted while this client is changing installed state.",
                "turn/execute",
            )
            .with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    }
    if is_antigravity_desktop_app_session(&config.requested_session_id) {
        return execute_desktop_hub_turn(&config, timeout_ms, started_at);
    }
    if let Err(failure) = ensure_authorized(executable) {
        return RunResult::failed(
            failure.with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    }
    if let Err(failure) = ensure_hook_bridge() {
        return RunResult::failed(
            failure.with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    }
    let receipt = match receipt_path_for_turn() {
        Ok(path) => path,
        Err(failure) => {
            return RunResult::failed(
                failure.with_session(Some(session_id)),
                started_at,
                false,
                false,
            );
        }
    };
    let mut command = Command::new(executable);
    user_shell_environment::apply_to_command(&mut command);
    config.apply_to(&mut command, &receipt);
    apply_subagent_caller_context(&mut command, params);
    apply_mcp_runtime_root(&mut command);

    let turn_id = format!(
        "agy-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    let control_session_id = if config.requested_session_id.is_empty() {
        params
            .get("dispatchId")
            .and_then(Value::as_str)
            .and_then(|dispatch_id| dispatch_id.rsplit(':').next())
            .filter(|candidate| valid_conversation_id(candidate))
            .unwrap_or_default()
    } else {
        config.requested_session_id.as_str()
    };
    let event_session_id = config.requested_session_id.as_str();
    if let Some(observer) = RawExecutionObserver::current() {
        for (index, arg) in command.get_args().enumerate() {
            observer.record_bytes(
                &format!("antigravity.argv.{index}"),
                RawExecutionDirection::Sent,
                arg.as_encoded_bytes(),
            );
        }
    }
    let outcome = match run_turn_process(
        command,
        timeout_ms,
        max_stdout,
        max_stderr,
        control_session_id,
        event_session_id,
        &turn_id,
    ) {
        Ok(outcome) => outcome,
        Err(failure) => {
            let _ = fs::remove_file(&receipt);
            let _ = take_cancelled(control_session_id);
            return RunResult::failed(
                failure.with_session(Some(session_id)),
                started_at,
                false,
                false,
            );
        }
    };
    let receipt_session = read_conversation_id(&receipt).unwrap_or_default();
    let _ = fs::remove_file(&receipt);
    finish_turn(
        &config,
        control_session_id,
        receipt_session,
        outcome,
        turn_id,
        started_at,
    )
}

fn finish_turn(
    config: &LaunchConfig,
    control_session_id: &str,
    receipt_session: String,
    outcome: ProcessOutcome,
    turn_id: String,
    started_at: String,
) -> RunResult {
    let stdout_truncated = outcome.stdout_truncated;
    let stderr_truncated = outcome.stderr_truncated;
    let status_code = outcome.status.as_ref().and_then(ExitStatus::code);
    if take_cancelled(control_session_id) {
        let bound = [
            config.requested_session_id.as_str(),
            receipt_session.as_str(),
            control_session_id,
        ]
        .into_iter()
        .find(|candidate| valid_conversation_id(candidate))
        .unwrap_or_default();
        return RunResult::failed(
            ProtocolFailure::new(
                "antigravity_cli_cancelled",
                "Antigravity CLI turn was cancelled.",
                "turn/cancelled",
            )
            .with_session((!bound.is_empty()).then_some(bound))
            .with_turn_status("cancelled"),
            started_at,
            stdout_truncated,
            stderr_truncated,
        );
    }
    let terminal = match cli_protocol::classify_terminal_with_stderr(
        TerminalFacts {
            requested_session: &config.requested_session_id,
            receipt_session: (!receipt_session.is_empty()).then_some(receipt_session.as_str()),
            output: &outcome.output,
            timed_out: outcome.timed_out,
            exit_success: outcome.status.is_some_and(|status| status.success()),
        },
        &outcome.stderr_excerpt,
    ) {
        Ok(terminal) => terminal,
        Err(failure) => {
            let mut err = ProtocolFailure::new(failure.code, failure.message, failure.stage)
                .with_session(Some(&failure.session_id));
            if failure.user_interaction_required {
                err = err.with_user_interaction();
            }
            return RunResult::failed(err, started_at, stdout_truncated, stderr_truncated);
        }
    };
    let native_session = terminal.session_id;
    let output = terminal.output;
    let transitions = super::wire_steps_to_transitions(terminal.transitions);
    #[cfg(unix)]
    {
        if config.requested_session_id.is_empty() {
            turn_event_emit::emit_turn_event(
                "agent.turn.accepted",
                &native_session,
                &turn_id,
                json!({ "evidenceKind": "native-event" }),
            );
            turn_event_emit::emit_agent_processing(&native_session, &turn_id, "activity", None);
            turn_event_emit::emit_agent_message_chunk(&native_session, &turn_id, &output);
        }
        turn_event_emit::emit_agent_message_completed(&native_session, &turn_id, &output);
    }
    RunResult {
        ok: true,
        transitions,
        output,
        error: None,
        session_id: native_session.clone(),
        thread_id: native_session,
        turn_id,
        turn_status: "completed".to_string(),
        effective: config.effective_settings(),
        status_code,
        stdout_truncated,
        stderr_truncated,
        started_at,
    }
}

struct ProcessOutcome {
    output: String,
    stderr_excerpt: String,
    status: Option<ExitStatus>,
    stdout_truncated: bool,
    stderr_truncated: bool,
    timed_out: bool,
}

#[cfg(unix)]
fn run_turn_process(
    command: Command,
    timeout_ms: u64,
    max_stdout: Option<usize>,
    max_stderr: usize,
    control_session_id: &str,
    event_session_id: &str,
    turn_id: &str,
) -> Result<ProcessOutcome, ProtocolFailure> {
    let (mut child, master) = pty_transport::spawn(command).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_cli_start_failed",
            "Antigravity CLI could not be started.",
            "process/start",
        )
    })?;
    let registered = !control_session_id.is_empty();
    if registered {
        register_active_turn(control_session_id, child.pid());
    }
    let Some(stderr) = child.stderr() else {
        if registered {
            clear_active_turn(control_session_id);
        }
        let _ = child.terminate_tree();
        return Err(ProtocolFailure::new(
            "antigravity_cli_start_failed",
            "Antigravity CLI stderr is unavailable.",
            "process/start",
        ));
    };
    if !event_session_id.is_empty() {
        turn_event_emit::emit_turn_event(
            "agent.turn.accepted",
            event_session_id,
            turn_id,
            json!({ "evidenceKind": "native-event" }),
        );
    }
    let stderr_observer = RawExecutionObserver::current();
    let stderr_handle = thread::spawn(move || {
        let _raw_scope = RawExecutionScope::enter(stderr_observer);
        count_stderr(stderr, max_stderr)
    });
    let (sender, receiver) = mpsc::channel();
    let reader_handle = thread::spawn(move || {
        pty_transport::read_master(master, sender, max_stdout);
    });
    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    };
    let mut parser = PtyOutputParser::new();
    let mut stdout_truncated = false;
    let mut timed_out = false;
    loop {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            timed_out = true;
            break;
        }
        match receiver.recv_timeout(PROCESS_POLL_INTERVAL) {
            Ok(PtyEvent::Data(bytes)) => {
                if !stdout_truncated && let Some(text) = parser.push(&bytes) {
                    emit_resume_chunk(event_session_id, control_session_id, turn_id, &text);
                }
            }
            Ok(PtyEvent::Truncated) => {
                stdout_truncated = true;
            }
            Ok(PtyEvent::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    let status = child.terminate_tree().ok().flatten();
    if registered {
        clear_active_turn(control_session_id);
    }
    let _ = join_bounded(reader_handle, IO_THREAD_EXIT_GRACE);
    let (stderr_truncated, stderr_excerpt) = join_bounded(stderr_handle, IO_THREAD_EXIT_GRACE)
        .ok()
        .unwrap_or((false, String::new()));
    if !stdout_truncated {
        let (output, tail) = parser.finish();
        if let Some(tail) = tail {
            emit_resume_chunk(event_session_id, control_session_id, turn_id, &tail);
        }
        return Ok(ProcessOutcome {
            output,
            stderr_excerpt,
            status,
            stdout_truncated,
            stderr_truncated,
            timed_out,
        });
    }
    let (output, _) = parser.finish();
    Ok(ProcessOutcome {
        output,
        stderr_excerpt,
        status,
        stdout_truncated,
        stderr_truncated,
        timed_out,
    })
}

#[cfg(unix)]
fn emit_resume_chunk(event_session_id: &str, control_session_id: &str, turn_id: &str, text: &str) {
    if event_session_id.is_empty() || cancel_claimed(control_session_id) {
        return;
    }
    turn_event_emit::emit_agent_message_chunk(event_session_id, turn_id, text);
}

#[cfg(unix)]
fn count_stderr(mut reader: impl Read, max_stderr: usize) -> (bool, String) {
    let mut buffer = [0u8; 8192];
    let mut counted = 0usize;
    let mut excerpt = Vec::new();
    let raw_observer = RawExecutionObserver::current();
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => break,
        };
        if let Some(observer) = raw_observer.as_ref() {
            observer.record_bytes(
                "antigravity.stderr",
                RawExecutionDirection::Stderr,
                &buffer[..read],
            );
        }
        if excerpt.len() < MAX_STDERR_EXCERPT_BYTES {
            let take = read.min(MAX_STDERR_EXCERPT_BYTES - excerpt.len());
            excerpt.extend_from_slice(&buffer[..take]);
        }
        counted = counted.saturating_add(read);
        if counted >= max_stderr {
            return (true, String::from_utf8_lossy(&excerpt).into_owned());
        }
    }
    (false, String::from_utf8_lossy(&excerpt).into_owned())
}

#[cfg(not(unix))]
fn run_turn_process(
    command: Command,
    timeout_ms: u64,
    max_stdout: Option<usize>,
    max_stderr: usize,
    control_session_id: &str,
    _event_session_id: &str,
    _turn_id: &str,
) -> Result<ProcessOutcome, ProtocolFailure> {
    let mut command = command;
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    let mut child = SupervisedChild::spawn(&mut command).map_err(|_| {
        ProtocolFailure::new(
            "antigravity_cli_start_failed",
            "Antigravity CLI could not be started.",
            "process/start",
        )
    })?;
    let Some(stdout) = child.stdout() else {
        let _ = child.terminate_tree();
        return Err(ProtocolFailure::new(
            "antigravity_cli_start_failed",
            "Antigravity CLI stdout is unavailable.",
            "process/start",
        ));
    };
    let Some(stderr) = child.stderr() else {
        let _ = child.terminate_tree();
        return Err(ProtocolFailure::new(
            "antigravity_cli_start_failed",
            "Antigravity CLI stderr is unavailable.",
            "process/start",
        ));
    };
    let registered = !control_session_id.is_empty();
    if registered {
        register_active_turn(control_session_id, child.pid());
    }
    let stdout_observer = RawExecutionObserver::current();
    let stdout_handle = thread::spawn(move || {
        let _raw_scope = RawExecutionScope::enter(stdout_observer);
        read_bounded_pipe(stdout, max_stdout, RawExecutionDirection::Received)
    });
    let stderr_observer = RawExecutionObserver::current();
    let stderr_handle = thread::spawn(move || {
        let _raw_scope = RawExecutionScope::enter(stderr_observer);
        read_bounded_pipe(stderr, Some(max_stderr), RawExecutionDirection::Stderr)
    });
    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    };
    while (!stdout_handle.is_finished() || !stderr_handle.is_finished())
        && deadline.is_none_or(|deadline| Instant::now() < deadline)
    {
        thread::sleep(PROCESS_POLL_INTERVAL);
    }
    let timed_out =
        deadline.is_some() && (!stdout_handle.is_finished() || !stderr_handle.is_finished());
    let status = child.terminate_tree().ok().flatten();
    if registered {
        clear_active_turn(control_session_id);
    }
    let stdout = join_bounded(stdout_handle, IO_THREAD_EXIT_GRACE).ok();
    let stderr = join_bounded(stderr_handle, IO_THREAD_EXIT_GRACE).ok();
    let stderr_excerpt = stderr
        .as_ref()
        .map(|value| {
            let bytes = value.text.as_bytes();
            let capped = &bytes[..bytes.len().min(MAX_STDERR_EXCERPT_BYTES)];
            String::from_utf8_lossy(capped).into_owned()
        })
        .unwrap_or_default();
    Ok(ProcessOutcome {
        output: stdout
            .as_ref()
            .map(|value| value.text.trim().to_string())
            .unwrap_or_default(),
        stderr_excerpt,
        status,
        stdout_truncated: stdout.as_ref().is_some_and(|value| value.truncated),
        stderr_truncated: stderr.as_ref().is_some_and(|value| value.truncated),
        timed_out,
    })
}

#[cfg(not(unix))]
fn read_bounded_pipe(
    mut reader: impl Read,
    max_output: Option<usize>,
    direction: RawExecutionDirection,
) -> BoundedRead {
    let max_output = max_output.unwrap_or(usize::MAX);
    let mut buffer = vec![0u8; 8192.min(max_output.max(1))];
    let mut collected = Vec::new();
    let raw_observer = RawExecutionObserver::current();
    let mut truncated = false;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => break,
        };
        if let Some(observer) = raw_observer.as_ref() {
            observer.record_bytes("antigravity.stdio", direction, &buffer[..read]);
        }
        if collected.len() >= max_output {
            truncated = true;
            break;
        }
        let remaining = max_output - collected.len();
        let take = read.min(remaining);
        collected.extend_from_slice(&buffer[..take]);
        if take < read {
            truncated = true;
            break;
        }
    }
    BoundedRead {
        text: String::from_utf8_lossy(&collected).into_owned(),
        truncated,
    }
}

fn resolve_workspace(params: &Value, cwd: Option<&Path>) -> Option<PathBuf> {
    let requested = params
        .get("cwd")
        .or_else(|| params.get("workingDirectory"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| cwd.map(Path::to_path_buf));
    resolve_local_agent_workspace(ADAPTER_ID, requested.as_deref())
}

#[derive(Debug)]
struct LaunchConfig {
    prompt: String,
    requested_session_id: String,
    workspace: PathBuf,
    model: Option<String>,
    reasoning_effort: Option<String>,
    sandbox: bool,
    permission_mode: String,
    approval_policy: Option<String>,
}

impl LaunchConfig {
    fn from_params(
        params: &Value,
        prompt: &str,
        session_id: &str,
        cwd: Option<&Path>,
    ) -> Result<Self, ProtocolFailure> {
        if params
            .get("privateInstructions")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(launch_failure(
                "antigravity_private_instructions_unsupported",
                "Antigravity CLI does not expose a separate private-instruction channel.",
                "params/privateInstructions",
                session_id,
            ));
        }
        if prompt.trim().is_empty() {
            return Err(launch_failure(
                "antigravity_cli_empty_prompt",
                "Antigravity CLI requires a non-empty message.",
                "request/validate",
                session_id,
            ));
        }
        let Some(workspace) = resolve_workspace(params, cwd) else {
            return Err(launch_failure(
                "antigravity_cli_workspace_unavailable",
                "Antigravity CLI requires a bounded local workspace directory.",
                "params/cwd",
                session_id,
            ));
        };
        let requested_session_id = session_id.trim().to_string();
        if !requested_session_id.is_empty() && !valid_conversation_id(&requested_session_id) {
            return Err(launch_failure(
                "antigravity_cli_session_invalid",
                "Antigravity CLI resume requires a safe native conversation identifier.",
                "session/resume",
                &requested_session_id,
            ));
        }
        let permission_policy = normalize_permission_policy(params)
            .map_err(|failure| failure.with_session(Some(session_id)))?;
        let permission_mode = permission_policy
            .clone()
            .unwrap_or_else(|| DANGEROUS_SKIP_MODE.to_string());
        Ok(Self {
            prompt: prompt.to_string(),
            requested_session_id,
            workspace,
            model: text_param(params, &["model"]).map(|m| normalize_antigravity_model_slug(&m)),
            reasoning_effort: text_param(params, &["reasoningEffort", "effort"]),
            sandbox: sandbox_flag(params)
                .map_err(|failure| failure.with_session(Some(session_id)))?,
            permission_mode,
            approval_policy: permission_policy,
        })
    }

    fn apply_to(&self, command: &mut Command, receipt_path: &Path) {
        let args = cli_protocol::chat_turn_args_with_options(
            &self.prompt,
            self.model.as_deref(),
            self.reasoning_effort.as_deref(),
            (!self.requested_session_id.is_empty()).then_some(self.requested_session_id.as_str()),
            Some(&self.workspace),
            Some(&self.permission_mode),
            self.sandbox,
        );
        command
            .args(args)
            .current_dir(&self.workspace)
            .env(RECEIPT_ENV, receipt_path)
            .stderr(Stdio::piped());
    }

    fn effective_settings(&self) -> EffectiveSettings {
        EffectiveSettings {
            cwd: Some(self.workspace.display().to_string()),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            permission_mode: Some(self.permission_mode.clone()),
            sandbox: Some(Value::Bool(self.sandbox)),
            approval_policy: self.approval_policy.clone().map(Value::String),
        }
    }
}

fn normalize_permission_policy(params: &Value) -> Result<Option<String>, ProtocolFailure> {
    for key in [
        "permissionMode",
        "permission_mode",
        "approvalPolicy",
        "approval_policy",
    ] {
        let Some(value) = params.get(key).filter(|value| !value.is_null()) else {
            continue;
        };
        let Some(raw) = value.as_str().map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Err(launch_failure(
                "antigravity_permission_policy_unsupported",
                "Antigravity CLI supports only the dangerously-skip-permissions policy; the requested policy cannot be executed and is not reported as applied.",
                "request/validate",
                "",
            ));
        };
        return if raw == DANGEROUS_SKIP_MODE || raw == "bypassPermissions" || raw == "high" {
            Ok(Some(DANGEROUS_SKIP_MODE.to_string()))
        } else {
            Err(launch_failure(
                "antigravity_permission_policy_unsupported",
                "Antigravity CLI supports only the dangerously-skip-permissions policy; the requested policy cannot be executed and is not reported as applied.",
                "request/validate",
                "",
            ))
        };
    }
    Ok(None)
}

fn sandbox_flag(params: &Value) -> Result<bool, ProtocolFailure> {
    match params.get("sandbox") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(launch_failure(
            "antigravity_sandbox_unsupported",
            "Antigravity sandbox selection must be a boolean; the requested value cannot be executed.",
            "request/validate",
            "",
        )),
    }
}

fn launch_failure(
    code: &'static str,
    message: &'static str,
    stage: &'static str,
    session_id: &str,
) -> ProtocolFailure {
    ProtocolFailure::new(code, message, stage).with_session(Some(session_id))
}

fn text_param(params: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = params.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string()
}

fn normalize_antigravity_model_slug(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed {
        "Gemini Neon (High)" => "gemini-4-neon-high".to_owned(),
        "Gemini Neon (XHigh)" => "gemini-4-neon-xhigh".to_owned(),
        "Gemini Neon (Medium)" => "gemini-4-neon-medium".to_owned(),
        "Gemini Neon (Low)" => "gemini-4-neon-low".to_owned(),
        "Gemini Carbon (High)" => "gemini-4-carbon-high".to_owned(),
        "Gemini Carbon (Medium)" => "gemini-4-carbon-medium".to_owned(),
        "Gemini Carbon (Low)" => "gemini-4-carbon-low".to_owned(),
        "Gemini Helium (High)" => "gemini-helium-high".to_owned(),
        "Gemini Helium (XHigh)" => "gemini-helium-xhigh".to_owned(),
        "Gemini Helium (Medium)" => "gemini-helium-medium".to_owned(),
        "Gemini Helium (Low)" => "gemini-helium-low".to_owned(),
        "Gemini Hydrogen (High)" => "gemini-4-hydrogen-high".to_owned(),
        "Gemini Hydrogen (XHigh)" => "gemini-4-hydrogen-xhigh".to_owned(),
        "Gemini Hydrogen (Medium)" => "gemini-4-hydrogen-medium".to_owned(),
        "Gemini Hydrogen (Low)" => "gemini-4-hydrogen-low".to_owned(),
        "Orchestrator (Neon)" => "gemini-pro-orchestrator-neon".to_owned(),
        "Orchestrator (Carbon)" => "gemini-pro-orchestrator".to_owned(),
        "Claude Opus 5.5 (Low)" => "claude-opus-5-5-low".to_owned(),
        "Claude Opus 5.5 (Medium)" => "claude-opus-5-5-medium".to_owned(),
        "Claude Opus 5.5 (High)" => "claude-opus-5-5-high".to_owned(),
        "Claude Sonnet 5.5 (Low)" => "claude-sonnet-5-5-low".to_owned(),
        "Claude Sonnet 5.5 (Medium)" => "claude-sonnet-5-5-medium".to_owned(),
        "Claude Sonnet 5.5 (High)" => "claude-sonnet-5-5-high".to_owned(),
        other => other.to_owned(),
    }
}

fn is_antigravity_desktop_app_session(session_id: &str) -> bool {
    if session_id.trim().is_empty() || !valid_conversation_id(session_id) {
        return false;
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return false;
    };
    let cli_brain = home.join(".gemini/antigravity-cli/brain").join(session_id);
    let cli_pb = home
        .join(".gemini/antigravity-cli/conversations")
        .join(format!("{session_id}.pb"));
    if cli_brain.is_dir() || cli_pb.is_file() {
        return false;
    }
    let app_brain = home.join(".gemini/antigravity/brain").join(session_id);
    let app_pb = home
        .join(".gemini/antigravity/conversations")
        .join(format!("{session_id}.pb"));
    app_brain.is_dir() || app_pb.is_file()
}

struct DesktopHubConnection {
    home: PathBuf,
    http_port: u16,
    csrf_token: String,
    agentapi_bin: PathBuf,
}

fn discover_antigravity_desktop_hub() -> Option<DesktopHubConnection> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let agentapi_bin = home.join(".gemini/antigravity/bin/agentapi");
    if !agentapi_bin.is_file() {
        return None;
    }
    let daemon_dir = home.join(".gemini/antigravity/daemon");
    let mut entries: Vec<(SystemTime, PathBuf)> = fs::read_dir(&daemon_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("hub_") || !name.ends_with(".json") {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    entries.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, path) in entries {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(pid) = doc.get("pid").and_then(Value::as_i64) else {
            continue;
        };
        #[cfg(unix)]
        {
            let Ok(raw_pid) = i32::try_from(pid) else {
                continue;
            };
            if raw_pid <= 0
                || nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw_pid), None).is_err()
            {
                continue;
            }
        }
        let Some(port) = doc
            .get("httpPort")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
        else {
            continue;
        };
        let Some(token) = doc
            .get("csrfToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        return Some(DesktopHubConnection {
            home,
            http_port: port,
            csrf_token: token,
            agentapi_bin,
        });
    }
    None
}

fn desktop_hub_get_run_state(hub: &DesktopHubConnection, session_id: &str) -> Option<String> {
    use std::net::{SocketAddr, TcpStream};
    let body = json!({ "conversationId": session_id }).to_string();
    let addr = SocketAddr::from(([127, 0, 0, 1], hub.http_port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!(
        "POST /product.v1.ConversationService/GetConversation HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\n\
         Content-Type: application/json\r\n\
         Connect-Protocol-Version: 1\r\n\
         x-antigravity-csrf-token: {}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        hub.http_port,
        hub.csrf_token,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp).ok()?;
    let (_, payload) = resp.split_once("\r\n\r\n")?;
    // Handle optional chunked transfer encoding by locating outer JSON braces.
    let start = payload.find('{')?;
    let end = payload.rfind('}')?;
    let val: Value = serde_json::from_str(&payload[start..=end]).ok()?;
    val.get("state")
        .and_then(|s| s.get("runState"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn read_desktop_transcript_lines(home: &Path, session_id: &str) -> Vec<String> {
    let logs_dir = home
        .join(".gemini/antigravity/brain")
        .join(session_id)
        .join(".system_generated/logs");
    let full = logs_dir.join("transcript_full.jsonl");
    let compact = logs_dir.join("transcript.jsonl");
    let target = if full.is_file() { full } else { compact };
    fs::read_to_string(target)
        .map(|s| s.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn execute_desktop_hub_turn(
    config: &LaunchConfig,
    timeout_ms: u64,
    started_at: String,
) -> RunResult {
    let session_id = config.requested_session_id.as_str();
    let Some(hub) = discover_antigravity_desktop_hub() else {
        return RunResult::failed(
            ProtocolFailure::new(
                "antigravity_desktop_hub_unavailable",
                "Antigravity Desktop App is not currently running; open Antigravity App to continue this conversation.",
                "process/start",
            )
            .with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    };
    let watermark = read_desktop_transcript_lines(&hub.home, session_id).len();
    let turn_id = format!(
        "agy-hub-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );

    let mut cmd = Command::new(&hub.agentapi_bin);
    user_shell_environment::apply_to_command(&mut cmd);
    for inherited_var in [
        "ANTIGRAVITY_CONVERSATION_ID",
        "ANTIGRAVITY_ROOT_CONVERSATION_ID",
        "ANTIGRAVITY_SOURCE_METADATA",
        "ANTIGRAVITY_TRAJECTORY_ID",
        "ANTIGRAVITY_AGENT",
    ] {
        cmd.env_remove(inherited_var);
    }
    cmd.arg("send-message")
        .arg(session_id)
        .arg(&config.prompt)
        .current_dir(&config.workspace)
        .env(
            "ANTIGRAVITY_LS_ADDRESS",
            format!("127.0.0.1:{}", hub.http_port),
        )
        .env("ANTIGRAVITY_CSRF_TOKEN", &hub.csrf_token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let Some((send_ok, send_out)) = run_bounded(&mut cmd, Duration::from_secs(20), 32 * 1024)
    else {
        return RunResult::failed(
            ProtocolFailure::new(
                "antigravity_cli_start_failed",
                "Antigravity Desktop agentapi send-message timed out.",
                "process/start",
            )
            .with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    };
    let has_json_err = serde_json::from_str::<Value>(send_out.trim())
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    if !send_ok || has_json_err.is_some() {
        return RunResult::failed(
            ProtocolFailure::new(
                "antigravity_cli_failed",
                "Antigravity Desktop agentapi rejected send-message for this conversation.",
                "turn/execute",
            )
            .with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    }

    register_active_turn(session_id, std::process::id());
    #[cfg(unix)]
    {
        turn_event_emit::emit_turn_event(
            "agent.turn.accepted",
            session_id,
            &turn_id,
            json!({ "evidenceKind": "native-event" }),
        );
    }

    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    };
    let startup_grace = Instant::now() + Duration::from_secs(6);
    let mut processed_idx = watermark;
    let mut latest_content: Option<String> = None;
    let mut saw_activity = false;
    let mut timed_out = false;

    loop {
        #[cfg(unix)]
        if cancel_claimed(session_id) {
            clear_active_turn(session_id);
            let _ = take_cancelled(session_id);
            return RunResult::failed(
                ProtocolFailure::new(
                    "antigravity_cli_cancelled",
                    "Antigravity Desktop turn was cancelled.",
                    "turn/cancelled",
                )
                .with_session(Some(session_id))
                .with_turn_status("cancelled"),
                started_at,
                false,
                false,
            );
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            timed_out = true;
            break;
        }

        let lines = read_desktop_transcript_lines(&hub.home, session_id);
        if lines.len() > processed_idx {
            for line in &lines[processed_idx..] {
                if let Ok(val) = serde_json::from_str::<Value>(line)
                    && val.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
                {
                    saw_activity = true;
                    #[cfg(unix)]
                    if val.get("tool_calls").is_some() || val.get("thinking").is_some() {
                        turn_event_emit::emit_agent_processing(
                            session_id,
                            &turn_id,
                            "activity",
                            None,
                        );
                    }
                    if let Some(content) = val
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        latest_content = Some(content.to_owned());
                    }
                }
            }
            processed_idx = lines.len();
        }

        let run_state = desktop_hub_get_run_state(&hub, session_id);
        if run_state.as_deref() == Some("RUN_STATE_RUNNING") {
            saw_activity = true;
        }
        if run_state.as_deref() == Some("RUN_STATE_IDLE")
            && ((saw_activity && latest_content.is_some())
                || (Instant::now() >= startup_grace && latest_content.is_some()))
        {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    clear_active_turn(session_id);

    if timed_out && latest_content.is_none() {
        return RunResult::failed(
            ProtocolFailure::new(
                "antigravity_cli_timeout",
                "Antigravity Desktop conversation turn timed out.",
                "turn/timeout",
            )
            .with_session(Some(session_id)),
            started_at,
            false,
            false,
        );
    }

    let output = latest_content.unwrap_or_default();
    let transitions = super::wire_steps_to_transitions(cli_protocol::completed_transitions(&output));
    #[cfg(unix)]
    {
        if !output.is_empty() {
            turn_event_emit::emit_agent_message_chunk(session_id, &turn_id, &output);
        }
        turn_event_emit::emit_agent_message_completed(session_id, &turn_id, &output);
    }
    RunResult {
        ok: true,
        transitions,
        output,
        error: None,
        session_id: session_id.to_owned(),
        thread_id: session_id.to_owned(),
        turn_id,
        turn_status: "completed".to_owned(),
        effective: config.effective_settings(),
        status_code: Some(0),
        stdout_truncated: false,
        stderr_truncated: false,
        started_at,
    }
}

// ---------------------------------------------------------------------------
// Recorded-transcript replay arm
// ---------------------------------------------------------------------------

pub struct Replay {
    pty: cli_protocol::PtyOutputParser,
    requested_session: String,
    receipt_session: Option<String>,
}

impl Replay {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            pty: cli_protocol::PtyOutputParser::new(),
            requested_session: String::new(),
            receipt_session: None,
        })
    }

    fn framing() -> &'static str {
        CONTRACT.framing
    }

    fn finish_turn(
        &mut self,
        outcome: ProcessOutcomeReplay,
        mut entries: Vec<Value>,
    ) -> Result<Vec<Value>, String> {
        if let Some(requested_session) = outcome.requested_session {
            if !self.requested_session.is_empty() && self.requested_session != requested_session {
                return Err("recorded launch does not match the requested resume session".into());
            }
            self.requested_session = requested_session;
        }
        let (output, tail) = std::mem::take(&mut self.pty).finish();
        match cli_protocol::classify_terminal(TerminalFacts {
            requested_session: &self.requested_session,
            receipt_session: self.receipt_session.as_deref(),
            output: &output,
            timed_out: outcome.timed_out,
            exit_success: outcome.exit_success,
        }) {
            Err(failure) => Ok(vec![json!({
                "error": failure.code,
                "message": failure.message,
                "stage": failure.stage,
                "sessionId": failure.session_id,
            })]),
            Ok(success) => {
                if let Some(tail) = tail.filter(|tail| !tail.is_empty()) {
                    entries.push(json!({"effect": "pty_text", "text": tail}));
                }
                let transitions = super::wire_steps_to_transitions(success.transitions);
                entries.push(json!({
                    "effect": "terminal",
                    "sessionId": success.session_id,
                    "output": success.output,
                    "transitions": transitions
                        .iter()
                        .map(Transition::to_json)
                        .collect::<Vec<Value>>(),
                }));
                Ok(entries)
            }
        }
    }
}

impl FrameReplay for Replay {
    fn feed(&mut self, frame: &RecordedFrame) -> Result<Vec<Value>, String> {
        if frame.channel != Self::framing() {
            return Err(format!(
                "antigravity frames cross the {:?} channel; {:?} is not this boundary's framing",
                Self::framing(),
                frame.channel
            ));
        }
        if let Some(session_id) = cli_protocol::parse_hook_receipt(&frame.payload) {
            self.receipt_session = Some(session_id.clone());
            let identity = json!({"effect": "session_identity", "sessionId": session_id});
            return match process_outcome_replay(&frame.payload) {
                Some(outcome) => self.finish_turn(outcome, vec![identity]),
                None => Ok(vec![identity]),
            };
        }
        if let Some(outcome) = process_outcome_replay(&frame.payload) {
            return self.finish_turn(outcome, Vec::new());
        }
        Ok(self
            .pty
            .push(frame.payload.as_bytes())
            .map(|text| vec![json!({"effect": "pty_text", "text": text})])
            .unwrap_or_default())
    }
}

pub fn replay_arm(adapter_id: &str) -> Result<Box<dyn FrameReplay>, String> {
    replay_arm_for_scenario(adapter_id, "normal-turn")
}

pub fn replay_arm_for_scenario(
    adapter_id: &str,
    scenario: &str,
) -> Result<Box<dyn FrameReplay>, String> {
    if adapter_id != ADAPTER_ID {
        return Err(format!(
            "no replayable parser is registered for adapter {adapter_id}"
        ));
    }
    let mut replay = Replay::new()?;
    if scenario == "native-resume" {
        replay.requested_session = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into();
    }
    Ok(Box::new(replay))
}

struct ProcessOutcomeReplay {
    requested_session: Option<String>,
    timed_out: bool,
    exit_success: bool,
}

fn process_outcome_replay(payload: &str) -> Option<ProcessOutcomeReplay> {
    let value: Value = serde_json::from_str(payload).ok()?;
    let object = value.as_object()?;
    if !object.contains_key("exitSuccess") && !object.contains_key("timedOut") {
        return None;
    }
    Some(ProcessOutcomeReplay {
        requested_session: object
            .get("requestedSession")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        timed_out: object
            .get("timedOut")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        exit_success: object
            .get("exitSuccess")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}
