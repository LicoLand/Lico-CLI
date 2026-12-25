use super::*;

#[test]
fn subagent_callback_and_wake_reuse_caller_membership_session() {
    let store = ConversationStore::open_in_memory().unwrap();
    let fixture = subagent_fixture(&store);
    store
        .runtime_binding_with_private_location(
            RuntimeBinding {
                id: "binding:callback-caller".to_owned(),
                conversation_id: fixture.conversation_id.clone(),
                membership_id: fixture.caller_membership.clone(),
                lane: "conversation".to_owned(),
                availability: "available".to_owned(),
                safe_reason: None,
            },
            Some("caller-native-session"),
            Some("caller-conversation.md"),
            Some("/workspace/caller"),
        )
        .unwrap();
    let runtime =
        PersistentConversationRuntime::with_cache_budget(store.clone(), DEFAULT_TURN_CACHE_BYTES);
    let target_turn = runtime
        .begin(&json!({
            "agent": "target-agent",
            "text": "delegated prompt",
            "conversationId": fixture.conversation_id.as_str(),
            "membershipId": fixture.target_membership.as_str(),
            "causationId": "subagent-mcp",
            "dispatchId": fixture.claim_id.as_str(),
        }))
        .unwrap();
    PersistentConversationRuntime::finish(
        &target_turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true, "output": "delegated final answer"}),
        },
    )
    .unwrap();

    let callback_dispatch = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(dispatch) = store
                .latest_send_dispatch(&fixture.conversation_id, &fixture.caller_membership)
                .unwrap()
            {
                break dispatch;
            }
            assert!(
                Instant::now() < deadline,
                "callback dispatch must be accepted by the persistent runtime"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    assert_eq!(callback_dispatch.session_mode, DispatchSessionMode::Resume);
    assert_eq!(
        runtime
            .inspect_turn(&callback_dispatch.id)
            .expect("callback PersistentTurn")
            .0,
        "caller-native-session"
    );

    let callback_dispatch = {
        let callback_id = callback_dispatch.id.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let dispatch = store
                .dispatch_record(&callback_id)
                .unwrap()
                .expect("callback dispatch record");
            if matches!(
                dispatch.state,
                DispatchState::Completed | DispatchState::Failed | DispatchState::Cancelled
            ) {
                break dispatch;
            }
            assert!(Instant::now() < deadline, "callback dispatch must settle");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let port = assistant_wake_port(runtime.clone(), None);
    (port.wake)(
        &fixture.conversation_id,
        &fixture.caller_membership,
        &json!({
            "kind": "strategy-flow-settled",
            "runId": "run-callback-wake",
            "stateId": "resume",
            "stateVisit": 1,
            "mode": "flow",
        }),
    )
    .unwrap();
    let wake_dispatch = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(dispatch) = store
                .latest_send_dispatch(&fixture.conversation_id, &fixture.caller_membership)
                .unwrap()
                .filter(|dispatch| dispatch.id != callback_dispatch.id)
            {
                break dispatch;
            }
            assert!(
                Instant::now() < deadline,
                "wake dispatch must be accepted by the persistent runtime"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    assert_eq!(wake_dispatch.session_mode, DispatchSessionMode::Resume);
    assert_eq!(
        runtime
            .inspect_turn(&wake_dispatch.id)
            .expect("wake PersistentTurn"),
        ("caller-native-session".to_owned(), String::new())
    );
}

/// A claimed delegated turn settles: the claim moves to the matching
/// terminal state eagerly and exactly one callback turn is dispatched to
/// the caller membership through the same PersistentTurn door.
#[test]
fn subagent_terminal_finish_fires_one_caller_callback_turn() {
    crate::test_ports::ensure_installed();
    let store = ConversationStore::open_in_memory().unwrap();
    let fixture = subagent_fixture(&store);
    let runtime =
        PersistentConversationRuntime::with_cache_budget(store.clone(), DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "target-agent",
            "text": "delegated prompt",
            "timeoutMs": 60_000,
            "conversationId": fixture.conversation_id.as_str(),
            "membershipId": fixture.target_membership.as_str(),
            "causationId": "subagent-mcp",
            "dispatchId": fixture.claim_id.as_str(),
        }))
        .unwrap();
    assert_eq!(
        runtime.inner.subagent_watchdog.lock().unwrap().len(),
        1,
        "a claimed dispatch with timeoutMs registers a watchdog deadline"
    );
    PersistentConversationRuntime::record_event(
        &turn,
        json!({
            "event": "agent.message.chunk",
            "sessionId": "native-session-1",
            "turnId": "turn-1",
            "payload": {"text": "delegated final answer"}
        }),
    )
    .unwrap();
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true, "output": "delegated final answer"}),
        },
    )
    .unwrap();

    // Eager claim writeback: `subagent_claim` is a direct row read that
    // never reconciles.
    assert_eq!(
        store
            .subagent_claim(&fixture.claim_id)
            .unwrap()
            .unwrap()
            .state,
        SubagentDispatchClaimState::Completed
    );
    assert!(
        runtime.inner.subagent_watchdog.lock().unwrap().is_empty(),
        "terminal settlement retires the pending watchdog deadline"
    );

    let callbacks = wait_for_callback_events(&store, &fixture.conversation_id, 1);
    assert_eq!(callbacks.len(), 1);
    assert_eq!(
        callbacks[0].author_membership_id.as_deref(),
        Some(fixture.caller_membership.as_str())
    );
    // The fired-once guard holds: the completion signal is one callback.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(callback_events(&store, &fixture.conversation_id).len(), 1);
}

/// The delegated turn never settles: at the configured deadline the
/// watchdog fires the same caller callback while the claim is still
/// running, and the later terminal settlement stays silent.
#[test]
fn subagent_watchdog_fires_current_state_callback_after_deadline() {
    crate::test_ports::ensure_installed();
    let store = ConversationStore::open_in_memory().unwrap();
    let fixture = subagent_fixture(&store);
    let runtime =
        PersistentConversationRuntime::with_cache_budget(store.clone(), DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "target-agent",
            "text": "delegated prompt",
            "timeoutMs": 1_000,
            "conversationId": fixture.conversation_id.as_str(),
            "membershipId": fixture.target_membership.as_str(),
            "causationId": "subagent-mcp",
            "dispatchId": fixture.claim_id.as_str(),
        }))
        .unwrap();

    let callbacks = wait_for_callback_events(&store, &fixture.conversation_id, 1);
    assert_eq!(callbacks.len(), 1);
    assert_eq!(
        callbacks[0].author_membership_id.as_deref(),
        Some(fixture.caller_membership.as_str())
    );
    assert_eq!(
        store
            .subagent_claim(&fixture.claim_id)
            .unwrap()
            .unwrap()
            .state,
        SubagentDispatchClaimState::Running,
        "the timeout fallback reports the current state, not a terminal one"
    );
    assert!(runtime.inner.subagent_watchdog.lock().unwrap().is_empty());

    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true, "output": "late answer"}),
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        callback_events(&store, &fixture.conversation_id).len(),
        1,
        "the terminal settlement after a watchdog fire must not re-notify"
    );
    assert_eq!(
        store
            .subagent_claim(&fixture.claim_id)
            .unwrap()
            .unwrap()
            .state,
        SubagentDispatchClaimState::Completed
    );
}

/// Without a durable claim row a dispatch never registers a watchdog and
/// its terminal finish stays silent: callback turns themselves can never
/// recurse into further callbacks.
#[test]
fn unclaimed_turn_with_timeout_never_registers_a_subagent_callback() {
    let store = ConversationStore::open_in_memory().unwrap();
    let runtime =
        PersistentConversationRuntime::with_cache_budget(store.clone(), DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "synthetic",
            "text": "synthetic prompt",
            "timeoutMs": 1_000,
        }))
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(runtime.inner.subagent_watchdog.lock().unwrap().is_empty());
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true}),
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(callback_events(&store, &turn.scope.conversation_id).is_empty());
}

#[test]
fn persistent_runtime_completed_turn_leaves_active_discovery() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true}),
        },
    )
    .unwrap();
    assert!(
        runtime.active(&json!({"agent": "synthetic"}))["turns"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn later_observer_failure_cannot_overwrite_first_native_terminal() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();
    let exact = PersistentTerminal {
        ok: false,
        payload: json!({
            "ok": false,
            "terminalTransition": {
                "kind": "failed",
                "code": "exact_native_failure",
                "stage": "native/turn"
            }
        }),
    };
    PersistentConversationRuntime::finish(&turn, exact).unwrap();
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: false,
            payload: json!({"code": "later_transport_failed"}),
        },
    )
    .unwrap();
    PersistentConversationRuntime::force_terminal(
        &turn,
        PersistentTerminal {
            ok: false,
            payload: json!({"code": "observer_disconnected"}),
        },
    );
    let state = turn.state.lock().unwrap();
    assert_eq!(
        state.terminal.as_ref().unwrap().payload["terminalTransition"]["code"],
        "exact_native_failure"
    );
}

#[test]
fn persistent_runtime_is_not_idle_with_client_or_active_turn() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    assert!(runtime.idle());
    runtime.client_connected();
    assert!(!runtime.idle());
    runtime.client_disconnected();
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();
    assert!(!runtime.idle());
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true}),
        },
    )
    .unwrap();
    assert!(runtime.idle());
}

#[test]
fn persistent_runtime_projects_adapter_failure_as_failed_canonical_turn() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            // The RPC itself completed normally, but the adapter response
            // reports a failed Agent turn.
            ok: true,
            payload: json!({
                "ok": false,
                "error": {
                    "code": "synthetic_failure",
                    "stage": "conversation/dispatch"
                }
            }),
        },
    )
    .unwrap();

    let canonical = turn
        .store
        .page_events(&turn.scope.conversation_id, None, 20)
        .unwrap();
    let assistant = canonical
        .events
        .iter()
        .find(|event| event.id == turn.scope.event_id)
        .unwrap();
    assert!(assistant.finalized);
    assert!(assistant.parts.iter().any(|part| {
        part.kind == EventPartKind::Diagnostic && part.content.contains("synthetic_failure")
    }));
    assert!(
        runtime.active(&json!({"conversationId": turn.scope.conversation_id}))["turns"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn conversation_worker_capacity_is_bounded() {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = Arc::new(Mutex::new(wait));
    let mut workers = Vec::new();
    for _ in 0..MAX_CONCURRENT_SENDS {
        let wait = Arc::clone(&wait);
        workers.push(std::thread::spawn(move || {
            let _ = wait.lock().unwrap().recv();
        }));
    }

    assert!(!has_capacity(&workers));
    for _ in 0..MAX_CONCURRENT_SENDS {
        release.send(()).unwrap();
    }
    assert!(join_until(&mut workers, Duration::from_secs(1)));
}

#[test]
fn conversation_worker_shutdown_has_a_deadline() {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let mut workers = vec![std::thread::spawn(move || {
        let _ = wait.recv();
    })];

    assert!(!join_until(&mut workers, Duration::from_millis(20)));
    release.send(()).unwrap();
    assert!(join_until(&mut workers, Duration::from_secs(1)));
}

/// The reply lane of a request is the lane of its reply.
///
/// The request loop writes the reply of a control request inline and cannot
/// read the next request until it did, so that reply must not queue behind
/// the bulk write budget; the same call for a worker lane must queue, or the
/// budget is not the producer's backpressure at all.
#[test]
fn producer_control_reply_is_not_queued_behind_the_bulk_budget() {
    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    let held: Vec<_> = (0..STDIO_RPC_BULK_WRITE_MAX_FRAMES)
        .map(|_| writer.bulk_budget().enter(1024))
        .collect();
    assert!(
        execute_reply_finishes_within(
            &writer,
            StdioRpcFrameLane::Control,
            std::time::Duration::from_secs(5),
        ),
        "the inline reply of a control request waited for the bulk budget"
    );
    let worker_reached = spawn_execute_reply(&writer, StdioRpcFrameLane::Stream);
    assert!(
        worker_reached
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_err(),
        "a worker reply took the writer without waiting for the bulk budget"
    );
    drop(held);
    assert!(
        worker_reached
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_ok(),
        "the worker reply did not settle once the bulk budget drained"
    );
    let frames = String::from_utf8(writer.lock_for_test().clone()).expect("utf8 frames");
    assert_eq!(
        frames.lines().count(),
        2,
        "each reply is one whole frame: {frames}"
    );
    assert!(
        frames
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok()),
        "every reply frame is one whole json line: {frames}"
    );
    assert!(frames.contains("request-steer"));
}

/// SQLite write failure injected into frame persistence: the host-facing
/// persistence path settles the turn with a typed error delta and the
/// runtime keeps accepting turns instead of unwinding the process.
#[test]
fn stdio_rpc_resilience_sqlite_write_failure_emits_error_delta_and_loop_survives() {
    let store = ConversationStore::open_in_memory().unwrap();
    let runtime =
        PersistentConversationRuntime::with_cache_budget(store.clone(), DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();
    // Inject the write failure behind the connection pool: remove the
    // registered dispatch rows so the next persisted frame fails closed.
    {
        let connection = rusqlite::Connection::open(store.db_path()).unwrap();
        connection
            .execute(
                "DELETE FROM conversation_dispatches WHERE id=?1",
                [turn.scope.dispatch_id.as_str()],
            )
            .unwrap();
    }

    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    let dispatched = execute(
        &writer,
        StdioRpcFrameLane::Stream,
        "request-resilience",
        "workflow-resilience",
        "send",
        json!({"agent": "synthetic", "text": "synthetic prompt"}),
        None,
        true,
        Some(turn),
    );
    assert!(
        dispatched.is_ok(),
        "frame persistence failure must not unwind the loop"
    );

    let output = String::from_utf8(writer.lock_for_test().clone()).unwrap();
    let frames = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let terminal = frames
        .iter()
        .find(|frame| frame["id"] == "request-resilience")
        .expect("terminal delta frame");
    assert!(terminal.get("result").is_none());
    // The known problem code degrades into the canonical ClientError
    // vocabulary; the exact external code is the host metadata codec for
    // frame-persistence failures.
    assert_eq!(terminal["error"]["data"]["code"], "command_failed");

    // The loop survived: the same runtime registers and persists a fresh,
    // healthy turn afterwards.
    let next = runtime
        .begin(&json!({"agent": "synthetic", "text": "next prompt"}))
        .unwrap();
    PersistentConversationRuntime::record_event(
        &next,
        json!({
            "event": "agent.message.chunk",
            "payload": {"ordinal": 1}
        }),
    )
    .unwrap();
}

/// A panicking dispatch is converted into a `command_panicked` error delta
/// at the frame-loop boundary and the loop keeps serving the next request.
#[test]
fn stdio_rpc_resilience_frame_loop_survives_panicking_dispatch() {
    let mut input = Vec::new();
    for frame in [
        json!({
            "jsonrpc": "2.0",
            "id": "request-panic",
            "method": "cli.execute",
            "params": {"args": ["boom"]},
        }),
        json!({
            "jsonrpc": "2.0",
            "id": "request-ok",
            "method": "cli.execute",
            "params": {"args": ["ok"]},
        }),
    ] {
        input.extend_from_slice(&serde_json::to_vec(&frame).unwrap());
        input.push(b'\n');
    }
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let output = serve_stdio_rpc_with_runtime(
        std::io::Cursor::new(input),
        Vec::new(),
        |args, _| -> std::result::Result<crate::ports::HostCliOutcome, anyhow::Error> {
            if args.first().map(String::as_str) == Some("boom") {
                // Deliberate panic injection: the frame-loop boundary
                // must convert it into a `command_panicked` error
                // delta.
                std::panic::panic_any("synthetic dispatch panic");
            }
            Ok(crate::ports::HostCliOutcome::Json(json!({"ok": true})))
        },
        runtime,
    )
    .unwrap();
    let text = String::from_utf8(output).unwrap();
    let frames = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["id"], "request-panic");
    assert_eq!(frames[0]["error"]["data"]["code"], "command_panicked");
    assert!(frames[0].get("result").is_none());
    assert_eq!(frames[1]["id"], "request-ok");
    assert_eq!(frames[1]["result"]["json"]["ok"], true);
}
