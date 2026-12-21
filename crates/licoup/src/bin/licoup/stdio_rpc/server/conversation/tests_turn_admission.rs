use super::*;

#[test]
fn detached_conversation_host_waits_for_active_work_to_complete() {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (joined, joined_rx) = std::sync::mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        let _ = wait.recv();
    });

    let host = std::thread::spawn(move || {
        let mut workers = vec![worker];
        join_until_completion(&mut workers);
        joined.send(()).unwrap();
    });

    assert!(joined_rx.recv_timeout(Duration::from_millis(20)).is_err());
    release.send(()).unwrap();
    joined_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    host.join().unwrap();
}

#[test]
fn persistent_runtime_drain_admitted_turns_waits_for_completion() {
    let runtime = runtime(64);
    assert!(runtime.drain_admitted_turns(Duration::from_millis(50)));

    let scope = ConversationRuntimeScope {
        conversation_id: "conv-drain".into(),
        membership_id: "mem-drain".into(),
        event_id: "evt-drain".into(),
        dispatch_id: "disp-drain".into(),
    };
    let turn = Arc::new(PersistentTurn {
        scope: scope.clone(),
        agent_id: "agent-drain".into(),
        session_id: Mutex::new("sess-drain".into()),
        turn_id: Mutex::new("turn-drain".into()),
        state: Mutex::new(PersistentTurnState::default()),
        cancel_requested: AtomicBool::new(false),
        changed: Condvar::new(),
        store: runtime.inner.store.clone(),
        cache_budget: 1024,
        runtime: Arc::downgrade(&runtime.inner),
        continuity_kind: None,
        admitted_assistant_turn: false,
    });
    runtime
        .inner
        .turns
        .lock()
        .unwrap()
        .insert(scope.dispatch_id.clone(), Arc::clone(&turn));

    // Active turn causes drain to wait and time out if not terminal
    assert!(!runtime.drain_admitted_turns(Duration::from_millis(30)));

    // Once turn becomes terminal, drain succeeds
    let turn_clone = Arc::clone(&turn);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        PersistentConversationRuntime::force_terminal(
            &turn_clone,
            PersistentTerminal {
                ok: true,
                payload: json!({"output": "done"}),
            },
        );
    });
    assert!(runtime.drain_admitted_turns(Duration::from_secs(1)));
}

#[test]
fn host_stop_requested_rejects_new_turn_admission() {
    let runtime = runtime(64);
    assert!(!runtime.is_host_stop_requested());
    runtime.request_host_stop();
    assert!(runtime.is_host_stop_requested());

    let params = json!({
        "agent": "fixture-agent",
        "sessionId": "sess-1",
        "text": "test turn",
    });
    let adapter_err = runtime.open_turn(&params).unwrap_err();
    assert_eq!(adapter_err, RuntimeAdapterError::ConversationDispatchFailed);
}

#[test]
fn host_boot_rearms_persisted_watchdog_deadlines() {
    let store = ConversationStore::open_in_memory().unwrap();
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let conversation = store.create_conversation("Project", owner).unwrap();
    let caller = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:caller".into(),
                kind: PrincipalKind::Agent,
                display_name: "Caller".into(),
                agent_id: Some("caller-agent".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let target = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:target".into(),
                kind: PrincipalKind::Agent,
                display_name: "Target".into(),
                agent_id: Some("target-agent".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let claim = store
        .claim_subagent_dispatch(&conversation.id, &caller.id, &target.id, None)
        .unwrap();
    store
        .set_subagent_watchdog_deadline(&claim.id, unix_now_ms() + 60_000)
        .unwrap();

    let runtime = PersistentConversationRuntime::with_cache_budget(store, 1024);
    let armed = runtime
        .inner
        .subagent_watchdog
        .lock()
        .unwrap()
        .contains_key(&claim.id);
    assert!(armed);
}

#[test]
fn live_turn_lookup_tracks_active_memberships() {
    let runtime = runtime(64);
    let store = runtime.inner.store.clone();
    let conversation = store
        .create_conversation(
            "Project",
            Principal {
                id: "human:owner".into(),
                kind: PrincipalKind::Human,
                display_name: "Owner".into(),
                agent_id: None,
                created_at_unix_ms: 1,
            },
        )
        .unwrap();
    let membership = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:entry".into(),
                kind: PrincipalKind::Agent,
                display_name: "Entry".into(),
                agent_id: Some("entry-agent".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let params = json!({
        "agent": "entry-agent",
        "text": "Adaptive Flywheel notice",
        "conversationId": conversation.id,
        "membershipId": membership.id,
    });
    let handle = runtime.open_turn(&params).unwrap();
    assert!(runtime.live_turn_for_membership(&membership.id));
    assert!(!runtime.live_turn_for_membership("membership-elsewhere"));
    runtime.abandon_turn(&handle);
    assert!(!runtime.live_turn_for_membership(&membership.id));
}

#[test]
fn prism_wake_waits_for_abandonment_and_dispatches_only_identifiers_once() {
    use licoup_conversation::{NewEventPart, PrismActor, PrismAdmission, PrismTerminal};

    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let store = &runtime.inner.store;
    store.ensure_continuity_migrated().unwrap();
    let fixture = subagent_fixture(store);
    let room = &fixture.conversation_id;
    let assistant = &fixture.caller_membership;
    let conversation = store.get(room).unwrap();
    let owner = conversation
        .memberships
        .iter()
        .find(|member| member.principal.kind == PrincipalKind::Human)
        .unwrap();
    store
        .set_conversation_assistant(room, &owner.id, conversation.revision, Some(assistant))
        .unwrap();
    let params = json!({
        "agent":"caller-agent", "conversationId":room, "membershipId":assistant, "text":"busy"
    });
    let busy = runtime.open_turn(&params).unwrap();
    let settlements = Arc::new(AtomicUsize::new(0));
    let observed = settlements.clone();
    runtime.set_settlement_hook(move |_, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    assert!(runtime.open_admitted_turn(&params).is_err());
    let worker = conversation
        .memberships
        .iter()
        .find(|member| member.id == fixture.target_membership)
        .unwrap();
    let start = store
        .admit_prism_run(&PrismAdmission {
            room,
            actor: &PrismActor::Owner,
            principal: worker.principal.clone(),
            request_id: None,
            request_hash: "hash",
            mode: "async",
            dry_run: false,
            posture: "speech",
            sandbox: None,
            source_ids: &[],
            budget: 1,
            reserve_binding: false,
            lineage_digest: "digest",
            notice: json!({}),
            invitation: None,
            contract: json!({}),
            capabilities: json!({}),
        })
        .unwrap();
    let event = store
        .settle_prism_run(&PrismTerminal {
            run_id: &start.receipt.run_id,
            state: "completed",
            failure_code: None,
            parts: &[NewEventPart {
                id: String::new(),
                kind: EventPartKind::Text,
                content: "not the wake".into(),
            }],
            private_result: Some("not the wake either"),
            session: None,
            turn: None,
            context_window: None,
            rotate: None,
        })
        .unwrap()
        .unwrap();
    let count_before = store.get(room).unwrap().event_count;
    runtime.kick_prism_wakes(room, assistant, None);
    assert_eq!(store.get(room).unwrap().event_count, count_before);
    runtime.abandon_turn(&busy);
    assert_eq!(store.get(room).unwrap().event_count, count_before + 1);
    runtime.kick_prism_wakes(room, assistant, None);
    assert!(runtime.drain_admitted_turns(Duration::from_secs(5)));
    runtime.recover_prism_wakes(None).unwrap();
    let direct = store
        .direct_turn_for_source(room, &event, assistant)
        .unwrap()
        .unwrap();
    let request = store
        .with_continuity_unit_of_work(|unit| {
            Ok(unit.query_row(
                "SELECT request_payload FROM conversation_dispatches WHERE id=?1",
                [&direct.id],
                |row| row.get::<_, String>(0),
            )?)
        })
        .unwrap();
    let request: Value = serde_json::from_str(&request).unwrap();
    let notice: Value = serde_json::from_str(request["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        notice,
        json!({"runId":start.receipt.run_id,"state":"completed","eventId":event})
    );
    assert_eq!(request["membershipId"], *assistant);
    assert_eq!(request["causationId"], event);
    assert!(request.get("attachments").is_none() && request.get("continuityKind").is_none());
    assert_eq!(store.get(room).unwrap().event_count, count_before + 1);
    assert_eq!(settlements.load(Ordering::SeqCst), 1);
}

#[test]
fn assistant_wake_skips_memberships_with_a_live_turn() {
    let runtime = runtime(64);
    let store = runtime.inner.store.clone();
    let conversation = store
        .create_conversation(
            "Project",
            Principal {
                id: "human:owner".into(),
                kind: PrincipalKind::Human,
                display_name: "Owner".into(),
                agent_id: None,
                created_at_unix_ms: 1,
            },
        )
        .unwrap();
    let membership = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:entry".into(),
                kind: PrincipalKind::Agent,
                display_name: "Entry".into(),
                agent_id: Some("entry-agent".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let params = json!({
        "agent": "entry-agent",
        "text": "Adaptive Flywheel notice",
        "conversationId": conversation.id,
        "membershipId": membership.id,
    });
    let handle = runtime.open_turn(&params).unwrap();
    let port = assistant_wake_port(runtime.clone(), None);
    let notice = json!({
        "kind": "strategy-flow-settled",
        "runId": "run-1",
        "stateId": "greet",
        "stateVisit": 1,
        "mode": "flow",
    });
    let before = runtime.inner.turns.lock().unwrap().len();
    (port.wake)(&conversation.id, &membership.id, &notice).unwrap();
    let after = runtime.inner.turns.lock().unwrap().len();
    assert_eq!(
        before, after,
        "a live membership turn keeps the notice timeline-only"
    );
    runtime.abandon_turn(&handle);
}

#[test]
fn strategy_turn_port_routes_open_through_host_admission() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let service = ConversationService::from_store(runtime.inner.store.clone());
    let (conversation_id, _owner, agent) = create_designated_group(&service, "Strategy admission");
    let port = strategy_turn_port(runtime.clone(), None);
    let handle = (port.open)(&json!({
        "agent": "codex",
        "text": "run the graph actor",
        "conversationId": conversation_id,
        "membershipId": agent,
        "causationId": "run:strategy-admission",
        "continuityKind": CONTINUITY_KIND_USER_POSTED,
    }))
    .unwrap();
    let turn = runtime.turn(&handle).expect("strategy PersistentTurn");
    assert!(
        turn.admitted_assistant_turn,
        "strategy actor admission must use the host-only turn boundary"
    );
    runtime.abandon_turn(&handle);
}

#[test]
fn execution_rpc_detaches_the_quoted_observer_without_cancelling_the_open_turn() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({"agent":"synthetic", "text":"observe"}))
        .unwrap();
    let observer = r#"watch."exec""#;
    let mut scope = json!({
        "conversationId":turn.scope.conversation_id,
        "membershipId":turn.scope.membership_id,
        "turnHandle":turn.scope.dispatch_id,
    });
    let observe = json!({"jsonrpc":"2.0", "id":observer, "method":"agent.conversation.execution", "params":scope});
    let ping = json!({"jsonrpc":"2.0", "id":22, "method":"rpc.ping"});
    scope["requestId"] = json!(observer);
    let detach = json!({"jsonrpc":"2.0", "id":23, "method":"agent.conversation.execution.detach", "params":scope});
    let reader = std::io::Cursor::new(format!("{observe}\n{ping}\n{detach}\n"));
    let service = ConversationService::from_store(runtime.inner.store.clone());
    let server = runtime.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = super::super::super::serve_stdio_rpc_with_persistent_conversation(
            reader,
            Vec::new(),
            |_, _| panic!("execution control must not fall back to CLI"),
            server,
            service,
        );
        let _ = tx.send(result);
    });
    let result = rx.recv_timeout(Duration::from_secs(5));
    if result.is_err() {
        runtime.abandon_turn(&turn.scope.dispatch_id);
    }
    let bytes = result.expect("observer did not detach").unwrap();
    worker.join().unwrap();
    let frames: Vec<Value> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        frames
            .iter()
            .any(|f| f["id"] == 22 && f["result"]["ok"] == true)
    );
    for id in [json!(observer), json!(23)] {
        assert!(
            frames
                .iter()
                .any(|f| f["id"] == id && f["result"]["detached"] == true)
        );
    }
    assert!(!turn.cancel_requested.load(Ordering::Acquire));
    assert!(turn.state.lock().unwrap().terminal.is_none());
    let cancel = runtime.request_cancel(&scope).unwrap();
    assert_eq!(cancel["status"], "cancel_requested");
    assert!(turn.cancel_requested.load(Ordering::Acquire));
    runtime.abandon_turn(&turn.scope.dispatch_id);
}

#[test]
fn persistent_turn_child_work_finishes_on_the_admitted_event() {
    let host = AdmittedTurns::new();
    let service = &host.service;
    let (conversation_id, owner, _) = create_designated_group(service, "Vertical parent");
    let (_, child, _) = host.delegate(&conversation_id, &owner, "prepare notes for the trip");
    let relation = service
        .store()
        .list_child_relations(&conversation_id, None, 8)
        .unwrap()
        .remove(0);
    let child_id = relation.child_conversation_id;
    assert_eq!(child.scope.conversation_id, child_id);
    let child_member = service
        .store()
        .get(&child_id)
        .unwrap()
        .assistant_membership_id
        .unwrap();
    let settled = host.settle(&child, "Child receipt");
    let dispatch_id = settled["dispatchId"].as_str().unwrap();
    assert!(settlement_applied(service.store(), &child_id, dispatch_id).unwrap());
    let event = service
        .store()
        .agent_turn_event_for_dispatch(&child_id, dispatch_id)
        .unwrap()
        .expect("canonical child turn event");
    assert_eq!(event.id, child.scope.event_id);
    assert_eq!(
        event.author_membership_id.as_deref(),
        Some(child_member.as_str())
    );
    assert_eq!(event.correlation_id.as_deref(), Some(dispatch_id));
    assert_eq!(
        visible_text(service.store(), &child_id, &event.id),
        "Child receipt"
    );
    let duplicates = service
        .store()
        .page_events(&child_id, None, 50)
        .unwrap()
        .events
        .iter()
        .filter(|item| item.correlation_id.as_deref() == Some(dispatch_id))
        .count();
    assert_eq!(duplicates, 1, "finish must reuse the admitted turn Event");
}
