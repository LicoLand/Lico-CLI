use super::*;

#[test]
#[cfg(unix)]
fn test_delegate_records_cwd_without_replacing_native_session_identity() {
    let store = ConversationStore::open_in_memory().unwrap();
    let (conversation, by_provider) = create_test_conversation(&store, &["codex", "claude-code"]);
    let caller_member_id = by_provider["codex"].clone();
    let target_member_id = by_provider["claude-code"].clone();

    let host = Arc::new(FixtureHost::new(
        store.clone(),
        BTreeMap::from([
            (
                caller_member_id.clone(),
                ProviderId::parse("codex").unwrap(),
            ),
            (
                target_member_id.clone(),
                ProviderId::parse("claude-code").unwrap(),
            ),
        ]),
    ));
    // The member already holds a durable native session identity.
    host.runtime_session_ids.lock().unwrap().insert(
        target_member_id.clone(),
        "native-session-claude-code".to_owned(),
    );

    let mut registry = AdapterRegistry::empty();
    let calls = Arc::new(Mutex::new(Vec::new()));
    for provider in ["codex", "claude-code"] {
        let provider_id = ProviderId::parse(provider).unwrap();
        registry
            .register_pair(
                Arc::new(FixtureCaller {
                    provider: provider_id.clone(),
                }),
                Arc::new(fixture_runtime(provider_id, Arc::clone(&calls), None)),
            )
            .unwrap();
    }

    let app = SubagentApplication::new(host.clone(), registry, Arc::new(FixtureTargets));
    let caller = CallerContext {
        provider_id: ProviderId::parse("codex").unwrap(),
        conversation_id: Some(conversation.id.clone()),
        membership_id: Some(caller_member_id),
        parent_dispatch_id: None,
        prism_run_lineage: None,
        authenticated: true,
    };

    let receipt = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "agent": "claude-code",
            "prompt": "run task in workspace",
            "workingDirectory": "/var/tmp/workspace-delegated"
        }),
    )
    .unwrap();
    assert_eq!(receipt["accepted"], true);
    let dispatch_id = receipt["dispatchId"].as_str().unwrap().to_owned();

    // The effective cwd is recorded, but the dispatch claim id never replaces
    // the native session identity used for exact resume.
    let binding = host
        .latest_resume_binding(&conversation.id, &target_member_id)
        .unwrap();
    assert_eq!(
        binding.working_directory(),
        Some("/var/tmp/workspace-delegated")
    );
    assert_eq!(binding.native_session_id(), "native-session-claude-code");
    assert_ne!(binding.native_session_id(), dispatch_id);
}
