use super::*;

#[test]
fn impossible_runtime_admission_stops_before_target_effect() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = ProviderId::parse("claude-code").unwrap();
    let target = TargetMembership {
        conversation_id: "conversation:fixture".into(),
        membership_id: "membership:target".into(),
        provider_id: provider.clone(),
        preferred_model: None,
        preferred_reasoning_effort: None,
        preferred_permission_mode: None,
        working_directory: None,
    };
    let app_with = |runtime: FixtureRuntime| {
        let mut registry = AdapterRegistry::empty();
        registry
            .register_pair(
                Arc::new(FixtureCaller {
                    provider: provider.clone(),
                }),
                Arc::new(runtime),
            )
            .unwrap();
        SubagentApplication::new(
            Arc::new(FixtureHost::new(
                ConversationStore::open_in_memory().unwrap(),
                BTreeMap::new(),
            )),
            registry,
            Arc::new(FixtureTargets),
        )
    };

    let mut missing_route = fixture_runtime(provider.clone(), Arc::clone(&calls), None);
    missing_route.execution_admitted = false;
    assert_eq!(
        app_with(missing_route)
            .runtime(&target, Operation::Delegate)
            .err()
            .unwrap()
            .code,
        "provider_not_installed"
    );

    let mut missing_capability = fixture_runtime(provider.clone(), Arc::clone(&calls), None);
    missing_capability.capability_available = false;
    assert_eq!(
        app_with(missing_capability)
            .runtime(&target, Operation::Delegate)
            .err()
            .unwrap()
            .code,
        "subagent_capability_unavailable"
    );

    let empty = SubagentApplication::new(
        Arc::new(FixtureHost::new(
            ConversationStore::open_in_memory().unwrap(),
            BTreeMap::new(),
        )),
        AdapterRegistry::empty(),
        Arc::new(FixtureTargets),
    );
    assert_eq!(
        empty
            .runtime(&target, Operation::Delegate)
            .err()
            .unwrap()
            .code,
        "subagent_adapter_unavailable"
    );

    let admitted = app_with(fixture_runtime(provider.clone(), Arc::clone(&calls), None));
    let unauthenticated = CallerContext {
        provider_id: provider,
        conversation_id: Some(target.conversation_id.clone()),
        membership_id: Some("membership:caller".into()),
        parent_dispatch_id: None,
        prism_run_lineage: None,
        authenticated: false,
    };
    assert_eq!(
        invoke(
            &admitted,
            &unauthenticated,
            "lico_subagent_delegate",
            json!({
                "conversationId": target.conversation_id,
                "membershipId": target.membership_id,
                "prompt": "must not execute"
            }),
        )
        .unwrap_err()
        .code,
        "caller_authentication_required"
    );
    let delegated = CallerContext {
        authenticated: true,
        prism_run_lineage: Some("opaque:1".into()),
        ..unauthenticated
    };
    assert_eq!(
        invoke(
            &admitted,
            &delegated,
            "lico_subagent_delegate",
            json!({"prompt":"work"})
        )
        .unwrap_err()
        .code,
        "prism_scope_denied"
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn unverified_direct_dispatch_records_inbound_claim_and_preserves_native_failure() {
    let store = ConversationStore::open_in_memory().unwrap();
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let members = ["codex", "claude-code", "antigravity"].map(|provider| {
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
        .create_conversation_with_members("Direct", owner, &members)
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
    for provider in ["codex", "claude-code", "antigravity"] {
        let provider_id = ProviderId::parse(provider).unwrap();
        registry
            .register_pair(
                Arc::new(FixtureCaller {
                    provider: provider_id.clone(),
                }),
                Arc::new(FixtureRuntime {
                    readiness: if provider == "claude-code" {
                        unverified(&provider_id)
                    } else {
                        ready(&provider_id)
                    },
                    ..fixture_runtime(
                        provider_id,
                        Arc::clone(&calls),
                        (provider == "claude-code").then(|| store.clone()),
                    )
                    .with_send_failure((provider == "antigravity").then_some(
                        AdapterFailure::retryable(
                            "provider_protocol_unavailable",
                            "protocol/initialize",
                        ),
                    ))
                }),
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
            "conversationId": conversation.id,
            "membershipId": by_provider["claude-code"],
            "prompt": "synthetic bounded work",
            "model": "fixture-model"
        }),
    )
    .unwrap();
    assert_eq!(receipt["accepted"], true);
    assert_eq!(receipt["agentId"], "claude-code");
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "only the selected target runs"
    );
    assert_eq!(
        calls.lock().unwrap()[0],
        receipt["dispatchId"].as_str().unwrap()
    );

    let edge = store
        .subagent_mesh_edge(
            &conversation.id,
            &by_provider["codex"],
            &by_provider["claude-code"],
        )
        .unwrap();
    assert!(edge.inbound_delegate);
    assert_eq!(edge.delegate_outcome.as_deref(), Some("accepted"));
    assert_eq!(edge.claim_state.as_deref(), Some("running"));
    assert_eq!(edge.dispatch_state.as_deref(), Some("accepted"));

    // The fixture turn never settles on its own, so the claim stays running
    // until the canonical dispatch does. Once the delegated PersistentTurn
    // reaches a terminal state, `finish_runtime_dispatch` moves the claim to
    // the matching terminal state in the same transaction; `subagent_claim`
    // is a direct row read that never reconciles, so this assertion proves
    // the eager writeback rather than the lazy reconciler.
    let dispatch_id = receipt["dispatchId"].as_str().unwrap();
    let delegated_event = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|event| {
            event.correlation_id.as_deref() == Some(dispatch_id)
                && event.author_membership_id.as_deref()
                    == Some(by_provider["claude-code"].as_str())
        })
        .unwrap();
    let scope = ConversationRuntimeScope {
        dispatch_id: dispatch_id.to_owned(),
        conversation_id: conversation.id.clone(),
        membership_id: by_provider["claude-code"].clone(),
        event_id: delegated_event.id.clone(),
    };
    store
        .finish_runtime_dispatch(
            &scope,
            &json!({"output": "fixture delegated output"}),
            DispatchState::Completed,
            None,
        )
        .unwrap();
    assert_eq!(
        store.subagent_claim(dispatch_id).unwrap().unwrap().state,
        SubagentDispatchClaimState::Completed
    );

    let calls_before_invalid_request = calls.lock().unwrap().len();
    assert_eq!(
        invoke(
            &app,
            &caller,
            "lico_subagent_delegate",
            json!({
                "conversationId": conversation.id,
                "membershipId": by_provider["claude-code"],
                "prompt": "   "
            }),
        )
        .unwrap_err()
        .code,
        "invalid_request"
    );
    assert_eq!(calls.lock().unwrap().len(), calls_before_invalid_request);

    let failure = invoke(
        &app,
        &caller,
        "lico_subagent_delegate",
        json!({
            "conversationId": conversation.id,
            "membershipId": by_provider["antigravity"],
            "prompt": "synthetic typed failure"
        }),
    )
    .unwrap_err();
    assert_eq!(failure.code, "provider_protocol_unavailable");
    assert_eq!(failure.stage, "protocol/initialize");
    assert!(failure.retryable);
    assert_eq!(failure.recovery, "retry_after_recovery");
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn assistant_execute_replays_settle_a_callback_wait_with_the_master_decision() {
    use crate::domain::workflow_runtime::{
        ActorTurnPort, StrategyPackageImporter, StrategyService, StrategyStore,
        TurnCancelDisposition,
    };

    let root =
        std::env::temp_dir().join(format!("licoup-subagent-callback-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let store = ConversationStore::open(&root).unwrap();
    let conversation = store
        .create_conversation(
            "Group",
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
                id: "agent:codex".into(),
                kind: PrincipalKind::Agent,
                display_name: "Codex".into(),
                agent_id: Some("codex".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let owner_membership_id = conversation
        .memberships
        .iter()
        .find(|candidate| candidate.principal.kind == PrincipalKind::Human)
        .unwrap()
        .id
        .clone();
    let revision = store.get(&conversation.id).unwrap().revision;
    store
        .set_conversation_assistant(
            &conversation.id,
            &owner_membership_id,
            revision,
            Some(&membership.id),
        )
        .unwrap();

    let strategy = StrategyService::from_parts(
        root.clone(),
        StrategyStore::open(&root).unwrap(),
        StrategyPackageImporter::open(&root).unwrap(),
    )
    .with_actor_turn_port(ActorTurnPort {
        open: Arc::new(|_| Ok("dispatch:entry-1".to_owned())),
        run: Arc::new(|_, _| {
            Ok(json!({"ok": true, "output": "done", "nativeSessionId": "session-1"}))
        }),
        cancel: Arc::new(|_| TurnCancelDisposition::NoActiveTurn),
        abandon: Arc::new(|_| {}),
    })
    .with_profile_snapshot_authority(std::sync::Arc::new(Mutex::new(Box::new(ReadyProfiles))));

    let host = Arc::new(StrategyFixtureHost {
        inner: FixtureHost::new(
            store.clone(),
            BTreeMap::from([(membership.id.clone(), ProviderId::parse("codex").unwrap())]),
        ),
        strategy,
    });
    let mut registry = AdapterRegistry::empty();
    let provider_id = ProviderId::parse("codex").unwrap();
    registry
        .register_pair(
            Arc::new(FixtureCaller {
                provider: provider_id.clone(),
            }),
            Arc::new(fixture_runtime(
                provider_id.clone(),
                Arc::new(Mutex::new(Vec::new())),
                None,
            )),
        )
        .unwrap();
    let app = SubagentApplication::new(host, registry, Arc::new(FixtureTargets));
    let caller = CallerContext {
        provider_id,
        conversation_id: Some(conversation.id.clone()),
        membership_id: Some(membership.id.clone()),
        parent_dispatch_id: None,
        prism_run_lineage: None,
        authenticated: true,
    };

    let workflow = json!({
        "schema": "licoup.adaptive-flywheel.workflow.v1",
        "metadata": {"id": "assistant-temporary", "name": "Assistant Callback Graph", "version": "1"},
        "limits": {"maxParallelism": 2, "maxWorksetItems": 16, "maxAttempts": 2},
        "actorSlots": [{"id": "subagent-a", "kind": "actor", "label": "Subagent A", "required": true, "entry": true}],
        "runtimes": [],
        "worksets": [],
        "initial": "running",
        "states": [
            {"id": "running", "kind": "actor", "label": "Running", "binding": "subagent-a"},
            {"id": "done", "kind": "succeed", "label": "Done"},
            {"id": "failed", "kind": "fail", "label": "Failed"}
        ],
        "transitions": [
            {"id": "succeeded", "from": "running", "event": "success", "to": "done", "mode": "callback"},
            {"id": "failed", "from": "running", "event": "failure", "to": "failed"}
        ]
    });
    let request = |idempotency_key: &str| {
        json!({
            "conversationId": conversation.id,
            "membershipId": membership.id,
            "workflow": workflow,
            "bindings": [{
                "slotId": "subagent-a",
                "ordinal": 0,
                "valueId": membership.id,
                "model": "model-a",
                "reasoningEffort": "",
                "revision": 1
            }],
            "input": {"message": "hi"},
            "idempotencyKey": idempotency_key
        })
    };

    // The entry effect completes, the callback edge parks the run, and the
    // execute call returns the pending decision to the MCP master.
    let parked = invoke(
        &app,
        &caller,
        "lico_assistant_workflow_execute",
        request("mcp-callback-1"),
    )
    .unwrap();
    assert_eq!(parked["ok"], true, "{parked}");
    assert_eq!(parked["result"]["status"], "waiting");
    assert_eq!(
        parked["result"]["terminal"]["code"],
        "callback_decision_required"
    );
    assert_eq!(
        parked["result"]["pendingCallbacks"][0]["stateId"],
        json!("running")
    );
    assert_eq!(
        parked["result"]["pendingCallbacks"][0]["stateVisit"],
        json!(1)
    );
    let run_id = parked["result"]["runId"].as_str().unwrap().to_owned();

    // The conversation surface names the MCP answer channel for the master.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let report = loop {
        let found = store
            .page_events(&conversation.id, None, 64)
            .unwrap()
            .events
            .iter()
            .filter_map(|event| {
                event
                    .parts
                    .iter()
                    .filter(|part| part.kind == licoup_conversation::EventPartKind::Metadata)
                    .filter_map(|part| serde_json::from_str::<Value>(&part.content).ok())
                    .find(|content| content["kind"] == json!("strategy-callback-request"))
            })
            .next();
        if let Some(report) = found {
            break report;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the callback request never reached the conversation"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(report["runId"], json!(run_id));
    assert_eq!(report["stateId"], json!("running"));
    assert_eq!(
        report["answerChannel"],
        json!("lico_assistant_workflow_execute")
    );
    assert_eq!(
        report["answerFields"],
        json!(["decision", "callbackStateId", "callbackStateVisit"])
    );

    // Inspect projects the pending wait...
    let inspected = invoke(
        &app,
        &caller,
        "lico_assistant_workflow_inspect",
        json!({"runId": run_id}),
    )
    .unwrap();
    assert_eq!(
        inspected["result"]["pendingCallbacks"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    // ...and the same idempotent execute carries the master decision back in.
    let mut advance = request("mcp-callback-1");
    advance["decision"] = json!("advance");
    advance["callbackStateId"] = json!("running");
    advance["callbackStateVisit"] = json!(1);
    let advanced = invoke(&app, &caller, "lico_assistant_workflow_execute", advance).unwrap();
    assert_eq!(advanced["ok"], true, "{advanced}");
    assert_eq!(advanced["result"]["terminal"]["status"], "completed");
    assert_eq!(advanced["result"]["runId"], json!(run_id));
    let inspected = invoke(
        &app,
        &caller,
        "lico_assistant_workflow_inspect",
        json!({"runId": run_id}),
    )
    .unwrap();
    assert_eq!(
        inspected["result"]["pendingCallbacks"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "the decided wait is cleared"
    );

    // A replayed decision is stale and never double-enters the target.
    let mut stale = request("mcp-callback-1");
    stale["decision"] = json!("advance");
    stale["callbackStateId"] = json!("running");
    stale["callbackStateVisit"] = json!(1);
    let stale = invoke(&app, &caller, "lico_assistant_workflow_execute", stale).unwrap();
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(stale["error"]["code"], "callback_stale");

    // Terminate delegates to the existing cancel semantics.
    let parked = invoke(
        &app,
        &caller,
        "lico_assistant_workflow_execute",
        request("mcp-callback-2"),
    )
    .unwrap();
    assert_eq!(parked["result"]["status"], "waiting");
    let mut terminate = request("mcp-callback-2");
    terminate["decision"] = json!("terminate");
    terminate["callbackStateId"] = json!("running");
    terminate["callbackStateVisit"] = json!(1);
    let terminated = invoke(&app, &caller, "lico_assistant_workflow_execute", terminate).unwrap();
    assert_eq!(terminated["ok"], true, "{terminated}");
    assert_eq!(terminated["result"]["terminal"]["status"], "cancelled");

    drop(app);
    for _ in 0..100 {
        if std::fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn self_call_records_rejected_inbound_without_a_claim() {
    let store = ConversationStore::open_in_memory().unwrap();
    let owner = Principal {
        id: "human:owner".into(),
        kind: PrincipalKind::Human,
        display_name: "Owner".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let conversation = store
        .create_conversation_with_members(
            "Self",
            owner,
            &[(
                Principal {
                    id: "agent:codex".into(),
                    kind: PrincipalKind::Agent,
                    display_name: "Codex".into(),
                    agent_id: Some("codex".into()),
                    created_at_unix_ms: 1,
                },
                MembershipAccess::Member,
            )],
        )
        .unwrap();
    let membership = conversation
        .memberships
        .iter()
        .find(|membership| membership.principal.agent_id.as_deref() == Some("codex"))
        .unwrap()
        .id
        .clone();
    let host = Arc::new(FixtureHost::new(
        store.clone(),
        BTreeMap::from([(membership.clone(), ProviderId::parse("codex").unwrap())]),
    ));
    let mut registry = AdapterRegistry::empty();
    let provider_id = ProviderId::parse("codex").unwrap();
    registry
        .register_pair(
            Arc::new(FixtureCaller {
                provider: provider_id.clone(),
            }),
            Arc::new(fixture_runtime(
                provider_id.clone(),
                Arc::new(Mutex::new(Vec::new())),
                None,
            )),
        )
        .unwrap();
    let app = SubagentApplication::new(host, registry, Arc::new(FixtureTargets));
    let caller = CallerContext {
        provider_id,
        conversation_id: Some(conversation.id.clone()),
        membership_id: Some(membership.clone()),
        parent_dispatch_id: None,
        prism_run_lineage: None,
        authenticated: true,
    };
    assert_eq!(
        invoke(
            &app,
            &caller,
            "lico_subagent_delegate",
            json!({
                "conversationId": conversation.id,
                "membershipId": membership,
                "prompt": "synthetic self call"
            }),
        )
        .unwrap_err()
        .code,
        "subagent_self_call_rejected"
    );
    let edge = store
        .subagent_mesh_edge(&conversation.id, &membership, &membership)
        .unwrap();
    assert!(edge.inbound_delegate);
    assert_eq!(
        edge.delegate_outcome.as_deref(),
        Some("subagent_self_call_rejected")
    );
    assert_eq!(edge.claim_state, None);
}
