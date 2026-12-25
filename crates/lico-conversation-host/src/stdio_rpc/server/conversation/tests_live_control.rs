use super::*;

#[test]
fn reopened_child_work_rejects_stale_control_and_retains_cancel_without_a_transport() {
    use crate::domain::assistant_continuity::ChildControlDisposition;

    let host = AdmittedTurns::new();
    let (conversation_id, owner, agent) = create_designated_group(&host.service, "Child control");
    let (_, child, _) = host.delegate(&conversation_id, &owner, "prepare notes for the trip");
    let child_id = &child.scope.conversation_id;
    let child_member = &child.scope.membership_id;
    let dispatch_id = &child.scope.dispatch_id;
    let relation = host
        .service
        .store()
        .list_child_relations(&conversation_id, None, 8)
        .unwrap()
        .remove(0);
    assert_eq!(&relation.child_conversation_id, child_id);
    host.service.claim_continuity_owner().unwrap();
    host.service.attend_due().unwrap();
    let accepted = lico_conversation::continuity::read_child_work_accepted(
        host.service.store(),
        &conversation_id,
        &relation.goal_id,
        1,
    )
    .unwrap()
    .expect("accepted child work");
    assert_eq!(accepted["dispatchId"].as_str(), Some(dispatch_id.as_str()));
    PersistentConversationRuntime::record_event(
        &child,
        json!({"event":"dispatch.turn.bound","sessionId":"control-session","turnId":"control-turn"}),
    ).unwrap();
    assert!(host.starts.try_recv().is_err());
    let runtime = host.runtime.clone();
    drop(host);

    let reopened = AdmittedTurns::bind(runtime);
    reopened.service.claim_continuity_owner().unwrap();
    reopened.service.attend_due().unwrap();
    assert!(
        reopened.starts.try_recv().is_err(),
        "recovery must not restart child work"
    );
    let runtime = &reopened.runtime;
    assert!(Arc::ptr_eq(&runtime.turn(dispatch_id).unwrap(), &child));
    let host = reopened.service.continuity().unwrap();
    assert_eq!(
        host.steer_admitted_child_follow_up(child_id, child_member, "turn:stale-other", "guidance"),
        ChildControlDisposition::Conflict
    );
    assert_eq!(
        host.cancel_admitted_child_turn(&conversation_id, &agent, dispatch_id),
        ChildControlDisposition::Ordinary
    );
    assert_eq!(
        host.cancel_admitted_child_turn(child_id, &agent, dispatch_id),
        ChildControlDisposition::Conflict
    );
    assert!(!child.cancel_requested.load(Ordering::Acquire));
    let resolved = runtime
        .scoped_control_params(&json!({
            "turnHandle": dispatch_id,
            "conversationId": child_id,
            "sessionId": "foreign-session",
            "turnId": "foreign-turn",
        }))
        .unwrap();
    assert_eq!(resolved["sessionId"], "control-session");
    assert_eq!(resolved["turnId"], "control-turn");
    assert_eq!(
        host.steer_admitted_child_follow_up(child_id, child_member, dispatch_id, "guidance"),
        ChildControlDisposition::Unavailable,
        "an admitted handle alone cannot acknowledge native steering"
    );
    assert_eq!(
        host.cancel_admitted_child_turn(child_id, child_member, dispatch_id),
        ChildControlDisposition::Accepted
    );
    assert!(child.cancel_requested.load(Ordering::Acquire));
    assert!(child.state.lock().unwrap().terminal.is_none());
    runtime.abandon_turn(dispatch_id);
    assert!(runtime.scoped_control_params(&resolved).is_err());
}

#[test]
fn ordinary_question_publishes_only_the_admitted_reply() {
    let host = AdmittedTurns::new();
    let store = host.service.store();
    let (conversation_id, owner, agent) =
        create_designated_group(&host.service, "Ordinary question");
    let reply = "标准正态分布的均值为 0，方差为 1。";
    let envelope = assistant_envelope_json(reply, &question_proposal_json(&conversation_id));
    let (_, turn) = host.post(&conversation_id, &owner, "解释一下正态分布。");
    let settled = host.settle(&turn, &envelope);
    assert_eq!(settled["ok"], true);
    let event = store
        .agent_turn_event_for_dispatch(&conversation_id, &turn.scope.dispatch_id)
        .unwrap()
        .expect("parent turn event");
    assert_eq!(event.author_membership_id.as_deref(), Some(agent.as_str()));
    assert_eq!(visible_text(store, &conversation_id, &event.id), reply);
    assert_eq!(
        store.runtime_response_mode(&turn.scope).unwrap().as_deref(),
        Some(TRUSTED_RESPONSE_MODE_ASSISTANT_TURN),
    );
    assert!(
        store
            .list_child_relations(&conversation_id, None, 8)
            .unwrap()
            .is_empty()
    );
    assert!(host.starts.try_recv().is_err());
    assert_eq!(
        host.runtime.live_message_texts(&turn.scope.dispatch_id),
        [reply]
    );
}

#[test]
fn durable_delegation_applies_private_proposal_once() {
    let host = AdmittedTurns::new();
    let service = &host.service;
    let (conversation_id, owner, agent) = create_designated_group(service, "Durable delegation");
    let reply = "我会在子对话里准备讲义，先把资料边界说清楚。";
    let envelope = assistant_envelope_json(reply, &typed_child_proposal_json(&conversation_id));
    let (posted_id, turn) = host.post(&conversation_id, &owner, "帮我筹备团队分享。");
    let settled = host.settle(&turn, &envelope);
    assert_eq!(settled["causationId"], posted_id);
    assert_eq!(turn.scope.membership_id, agent);
    assert_eq!(
        visible_text(service.store(), &conversation_id, &turn.scope.event_id),
        reply
    );
    service
        .after_runtime_settlement(&conversation_id, &settled)
        .unwrap();
    let relations = service
        .store()
        .list_child_relations(&conversation_id, None, 8)
        .unwrap();
    assert_eq!(relations.len(), 1, "exactly one child card");
    let (child, _) = host.starts.try_recv().unwrap();
    assert_eq!(
        child.scope.conversation_id,
        relations[0].child_conversation_id
    );
    assert!(
        host.starts.try_recv().is_err(),
        "duplicate settlement must not dispatch again"
    );
}

#[test]
fn chunked_envelope_never_publishes_private_text_and_reopens() {
    let root = tempfile::tempdir().unwrap();
    let store = ConversationStore::open(root.path()).unwrap();
    let host = AdmittedTurns::bind(PersistentConversationRuntime::new(store));
    let (conversation_id, owner, _) = create_designated_group(&host.service, "Chunked envelope");
    let reply = "He said \"use {\\\"ok\\\":true}\" then 均值 0.";
    let envelope = assistant_envelope_json(reply, &question_proposal_json(&conversation_id));
    let (_, turn) = host.post(&conversation_id, &owner, "stream the envelope");
    let split = envelope.find("interpretationProposal").unwrap() + 5;
    for chunk in [&envelope[..split], &envelope[split..]] {
        PersistentConversationRuntime::record_event(
            &turn,
            json!({"event":"agent.message.chunk","payload":{"text":chunk}}),
        )
        .unwrap();
    }
    host.settle(&turn, &envelope);
    let event_id = turn.scope.event_id.clone();
    assert_eq!(
        visible_text(host.service.store(), &conversation_id, &event_id),
        reply
    );
    let texts = host.runtime.live_message_texts(&turn.scope.dispatch_id);
    assert_eq!(texts.len(), 3);
    assert!(texts[0].is_empty());
    assert!(texts.iter().all(|text| text.is_empty() || text == reply));
    host.runtime.evict_turn_cache(&turn.scope.dispatch_id);
    let writer = Arc::new(StdioRpcWriter::new(Vec::new()));
    replay_turn(&writer, "attach-chunks", "s", &turn, 0).unwrap();
    let frames = decode_replay_frames(&writer);
    let high_water = host
        .runtime
        .turn_high_water(&turn.scope.dispatch_id)
        .unwrap();
    let terminal = assert_contiguous_store_fallback_replay(&frames, high_water);
    assert_eq!(terminal["result"]["output"], reply);
    let replayed: Vec<_> = frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/event/payload/text")?.as_str())
        .collect();
    assert_eq!(replayed, texts);
    drop(turn);
    drop(host);
    let reopened = ConversationStore::open(root.path()).unwrap();
    assert_eq!(visible_text(&reopened, &conversation_id, &event_id), reply);
}
