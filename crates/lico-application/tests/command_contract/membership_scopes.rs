use super::*;

#[test]
fn a_membership_cannot_dispatch_into_another_conversation() {
    // The native tool accepts an optional conversationId and rejects a mismatch
    // with subagent_cross_conversation_rejected. The facade must refuse the same
    // thing before verification, so neither interface can reach a port with a
    // cross-conversation dispatch.
    let (facade, ports) = facade(false);
    let claim = ActorClaim::membership("codex", "conversation:one", "membership:codex");
    let command = ApplicationCommand::Subagent(SubagentCommand::Delegate(DispatchRequest {
        conversation_id: Some("conversation:two".into()),
        agent_id: Some("claude-code".into()),
        prompt: "work elsewhere".into(),
        ..DispatchRequest::default()
    }));

    let failure = facade
        .execute(&claim, &command)
        .expect_err("must be refused");
    assert_eq!(failure.code, "actor_conversation_mismatch");
    assert!(
        ports.calls().is_empty(),
        "binding is decided before verification"
    );
}

#[test]
fn a_membership_dispatch_into_its_own_conversation_is_allowed() {
    let (facade, _) = facade(false);
    let claim = ActorClaim::membership("codex", "conversation:one", "membership:codex");
    let command = ApplicationCommand::Subagent(SubagentCommand::Delegate(DispatchRequest {
        conversation_id: Some("conversation:one".into()),
        agent_id: Some("claude-code".into()),
        prompt: "review the diff".into(),
        ..DispatchRequest::default()
    }));

    assert!(facade.execute(&claim, &command).is_ok());
}

#[test]
fn a_working_directory_is_judged_by_the_platforms_own_rule() {
    // A Unix-shaped `starts_with('/')` check would reject every Windows path;
    // the native dispatch path uses the platform rule, so this must too.
    let absolute = std::env::temp_dir()
        .join("licoup-contract-workspace")
        .to_string_lossy()
        .into_owned();
    assert!(
        ApplicationCommand::Subagent(SubagentCommand::Delegate(DispatchRequest {
            agent_id: Some("codex".into()),
            prompt: "work".into(),
            working_directory: Some(absolute),
            ..DispatchRequest::default()
        }))
        .validate()
        .is_ok(),
        "an absolute platform-native path must be accepted"
    );

    let relative = ApplicationCommand::Subagent(SubagentCommand::Delegate(DispatchRequest {
        agent_id: Some("codex".into()),
        prompt: "work".into(),
        working_directory: Some("workspace".into()),
        ..DispatchRequest::default()
    }));
    assert_eq!(
        relative
            .validate()
            .expect_err("relative must be refused")
            .field
            .as_deref(),
        Some("working_directory")
    );
}

#[test]
fn a_read_returns_a_payload_without_claiming_a_live_operation() {
    let (facade, _) = facade(false);
    let claim = ActorClaim::local_admin("membership:owner");
    let command = ApplicationCommand::Conversation(ConversationCommand::List {
        include_archived: false,
    });

    let outcome = facade.execute(&claim, &command).expect("read");
    assert!(!outcome.is_live(), "a read has no live identity to follow");
    assert!(!outcome.payload.is_null(), "a read carries its payload");
}
