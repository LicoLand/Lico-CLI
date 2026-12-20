use super::*;

#[test]
fn distinct_completed_reply_after_commentary_becomes_its_own_message_unit() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:one".into(),
                kind: PrincipalKind::Agent,
                display_name: "One".into(),
                agent_id: Some("one".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            "one",
            "",
            "hello",
            Some(&conversation.id),
            Some(&agent.id),
            Some("event:user"),
            None,
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "agent.message.chunk",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {"text": "我会先查一下。"}
            }),
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            2,
            &serde_json::json!({
                "event": "agent.message.completed",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {"text": "我读了近期的主对话，结论如下。"}
            }),
        )
        .unwrap();
    let event = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|candidate| candidate.id == scope.event_id)
        .unwrap();
    let text_parts: Vec<_> = event
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Text)
        .collect();
    assert_eq!(text_parts.len(), 2);
    assert_eq!(text_parts[0].content, "我会先查一下。");
    assert_eq!(text_parts[1].content, "我读了近期的主对话，结论如下。");
    let boundary = event
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Metadata && part.content.contains("messageUnit"))
        .collect::<Vec<_>>();
    assert_eq!(boundary.len(), 1);
    let boundary_ordinal = boundary[0].ordinal;
    assert!(text_parts[0].ordinal < boundary_ordinal);
    assert!(boundary_ordinal < text_parts[1].ordinal);
}

#[test]
fn user_message_projection_does_not_mix_into_agent_event() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:one".into(),
                kind: PrincipalKind::Agent,
                display_name: "One".into(),
                agent_id: Some("one".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let human = conversation.memberships[0].id.clone();
    let user_event = store
        .post_message_with_attachments(&conversation.id, Some(&human), "follow up", None, &[], &[])
        .unwrap()
        .0;
    let scope = store
        .prepare_runtime_dispatch(
            "one",
            "",
            "follow up",
            Some(&conversation.id),
            Some(&agent.id),
            Some(&user_event.id),
            None,
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "agent.message.chunk",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {"messageUnit": "1", "text": "Reply"}
            }),
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            2,
            &serde_json::json!({
                "event": crate::projection::USER_MESSAGE_EVENT_KIND,
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {
                    "text": "follow up",
                    "role": "user",
                    "lifecyclePrefix": ["submitted"]
                }
            }),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({"output": "Reply"}),
            DispatchState::Completed,
            None,
        )
        .unwrap();

    let events = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events;
    let user = events
        .iter()
        .find(|event| event.id == user_event.id)
        .unwrap();
    let assistant = events
        .iter()
        .find(|event| event.id == scope.event_id)
        .unwrap();
    assert_eq!(user.author_membership_id.as_deref(), Some(human.as_str()));
    assert!(user.finalized);
    assert_eq!(user.parts[0].kind, EventPartKind::Text);
    assert_eq!(user.parts[0].content, "follow up");
    assert_eq!(
        assistant.author_membership_id.as_deref(),
        Some(agent.id.as_str())
    );
    assert!(assistant.finalized);
    let assistant_text: String = assistant
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Text)
        .map(|part| part.content.as_str())
        .collect();
    assert_eq!(assistant_text, "Reply");
    assert!(assistant.parts.iter().all(|part| {
        !part
            .content
            .contains(crate::projection::USER_MESSAGE_EVENT_KIND)
            && part.content != "follow up"
    }));
}

#[test]
fn rejoining_member_reuses_the_left_membership_id() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let principal = Principal {
        id: "agent:one".into(),
        kind: PrincipalKind::Agent,
        display_name: "One".into(),
        agent_id: Some("one".into()),
        created_at_unix_ms: 1,
    };
    let first = store
        .add_member(
            &conversation.id,
            principal.clone(),
            MembershipAccess::Member,
        )
        .unwrap();
    store.leave_member(&conversation.id, &first.id).unwrap();
    let second = store
        .add_member(&conversation.id, principal, MembershipAccess::Member)
        .unwrap();
    assert_eq!(second.id, first.id);
    assert_eq!(second.status, MembershipStatus::Active);
    assert_eq!(second.left_at_unix_ms, None);
    let matching = store
        .get(&conversation.id)
        .unwrap()
        .memberships
        .into_iter()
        .filter(|membership| membership.principal.id == "agent:one")
        .collect::<Vec<_>>();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].id, first.id);
}

#[test]
fn v12_collapses_duplicate_left_and_active_memberships() {
    let root = std::env::temp_dir().join(format!("lico-conv-v12-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&root).unwrap();
    let store = ConversationStore::open_for_migration(&root).unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let conversation_id = conversation.id.clone();
    let agent = store
        .add_member(
            &conversation_id,
            Principal {
                id: "agent:one".into(),
                kind: PrincipalKind::Agent,
                display_name: "One".into(),
                agent_id: Some("one".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let leftover_id = format!("membership:{}", Uuid::new_v4());
    store
        .with_connection(|connection| {
            connection.execute("UPDATE schema_meta SET value='11' WHERE key='version'", [])?;
            connection.execute_batch(
                "DROP INDEX IF EXISTS memberships_principal_unique;
                     CREATE UNIQUE INDEX IF NOT EXISTS memberships_active_unique
                       ON memberships(conversation_id, principal_id)
                       WHERE status='active';",
            )?;
            connection.execute(
                "INSERT INTO memberships(
                       id, conversation_id, principal_id, access, status, joined_at, left_at
                     ) VALUES (?1, ?2, 'agent:one', 'member', 'left', 1, 2)",
                params![leftover_id, conversation_id],
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);

    let migrated = ConversationStore::open_for_migration(&root).unwrap();
    assert_eq!(schema_version(&root), CURRENT_SCHEMA_VERSION);
    let matching = migrated
        .get(&conversation_id)
        .unwrap()
        .memberships
        .into_iter()
        .filter(|membership| membership.principal.id == "agent:one")
        .collect::<Vec<_>>();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].id, agent.id);
    assert_eq!(matching[0].status, MembershipStatus::Active);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn completed_snapshot_falls_back_to_terminal_output_without_chunks() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:one".into(),
                kind: PrincipalKind::Agent,
                display_name: "One".into(),
                agent_id: Some("one".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            "one",
            "",
            "hello",
            Some(&conversation.id),
            Some(&agent.id),
            Some("event:user"),
            None,
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "agent.message.completed",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {"text": "Complete"}
            }),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({}),
            DispatchState::Completed,
            None,
        )
        .unwrap();

    let event = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|candidate| candidate.id == scope.event_id)
        .unwrap();
    let text_parts: Vec<_> = event
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Text)
        .collect();
    assert_eq!(text_parts.len(), 1);
    assert_eq!(text_parts[0].content, "Complete");
}

#[test]
fn failed_runtime_terminal_keeps_turn_status_and_skips_generic_failed_frame() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:one".into(),
                kind: PrincipalKind::Agent,
                display_name: "One".into(),
                agent_id: Some("one".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            "one",
            "",
            "hello",
            Some(&conversation.id),
            Some(&agent.id),
            Some("event:user"),
            None,
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "agent.turn.accepted",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {
                    "lifecyclePrefix": ["submitted", "accepted"]
                }
            }),
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            2,
            &serde_json::json!({
                "event": "dispatch.turn.failed",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {
                    "turnStatus": "failed/UsageLimitExceeded",
                    "code": "codex_usage_limit_exceeded"
                }
            }),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({
                "ok": false,
                "turnStatus": "failed/UsageLimitExceeded",
                "error": {
                    "code": "codex_usage_limit_exceeded",
                    "stage": "turn/completed",
                    "component": "native_cli",
                    "retryable": false,
                    "recovery": "select_available_model_or_wait_for_quota_reset",
                    "rootCause": "quota",
                    "turnStatus": "failed/UsageLimitExceeded",
                    "message": "turn-fixture/secret.txt is unreadable"
                }
            }),
            DispatchState::Failed,
            Some("codex_usage_limit_exceeded"),
        )
        .unwrap();
    let event = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|candidate| candidate.id == scope.event_id)
        .unwrap();
    let diagnostics: Vec<_> = event
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Diagnostic)
        .map(|part| part.content.as_str())
        .collect();
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].contains("codex_usage_limit_exceeded"));
    assert!(diagnostics[0].contains("turn/completed"));
    assert!(diagnostics[0].contains("failed/UsageLimitExceeded"));
    assert!(diagnostics[0].contains("native_cli"));
    assert!(diagnostics[0].contains("\"retryable\":false"));
    assert!(diagnostics[0].contains("select_available_model_or_wait_for_quota_reset"));
    assert!(diagnostics[0].contains("\"rootCause\":\"quota\""));
    assert!(!diagnostics[0].contains("secret.txt"));
    assert!(!diagnostics[0].contains("turn-fixture"));
    assert!(!diagnostics.contains(&"runtime diagnostic"));
    assert!(
        event.parts.iter().any(|part| {
            part.kind == EventPartKind::Metadata && part.content.contains("failed")
        })
    );
    assert!(
        event.parts.iter().any(|part| {
            part.kind == EventPartKind::Metadata && part.content.contains("accepted")
        })
    );
}

#[test]
fn terminal_diagnostic_root_cause_is_allow_listed() {
    let carried = runtime_terminal_diagnostic(
        &serde_json::json!({
            "error": {
                "code": "antigravity_hook_receipt_missing",
                "stage": "session/new",
                "rootCause": "env_mismatch",
                "recovery": "subagent_env_mismatch: LicoUp-launched CLI environment differs from user terminal"
            }
        }),
        None,
    );
    assert!(carried.contains("\"rootCause\":\"env_mismatch\""));
    assert!(carried.contains("subagent_env_mismatch"));

    let dropped = runtime_terminal_diagnostic(
        &serde_json::json!({
            "error": {
                "code": "agent_conversation_dispatch_failed",
                "rootCause": "unreviewed-root-cause-text",
                "recovery": "unreviewed-recovery-text"
            }
        }),
        None,
    );
    assert!(!dropped.contains("rootCause"));
    assert!(!dropped.contains("unreviewed"));
}

#[test]
fn permission_denied_frame_projects_typed_diagnostic_json() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:one".into(),
                kind: PrincipalKind::Agent,
                display_name: "One".into(),
                agent_id: Some("one".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            "one",
            "",
            "hello",
            Some(&conversation.id),
            Some(&agent.id),
            Some("event:user"),
            None,
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "permission.denied",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {"text": "permission denied"}
            }),
        )
        .unwrap();
    let event = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|candidate| candidate.id == scope.event_id)
        .unwrap();
    let diagnostics: Vec<_> = event
        .parts
        .iter()
        .filter(|part| part.kind == EventPartKind::Diagnostic)
        .map(|part| part.content.as_str())
        .collect();
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].contains("permission_denied"));
    assert!(!diagnostics.contains(&"permission denied"));
    assert!(!diagnostics.contains(&"runtime diagnostic"));
}

#[test]
fn three_member_tool_error_stays_tool_result_and_skips_terminal_diagnostic() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store
        .create_conversation_with_members(
            "Mesh",
            owner(),
            &[
                (
                    agent("claude-code", "claude-code"),
                    MembershipAccess::Member,
                ),
                (agent("codex", "codex"), MembershipAccess::Member),
                (
                    agent("antigravity", "antigravity"),
                    MembershipAccess::Member,
                ),
            ],
        )
        .unwrap();
    assert_eq!(conversation.memberships.len(), 4);
    let caller = conversation
        .memberships
        .iter()
        .find(|membership| membership.principal.agent_id.as_deref() == Some("claude-code"))
        .unwrap();
    let scope = store
        .prepare_runtime_dispatch(
            "claude-code",
            "",
            "delegate",
            Some(&conversation.id),
            Some(&caller.id),
            Some("event:user"),
            None,
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            1,
            &serde_json::json!({
                "event": "agent.turn.processing",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {
                    "evidenceKind": "tool",
                    "toolName": "lico_subagent_delegate"
                }
            }),
        )
        .unwrap();
    store
        .append_runtime_frame(
            &scope,
            2,
            &serde_json::json!({
                "event": "agent.tool.result",
                "sessionId": "session-1",
                "turnId": "turn-1",
                "payload": {
                    "text": "caller_membership_not_authorized",
                    "toolName": "lico_subagent_delegate",
                    "status": "error"
                }
            }),
        )
        .unwrap();
    store
        .finish_runtime_dispatch(
            &scope,
            &serde_json::json!({
                "ok": false,
                "error": {
                    "code": "claude_code_turn_failed",
                    "stage": "turn/completed"
                }
            }),
            DispatchState::Failed,
            Some("claude_code_turn_failed"),
        )
        .unwrap();
    let event = store
        .page_events(&conversation.id, None, 50)
        .unwrap()
        .events
        .into_iter()
        .find(|candidate| candidate.id == scope.event_id)
        .unwrap();
    assert!(event.parts.iter().any(|part| {
        part.kind == EventPartKind::ToolCall && part.content == "lico_subagent_delegate"
    }));
    assert!(event.parts.iter().any(|part| {
        part.kind == EventPartKind::ToolResult && part.content == "caller_membership_not_authorized"
    }));
    assert!(
        !event
            .parts
            .iter()
            .any(|part| part.kind == EventPartKind::Diagnostic)
    );
    assert!(
        event.parts.iter().any(|part| {
            part.kind == EventPartKind::Metadata && part.content.contains("failed")
        })
    );
}
