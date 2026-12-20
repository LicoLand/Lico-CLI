use super::*;

#[test]
fn session_bound_delegate_accepts_agent_and_prompt() {
    let store = ConversationStore::open_in_memory().unwrap();
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let members = ["codex", "claude-code"].map(|provider| {
        (
            Principal {
                id: format!("agent:{provider}"),
                kind: PrincipalKind::Agent,
                display_name: provider.into(),
                agent_id: Some(provider.into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
    });
    let conversation = store
        .create_conversation_with_members("Session", owner, &members)
        .unwrap();
    let by_provider = conversation
        .memberships
        .iter()
        .filter_map(|membership| {
            membership
                .principal
                .agent_id
                .as_deref()
                .map(|provider| (provider.to_owned(), membership.id.clone()))
        })
        .collect::<BTreeMap<_, _>>();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let host = Arc::new(FixtureHost::new(
        store.clone(),
        by_provider
            .iter()
            .map(|(provider, membership)| {
                (
                    membership.clone(),
                    ProviderId::parse(provider.clone()).unwrap(),
                )
            })
            .collect(),
    ));
    let mut registry = AdapterRegistry::empty();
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
    let app = SubagentApplication::new(host, registry, Arc::new(FixtureTargets));
    let caller = CallerContext {
        provider_id: ProviderId::parse("codex").unwrap(),
        conversation_id: Some(conversation.id.clone()),
        membership_id: Some(by_provider["codex"].clone()),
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
            "prompt": "bounded task from session"
        }),
    )
    .unwrap();
    assert_eq!(receipt["accepted"], true);
    assert_eq!(receipt["agentId"], "claude-code");
    assert_eq!(receipt["membershipId"], by_provider["claude-code"]);
    assert_eq!(calls.lock().unwrap().len(), 1);

    let missing = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "agent": "unknown",
            "prompt": "no seat"
        }),
    )
    .unwrap_err();
    assert_eq!(missing.code, "subagent_target_seat_missing");
    assert!(missing.retryable);
    assert_eq!(missing.stage, "conversation/authorize");

    let no_target = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "prompt": "no seat selector"
        }),
    )
    .unwrap_err();
    assert_eq!(no_target.code, "subagent_target_seat_missing");
    assert!(no_target.retryable);
}

#[test]
#[cfg(unix)]
fn test_subagent_workspace_isolation_facts() {
    let isolation = SubagentWorkspaceIsolation::new("/abs/workspace/path").unwrap();
    assert_eq!(isolation.working_directory, "/abs/workspace/path");
    // Explicit assertion: cwd isolation is NOT isolation of quota, database, generated dirs, or tool effects
    assert!(!isolation.isolates_quota);
    assert!(!isolation.isolates_database);
    assert!(!isolation.isolates_generated_dirs);
    assert!(!isolation.isolates_tool_effects);
    isolation.assert_unisolated_invariants();

    let json_repr = serde_json::to_value(&isolation).unwrap();
    assert_eq!(json_repr["isolatesQuota"], false);
    assert_eq!(json_repr["isolatesDatabase"], false);
    assert_eq!(json_repr["isolatesGeneratedDirs"], false);
    assert_eq!(json_repr["isolatesToolEffects"], false);
}

#[test]
fn test_subagent_continuity_modes_rebuild_not_exact_restore() {
    // Only ExactResume represents exact restore; Fork, Rehydrate, and Rebuild do not.
    assert!(SubagentContinuityMode::ExactResume.is_exact_restore());
    assert!(!SubagentContinuityMode::Fork.is_exact_restore());
    assert!(!SubagentContinuityMode::Rehydrate.is_exact_restore());
    assert!(!SubagentContinuityMode::Rebuild.is_exact_restore());

    let capabilities = SubagentExtendedCapabilities {
        exact_resume: true,
        fork: false,
        rehydrate: false,
        rebuild: true,
    };
    assert!(
        capabilities
            .validate_mode(SubagentContinuityMode::ExactResume)
            .is_ok()
    );
    assert_eq!(
        capabilities
            .validate_mode(SubagentContinuityMode::Fork)
            .unwrap_err()
            .code,
        "subagent_fork_unavailable"
    );
    assert_eq!(
        capabilities
            .validate_mode(SubagentContinuityMode::Rehydrate)
            .unwrap_err()
            .code,
        "subagent_rehydrate_unavailable"
    );
    // Rebuild is always supported as a fallback, but is NOT exact restore
    assert!(
        capabilities
            .validate_mode(SubagentContinuityMode::Rebuild)
            .is_ok()
    );
}

#[test]
fn test_resume_working_directory_verification_rules() {
    // 1. None requested, none recorded => Ok(None)
    assert_eq!(verify_resume_working_directory(None, None).unwrap(), None);

    // 2. None requested, recorded present => Ok(Some(recorded)) [inherits recorded cwd]
    assert_eq!(
        verify_resume_working_directory(None, Some("/repo/base")).unwrap(),
        Some("/repo/base".to_string())
    );

    // 3. Requested matches recorded => Ok(Some(recorded))
    assert_eq!(
        verify_resume_working_directory(Some("/repo/base"), Some("/repo/base")).unwrap(),
        Some("/repo/base".to_string())
    );

    // 4. Requested differs from recorded => Err(conversation_working_directory_mismatch)
    let mismatch =
        verify_resume_working_directory(Some("/repo/other"), Some("/repo/base")).unwrap_err();
    assert_eq!(mismatch.code, "conversation_working_directory_mismatch");

    // 5. Requested present, but none was recorded => Err(conversation_working_directory_mismatch)
    let new_binding = verify_resume_working_directory(Some("/repo/other"), None).unwrap_err();
    assert_eq!(new_binding.code, "conversation_working_directory_mismatch");
}

#[test]
#[cfg(unix)]
fn test_atomic_admission_binds_member_profile_and_cwd_together() {
    let store = ConversationStore::open_in_memory().unwrap();
    let (conversation, by_provider) = create_test_conversation(&store, &["codex"]);
    let caller_member_id = by_provider["codex"].clone();

    let host = Arc::new(FixtureHost::new(
        store.clone(),
        BTreeMap::from([(
            caller_member_id.clone(),
            ProviderId::parse("codex").unwrap(),
        )]),
    ));

    let mut registry = AdapterRegistry::empty();
    let calls = Arc::new(Mutex::new(Vec::new()));
    for provider in ["codex", "antigravity"] {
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

    // Before delegation: "antigravity" has no seat in the conversation
    assert!(
        host.target_membership_by_agent(&conversation.id, "antigravity")
            .is_err()
    );

    // Delegate to unseated agent "antigravity" with explicit cwd, model, and reasoning effort
    let receipt = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "agent": "antigravity",
            "prompt": "run task with cwd and model",
            "workingDirectory": "/var/tmp/project",
            "model": "gemini-ultra",
            "reasoningEffort": "high"
        }),
    )
    .unwrap();
    assert_eq!(receipt["accepted"], true);
    assert_eq!(receipt["agentId"], "antigravity");

    // Verify target membership was atomically admitted into host with all attributes
    let target = host
        .target_membership_by_agent(&conversation.id, "antigravity")
        .unwrap();
    assert_eq!(target.provider_id.as_str(), "antigravity");
    assert_eq!(target.preferred_model.as_deref(), Some("gemini-ultra"));
    assert_eq!(target.preferred_reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        target.working_directory.as_deref(),
        Some("/var/tmp/project")
    );
}

#[test]
#[cfg(unix)]
fn test_atomic_admission_failure_rolls_back_and_leaves_no_half_member() {
    let store = ConversationStore::open_in_memory().unwrap();
    let (conversation, by_provider) = create_test_conversation(&store, &["codex"]);
    let caller_member_id = by_provider["codex"].clone();

    let host = Arc::new(FixtureHost::new(
        store.clone(),
        BTreeMap::from([(
            caller_member_id.clone(),
            ProviderId::parse("codex").unwrap(),
        )]),
    ));

    let mut registry = AdapterRegistry::empty();
    let calls = Arc::new(Mutex::new(Vec::new()));
    for provider in ["codex", "antigravity"] {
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

    // Case 1: Profile binding failure causes complete atomic rollback
    host.simulate_profile_failure
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "agent": "antigravity",
            "prompt": "run task",
            "workingDirectory": "/var/tmp/project",
            "model": "gemini-ultra"
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, "subagent_profile_binding_failed");

    // Assert NO half-member remains in host
    assert!(host.dynamic_providers.lock().unwrap().is_empty());
    assert!(host.profiles.lock().unwrap().is_empty());
    assert!(host.working_directories.lock().unwrap().is_empty());
    assert_eq!(
        host.target_membership_by_agent(&conversation.id, "antigravity")
            .unwrap_err()
            .code,
        "subagent_target_seat_missing"
    );

    // Case 2: CWD binding failure causes complete atomic rollback
    host.simulate_profile_failure
        .store(false, std::sync::atomic::Ordering::SeqCst);
    host.simulate_cwd_failure
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "agent": "antigravity",
            "prompt": "run task",
            "workingDirectory": "/var/tmp/project",
            "model": "gemini-ultra"
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, "subagent_cwd_binding_failed");

    // Assert NO half-member, orphan profile, or leaked cwd remains
    assert!(host.dynamic_providers.lock().unwrap().is_empty());
    assert!(host.profiles.lock().unwrap().is_empty());
    assert!(host.working_directories.lock().unwrap().is_empty());
    assert_eq!(
        host.target_membership_by_agent(&conversation.id, "antigravity")
            .unwrap_err()
            .code,
        "subagent_target_seat_missing"
    );
}

#[test]
#[cfg(unix)]
fn test_resume_rejects_conflicting_working_directory_end_to_end() {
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
    // Pre-record working directory for the target member
    host.working_directories.lock().unwrap().insert(
        target_member_id.clone(),
        "/var/tmp/workspace-original".into(),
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

    // Attempting to continue with a DIFFERENT working directory must be rejected
    let mismatch_err = invoke(
        &app,
        &caller,
        "lico_subagent_continue",
        json!({
            "agent": "claude-code",
            "prompt": "continue with different cwd",
            "workingDirectory": "/var/tmp/workspace-conflicting"
        }),
    )
    .unwrap_err();
    assert_eq!(mismatch_err.code, "conversation_working_directory_mismatch");
    // No dispatch calls were made to runtime
    assert_eq!(calls.lock().unwrap().len(), 0);
}

#[test]
fn test_resume_inherits_recorded_working_directory_end_to_end() {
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
    host.working_directories.lock().unwrap().insert(
        target_member_id.clone(),
        "/var/tmp/workspace-original".into(),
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

    // Continuing with NO workingDirectory inherits the recorded working directory
    let receipt = invoke(
        &app,
        &caller,
        "lico_subagent_continue",
        json!({
            "agent": "claude-code",
            "prompt": "continue with inherited cwd"
        }),
    )
    .unwrap();
    assert_eq!(receipt["accepted"], true);
    assert_eq!(calls.lock().unwrap().len(), 1);

    // Verify latest resume binding in host holds the inherited working directory
    let binding = host
        .latest_resume_binding(&conversation.id, &target_member_id)
        .unwrap();
    assert_eq!(
        binding.working_directory(),
        Some("/var/tmp/workspace-original")
    );
}

#[test]
fn test_relative_working_directory_rejected() {
    let store = ConversationStore::open_in_memory().unwrap();
    let (conversation, by_provider) = create_test_conversation(&store, &["codex"]);
    let caller_member_id = by_provider["codex"].clone();

    let host = Arc::new(FixtureHost::new(
        store.clone(),
        BTreeMap::from([(
            caller_member_id.clone(),
            ProviderId::parse("codex").unwrap(),
        )]),
    ));
    let registry = AdapterRegistry::empty();
    let app = SubagentApplication::new(host, registry, Arc::new(FixtureTargets));
    let caller = CallerContext {
        provider_id: ProviderId::parse("codex").unwrap(),
        conversation_id: Some(conversation.id.clone()),
        membership_id: Some(caller_member_id),
        parent_dispatch_id: None,
        prism_run_lineage: None,
        authenticated: true,
    };

    let err = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "agent": "claude-code",
            "prompt": "task",
            "workingDirectory": "relative/path"
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_working_directory");
}

#[test]
fn test_continue_to_unseated_agent_does_not_auto_admit() {
    let store = ConversationStore::open_in_memory().unwrap();
    let (conversation, by_provider) = create_test_conversation(&store, &["codex"]);
    let caller_member_id = by_provider["codex"].clone();

    let host = Arc::new(FixtureHost::new(
        store.clone(),
        BTreeMap::from([(
            caller_member_id.clone(),
            ProviderId::parse("codex").unwrap(),
        )]),
    ));

    let mut registry = AdapterRegistry::empty();
    let calls = Arc::new(Mutex::new(Vec::new()));
    for provider in ["codex", "antigravity"] {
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

    // "antigravity" is probe-able inventory but holds no seat: a continue has
    // no native session to resume and must not admit one as a side effect.
    let err = invoke(
        &app,
        &caller,
        "lico_subagent_continue",
        json!({
            "agent": "antigravity",
            "prompt": "continue task"
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, "subagent_target_seat_missing");
    assert!(
        host.target_membership_by_agent(&conversation.id, "antigravity")
            .is_err()
    );
    assert!(host.dynamic_providers.lock().unwrap().is_empty());
    assert_eq!(calls.lock().unwrap().len(), 0);
}
