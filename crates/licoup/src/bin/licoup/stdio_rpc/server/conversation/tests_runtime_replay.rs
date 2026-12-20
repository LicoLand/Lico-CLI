use super::*;

/// A boundary-queued continuation of a post with image attachments must
/// carry the same attachment references to the member adapter admission.
#[test]
fn direct_turn_params_carry_image_attachment_references() {
    let mut context = DirectTurnExecutionContext {
        turn: DirectTurn {
            id: "turn:synthetic".to_owned(),
            conversation_id: "conversation:synthetic".to_owned(),
            source_event_id: "event:synthetic".to_owned(),
            membership_id: "membership:agent".to_owned(),
            state: TurnState::Claimed,
            ordinal: 0,
        },
        agent_id: "codex".to_owned(),
        source_content: "exact user-authored text".to_owned(),
        source_attachments: Vec::new(),
        is_assistant: false,
        preferred_model: None,
        preferred_reasoning_effort: None,
        preferred_source_id: None,
        preferred_permission_mode: None,
        preferred_instructions: None,
        preferred_context_window: None,
        runtime_session_id: None,
        runtime_conversation_path: None,
        working_directory: None,
    };
    assert!(
        direct_turn_params(&context, None)
            .unwrap()
            .get("attachments")
            .is_none()
    );

    context.source_attachments = vec![ImageAttachmentReference {
        part_id: "part:image-1".to_owned(),
        attachment: ImageAttachment {
            path: "fixtures/mockup.png".to_owned(),
            name: "mockup.png".to_owned(),
            media_type: "image/png".to_owned(),
            byte_size: 12,
        },
    }];
    let params = direct_turn_params(&context, None).unwrap();
    assert_eq!(
        params["attachments"],
        json!([{
            "id": "part:image-1",
            "name": "mockup.png",
            "mediaType": "image/png",
            "path": "fixtures/mockup.png",
        }])
    );
}

#[test]
fn assistant_boundary_continuation_keeps_guidance_private_and_user_text_exact() {
    let context = DirectTurnExecutionContext {
        turn: DirectTurn {
            id: "turn:synthetic".to_owned(),
            conversation_id: "conversation:synthetic".to_owned(),
            source_event_id: "event:synthetic".to_owned(),
            membership_id: "membership:assistant".to_owned(),
            state: TurnState::Claimed,
            ordinal: 0,
        },
        agent_id: "codex".to_owned(),
        source_content: "exact user-authored text".to_owned(),
        source_attachments: Vec::new(),
        is_assistant: true,
        preferred_model: None,
        preferred_reasoning_effort: None,
        preferred_source_id: None,
        preferred_permission_mode: None,
        preferred_instructions: None,
        preferred_context_window: None,
        runtime_session_id: None,
        runtime_conversation_path: None,
        working_directory: None,
    };

    let params = direct_turn_params(&context, None).unwrap();
    let text = params["text"].as_str().unwrap();
    assert_eq!(text, "exact user-authored text");
    let instructions = context.private_instructions().unwrap();
    assert_eq!(params["developerInstructions"], instructions);
    assert_eq!(params.get("privateInstructions"), None);

    let mut ordinary = context;
    ordinary.is_assistant = false;
    let ordinary_params = direct_turn_params(&ordinary, None).unwrap();
    assert_eq!(
        ordinary_params["text"].as_str().unwrap(),
        "exact user-authored text"
    );
    assert!(ordinary_params.get("privateInstructions").is_none());
}

#[test]
fn direct_turn_params_pass_profile_reasoning_effort() {
    let context = DirectTurnExecutionContext {
        turn: DirectTurn {
            id: "turn:synthetic".to_owned(),
            conversation_id: "conversation:synthetic".to_owned(),
            source_event_id: "event:synthetic".to_owned(),
            membership_id: "membership:agent".to_owned(),
            state: TurnState::Claimed,
            ordinal: 0,
        },
        agent_id: "claude-code".to_owned(),
        source_content: "exact user-authored text".to_owned(),
        source_attachments: Vec::new(),
        is_assistant: false,
        preferred_model: Some("opus-5".to_owned()),
        preferred_reasoning_effort: Some("xhigh".to_owned()),
        preferred_source_id: None,
        preferred_permission_mode: None,
        preferred_instructions: None,
        preferred_context_window: None,
        runtime_session_id: None,
        runtime_conversation_path: None,
        working_directory: None,
    };
    let params = direct_turn_params(&context, None).unwrap();
    assert_eq!(params["model"], "opus-5");
    assert_eq!(params["reasoningEffort"], "xhigh");
    assert_eq!(params["timeoutMs"], 0);
    assert!(params.get("timeoutUnbounded").is_none());
    assert!(params.get("sourceId").is_none());

    let empty = DirectTurnExecutionContext {
        preferred_model: None,
        preferred_reasoning_effort: None,
        preferred_source_id: None,
        ..context
    };
    let empty_params = direct_turn_params(&empty, None).unwrap();
    assert!(empty_params.get("reasoningEffort").is_none());
}

#[test]
fn boundary_dispatch_keeps_one_off_settings_separate_from_saved_profile() {
    let runtime = runtime(1);
    let store = &runtime.inner.store;
    let fixture = subagent_fixture(store);
    let id = fixture.conversation_id;
    let seat = fixture.target_membership;
    let room = store.get(&id).unwrap();
    let agent = room
        .memberships
        .iter()
        .find(|m| m.id == seat)
        .unwrap()
        .principal
        .clone();
    let owner = &room
        .memberships
        .iter()
        .find(|m| m.principal.kind == PrincipalKind::Human)
        .unwrap()
        .id;
    let prefs = licoup_conversation::ProfileIntentUpdate {
        preferred_model: Some("saved".into()),
        preferred_reasoning_effort: Some("low".into()),
        ..Default::default()
    };
    store
        .admit_specialist(&id, None, agent, &prefs, None)
        .unwrap();
    store
        .set_subagent_binding(&id, &seat, Some("native-session"), None)
        .unwrap();
    let saved = store.membership_profile(&seat).unwrap();
    let service = ConversationService::from_store(store.clone());
    for (mention, expected_model, expected_effort) in [
        (
            json!([{"agentId":"target-agent","model":"once","reasoningEffort":"high"}]),
            "once",
            Some("high"),
        ),
        (
            json!([{"agentId":"target-agent","model":"other","reasoningEffort":""}]),
            "other",
            None,
        ),
        (json!([]), "saved", Some("low")),
    ] {
        let post=service.execute(json!({"action":"conversation.message.post","conversationId":id,"authorMembershipId":owner,
            "content":"follow-up","mentions":mention})).unwrap();
        let event = post["event"]["id"].as_str().unwrap();
        store
            .enqueue_mention_turns(&id, event, std::slice::from_ref(&seat))
            .unwrap();
        let context = store
            .claim_next_pending_direct_turn(&id, &seat)
            .unwrap()
            .unwrap();
        let params = runtime.resolve_dispatch_params(&direct_turn_params(&context, None).unwrap());
        assert_eq!(params["model"], expected_model);
        assert_eq!(
            params.get("reasoningEffort").and_then(Value::as_str),
            expected_effort
        );
        if expected_effort.is_none() {
            assert!(params.get("reasoningEffort").is_none());
        }
        assert!(params.get("variant").is_none() && params.get("reasoning_effort").is_none());
        assert_eq!(params["sessionId"], "native-session");
        assert_eq!(store.membership_profile(&seat).unwrap(), saved);
        store
            .fail_direct_turn_unless_dispatched(&context.turn.id, "fixture settled")
            .unwrap();
    }
}

#[test]
fn persistent_runtime_replays_after_cursor_in_order() {
    let runtime = runtime(1);
    let turn = runtime
        .begin(&json!({
            "agent": "synthetic",
            "sessionId": "session-1",
            "text": "synthetic prompt"
        }))
        .unwrap();
    for ordinal in 1..=3 {
        PersistentConversationRuntime::record_event(
            &turn,
            json!({
                "event": "agent.message.chunk",
                "sessionId": "session-1",
                "turnId": "native-turn-1",
                "payload": {"ordinal": ordinal}
            }),
        )
        .unwrap();
    }
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({
                "ok": true,
                "sessionId": "session-1",
                "output": "final answer"
            }),
        },
    )
    .unwrap();

    let state = turn.state.lock().unwrap();
    assert!(state.cache_bytes <= 1);
    assert!(state.cache.is_empty());
    drop(state);

    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    replay_turn(&writer, "request-attach", "workflow-1", &turn, 1).unwrap();
    let output = String::from_utf8(writer.lock_for_test().clone()).unwrap();
    let frames = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["params"]["event"]["cursor"], 2);
    assert_eq!(frames[1]["params"]["event"]["cursor"], 3);
    assert!(frames[2].get("result").is_some(), "got {}", frames[2]);
    assert_eq!(frames[0]["params"]["sequence"], 1);
    assert_eq!(frames[2]["id"], frames[0]["params"]["requestId"]);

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
    assert_eq!(
        assistant.correlation_id.as_deref(),
        Some(turn.scope.dispatch_id.as_str())
    );
    assert!(
        assistant
            .parts
            .iter()
            .any(|part| { part.kind == EventPartKind::Text && part.content == "final answer" })
    );
    assert!(
        assistant
            .parts
            .iter()
            .all(|part| !part.content.contains("turnHandle"))
    );
}

#[test]
fn record_event_does_not_advance_cursor_for_user_speech_frames() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "synthetic",
            "sessionId": "session-1",
            "text": "synthetic prompt"
        }))
        .unwrap();
    let live_event = PersistentConversationRuntime::record_event(
        &turn,
        json!({
            "event": licoup_conversation::projection::USER_MESSAGE_EVENT_KIND,
            "sessionId": "session-1",
            "turnId": "native-turn-1",
            "payload": {"text": "follow up", "role": "user"}
        }),
    )
    .unwrap();
    assert_eq!(
        live_event["turnHandle"].as_str(),
        Some(turn.scope.dispatch_id.as_str()),
        "user-speech live frame must carry dispatch turnHandle so clients do not re-scope the turn"
    );
    assert_eq!(
        live_event["conversationId"].as_str(),
        Some(turn.scope.conversation_id.as_str())
    );
    assert_eq!(
        live_event["membershipId"].as_str(),
        Some(turn.scope.membership_id.as_str())
    );
    assert!(
        live_event.get("cursor").is_none(),
        "user-speech must not carry a replay cursor"
    );
    assert_eq!(
        turn.state.lock().unwrap().high_water,
        0,
        "user-speech must not occupy a replay cursor"
    );
    PersistentConversationRuntime::record_event(
        &turn,
        json!({
            "event": "agent.message.chunk",
            "sessionId": "session-1",
            "turnId": "native-turn-1",
            "payload": {"ordinal": 1, "text": "Reply"}
        }),
    )
    .unwrap();
    assert_eq!(turn.state.lock().unwrap().high_water, 1);
    let frames = turn
        .store
        .runtime_frames_after(&turn.scope, 0, 1, 8)
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["cursor"], 1);
    assert_eq!(frames[0]["event"], "agent.message.chunk");
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({"ok": true, "output": "Reply"}),
        },
    )
    .unwrap();
    runtime.evict_turn_cache(&turn.scope.dispatch_id);
    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    replay_turn(&writer, "request-user-speech", "workflow-1", &turn, 0).unwrap();
    let replayed = decode_replay_frames(&writer);
    assert_contiguous_store_fallback_replay(&replayed, 1);
}

#[test]
fn persistent_runtime_serializes_concurrent_cursor_persistence() {
    const EMITTERS: usize = 8;
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(EMITTERS));
    let mut emitters = Vec::with_capacity(EMITTERS);
    for ordinal in 0..EMITTERS {
        let turn = Arc::clone(&turn);
        let barrier = Arc::clone(&barrier);
        emitters.push(std::thread::spawn(move || {
            barrier.wait();
            PersistentConversationRuntime::record_event(
                &turn,
                json!({
                    "event": "agent.message.chunk",
                    "payload": {"ordinal": ordinal}
                }),
            )
            .unwrap();
        }));
    }
    for emitter in emitters {
        emitter.join().unwrap();
    }

    let state = turn.state.lock().unwrap();
    assert_eq!(state.high_water, EMITTERS as u64);
    drop(state);
    let frames = turn
        .store
        .runtime_frames_after(&turn.scope, 0, EMITTERS as u64, EMITTERS)
        .unwrap();
    assert_eq!(frames.len(), EMITTERS);
    assert_eq!(
        frames
            .iter()
            .filter_map(|frame| frame.get("cursor").and_then(Value::as_u64))
            .collect::<Vec<_>>(),
        (1..=EMITTERS as u64).collect::<Vec<_>>()
    );
}

#[test]
fn persistent_runtime_active_discovery_is_scoped_without_content() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "synthetic",
            "sessionId": "session-1",
            "text": "synthetic prompt"
        }))
        .unwrap();
    PersistentConversationRuntime::record_event(
        &turn,
        json!({
            "event": "agent.turn.processing",
            "sessionId": "session-1",
            "turnId": "native-turn-1",
            "payload": {"private": "not projected by discovery"}
        }),
    )
    .unwrap();

    let active = runtime.active(&json!({"agent": "synthetic", "sessionId": "session-1"}));
    assert_eq!(active["turns"].as_array().unwrap().len(), 1);
    let encoded = serde_json::to_string(&active).unwrap();
    assert!(!encoded.contains("not projected"));
    assert_eq!(active["turns"][0]["highWater"], 1);
    assert_eq!(
        active["turns"][0]["conversationId"],
        turn.scope.conversation_id
    );
}

#[test]
fn persistent_runtime_active_discovery_waits_for_registration_signal() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let waiter = runtime.clone();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let wait_barrier = Arc::clone(&barrier);
    let waiting = std::thread::spawn(move || {
        wait_barrier.wait();
        waiter.active(&json!({
            "agent": "synthetic",
            "waitForChangeMs": 1000
        }))
    });
    barrier.wait();
    let turn = runtime
        .begin(&json!({"agent": "synthetic", "text": "synthetic prompt"}))
        .unwrap();

    let active = waiting.join().unwrap();
    assert_eq!(active["turns"][0]["turnHandle"], turn.scope.dispatch_id);
}

#[test]
fn persistent_runtime_resolves_controls_only_for_the_canonical_scope() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "synthetic",
            "sessionId": "session-1",
            "text": "synthetic prompt"
        }))
        .unwrap();
    PersistentConversationRuntime::record_event(
        &turn,
        json!({
            "event": "agent.turn.processing",
            "sessionId": "session-1",
            "turnId": "native-turn-1",
            "payload": {"status": "processing"}
        }),
    )
    .unwrap();

    let resolved = runtime
        .scoped_control_params(&json!({
            "turnHandle": turn.scope.dispatch_id,
            "conversationId": turn.scope.conversation_id,
            "text": "focus"
        }))
        .unwrap();
    assert_eq!(resolved["agent"], "synthetic");
    assert_eq!(resolved["sessionId"], "session-1");
    assert_eq!(resolved["turnId"], "native-turn-1");
    assert!(
        runtime
            .scoped_control_params(&json!({
                "turnHandle": turn.scope.dispatch_id,
                "conversationId": "conversation:other"
            }))
            .is_err()
    );
    assert!(
        runtime
            .scoped_control_params(&json!({"turnHandle": turn.scope.dispatch_id}))
            .is_err()
    );
}

#[test]
fn persistent_runtime_retains_cancel_requested_before_native_binding() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "claude-code",
            "text": "synthetic prompt"
        }))
        .unwrap();

    let pending = runtime
        .request_cancel(&json!({
            "turnHandle": turn.scope.dispatch_id,
            "conversationId": turn.scope.conversation_id,
            "agentId": "claude-code"
        }))
        .unwrap();
    assert_eq!(pending["ok"], true);
    assert_eq!(pending["status"], "cancel_requested");
    assert!(turn.cancel_requested.load(Ordering::Acquire));
}

#[test]
fn persistent_runtime_reuses_group_conversation_ownership() {
    let store = ConversationStore::open_in_memory().unwrap();
    let service = ConversationService::from_store(store.clone());
    let group = service
        .execute(json!({
            "action": "conversation.create",
            "title": "Persistent Group",
            "owner": {"id": "human:local", "kind": "human", "displayName": "You"},
            "members": [
                {"principal": {"id": "agent:synthetic", "kind": "agent", "displayName": "Synthetic", "agentId": "synthetic"}, "access": "member"}
            ]
        }))
        .unwrap();
    let conversation_id = group["id"].as_str().unwrap();
    let membership_id = group["memberships"]
        .as_array()
        .unwrap()
        .iter()
        .find(|membership| membership["principal"]["kind"] == "agent")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    store
        .runtime_binding_with_private_location(
            RuntimeBinding {
                id: "binding:persistent-runtime".to_owned(),
                conversation_id: conversation_id.to_owned(),
                membership_id: membership_id.to_owned(),
                lane: "conversation".to_owned(),
                availability: "available".to_owned(),
                safe_reason: None,
            },
            Some("native-session-existing"),
            Some("conversation.md"),
            Some("/workspace/project"),
        )
        .unwrap();
    let runtime =
        PersistentConversationRuntime::with_cache_budget(store.clone(), DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin(&json!({
            "agent": "synthetic",
            "text": "group prompt",
            "conversationId": conversation_id,
            "membershipId": membership_id,
            "causationId": "event:source"
        }))
        .unwrap();

    assert_eq!(turn.scope.conversation_id, conversation_id);
    assert_eq!(turn.scope.membership_id, membership_id);
    assert_eq!(
        turn.session_id.lock().unwrap().as_str(),
        "native-session-existing"
    );
    let dispatch = store
        .dispatch_record(&turn.scope.dispatch_id)
        .unwrap()
        .expect("group dispatch record");
    assert_eq!(dispatch.session_mode, DispatchSessionMode::Resume);
    let native_params = runtime.params_for_turn(
        &turn,
        &json!({
            "agent": "synthetic",
            "text": "group prompt",
            "conversationId": conversation_id,
            "membershipId": membership_id,
        }),
    );
    assert_eq!(native_params["sessionId"], "native-session-existing");
    assert_eq!(native_params["sourcePath"], "conversation.md");
    assert_eq!(native_params["workingDirectory"], "/workspace/project");
    assert_eq!(
        runtime.active(&json!({"conversationId": conversation_id}))["turns"][0]["turnHandle"],
        turn.scope.dispatch_id
    );
}
