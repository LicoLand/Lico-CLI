use super::*;

#[test]
fn persistent_turn_child_work_dispatch_includes_only_granted_source() {
    let host = AdmittedTurns::new();
    let service = &host.service;
    let (conversation_id, owner, _) = create_designated_group(service, "Vertical grants");
    let (secret_id, first) = host.post(
        &conversation_id,
        &owner,
        "OUT-OF-SCOPE-SECRET chitchat only",
    );
    host.settle(
        &first,
        &assistant_envelope_json(
            "Ordinary chitchat.",
            &question_proposal_json(&conversation_id),
        ),
    );

    let (event_id, child, params) = host.delegate(
        &conversation_id,
        &owner,
        "PRODUCTION-GRANT-SENTINEL prepare notes",
    );
    let child_id = &child.scope.conversation_id;
    let child_member = &child.scope.membership_id;
    let grants = list_all_parent_grants(service.store()).unwrap();
    assert!(
        grants.iter().any(|grant| {
            &grant.recipient_conversation_id == child_id
                && &grant.recipient_membership_id == child_member
                && grant
                    .source_refs
                    .iter()
                    .any(|source| source.opaque_id == event_id)
        }),
        "admitted child grant must bind the posted sentinel event"
    );
    assert!(
        !grants.iter().any(|grant| grant
            .source_refs
            .iter()
            .any(|source| source.opaque_id == secret_id)),
        "chitchat without admission must not receive a grant"
    );
    assert!(
        params["text"]
            .as_str()
            .unwrap()
            .contains("PRODUCTION-GRANT-SENTINEL")
    );
    assert!(!params.to_string().contains("OUT-OF-SCOPE-SECRET"));

    PersistentConversationRuntime::record_event(
        &child,
        json!({"event":"dispatch.turn.bound","sessionId":"child-session","turnId":"child-turn"}),
    )
    .unwrap();
    let settled = host.settle(&child, "Child receipt");
    let dispatch_id = settled["dispatchId"].as_str().unwrap();
    assert!(settlement_applied(service.store(), child_id, dispatch_id).unwrap());
    assert_eq!(
        host.runtime.inspect_turn(dispatch_id).unwrap(),
        ("child-session".into(), "child-turn".into())
    );
    let frames = service
        .store()
        .runtime_frames_after(&child.scope, 0, i64::MAX as u64, 64)
        .unwrap();
    assert!(frames.iter().any(|frame| frame["event"] == "dispatch.turn.bound" && frame["turnId"] == "child-turn"));
}
