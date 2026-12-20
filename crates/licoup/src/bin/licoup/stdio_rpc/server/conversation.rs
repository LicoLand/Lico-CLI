use super::super::*;
use anyhow::anyhow;
use licoup::domain::assistant_continuity::execution::CONTINUITY_KIND_USER_POSTED;
use licoup::domain::client_conversation::{
    ConversationRuntimeScope, ConversationStore, DispatchState, SubagentDispatchClaim,
    SubagentDispatchClaimState,
};
use licoup::ffi::generated::client_error::ClientError;
use licoup::platform::runtime_adapters::RuntimeAdapterError;
use licoup_conversation::continuity::{
    TRUSTED_RESPONSE_MODE_ASSISTANT_TURN, apply_admitted_validation_failure_facts,
    project_admitted_known_text_fields, public_admitted_output,
    redact_live_runtime_event_with_assembly,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) const MAX_CONCURRENT_SENDS: usize = 16;
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_TRACKED_TURNS: usize = 64;
const DEFAULT_TURN_CACHE_BYTES: usize = 16 * 1024 * 1024;
const REPLAY_PAGE_SIZE: usize = 256;

#[path = "conversation/execution.rs"]
mod execution;
pub(super) use execution::spawn_execution;

#[derive(Clone)]
pub(crate) struct PersistentConversationRuntime {
    inner: Arc<PersistentConversationRuntimeInner>,
}

struct PersistentConversationRuntimeInner {
    turns: Mutex<HashMap<String, Arc<PersistentTurn>>>,
    member_admissions: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    prism_root: std::sync::OnceLock<PathBuf>,
    execution_observers: Mutex<HashMap<(String, String), Arc<execution::ExecutionObservation>>>,
    turns_changed: Condvar,
    clients: AtomicUsize,
    store: ConversationStore,
    cache_budget: usize,
    /// Fired-once guard for subagent caller callbacks, keyed by claim id. One
    /// completion signal per claim is the contract: terminal settlement and
    /// the timeout watchdog race here and the loser stays silent. Deadlines
    /// are durable on the claim; host boot re-arms the in-memory watcher.
    subagent_callback_fired: Mutex<BTreeSet<String>>,
    /// Watchdog deadlines (claim/dispatch id → fire-at) for claimed subagent
    /// dispatches after the writable timeout policy resolves. One watcher
    /// thread wakes at the earliest registered deadline.
    subagent_watchdog: Mutex<BTreeMap<String, Instant>>,
    subagent_watchdog_changed: Condvar,
    subagent_watchdog_spawned: AtomicBool,
    #[allow(clippy::type_complexity)]
    settlement_hook: Mutex<Option<Arc<dyn Fn(&str, &Value) -> Result<(), String> + Send + Sync>>>,
    #[allow(clippy::type_complexity)]
    live_turn_observer: Mutex<Option<Arc<dyn Fn(&str, &str, &str, &str) + Send + Sync>>>,
    host_stop_requested: AtomicBool,
}

pub(super) struct PersistentTurn {
    scope: ConversationRuntimeScope,
    agent_id: String,
    session_id: Mutex<String>,
    turn_id: Mutex<String>,
    state: Mutex<PersistentTurnState>,
    cancel_requested: AtomicBool,
    changed: Condvar,
    store: ConversationStore,
    cache_budget: usize,
    /// Back-reference used to dispatch the subagent caller callback after a
    /// terminal settlement. Weak so a finished turn never keeps the runtime
    /// alive.
    runtime: Weak<PersistentConversationRuntimeInner>,
    continuity_kind: Option<String>,
    admitted_assistant_turn: bool,
}

#[derive(Default)]
struct PersistentTurnState {
    cache: VecDeque<CachedFrame>,
    cache_bytes: usize,
    high_water: u64,
    execution_generation: u64,
    raw_capture_failed: bool,
    native_provenance_keys: BTreeSet<(String, String, String)>,
    terminal: Option<PersistentTerminal>,
    continuation_dir: Option<PathBuf>,
    prism_wake: bool,
    live_raw_text: String,
}

impl PersistentTurnState {
    fn take_live_assembly(&mut self, event: &Value) -> String {
        let kind = event.get("event").and_then(Value::as_str).unwrap_or("");
        let text = event
            .pointer("/payload/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent.message.chunk" => {
                self.live_raw_text.push_str(text);
                self.live_raw_text.clone()
            }
            "agent.message.completed" => {
                if text.is_empty() {
                    self.live_raw_text.clone()
                } else {
                    text.to_owned()
                }
            }
            _ => self.live_raw_text.clone(),
        }
    }
}

fn redact_store_live_event(event: Value, assembled: &mut String) -> Value {
    let kind = event.get("event").and_then(Value::as_str).unwrap_or("");
    let text = event
        .pointer("/payload/text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let assembly = match kind {
        "agent.message.chunk" => {
            assembled.push_str(text);
            assembled.clone()
        }
        "agent.message.completed" if !text.is_empty() => text.to_owned(),
        _ => assembled.clone(),
    };
    if kind == "agent.message.chunk" || kind == "agent.message.completed" {
        redact_live_runtime_event_with_assembly(&event, &assembly)
    } else {
        event
    }
}

#[derive(Clone)]
struct CachedFrame {
    cursor: u64,
    encoded_bytes: usize,
    event: Value,
}

#[derive(Clone)]
struct PersistentTerminal {
    ok: bool,
    payload: Value,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PersistentTurnAdmission {
    Public,
    Host,
}

impl PersistentTurnAdmission {
    fn continuity_kind(self, params: &Value) -> Option<String> {
        match self {
            Self::Public => None,
            Self::Host => params
                .get("continuityKind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        }
    }

    fn admits_assistant_turn(self, params: &Value) -> bool {
        self.continuity_kind(params).as_deref() == Some(CONTINUITY_KIND_USER_POSTED)
    }
}

impl PersistentConversationRuntime {
    pub(crate) fn new(store: ConversationStore) -> Self {
        Self::with_cache_budget(store, DEFAULT_TURN_CACHE_BYTES)
    }

    fn with_cache_budget(store: ConversationStore, cache_budget: usize) -> Self {
        let runtime = Self {
            inner: Arc::new(PersistentConversationRuntimeInner {
                turns: Mutex::new(HashMap::new()),
                member_admissions: Mutex::new(HashMap::new()),
                prism_root: std::sync::OnceLock::new(),
                execution_observers: Mutex::new(HashMap::new()),
                turns_changed: Condvar::new(),
                clients: AtomicUsize::new(0),
                store,
                cache_budget,
                subagent_callback_fired: Mutex::new(BTreeSet::new()),
                subagent_watchdog: Mutex::new(BTreeMap::new()),
                subagent_watchdog_changed: Condvar::new(),
                subagent_watchdog_spawned: AtomicBool::new(false),
                settlement_hook: Mutex::new(None),
                live_turn_observer: Mutex::new(None),
                host_stop_requested: AtomicBool::new(false),
            }),
        };
        runtime.rearm_persisted_watchdogs();
        runtime
    }

    pub(crate) fn client_connected(&self) {
        let _turns = self
            .inner
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.inner.clients.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn client_disconnected(&self) {
        let _turns = self
            .inner
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.inner.clients.fetch_sub(1, Ordering::AcqRel);
        self.inner.turns_changed.notify_all();
    }

    pub(crate) fn set_settlement_hook(
        &self,
        hook: impl Fn(&str, &Value) -> Result<(), String> + Send + Sync + 'static,
    ) {
        *self
            .inner
            .settlement_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(hook));
    }

    pub(crate) fn set_live_turn_observer(
        &self,
        observer: impl Fn(&str, &str, &str, &str) + Send + Sync + 'static,
    ) {
        *self
            .inner
            .live_turn_observer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(observer));
    }

    pub(crate) fn inspect_turn(&self, handle: &str) -> Option<(String, String)> {
        let turn = self.turn(handle)?;
        Some((
            turn.session_id.lock().ok()?.clone(),
            turn.turn_id.lock().ok()?.clone(),
        ))
    }

    #[allow(dead_code)]
    pub(crate) fn idle(&self) -> bool {
        self.inner.clients.load(Ordering::Acquire) == 0
            && self.inner.turns.lock().is_ok_and(|turns| {
                turns.values().all(|turn| {
                    turn.state
                        .lock()
                        .is_ok_and(|state| state.terminal.is_some())
                })
            })
    }

    pub(crate) fn request_host_stop(&self) {
        self.inner
            .host_stop_requested
            .store(true, Ordering::Release);
        self.inner.turns_changed.notify_all();
    }

    pub(crate) fn is_host_stop_requested(&self) -> bool {
        self.inner.host_stop_requested.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub(crate) fn has_active_turns(&self) -> bool {
        let turns = self
            .inner
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        turns.values().any(|turn| {
            turn.state
                .lock()
                .map(|state| state.terminal.is_none())
                .unwrap_or(false)
        })
    }

    #[cfg(test)]
    pub(crate) fn drain_admitted_turns(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut turns_guard = self
            .inner
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let active = turns_guard.values().any(|turn| {
                turn.state
                    .lock()
                    .map(|state| state.terminal.is_none())
                    .unwrap_or(false)
            });
            if !active {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline - now;
            let (next_guard, wait_res) = self
                .inner
                .turns_changed
                .wait_timeout(turns_guard, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            turns_guard = next_guard;
            if wait_res.timed_out() {
                let still_active = turns_guard.values().any(|turn| {
                    turn.state
                        .lock()
                        .map(|state| state.terminal.is_none())
                        .unwrap_or(false)
                });
                return !still_active;
            }
        }
    }

    /// Wait until every admitted turn has reached a terminal state. Host
    /// relocation and explicit shutdown use this as a quiescence condition;
    /// elapsed time is never treated as proof that writers have stopped.
    pub(crate) fn wait_for_admitted_turns(&self) {
        let mut turns_guard = self
            .inner
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let active = turns_guard.values().any(|turn| {
                turn.state
                    .lock()
                    .map(|state| state.terminal.is_none())
                    .unwrap_or(false)
            });
            if !active {
                return;
            }
            turns_guard = self
                .inner
                .turns_changed
                .wait(turns_guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Wait until all admitted RPC sessions have left. The count transition
    /// and waiter use the same mutex, so a disconnect notification cannot be
    /// lost between the condition check and Condvar wait.
    pub(crate) fn wait_for_clients_to_disconnect(&self) {
        let mut turns_guard = self
            .inner
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while self.inner.clients.load(Ordering::Acquire) != 0 {
            turns_guard = self
                .inner
                .turns_changed
                .wait(turns_guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// True while a Membership-scoped turn is registered and not terminal.
    /// The designated-Assistant wake uses this to keep a notice timeline-only
    /// when a turn of that membership is already in flight; it never stacks a
    /// second turn for one wake.
    fn live_turn_for_membership(&self, membership_id: &str) -> bool {
        self.inner.turns.lock().is_ok_and(|turns| {
            turns.values().any(|turn| {
                turn.scope.membership_id == membership_id
                    && turn
                        .state
                        .lock()
                        .is_ok_and(|state| state.terminal.is_none())
            })
        })
    }

    fn begin(&self, params: &Value) -> std::result::Result<Arc<PersistentTurn>, ClientError> {
        self.begin_with(params, PersistentTurnAdmission::Public)
    }

    /// Resolve the native context for one Membership-scoped dispatch at the
    /// single runtime boundary. Callback, wake, Graph, and ordinary dispatch
    /// producers may omit the private binding because it is host-owned; the
    /// native adapter still receives the exact session and its working
    /// location when the Membership already has one. An explicit session is
    /// preserved so adapter-owned identity validation remains authoritative.
    fn resolve_dispatch_params(&self, params: &Value) -> Value {
        let Some(object) = params.as_object() else {
            return params.clone();
        };
        let conversation_id = object
            .get("conversationId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let membership_id = object
            .get("membershipId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let binding = match (conversation_id, membership_id) {
            (Some(conversation_id), Some(membership_id)) => self
                .inner
                .store
                .private_runtime_binding(conversation_id, membership_id)
                .ok()
                .flatten(),
            _ => None,
        };
        let mut resolved = params.clone();
        let Some(resolved_object) = resolved.as_object_mut() else {
            return resolved;
        };
        if let Some(binding) = binding.as_ref() {
            let binding_session = binding.runtime_session_id.trim();
            let current_session = resolved_object
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if current_session.is_none() && !binding_session.is_empty() {
                resolved_object.insert(
                    "sessionId".to_owned(),
                    Value::String(binding_session.to_owned()),
                );
            }
            let session_matches_binding = resolved_object
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|session| session == binding_session);
            if session_matches_binding {
                if resolved_object
                    .get("sourcePath")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none()
                    && let Some(path) = binding
                        .runtime_conversation_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                {
                    resolved_object.insert("sourcePath".to_owned(), json!(path));
                }
                if resolved_object
                    .get("workingDirectory")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none()
                    && let Some(cwd) = binding
                        .working_directory
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                {
                    resolved_object.insert("workingDirectory".to_owned(), json!(cwd));
                }
            }
        }
        if let Some(membership_id) = membership_id
            && let Ok(Some(profile)) = self.inner.store.membership_profile(membership_id)
        {
            if resolved_object
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none()
                && let Some(model) = profile
                    .preferred_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            {
                resolved_object.insert("model".to_owned(), json!(model));
            }
            if resolved_object
                .get("reasoningEffort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none()
                && let Some(reasoning) = profile
                    .preferred_reasoning_effort
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                // A claimed DirectTurn has already resolved its source-event
                // selection. Do not fill an intentionally absent effort again.
                && !params["dispatchId"].as_str()
                    .and_then(|id|self.inner.store.direct_turn_record(id).ok().flatten())
                    .is_some_and(|turn|turn.membership_id==membership_id
                        && Some(turn.conversation_id.as_str())==conversation_id
                        && params["causationId"]==turn.source_event_id)
            {
                resolved_object.insert("reasoningEffort".to_owned(), json!(reasoning));
            }
            if resolved_object
                .get("workingDirectory")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none()
                && let Some(environment) = profile
                    .preferred_environment
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            {
                resolved_object.insert("workingDirectory".to_owned(), json!(environment));
            }
            if !resolved_object.contains_key("requiredCapabilities")
                && !profile.required_capabilities.is_empty()
            {
                resolved_object.insert(
                    "requiredCapabilities".to_owned(),
                    json!(profile.required_capabilities),
                );
            }
        }
        resolved
    }
}

fn direct_turn_params(
    context: &licoup::domain::client_conversation::DirectTurnExecutionContext,
    wake: Option<&Value>,
) -> std::result::Result<Value, &'static str> {
    let mut params = json!({
        "agentId": context.agent_id,
        "agent": context.agent_id,
        "streamEvents": true,
        // 0 means "use the writable policy default", not unbounded.
        "timeoutMs": 0,
        "conversationId": context.turn.conversation_id,
        "membershipId": context.turn.membership_id,
        "causationId": context.turn.source_event_id,
        "dispatchId": context.turn.id,
    });
    if let Some(notice) = wake {
        if !context.is_assistant || notice["eventId"] != context.turn.source_event_id {
            return Err("prism_scope_denied");
        }
        params["text"] = Value::String(notice.to_string());
    } else {
        let delivery = licoup::platform::runtime_adapters::compose_generated_instruction_delivery(
            &context.agent_id,
            &context.source_content,
            context.private_instructions(),
        )?;
        params["text"] = json!(delivery.text);
        if let (Some(field), Some(guidance)) = (delivery.field, delivery.guidance) {
            params[field] = json!(guidance);
        }
        if context.is_assistant {
            params["continuityKind"] = json!(CONTINUITY_KIND_USER_POSTED);
        }
        if !context.source_attachments.is_empty() {
            params["attachments"] = licoup::domain::client_conversation::dispatch_attachments_param(
                &context.source_attachments,
            );
        }
    }
    for (key, value) in [
        ("sessionId", context.runtime_session_id.as_deref()),
        ("sourcePath", context.runtime_conversation_path.as_deref()),
        ("workingDirectory", context.working_directory.as_deref()),
        ("model", context.preferred_model.as_deref()),
        (
            "reasoningEffort",
            context.preferred_reasoning_effort.as_deref(),
        ),
        ("sourceId", context.preferred_source_id.as_deref()),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            params[key] = json!(value);
        }
    }
    Ok(params)
}

/// `spawn_send` with a session cancellation entry: the turn handle is bound
/// into the entry as soon as the turn opens, so `rpc.cancel` can reach the
/// exact turn even before it finishes binding.
pub(super) fn spawn_send_cancellable<W>(
    writer: Arc<StdioRpcWriter<W>>,
    request_id: String,
    workflow_id: String,
    params: Value,
    portable_data_dir: Option<PathBuf>,
    runtime: PersistentConversationRuntime,
    cancellation: Arc<super::CancellationEntry>,
) -> std::result::Result<std::thread::JoinHandle<()>, ClientError>
where
    W: Write + Send + 'static,
{
    spawn_send_inner(
        writer,
        request_id,
        workflow_id,
        params,
        portable_data_dir,
        runtime,
        Some(cancellation),
    )
}

fn spawn_send_inner<W>(
    writer: Arc<StdioRpcWriter<W>>,
    request_id: String,
    workflow_id: String,
    params: Value,
    portable_data_dir: Option<PathBuf>,
    runtime: PersistentConversationRuntime,
    cancellation: Option<Arc<super::CancellationEntry>>,
) -> std::result::Result<std::thread::JoinHandle<()>, ClientError>
where
    W: Write + Send + 'static,
{
    let turn = runtime.begin(&params)?;
    turn.state.lock().expect("turn state lock").continuation_dir = portable_data_dir.clone();
    if let Some(entry) = &cancellation {
        *entry
            .turn_handle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(turn.scope.dispatch_id.clone());
    }
    let handle = turn.scope.dispatch_id.clone();
    std::thread::Builder::new()
        .name("conversation-send".to_owned())
        .spawn(move || {
            let _ = execute(
                &writer,
                StdioRpcFrameLane::Stream,
                &request_id,
                &workflow_id,
                "send",
                params,
                portable_data_dir,
                true,
                Some(turn),
            );
        })
        .map_err(|_| {
            runtime.abandon_turn(&handle);
            stdio_rpc_client_error("agent_conversation_dispatch_failed")
        })
}

pub(super) fn spawn_attach<W>(
    writer: Arc<StdioRpcWriter<W>>,
    request_id: String,
    workflow_id: String,
    params: Value,
    runtime: PersistentConversationRuntime,
) -> std::result::Result<std::thread::JoinHandle<()>, ClientError>
where
    W: Write + Send + 'static,
{
    let handle = params
        .get("turnHandle")
        .and_then(Value::as_str)
        .filter(|value| valid_turn_handle(value))
        .ok_or_else(|| stdio_rpc_client_error("invalid_turn_handle"))?;
    let conversation_id = params
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|value| valid_turn_handle(value))
        .ok_or_else(|| stdio_rpc_client_error("invalid_conversation_scope"))?;
    let after_cursor = params
        .get("afterCursor")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let turn = runtime
        .turn(handle)
        .ok_or_else(|| stdio_rpc_client_error("turn_not_found"))?;
    if turn.scope.conversation_id != conversation_id {
        return Err(stdio_rpc_client_error("turn_scope_mismatch"));
    }
    let high_water = turn
        .state
        .lock()
        .map_err(|_| stdio_rpc_client_error("turn_unavailable"))?
        .high_water;
    if after_cursor > high_water {
        return Err(stdio_rpc_client_error("cursor_ahead"));
    }
    std::thread::Builder::new()
        .name("conversation-attach".to_owned())
        .spawn(move || {
            let _ = replay_turn(&writer, &request_id, &workflow_id, &turn, after_cursor);
        })
        .map_err(|_| stdio_rpc_client_error("agent_conversation_dispatch_failed"))
}

fn replay_turn<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    request_id: &str,
    workflow_id: &str,
    turn: &Arc<PersistentTurn>,
    mut cursor: u64,
) -> Result<()> {
    let mut request_sequence = 0_u64;
    loop {
        let (captured_high_water, cached, terminal) = {
            let state = turn.state.lock().expect("turn state lock");
            let cache_floor = state
                .cache
                .front()
                .map(|frame| frame.cursor)
                .unwrap_or(state.high_water.saturating_add(1));
            let cached = (cursor.saturating_add(1) >= cache_floor).then(|| {
                state
                    .cache
                    .iter()
                    .filter(|frame| frame.cursor > cursor)
                    .map(|frame| frame.event.clone())
                    .collect::<Vec<_>>()
            });
            (state.high_water, cached, state.terminal.clone())
        };
        while cursor < captured_high_water {
            let frames = if let Some(cached) = cached.as_ref() {
                cached
                    .iter()
                    .filter(|event| event.get("cursor").and_then(Value::as_u64) > Some(cursor))
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                turn.store
                    .runtime_frames_after(
                        &turn.scope,
                        cursor,
                        captured_high_water,
                        REPLAY_PAGE_SIZE,
                    )?
                    .into_iter()
                    .scan(String::new(), |assembled, event| {
                        Some(if turn.admitted_assistant_turn {
                            redact_store_live_event(event, assembled)
                        } else {
                            event
                        })
                    })
                    .collect()
            };
            if frames.is_empty() {
                return Err(anyhow!("canonical_replay_gap"));
            }
            for event in frames {
                let next_cursor = event
                    .get("cursor")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| anyhow!("canonical_replay_cursor_missing"))?;
                if next_cursor != cursor + 1 || next_cursor > captured_high_water {
                    return Err(anyhow!("canonical_replay_cursor_invalid"));
                }
                request_sequence += 1;
                write_stdio_rpc_event(
                    writer.stream(),
                    request_id,
                    workflow_id,
                    request_sequence,
                    event,
                )?;
                cursor = next_cursor;
            }
        }
        if let Some(terminal) = terminal {
            request_sequence += 1;
            return write_persistent_terminal(
                writer,
                StdioRpcFrameLane::Stream,
                request_id,
                workflow_id,
                request_sequence,
                &terminal,
            )
            .map_err(Into::into);
        }
        let mut state = turn.state.lock().expect("turn state lock");
        while state.high_water == cursor && state.terminal.is_none() {
            state = turn.changed.wait(state).expect("turn state lock");
        }
    }
}

/// A structured native interaction reply (Desktop `resolveInteraction` or an
/// async Prism `pendingApprovals` answer) carries the callback identity
/// instead of a persistent turn handle, because async Prism runs never live
/// in `PersistentConversationRuntime`.
pub(super) fn is_native_interaction_steer(params: &Value) -> bool {
    params.get("adapterCallbackTokenRef").is_some() || params.get("interactionResponse").is_some()
}

#[cfg(test)]
#[path = "conversation/tests.rs"]
mod tests;

#[path = "conversation/turn_dispatch.rs"]
mod turn_dispatch;

#[path = "conversation/event_delivery.rs"]
mod event_delivery;

#[path = "conversation/terminal_projection.rs"]
mod terminal_projection;
pub(super) use terminal_projection::{
    assistant_wake_port, execute, has_capacity, join_until_completion, reap_finished, stop_task,
    strategy_turn_port,
};
#[cfg(test)]
use terminal_projection::{join_until, stored_public_terminal};
use terminal_projection::{
    persist_runtime_failure, public_persistent_terminal, settlement_source_event_id, unix_now_ms,
    valid_turn_handle, write_persistent_terminal,
};
