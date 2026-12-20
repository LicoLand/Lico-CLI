use super::*;

pub(super) fn valid_turn_handle(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn execute<W>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    operation: &str,
    params: Value,
    portable_data_dir: Option<PathBuf>,
    stream_events: bool,
    persistent_turn: Option<Arc<PersistentTurn>>,
) -> Result<()>
where
    W: Write + Send + 'static,
{
    // Structured native UI replies use the already trusted, live-turn-scoped
    // steer RPC. They never become prompt text: the callback token and exact
    // structured response resolve one parked transport generation directly.
    // A malformed, stale or replayed reply is a structured JSON-RPC error on
    // the same connection; it never tears down the frame loop.
    if operation == "steer" && is_native_interaction_steer(&params) {
        fn native_interaction_rejection<W: Write + Send + 'static>(
            writer: &Arc<StdioRpcWriter<W>>,
            lane: StdioRpcFrameLane,
            request_id: &str,
            workflow_id: &str,
            code: &str,
        ) -> Result<()> {
            write_stdio_rpc_terminal_error(
                writer.lane_target(lane),
                request_id,
                workflow_id,
                1,
                &stdio_rpc_client_error(code),
            )?;
            Ok(())
        }
        fn native_identity<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
            params
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        }
        let Some(token) = native_identity(&params, "adapterCallbackTokenRef") else {
            return native_interaction_rejection(
                writer,
                lane,
                request_id,
                workflow_id,
                "native_interaction_token_missing",
            );
        };
        let Some(response) = params.get("interactionResponse").cloned() else {
            return native_interaction_rejection(
                writer,
                lane,
                request_id,
                workflow_id,
                "native_interaction_response_missing",
            );
        };
        let Some(session_id) = native_identity(&params, "sessionId") else {
            return native_interaction_rejection(
                writer,
                lane,
                request_id,
                workflow_id,
                "native_interaction_session_id_missing",
            );
        };
        let Some(turn_id) = native_identity(&params, "turnId") else {
            return native_interaction_rejection(
                writer,
                lane,
                request_id,
                workflow_id,
                "native_interaction_turn_id_missing",
            );
        };
        let resolved = match licoup::platform::resolve_scoped_native_agent_interaction(
            token,
            Some(session_id),
            Some(turn_id),
            response,
        ) {
            Ok(resolved) => resolved,
            Err(code) => {
                return native_interaction_rejection(writer, lane, request_id, workflow_id, code);
            }
        };
        write_stdio_rpc_terminal_success(
            writer.lane_target(lane),
            request_id,
            workflow_id,
            1,
            resolved,
        )?;
        return Ok(());
    }
    let direct_text = (operation == "send"
        && persistent_turn.is_some()
        && params["conversationId"]
            .as_str()
            .is_none_or(|id| id.trim().is_empty()))
    .then(|| {
        ["text", "message", "prompt"]
            .iter()
            .find_map(|key| params[*key].as_str())
    })
    .flatten()
    .filter(|text| !text.trim().is_empty());
    let submitted = direct_text.is_some();
    let (initial_sequence, observer_is_connected) = if let Some(turn) = persistent_turn.as_ref() {
        let mut sequence_cursor = 0u64;
        let mut connected = true;
        let user = direct_text.map(|text| {
            json!({
                "event": licoup_conversation::projection::USER_MESSAGE_EVENT_KIND,
                "sessionId": params["sessionId"].as_str().unwrap_or_default(),
                "turnId": "",
                "payload": {"text": text, "lifecyclePrefix": ["submitted"]}
            })
        });
        let accepted = json!({
            "event": "agent.turn.accepted", "sessionId": "", "turnId": "",
            "payload": {"status":"accepted","lifecyclePrefix":["submitted","accepted"]}
        });
        for frame in user.into_iter().chain([accepted]) {
            sequence_cursor += 1;
            let recorded = match PersistentConversationRuntime::record_event(turn, frame) {
                Ok(recorded) => recorded,
                Err(_) => {
                    let error = stdio_rpc_client_error("conversation_persistence_failed");
                    let terminal = PersistentTerminal {
                        ok: false,
                        payload: serde_json::to_value(&error)
                            .unwrap_or_else(|_| json!({"code": "conversation_persistence_failed"})),
                    };
                    if PersistentConversationRuntime::finish(turn, terminal.clone()).is_err() {
                        PersistentConversationRuntime::force_terminal(turn, terminal);
                    }
                    write_stdio_rpc_terminal_error(
                        writer.lane_target(lane),
                        request_id,
                        workflow_id,
                        sequence_cursor,
                        &error,
                    )?;
                    return Ok(());
                }
            };
            if connected {
                connected = write_stdio_rpc_event(
                    writer.lane_target(lane),
                    request_id,
                    workflow_id,
                    sequence_cursor,
                    recorded,
                )
                .is_ok();
            }
        }
        (sequence_cursor, connected)
    } else {
        (0, true)
    };
    let sequence = Arc::new(AtomicU64::new(initial_sequence));
    let observer_connected = Arc::new(AtomicBool::new(observer_is_connected));
    let persistence_failed = Arc::new(AtomicBool::new(false));
    let stream_guard = stream_events.then(|| {
        let writer = Arc::clone(writer);
        let request_id = request_id.to_owned();
        let workflow_id = workflow_id.to_owned();
        let sequence = Arc::clone(&sequence);
        let observer_connected = Arc::clone(&observer_connected);
        let persistence_failed = Arc::clone(&persistence_failed);
        let persistent_turn = persistent_turn.clone();
        licoup::platform::install_stream_sink(Box::new(move |event| {
            // The lane projects the same submitted text again at settlement.
            if submitted
                && event["event"] == licoup_conversation::projection::USER_MESSAGE_EVENT_KIND
            {
                return;
            }
            let event = if let Some(turn) = persistent_turn.as_ref() {
                match PersistentConversationRuntime::record_event(turn, event) {
                    Ok(event) => event,
                    Err(_) => {
                        // A SQLite write failure is a typed persistence-failure
                        // signal, never a panic: drop the frame and let the
                        // turn settle with a `conversation_persistence_failed`
                        // delta.
                        persistence_failed.store(true, Ordering::Release);
                        return;
                    }
                }
            } else {
                event
            };
            let next = sequence.load(Ordering::Acquire) + 1;
            if observer_connected.load(Ordering::Acquire)
                && write_stdio_rpc_event(writer.stream(), &request_id, &workflow_id, next, event)
                    .is_ok()
            {
                sequence.store(next, Ordering::Release);
            } else {
                observer_connected.store(false, Ordering::Release);
            }
        }));
        licoup::platform::StreamSinkGuard
    });
    let execution = catch_unwind(AssertUnwindSafe(|| {
        let _guard = PortableDataDirOverrideGuard::set(portable_data_dir);
        licoup::dispatch_agent_operation(operation, &params)
            .map(licoup::ffi::commands::CliExecution::Json)
    }));
    drop(stream_guard);
    let terminal_sequence = sequence.fetch_add(1, Ordering::AcqRel) + 1;
    match execution {
        Ok(Ok(licoup::ffi::commands::CliExecution::Json(value))) => {
            if let Some(turn) = persistent_turn.as_ref()
                && PersistentConversationRuntime::finish(
                    turn,
                    PersistentTerminal {
                        ok: true,
                        payload: value.clone(),
                    },
                )
                .is_err()
            {
                return finish_error(
                    writer,
                    lane,
                    request_id,
                    workflow_id,
                    terminal_sequence,
                    persistent_turn.as_ref(),
                    stdio_rpc_client_error("conversation_persistence_failed"),
                )
                .map_err(Into::into);
            }
            if let Some(public) = persistent_turn.as_ref().and_then(stored_public_terminal) {
                write_persistent_terminal(
                    writer,
                    lane,
                    request_id,
                    workflow_id,
                    terminal_sequence,
                    &public,
                )
            } else {
                write_stdio_rpc_terminal_success(
                    writer.lane_target(lane),
                    request_id,
                    workflow_id,
                    terminal_sequence,
                    value,
                )
            }
        }
        Ok(Err(error)) => finish_error(
            writer,
            lane,
            request_id,
            workflow_id,
            terminal_sequence,
            persistent_turn.as_ref(),
            licoup::platform::runtime_adapters::client_error::client_error(&error),
        ),
        Err(_) => finish_error(
            writer,
            lane,
            request_id,
            workflow_id,
            terminal_sequence,
            persistent_turn.as_ref(),
            stdio_rpc_client_error(if persistence_failed.load(Ordering::Acquire) {
                "conversation_persistence_failed"
            } else {
                "command_panicked"
            }),
        ),
        Ok(Ok(_)) => finish_error(
            writer,
            lane,
            request_id,
            workflow_id,
            terminal_sequence,
            persistent_turn.as_ref(),
            stdio_rpc_client_error("command_failed"),
        ),
    }?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finish_error<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    sequence: u64,
    turn: Option<&Arc<PersistentTurn>>,
    error: ClientError,
) -> io::Result<()> {
    if let Some(turn) = turn {
        let terminal = PersistentTerminal {
            ok: false,
            payload: serde_json::to_value(&error)
                .unwrap_or_else(|_| json!({"code": "command_failed"})),
        };
        if PersistentConversationRuntime::finish(turn, terminal.clone()).is_err() {
            PersistentConversationRuntime::force_terminal(turn, terminal);
        }
    }
    write_stdio_rpc_terminal_error(
        writer.lane_target(lane),
        request_id,
        workflow_id,
        sequence,
        &error,
    )
}

pub(super) fn stored_public_terminal(turn: &Arc<PersistentTurn>) -> Option<PersistentTerminal> {
    turn.state.lock().ok()?.terminal.clone()
}

pub(super) fn settlement_source_event_id(turn: &PersistentTurn) -> String {
    turn.store
        .event(&turn.scope.conversation_id, &turn.scope.event_id)
        .ok()
        .flatten()
        .and_then(|event| event.causation_id)
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| turn.scope.event_id.clone())
}

pub(super) fn public_persistent_terminal(
    original: &PersistentTerminal,
    recorded_state: DispatchState,
    persisted_state: DispatchState,
    admitted_assistant_turn: bool,
) -> PersistentTerminal {
    if !admitted_assistant_turn {
        return original.clone();
    }
    let mut payload = original.payload.clone();
    match persisted_state {
        DispatchState::Failed => {
            if recorded_state == DispatchState::Completed {
                apply_admitted_validation_failure_facts(&mut payload);
            } else {
                payload["ok"] = json!(false);
            }
            project_admitted_known_text_fields(&mut payload, "");
            PersistentTerminal { ok: false, payload }
        }
        DispatchState::Completed => {
            let reply = payload
                .get("output")
                .and_then(Value::as_str)
                .and_then(public_admitted_output)
                .unwrap_or_default();
            project_admitted_known_text_fields(&mut payload, &reply);
            payload["ok"] = json!(true);
            PersistentTerminal { ok: true, payload }
        }
        DispatchState::Cancelled => {
            project_admitted_known_text_fields(&mut payload, "");
            PersistentTerminal {
                ok: original.ok,
                payload,
            }
        }
        _ => original.clone(),
    }
}

pub(super) fn persist_runtime_failure(turn: &Arc<PersistentTurn>, error: &ClientError) {
    let terminal = PersistentTerminal {
        ok: false,
        payload: serde_json::to_value(error)
            .unwrap_or_else(|_| json!({"code": "conversation_dispatch_failed"})),
    };
    if PersistentConversationRuntime::finish(turn, terminal.clone()).is_err() {
        PersistentConversationRuntime::force_terminal(turn, terminal);
    }
}

pub(super) fn write_persistent_terminal<W: Write>(
    writer: &Arc<StdioRpcWriter<W>>,
    lane: StdioRpcFrameLane,
    request_id: &str,
    workflow_id: &str,
    sequence: u64,
    terminal: &PersistentTerminal,
) -> io::Result<()> {
    if terminal.ok {
        write_stdio_rpc_terminal_success(
            writer.lane_target(lane),
            request_id,
            workflow_id,
            sequence,
            terminal.payload.clone(),
        )
    } else {
        let error: licoup::ffi::generated::client_error::ClientError =
            serde_json::from_value(terminal.payload.clone()).unwrap_or_else(|_| {
                let code = terminal
                    .payload
                    .get("code")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        terminal
                            .payload
                            .pointer("/error/code")
                            .and_then(Value::as_str)
                    })
                    .filter(|code| !code.is_empty())
                    .unwrap_or("conversation_dispatch_failed");
                stdio_rpc_client_error(code)
            });
        let mut data = serde_json::to_value(&error).unwrap_or_else(|_| json!({}));
        if let (Some(map), Some(payload)) = (data.as_object_mut(), terminal.payload.as_object()) {
            for (key, value) in payload {
                map.insert(key.clone(), value.clone());
            }
        }
        if request_id.is_empty() {
            return Ok(());
        }
        write_rpc_error(
            writer.lane_target(lane),
            &typed_id_value(request_id, workflow_id),
            APPLICATION_ERROR,
            "application error",
            Some(data),
        )
    }
}

/// Stop one admitted task through its actual owner.
///
/// The durable workflow run is reached through the same strategy service
/// composition the RPC strategy arm uses, so the run drive signals its exact
/// live turn. The persistent conversation turn and the supervised lane session
/// keep their existing owners; this composition adds no second control path.
/// A process that hosts neither owner reports the owner as unavailable instead
/// of fabricating a cancellation.
pub(in super::super) fn stop_task(
    params: &Value,
    runtime: Option<&PersistentConversationRuntime>,
    portable_data_dir: Option<PathBuf>,
) -> Value {
    use licoup::domain::workflow_runtime::TurnCancelDisposition;
    use licoup::platform::stop_control::{OwnerStopDisposition, StopTarget, WorkStopPorts};
    let turn_runtime = runtime.cloned();
    let turn_port = move |target: &StopTarget| -> OwnerStopDisposition {
        let Some(runtime) = turn_runtime.as_ref() else {
            return OwnerStopDisposition::Unavailable;
        };
        let Some(handle) = target.turn_handle.as_deref() else {
            return OwnerStopDisposition::NotActive;
        };
        match runtime.cancel_opened_turn(handle) {
            TurnCancelDisposition::Accepted => OwnerStopDisposition::Acknowledged,
            TurnCancelDisposition::NoActiveTurn => OwnerStopDisposition::NotActive,
            TurnCancelDisposition::Unavailable => OwnerStopDisposition::Unavailable,
        }
    };
    let run_runtime = runtime.cloned();
    let run_port = move |target: &StopTarget| -> OwnerStopDisposition {
        let Some(run_id) = target.run_id.as_deref() else {
            return OwnerStopDisposition::NotActive;
        };
        // Without the persistent host runtime the drive that owns the live
        // turn does not exist in this process; no cancellation can reach it.
        let Some(runtime) = run_runtime.as_ref() else {
            return OwnerStopDisposition::Unavailable;
        };
        let Ok(root) = licoup_foundation::platform::paths::portable_data_dir() else {
            return OwnerStopDisposition::Unavailable;
        };
        let Ok(service) = licoup::domain::workflow_runtime::StrategyService::open(&root) else {
            return OwnerStopDisposition::Unavailable;
        };
        let service = service
            .with_actor_turn_port(strategy_turn_port(
                runtime.clone(),
                portable_data_dir.clone(),
            ))
            .with_assistant_wake_port(assistant_wake_port(
                runtime.clone(),
                portable_data_dir.clone(),
            ));
        // An Assistant-owned run cancels through its own action; the durable
        // admission of that action also requires its route receipt.
        let assistant_owned = service
            .store()
            .run(run_id)
            .map(|snapshot| {
                snapshot.assistant_membership_id.is_some() && snapshot.route_receipt.is_some()
            })
            .unwrap_or(false);
        let action = if assistant_owned {
            "strategy.assistant.workflow.cancel"
        } else {
            "strategy.run.cancel"
        };
        let request = json!({
            "action": action,
            "runId": run_id,
            "correlationId": target.correlation_id,
        });
        match service.execute(request) {
            Ok(response) if response.get("ok").and_then(Value::as_bool) == Some(true) => {
                let settled = service
                    .store()
                    .run(run_id)
                    .map(|snapshot| {
                        !snapshot.commands.values().any(|command| {
                            matches!(
                                command.status,
                                licoup_workflow::CommandStatus::InDoubt
                                    | licoup_workflow::CommandStatus::CancelRequested
                            )
                        })
                    })
                    .unwrap_or(false);
                if settled {
                    OwnerStopDisposition::Acknowledged
                } else {
                    OwnerStopDisposition::Requested
                }
            }
            _ => OwnerStopDisposition::Unavailable,
        }
    };
    let ports = WorkStopPorts {
        turn: runtime
            .is_some()
            .then_some(&turn_port as &(dyn Fn(&StopTarget) -> OwnerStopDisposition + Sync)),
        run: Some(&run_port as &(dyn Fn(&StopTarget) -> OwnerStopDisposition + Sync)),
    };
    licoup::platform::stop_control::stop_work(params, &ports)
}

pub(in super::super) fn has_capacity(workers: &[std::thread::JoinHandle<()>]) -> bool {
    workers.len() < MAX_CONCURRENT_SENDS
}

/// The strategy drive's Conversation-dispatch port, composed once where the
/// persistent host runtime already exists. Strategy commands cross the host
/// admission boundary before they run; open registers a turn, run executes an
/// opened turn, and abandon settles one that will never run. An absent runtime
/// keeps the strategy service fail closed.
pub(in super::super) fn strategy_turn_port(
    runtime: PersistentConversationRuntime,
    portable_data_dir: Option<PathBuf>,
) -> licoup::domain::workflow_runtime::ActorTurnPort {
    let open_runtime = runtime.clone();
    let run_runtime = runtime.clone();
    let cancel_runtime = runtime.clone();
    let run_dir = portable_data_dir;
    licoup::domain::workflow_runtime::ActorTurnPort {
        open: Arc::new(move |params| {
            open_runtime.open_admitted_turn(params).map_err(|error| {
                licoup::domain::workflow_runtime::ActorTurnError::dispatch_failed(error.to_string())
            })
        }),
        run: Arc::new(move |handle, params| {
            run_runtime
                .run_open_turn(handle, params, run_dir.clone())
                .map_err(|error| {
                    licoup::domain::workflow_runtime::ActorTurnError::dispatch_failed(
                        error.to_string(),
                    )
                })
        }),
        cancel: Arc::new(move |handle| cancel_runtime.cancel_opened_turn(handle)),
        abandon: Arc::new(move |handle| runtime.abandon_turn(handle)),
    }
}

/// The designated-Assistant notice port: a notice already durable on the
/// Conversation timeline wakes exactly one new Assistant turn, and only when
/// no turn of that membership is in flight. Composition shares the persistent
/// host runtime; without it the strategy service keeps notices timeline-only.
pub(in super::super) fn assistant_wake_port(
    runtime: PersistentConversationRuntime,
    portable_data_dir: Option<PathBuf>,
) -> licoup::domain::workflow_runtime::AssistantWakePort {
    licoup::domain::workflow_runtime::AssistantWakePort {
        wake: Arc::new(move |conversation_id, membership_id, notice| {
            if runtime.live_turn_for_membership(membership_id) {
                return Ok(());
            }
            let agent_id = {
                let conversation = runtime
                    .inner
                    .store
                    .get(conversation_id)
                    .map_err(|_| "assistant_wake_conversation_unavailable".to_owned())?;
                conversation
                    .memberships
                    .iter()
                    .find(|membership| membership.id == membership_id)
                    .and_then(|membership| membership.principal.agent_id.clone())
                    .ok_or_else(|| "assistant_wake_agent_unavailable".to_owned())?
            };
            let params = json!({
                "agent": agent_id,
                "agentId": agent_id,
                "text": assistant_notice_text(notice),
                "streamEvents": true,
                "conversationId": conversation_id,
                "membershipId": membership_id,
                "causationId": notice.get("runId").cloned().unwrap_or(Value::Null),
            });
            let wake_runtime = runtime.clone();
            let wake_dir = portable_data_dir.clone();
            std::thread::Builder::new()
                .name("assistant-wake".to_owned())
                .spawn(move || {
                    let _ = wake_runtime.start_admitted_background(&params, wake_dir);
                })
                .map_err(|error| error.to_string())?;
            Ok(())
        }),
    }
}

/// The turn input for a notice carries the identifier event only: its kind,
/// run/state/visit identifiers, and edge mode. Worker transcripts, prompts,
/// paths and tool results never enter the Assistant turn.
pub(super) fn assistant_notice_text(notice: &Value) -> String {
    let payload = serde_json::to_string(notice).unwrap_or_else(|_| "{}".to_owned());
    format!(
        "Adaptive Flywheel notice for the designated Assistant — identifier-only; read this Conversation for details: {payload}"
    )
}

pub(in super::super) fn join_until_completion(workers: &mut Vec<std::thread::JoinHandle<()>>) {
    while !workers.is_empty() {
        reap_finished(workers);
        if !workers.is_empty() {
            std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
        }
    }
}

pub(super) fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
pub(super) fn join_until(
    workers: &mut Vec<std::thread::JoinHandle<()>>,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        reap_finished(workers);
        if workers.is_empty() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(in super::super) fn reap_finished(workers: &mut Vec<std::thread::JoinHandle<()>>) {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].is_finished() {
            let worker = workers.swap_remove(index);
            let _ = worker.join();
        } else {
            index += 1;
        }
    }
}
