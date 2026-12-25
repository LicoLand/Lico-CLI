//! Host-private local callback channel for Prism hook shims.
//!
//! The conversation host owns one Unix domain socket (`prism-hook.sock`) and
//! one per-host random token (`prism-hook.token`) below the client-owned data
//! root. A hook shim sends one bounded NDJSON frame and receives one
//! deterministic verdict envelope. Missing or malformed authority fails closed
//! (`prism_scope_denied`); an unregistered run receives `deny` for enforcement
//! events and `noop` for pure observation.
#![cfg_attr(not(unix), allow(dead_code))]

use anyhow::{Result, anyhow};
use rand_core::{OsRng, RngCore};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use subtle::ConstantTimeEq;

#[cfg(unix)]
use std::{
    os::unix::{
        fs::{FileTypeExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    sync::atomic::AtomicUsize,
    thread::{self, JoinHandle},
};

pub(super) const SOCKET_FILE_NAME: &str = "prism-hook.sock";
pub(super) const TOKEN_FILE_NAME: &str = "prism-hook.token";

const MAX_FRAME_BYTES: usize = 256 * 1024;
const MAX_RUN_ID_BYTES: usize = 128;
const TOKEN_BYTES: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(unix)]
const MAX_CONCURRENT_CONNECTIONS: usize = 16;
#[cfg(unix)]
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HookEvent {
    ToolApproval,
    StopVeto,
    Observe,
}

impl HookEvent {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "tool-approval" => Some(Self::ToolApproval),
            "stop-veto" => Some(Self::StopVeto),
            "observe" => Some(Self::Observe),
            _ => None,
        }
    }

    const fn as_wire(self) -> &'static str {
        match self {
            Self::ToolApproval => "tool-approval",
            Self::StopVeto => "stop-veto",
            Self::Observe => "observe",
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HookDecision {
    AllowOnce,
    Deny,
    Noop,
}

impl HookDecision {
    const fn as_wire(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow-once",
            Self::Deny => "deny",
            Self::Noop => "noop",
        }
    }

    fn envelope(self) -> Value {
        json!({ "ok": true, "decision": self.as_wire() })
    }
}

pub(super) type RunHookHandler =
    Arc<dyn Fn(HookEvent, &Value) -> HookDecision + Send + Sync + 'static>;

fn deny_scope() -> Value {
    json!({ "ok": false, "error": "prism_scope_denied" })
}

fn runtime_dir(root: &Path) -> PathBuf {
    root.join("client-state").join("conversation-runtime")
}

fn valid_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= MAX_RUN_ID_BYTES
        && run_id.bytes().all(|byte| byte.is_ascii_graphic())
}

fn token_matches(expected: &str, provided: &str) -> bool {
    !expected.is_empty() && bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
}

fn generate_token_hex() -> String {
    use std::fmt::Write as _;

    let mut bytes = [0_u8; TOKEN_BYTES];
    OsRng.fill_bytes(&mut bytes);
    let mut token = String::with_capacity(TOKEN_BYTES * 2);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    token
}

#[derive(Debug)]
enum FrameReadError {
    Io,
    Oversized,
    Empty,
}

fn read_ndjson_frame<R: Read>(reader: &mut R) -> std::result::Result<Vec<u8>, FrameReadError> {
    let mut frame = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                if frame.is_empty() {
                    return Err(FrameReadError::Empty);
                }
                return Ok(trim_carriage_return(frame));
            }
            Ok(count) => {
                let bytes = &chunk[..count];
                if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
                    let remaining = MAX_FRAME_BYTES.saturating_sub(frame.len());
                    if newline > remaining {
                        return Err(FrameReadError::Oversized);
                    }
                    frame.extend_from_slice(&bytes[..newline]);
                    return Ok(trim_carriage_return(frame));
                }
                if frame.len() + count > MAX_FRAME_BYTES {
                    return Err(FrameReadError::Oversized);
                }
                frame.extend_from_slice(bytes);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(FrameReadError::Io),
        }
    }
}

fn trim_carriage_return(mut frame: Vec<u8>) -> Vec<u8> {
    if frame.last() == Some(&b'\r') {
        frame.pop();
    }
    frame
}

fn handler_registry() -> &'static Mutex<HashMap<String, RunHookHandler>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, RunHookHandler>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup_run_handler(run_id: &str) -> Option<RunHookHandler> {
    handler_registry()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(run_id)
        .cloned()
}

/// Register the active lease callback that authorizes one `runId`.
#[allow(dead_code)]
pub(super) fn register_run_handler(run_id: impl Into<String>, handler: RunHookHandler) -> bool {
    let run_id = run_id.into();
    if !valid_run_id(&run_id) {
        return false;
    }
    handler_registry()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(run_id, handler);
    true
}

/// Remove the active lease callback for one `runId`.
#[allow(dead_code)]
pub(super) fn unregister_run_handler(run_id: &str) -> bool {
    handler_registry()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(run_id)
        .is_some()
}

fn handle_request_line(line: &[u8], expected_token: &str) -> Value {
    if line.len() > MAX_FRAME_BYTES {
        return deny_scope();
    }
    let Ok(Value::Object(request)) = serde_json::from_slice::<Value>(line) else {
        return deny_scope();
    };
    let Some(token) = request.get("token").and_then(Value::as_str) else {
        return deny_scope();
    };
    if !token_matches(expected_token, token) {
        return deny_scope();
    }
    let Some(run_id) = request.get("runId").and_then(Value::as_str) else {
        return deny_scope();
    };
    if !valid_run_id(run_id) {
        return deny_scope();
    }
    let Some(event) = request
        .get("event")
        .and_then(Value::as_str)
        .and_then(HookEvent::parse)
    else {
        return deny_scope();
    };
    let Some(payload) = request.get("payload").filter(|value| value.is_object()) else {
        return deny_scope();
    };
    let decision = match event {
        HookEvent::Observe => HookDecision::Noop,
        HookEvent::ToolApproval | HookEvent::StopVeto => match lookup_run_handler(run_id) {
            Some(handler) => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handler(event, payload)
            })) {
                Ok(HookDecision::Noop) | Err(_) => HookDecision::Deny,
                Ok(decision) => decision,
            },
            None => HookDecision::Deny,
        },
    };
    decision.envelope()
}

#[cfg(unix)]
fn bind_unix_listener(socket_path: &Path) -> Result<UnixListener> {
    match fs::symlink_metadata(socket_path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(anyhow!("prism hook socket unavailable"));
            }
            fs::remove_file(socket_path).map_err(|_| anyhow!("prism hook socket unavailable"))?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(anyhow!("prism hook socket unavailable")),
    }
    let listener =
        UnixListener::bind(socket_path).map_err(|_| anyhow!("prism hook socket unavailable"))?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|_| anyhow!("prism hook socket unavailable"))?;
    Ok(listener)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::unix::io::AsRawFd;

    let (uid, _) = nix::unistd::getpeereid(stream.as_raw_fd()).map_err(io::Error::from)?;
    Ok(uid.as_raw())
}

#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};

    let credentials = getsockopt(stream, PeerCredentials).map_err(io::Error::from)?;
    Ok(credentials.uid())
}

#[cfg(all(
    unix,
    not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    ))
))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let _ = stream;
    Err(io::ErrorKind::PermissionDenied.into())
}

#[cfg(unix)]
fn authenticate_peer(stream: &UnixStream) -> io::Result<()> {
    let uid = peer_uid(stream)?;
    let own = nix::unistd::Uid::effective().as_raw();
    if uid == own {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

#[cfg(unix)]
fn write_reply(stream: &mut UnixStream, reply: &Value) -> io::Result<()> {
    let encoded = serde_json::to_vec(reply).map_err(io::Error::other)?;
    if encoded.len() > MAX_FRAME_BYTES {
        return Err(io::Error::other("prism hook reply too large"));
    }
    stream.write_all(&encoded)?;
    stream.write_all(b"\n")?;
    stream.flush()
}

#[cfg(unix)]
fn handle_connection(mut stream: UnixStream, token: &str) {
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        return;
    }
    let reply = match read_ndjson_frame(&mut stream) {
        Ok(frame) => handle_request_line(&frame, token),
        Err(_) => deny_scope(),
    };
    let _ = write_reply(&mut stream, &reply);
}

#[cfg(unix)]
struct ActiveConnection(Arc<AtomicUsize>);

#[cfg(unix)]
impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(unix)]
fn accept_loop(listener: UnixListener, token: String, stop: Arc<AtomicBool>) {
    let active = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if authenticate_peer(&stream).is_err() {
                    continue;
                }
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if active.load(Ordering::Acquire) >= MAX_CONCURRENT_CONNECTIONS {
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                let connection_token = token.clone();
                let active_for_thread = Arc::clone(&active);
                let spawned = thread::Builder::new()
                    .name("prism-hook-connection".into())
                    .spawn(move || {
                        let _active = ActiveConnection(active_for_thread);
                        handle_connection(stream, &connection_token);
                    });
                if spawned.is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => thread::sleep(ACCEPT_POLL_INTERVAL),
        }
    }
}

pub(super) struct PrismHookServer {
    socket_path: PathBuf,
    token_path: PathBuf,
    stop: Arc<AtomicBool>,
    #[cfg(unix)]
    accept_thread: Option<JoinHandle<()>>,
}

impl PrismHookServer {
    #[cfg(unix)]
    pub(super) fn bind(root: &Path) -> Result<Self> {
        use lico_foundation::platform::file_security::{
            atomic_write_private_text, ensure_private_dir,
        };

        let client_state = root.join("client-state");
        let runtime = runtime_dir(root);
        ensure_private_dir(&client_state)
            .map_err(|_| anyhow!("prism hook directory unavailable"))?;
        ensure_private_dir(&runtime).map_err(|_| anyhow!("prism hook directory unavailable"))?;
        let socket_path = runtime.join(SOCKET_FILE_NAME);
        let token_path = runtime.join(TOKEN_FILE_NAME);
        let token = generate_token_hex();
        atomic_write_private_text(&token_path, &token)
            .map_err(|_| anyhow!("prism hook token unavailable"))?;
        let listener = match bind_unix_listener(&socket_path) {
            Ok(listener) => listener,
            Err(error) => {
                let _ = fs::remove_file(&token_path);
                return Err(error);
            }
        };
        if listener.set_nonblocking(true).is_err() {
            let _ = fs::remove_file(&socket_path);
            let _ = fs::remove_file(&token_path);
            return Err(anyhow!("prism hook socket unavailable"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let accept_thread = match thread::Builder::new()
            .name("prism-hook-listener".into())
            .spawn(move || accept_loop(listener, token, thread_stop))
        {
            Ok(handle) => handle,
            Err(_) => {
                let _ = fs::remove_file(&socket_path);
                let _ = fs::remove_file(&token_path);
                return Err(anyhow!("prism hook listener unavailable"));
            }
        };
        Ok(Self {
            socket_path,
            token_path,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    #[cfg(not(unix))]
    pub(super) fn bind(_root: &Path) -> Result<Self> {
        Err(anyhow!("prism hook transport unavailable"))
    }

    #[cfg(test)]
    fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    #[cfg(test)]
    fn token_path(&self) -> &Path {
        &self.token_path
    }
}

impl Drop for PrismHookServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(unix)]
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_file(&self.token_path);
    }
}

/// CLI entry for `lico prism hook [--event <event>] [--run-id <id>]`.
pub fn entry(args: &[String]) -> Result<()> {
    let reply = run_shim(args);
    write_stdout_json(&reply)
}

fn write_stdout_json(value: &Value) -> Result<()> {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    serde_json::to_writer(&mut writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

struct ShimArgs {
    event: Option<String>,
    run_id: Option<String>,
}

fn parse_shim_args(args: &[String]) -> Option<ShimArgs> {
    let mut event = None;
    let mut run_id = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--event" => {
                index += 1;
                event = Some(args.get(index)?.clone());
            }
            "--run-id" => {
                index += 1;
                run_id = Some(args.get(index)?.clone());
            }
            "--json" => {}
            "--stdin-json" => {
                if let Some(value) = args.get(index + 1)
                    && matches!(value.as_str(), "true" | "false")
                {
                    index += 1;
                }
            }
            _ if let Some(value) = arg.strip_prefix("--event=") => {
                event = Some(value.to_owned());
            }
            _ if let Some(value) = arg.strip_prefix("--run-id=") => {
                run_id = Some(value.to_owned());
            }
            _ => return None,
        }
        index += 1;
    }
    Some(ShimArgs { event, run_id })
}

fn run_shim(args: &[String]) -> Value {
    let Some(parsed) = parse_shim_args(args) else {
        return deny_scope();
    };
    let Some(payload) = read_bounded_stdin_value() else {
        return deny_scope();
    };
    let Some(event) = resolve_event(parsed.event.as_deref(), &payload) else {
        return deny_scope();
    };
    let Some(run_id) = resolve_run_id(parsed.run_id.as_deref(), &payload) else {
        return deny_scope();
    };
    let Ok(root) = lico_foundation::platform::paths::portable_data_dir_read_only() else {
        return deny_scope();
    };
    let Some((socket_path, token)) = hook_authority(&root) else {
        return deny_scope();
    };
    let request = json!({
        "token": token,
        "runId": run_id,
        "event": event.as_wire(),
        "payload": payload,
    });
    send_callback(&socket_path, &request).unwrap_or_else(deny_scope)
}

fn read_bounded_stdin_value() -> Option<Value> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_FRAME_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_FRAME_BYTES {
        return None;
    }
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Some(json!({}));
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.is_object().then_some(value)
}

fn resolve_event(explicit: Option<&str>, payload: &Value) -> Option<HookEvent> {
    if let Some(explicit) = explicit {
        return HookEvent::parse(explicit);
    }
    for key in ["hookEvent", "event"] {
        match payload.get(key) {
            Some(Value::String(value)) => return HookEvent::parse(value),
            Some(Value::Null) | None => {}
            Some(_) => return None,
        }
    }
    Some(HookEvent::Observe)
}

fn resolve_run_id(explicit: Option<&str>, payload: &Value) -> Option<String> {
    let candidate = match explicit {
        Some(value) => Some(value),
        None => payload
            .get("runId")
            .and_then(Value::as_str)
            .or_else(|| payload.get("run_id").and_then(Value::as_str)),
    }?;
    valid_run_id(candidate).then(|| candidate.to_owned())
}

#[cfg(unix)]
fn hook_authority(root: &Path) -> Option<(PathBuf, String)> {
    use lico_foundation::platform::file_security::read_existing_private_text_bounded;
    use std::os::unix::fs::MetadataExt;

    let runtime = runtime_dir(root);
    let token = read_existing_private_text_bounded(&runtime.join(TOKEN_FILE_NAME), TOKEN_BYTES * 2)
        .ok()??;
    if token.len() != TOKEN_BYTES * 2 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let socket = runtime.join(SOCKET_FILE_NAME);
    let metadata = fs::symlink_metadata(&socket).ok()?;
    (metadata.file_type().is_socket()
        && metadata.uid() == nix::unistd::Uid::effective().as_raw()
        && metadata.mode() & 0o777 == 0o600)
        .then_some((socket, token))
}

#[cfg(not(unix))]
fn hook_authority(_root: &Path) -> Option<(PathBuf, String)> {
    None
}

#[cfg(unix)]
fn send_callback(socket_path: &Path, request: &Value) -> Option<Value> {
    let encoded = serde_json::to_vec(request).ok()?;
    if encoded.len() > MAX_FRAME_BYTES {
        return None;
    }
    let mut stream = UnixStream::connect(socket_path).ok()?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    authenticate_peer(&stream).ok()?;
    stream.write_all(&encoded).ok()?;
    stream.write_all(b"\n").ok()?;
    stream.flush().ok()?;
    let line = read_ndjson_frame(&mut stream).ok()?;
    let reply: Value = serde_json::from_slice(&line).ok()?;
    reply.is_object().then_some(reply)
}

#[cfg(not(unix))]
fn send_callback(_socket_path: &Path, _request: &Value) -> Option<Value> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::thread;

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new(tag: &str) -> Self {
            let unique = uuid::Uuid::new_v4().simple().to_string();
            let path = PathBuf::from(format!("/tmp/lph-{tag}-{}", &unique[..8]));
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read_token(path: &Path) -> String {
        let token = fs::read_to_string(path).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "prism hook token file must be owner-only");
        token
    }

    fn run_identifier() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    fn send_request(socket_path: &Path, request: &Value) -> Value {
        let mut stream = UnixStream::connect(socket_path).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut encoded = serde_json::to_vec(request).unwrap();
        encoded.push(b'\n');
        stream.write_all(&encoded).unwrap();
        stream.flush().unwrap();
        let reply = read_ndjson_frame(&mut stream).unwrap();
        serde_json::from_slice(&reply).unwrap()
    }

    #[test]
    fn shim_requires_private_authority_in_one_runtime_directory() {
        let root = TestRoot::new("auth");
        let server = PrismHookServer::bind(root.path()).unwrap();
        let (socket, token) = hook_authority(root.path()).unwrap();
        assert_eq!(socket, server.socket_path());
        assert!(token_matches(&read_token(server.token_path()), &token));
        assert!(hook_authority(TestRoot::new("empty").path()).is_none());
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(hook_authority(root.path()).is_none());
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(server.token_path(), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(hook_authority(root.path()).is_none());
        fs::set_permissions(server.token_path(), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(server.token_path(), "invalid").unwrap();
        assert!(hook_authority(root.path()).is_none());
    }

    #[test]
    fn valid_token_observe_returns_noop() {
        let root = TestRoot::new("obs");
        let server = PrismHookServer::bind(root.path()).unwrap();
        let token = read_token(server.token_path());
        let socket_mode = fs::metadata(server.socket_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(socket_mode, 0o600, "prism hook socket must be owner-only");
        let reply = send_request(
            server.socket_path(),
            &json!({
                "token": token,
                "runId": run_identifier(),
                "event": "observe",
                "payload": {},
            }),
        );
        assert_eq!(reply, json!({ "ok": true, "decision": "noop" }));
    }

    #[test]
    fn valid_token_unregistered_stop_veto_fails_closed_deny() {
        let root = TestRoot::new("veto");
        let server = PrismHookServer::bind(root.path()).unwrap();
        let token = read_token(server.token_path());
        let run_id = run_identifier();
        let stop_reply = send_request(
            server.socket_path(),
            &json!({
                "token": token,
                "runId": run_id,
                "event": "stop-veto",
                "payload": {},
            }),
        );
        assert_eq!(stop_reply, json!({ "ok": true, "decision": "deny" }));
        let approval_reply = send_request(
            server.socket_path(),
            &json!({
                "token": token,
                "runId": run_id,
                "event": "tool-approval",
                "payload": {},
            }),
        );
        assert_eq!(approval_reply, json!({ "ok": true, "decision": "deny" }));
    }

    #[test]
    fn registered_run_handler_round_trip() {
        let root = TestRoot::new("reg");
        let server = PrismHookServer::bind(root.path()).unwrap();
        let token = read_token(server.token_path());
        let run_id = run_identifier();
        assert!(register_run_handler(
            run_id.clone(),
            Arc::new(|event, payload| {
                assert_eq!(event, HookEvent::ToolApproval);
                if payload.get("approve").and_then(Value::as_bool) == Some(true) {
                    HookDecision::AllowOnce
                } else {
                    HookDecision::Deny
                }
            }),
        ));
        let allowed = send_request(
            server.socket_path(),
            &json!({
                "token": token,
                "runId": run_id,
                "event": "tool-approval",
                "payload": { "approve": true },
            }),
        );
        assert_eq!(allowed, json!({ "ok": true, "decision": "allow-once" }));
        let denied = send_request(
            server.socket_path(),
            &json!({
                "token": token,
                "runId": run_id,
                "event": "tool-approval",
                "payload": { "approve": false },
            }),
        );
        assert_eq!(denied, json!({ "ok": true, "decision": "deny" }));
        assert!(unregister_run_handler(&run_id));
        let after_unregister = send_request(
            server.socket_path(),
            &json!({
                "token": token,
                "runId": run_id,
                "event": "tool-approval",
                "payload": { "approve": true },
            }),
        );
        assert_eq!(after_unregister, json!({ "ok": true, "decision": "deny" }));
    }

    #[test]
    fn wrong_token_returns_prism_scope_denied() {
        let root = TestRoot::new("tok");
        let server = PrismHookServer::bind(root.path()).unwrap();
        let token = read_token(server.token_path());
        let wrong = if token.starts_with('0') {
            "1".repeat(64)
        } else {
            "0".repeat(64)
        };
        let reply = send_request(
            server.socket_path(),
            &json!({
                "token": wrong,
                "runId": run_identifier(),
                "event": "observe",
                "payload": {},
            }),
        );
        assert_eq!(reply, json!({ "ok": false, "error": "prism_scope_denied" }));
        let missing = send_request(
            server.socket_path(),
            &json!({
                "runId": run_identifier(),
                "event": "observe",
                "payload": {},
            }),
        );
        assert_eq!(
            missing,
            json!({ "ok": false, "error": "prism_scope_denied" })
        );
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let root = TestRoot::new("big");
        let server = PrismHookServer::bind(root.path()).unwrap();
        let token = read_token(server.token_path());
        let request = json!({
            "token": token,
            "runId": run_identifier(),
            "event": "observe",
            "payload": { "blob": "x".repeat(MAX_FRAME_BYTES) },
        });
        let mut frame = serde_json::to_vec(&request).unwrap();
        assert!(frame.len() > MAX_FRAME_BYTES);
        frame.push(b'\n');
        let mut stream = UnixStream::connect(server.socket_path()).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let writer_thread = thread::spawn(move || {
            let _ = writer.write_all(&frame);
            let _ = writer.flush();
            let _ = writer.shutdown(std::net::Shutdown::Write);
        });
        let reply = read_ndjson_frame(&mut stream).unwrap();
        drop(stream);
        writer_thread.join().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reply).unwrap(),
            json!({ "ok": false, "error": "prism_scope_denied" })
        );
    }

    #[test]
    fn cleanup_removes_socket_and_token_files() {
        let root = TestRoot::new("cln");
        let socket_path;
        let token_path;
        {
            let server = PrismHookServer::bind(root.path()).unwrap();
            socket_path = server.socket_path().to_path_buf();
            token_path = server.token_path().to_path_buf();
            assert!(socket_path.exists());
            assert!(token_path.exists());
        }
        assert!(!socket_path.exists(), "cleanup must remove the hook socket");
        assert!(!token_path.exists(), "cleanup must remove the token file");
    }
}
