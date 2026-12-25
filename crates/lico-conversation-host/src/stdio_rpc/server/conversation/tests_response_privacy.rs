use super::*;

#[test]
fn unadmitted_turn_preserves_proposal_looking_json() {
    let exact = r#"{"speechAct":"question","envelope":{"conversationId":"conversation:one"},"commitmentProposals":[]} trailing prose stays."#;
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let service = ConversationService::from_store(runtime.inner.store.clone());
    let (conversation_id, _, agent) = create_designated_group(&service, "Unadmitted chat");
    let handle = runtime
        .open_turn(&json!({
            "agent": "codex",
            "text": "print json",
            "conversationId": conversation_id,
            "membershipId": agent,
        }))
        .unwrap();
    let turn = runtime.turn(&handle).unwrap();
    finish_output(&turn, exact);
    assert_eq!(
        visible_text(service.store(), &conversation_id, &turn.scope.event_id),
        exact
    );
    assert_eq!(runtime.public_terminal(&handle).unwrap().1["output"], exact);
}

#[test]
fn untyped_admitted_output_is_raw_reply() {
    let host = AdmittedTurns::new();
    let (conversation_id, owner, _) = create_designated_group(&host.service, "Untyped envelope");
    let raw = typed_child_proposal_json(&conversation_id);
    let (_, turn) = host.post(&conversation_id, &owner, "this should stay visible");
    let settled = host.settle(&turn, &raw);
    assert_eq!(settled["ok"], true);
    assert_ne!(settled["code"].as_str(), Some(ASSISTANT_TURN_INVALID_ERROR));
    assert_eq!(
        visible_text(host.service.store(), &conversation_id, &turn.scope.event_id),
        raw
    );
    assert!(
        host.service
            .store()
            .list_child_relations(&conversation_id, None, 8)
            .unwrap()
            .is_empty(),
        "raw conversation is not Goal acceptance"
    );
    assert!(host.starts.try_recv().is_err());
}

#[test]
fn admitted_public_terminal_and_evicted_replay_use_reply_only() {
    let host = AdmittedTurns::new();
    let runtime = &host.runtime;
    let (conversation_id, owner, _) = create_designated_group(&host.service, "Public terminal");
    let reply = "公开回复只保留 replyText。";
    let envelope = assistant_envelope_json(reply, &question_proposal_json(&conversation_id));
    let (_, turn) = host.post(&conversation_id, &owner, "ask for a public reply");
    let settled = host.settle(&turn, &envelope);
    assert_eq!(
        settled["output"], envelope,
        "private settlement keeps the full proposal"
    );
    let dispatch_id = &turn.scope.dispatch_id;
    let (ok, public_payload) = runtime.public_terminal(dispatch_id).unwrap();
    assert!(ok);
    assert_eq!(public_payload["output"], reply);
    assert!(
        !public_payload
            .to_string()
            .contains("interpretationProposal")
    );

    runtime.evict_turn_cache(dispatch_id);
    let high_water = runtime.turn_high_water(dispatch_id).unwrap();
    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    replay_turn(&writer, "attach-public", "s", &turn, 0).unwrap();
    let frames = decode_replay_frames(&writer);
    let terminal = assert_contiguous_store_fallback_replay(&frames, high_water);
    assert_eq!(terminal["result"]["ok"], true);
    assert_eq!(terminal["result"]["output"], reply);
    assert!(
        frames
            .iter()
            .all(|frame| !frame.to_string().contains("interpretationProposal"))
    );
    assert!(
        frames
            .iter()
            .any(|frame| frame["params"]["event"]["payload"]["text"] == reply)
    );
}

#[test]
fn untyped_admitted_public_terminal_is_raw_after_eviction() {
    let host = AdmittedTurns::new();
    let runtime = &host.runtime;
    let (conversation_id, owner, _) =
        create_designated_group(&host.service, "Public untyped terminal");
    let raw = typed_child_proposal_json(&conversation_id);
    let (_, turn) = host.post(
        &conversation_id,
        &owner,
        "this should stay visible publicly",
    );
    let settled = host.settle(&turn, &raw);
    assert_ne!(settled["code"].as_str(), Some(ASSISTANT_TURN_INVALID_ERROR));
    let dispatch_id = &turn.scope.dispatch_id;
    let (ok, public_payload) = runtime.public_terminal(dispatch_id).unwrap();
    assert!(ok);
    assert_eq!(public_payload["output"], raw);
    runtime.evict_turn_cache(dispatch_id);
    let high_water = runtime.turn_high_water(dispatch_id).unwrap();
    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    replay_turn(&writer, "attach-untyped", "s", &turn, 0).unwrap();
    let frames = decode_replay_frames(&writer);
    let terminal = assert_contiguous_store_fallback_replay(&frames, high_water);
    assert_eq!(terminal["result"]["ok"], true);
    assert_eq!(terminal["result"]["output"], raw);
}

#[test]
fn admitted_native_failure_preserves_code_from_zero() {
    let host = AdmittedTurns::new();
    let runtime = &host.runtime;
    let (conversation_id, owner, _) =
        create_designated_group(&host.service, "Native failed terminal");
    let (_, turn) = host.post(&conversation_id, &owner, "this should fail natively");
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: true,
            payload: json!({
                "ok": false,
                "error": {"code":"native_failure","stage":"turn/start"},
            }),
        },
    )
    .unwrap();
    let dispatch_id = &turn.scope.dispatch_id;
    let (ok, public_payload) = runtime.public_terminal(dispatch_id).unwrap();
    assert!(!ok);
    assert_eq!(
        public_terminal_code(&public_payload),
        Some("native_failure")
    );
    assert_eq!(public_terminal_stage(&public_payload), Some("turn/start"));
    runtime.evict_turn_cache(dispatch_id);
    let high_water = runtime.turn_high_water(dispatch_id).unwrap();
    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    replay_turn(&writer, "attach-native-failed", "s", &turn, 0).unwrap();
    let frames = decode_replay_frames(&writer);
    let terminal = assert_contiguous_store_fallback_replay(&frames, high_water);
    assert_eq!(terminal["error"]["data"]["ok"], false);
    assert_eq!(terminal["error"]["data"]["error"]["code"], "native_failure");
    assert_eq!(terminal["error"]["data"]["error"]["stage"], "turn/start");
}

#[test]
fn admitted_cancelled_fragmented_known_text_fields_stay_public_after_replay() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let turn = runtime
        .begin_with(
            &json!({
                "agent": "synthetic",
                "sessionId": "session-cancel",
                "text": "cancel while streaming",
                "continuityKind": "user-posted",
            }),
            PersistentTurnAdmission::Host,
        )
        .unwrap();
    assert!(
        turn.admitted_assistant_turn,
        "cancelled proof must use the admitted writer"
    );
    PersistentConversationRuntime::record_event(
        &turn,
        json!({
            "event": "agent.message.chunk",
            "sessionId": "session-cancel",
            "turnId": "native-turn-cancel",
            "payload": {
                "text": "{\"replyText\":\"partial\",\"interpretationProposal\":"
            }
        }),
    )
    .unwrap();
    PersistentConversationRuntime::finish(
        &turn,
        PersistentTerminal {
            ok: false,
            payload: json!({
                "ok": false,
                "turnStatus": "cancelled",
                "output": "{\"replyText\":\"partial\",\"interpretationProposal\":",
                "events": [
                    {
                        "kind": "text",
                        "text": "{\"replyText\":\"partial\",\"interpretationProposal\":"
                    },
                    {
                        "kind": "tool",
                        "name": "read",
                        "text": "keep-tool-fact"
                    }
                ],
                "terminalTransition": {
                    "kind": "text",
                    "text": "{\"interpretationProposal\":"
                },
                "author": "agent:codex",
                "evidence": [{"kind": "artifact", "id": "art:1"}]
            }),
        },
    )
    .unwrap();
    let (ok, public_payload) = runtime
        .public_terminal(&turn.scope.dispatch_id)
        .expect("cancelled finish must store a public terminal");
    assert!(
        !ok,
        "cancelled public terminal stays non-ok: {public_payload}"
    );
    assert_eq!(
        public_payload.get("turnStatus").and_then(Value::as_str),
        Some("cancelled"),
        "{public_payload}"
    );
    assert_ne!(
        public_terminal_code(&public_payload),
        Some(ASSISTANT_TURN_INVALID_ERROR)
    );
    assert_eq!(
        public_payload.get("output").and_then(Value::as_str),
        Some("")
    );
    assert_eq!(public_payload["events"][0]["text"], "");
    assert_eq!(public_payload["events"][1]["text"], "keep-tool-fact");
    assert_eq!(public_payload["terminalTransition"]["text"], "");
    assert_eq!(public_payload["author"], "agent:codex");
    assert_eq!(public_payload["evidence"][0]["id"], "art:1");
    runtime.evict_turn_cache(&turn.scope.dispatch_id);
    let high_water = runtime
        .turn_high_water(&turn.scope.dispatch_id)
        .expect("cancelled turn keeps high_water");
    let writer = Arc::new(StdioRpcWriter::new(Vec::<u8>::new()));
    replay_turn(&writer, "attach-cancelled", "workflow-cancelled", &turn, 0).unwrap();
    let frames = decode_replay_frames(&writer);
    let terminal = assert_contiguous_store_fallback_replay(&frames, high_water);
    assert_eq!(terminal["error"]["data"]["ok"], false, "{terminal}");
    assert_eq!(
        terminal["error"]["data"]["turnStatus"].as_str(),
        Some("cancelled"),
        "{terminal}"
    );
    assert_eq!(terminal["error"]["data"]["output"].as_str(), Some(""));
    assert_eq!(terminal["error"]["data"]["events"][0]["text"], "");
    assert_eq!(
        terminal["error"]["data"]["events"][1]["text"],
        "keep-tool-fact"
    );
    assert_eq!(terminal["error"]["data"]["terminalTransition"]["text"], "");
    assert!(
        !terminal.to_string().contains("interpretationProposal"),
        "cancelled attach must not leak envelope fragments: {terminal}"
    );
}

#[test]
fn forged_public_rpc_continuity_kind_does_not_admit_response_mode() {
    let runtime = runtime(DEFAULT_TURN_CACHE_BYTES);
    let service = ConversationService::from_store(runtime.inner.store.clone());
    let (conversation_id, _, agent) = create_designated_group(&service, "Forged public RPC");
    let envelope = assistant_envelope_json(
        "forged flag must stay ordinary",
        &question_proposal_json(&conversation_id),
    );
    let frame = json!({
        "jsonrpc": "2.0",
        "id": "forged-dispatch",
        "method": "agent.conversation.dispatch",
        "params": {
            "agent": "codex",
            "agentId": "codex",
            "text": "print envelope",
            "streamEvents": true,
            "conversationId": conversation_id,
            "membershipId": agent,
            "continuityKind": "user-posted",
        },
    });
    let request = parse_stdio_rpc_request(&serde_json::to_vec(&frame).unwrap()).unwrap();
    let StdioRpcMethod::Conversation {
        operation, params, ..
    } = request.method
    else {
        panic!("expected a conversation request");
    };
    assert_eq!(operation, "dispatch");
    let handle = runtime.open_turn(&params).unwrap();
    let turn = runtime.turn(&handle).unwrap();
    assert!(!turn.admitted_assistant_turn);
    assert!(turn.continuity_kind.is_none());
    finish_output(&turn, &envelope);
    assert_eq!(
        service.store().runtime_response_mode(&turn.scope).unwrap(),
        None
    );
    assert_eq!(
        visible_text(service.store(), &conversation_id, &turn.scope.event_id),
        envelope
    );
    assert_eq!(
        runtime.public_terminal(&handle).unwrap().1["output"],
        envelope
    );
}
