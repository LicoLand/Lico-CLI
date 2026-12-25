use super::*;

#[test]
fn creates_initial_group_memberships_atomically() {
    let store = ConversationStore::open_in_memory().unwrap();
    let agent = |id: &str| Principal {
        id: format!("agent:{id}"),
        kind: PrincipalKind::Agent,
        display_name: id.to_owned(),
        agent_id: Some(id.to_owned()),
        created_at_unix_ms: 1,
    };
    let conversation = store
        .create_conversation_with_members(
            "Group",
            owner(),
            &[(agent("one"), MembershipAccess::Member)],
        )
        .unwrap();

    assert!(conversation.is_group);
    assert_eq!(conversation.memberships.len(), 2);
    assert_eq!(conversation.event_count, 1);
    assert_eq!(store.list(false).unwrap()[0].membership_count, 2);

    assert!(
        store
            .create_conversation_with_members("Empty", owner(), &[])
            .is_err()
    );

    let failure = store.create_conversation_with_members(
        "Invalid",
        owner(),
        &[
            (agent("duplicate"), MembershipAccess::Member),
            (agent("duplicate"), MembershipAccess::Member),
        ],
    );
    assert!(failure.is_err());
    assert_eq!(store.list(false).unwrap().len(), 1);
}

#[test]
fn list_summaries_carry_member_agent_ids_and_local_owner() {
    let store = ConversationStore::open_in_memory().unwrap();
    let agent = |id: &str| Principal {
        id: format!("agent:{id}"),
        kind: PrincipalKind::Agent,
        display_name: id.to_owned(),
        agent_id: Some(id.to_owned()),
        created_at_unix_ms: 1,
    };
    let group = store
        .create_conversation_with_members(
            "Mosaic",
            owner(),
            &[
                (agent("one"), MembershipAccess::Member),
                (agent("two"), MembershipAccess::Member),
            ],
        )
        .unwrap();
    // A direct conversation without an agent member still lists; its
    // member id list stays empty.
    store.create_conversation("Direct", owner()).unwrap();

    let summaries = store.list(false).unwrap();
    let group_summary = summaries
        .iter()
        .find(|summary| summary.id == group.id)
        .unwrap();
    assert_eq!(group_summary.member_agent_ids, ["one", "two"]);
    assert!(group_summary.has_local_owner);
    let direct = summaries
        .iter()
        .find(|summary| summary.id != group.id)
        .unwrap();
    assert!(direct.member_agent_ids.is_empty());
    assert!(direct.has_local_owner);
}

#[test]
fn schema_upgrade_recovers_existing_multi_member_groups() {
    let store = ConversationStore::open_in_memory().unwrap();
    let agent = |id: &str| Principal {
        id: format!("agent:{id}"),
        kind: PrincipalKind::Agent,
        display_name: id.to_owned(),
        agent_id: Some(id.to_owned()),
        created_at_unix_ms: 1,
    };
    let conversation = store
        .create_conversation_with_members(
            "Existing group",
            owner(),
            &[
                (agent("one"), MembershipAccess::Member),
                (agent("two"), MembershipAccess::Member),
            ],
        )
        .unwrap();
    store
        .with_connection(|connection| {
            connection.execute(
                "UPDATE conversations SET is_group=0 WHERE id=?1",
                params![conversation.id],
            )?;
            initialize_schema(connection)
        })
        .unwrap();

    assert!(store.get(&conversation.id).unwrap().is_group);
}

#[test]
fn structured_mentions_are_exact_deduplicated_direct_turns() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let first = store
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
    let second = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:two".into(),
                kind: PrincipalKind::Agent,
                display_name: "Two".into(),
                agent_id: Some("two".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let event = store
        .append_event(
            &conversation.id,
            None,
            EventKind::Message,
            &[NewEventPart {
                id: String::new(),
                kind: EventPartKind::Text,
                content: "Names in text are not authority".into(),
            }],
            None,
            None,
            true,
        )
        .unwrap();
    let turns = store
        .enqueue_mention_turns(
            &conversation.id,
            &event.id,
            &[first.id.clone(), first.id.clone(), second.id.clone()],
        )
        .unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].membership_id, first.id);
    assert_eq!(turns[1].membership_id, second.id);
}

#[test]
fn message_and_mentions_commit_together_and_only_pending_turns_are_claimable() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:claim".into(),
                kind: PrincipalKind::Agent,
                display_name: "Claim".into(),
                agent_id: Some("claim".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let owner_id = store
        .get(&conversation.id)
        .unwrap()
        .memberships
        .into_iter()
        .find(|membership| membership.principal.kind == PrincipalKind::Human)
        .unwrap()
        .id;

    let (event, turns) = store
        .post_message_with_mentions(
            &conversation.id,
            Some(&owner_id),
            "run once",
            None,
            &[agent.id],
        )
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert!(
        store
            .page_events(&conversation.id, None, 50)
            .unwrap()
            .events
            .iter()
            .any(|candidate| candidate.id == event.id)
    );

    let claimed = store.claim_direct_turn(&turns[0].id).unwrap().unwrap();
    assert_eq!(claimed.turn.state, TurnState::Claimed);
    assert!(store.claim_direct_turn(&turns[0].id).unwrap().is_none());
    assert!(store.mark_direct_turn_running(&turns[0].id).unwrap());
    assert!(store.claim_direct_turn(&turns[0].id).unwrap().is_none());
    assert!(!store.mark_direct_turn_running(&turns[0].id).unwrap());
    assert_eq!(
        store.direct_turn(&turns[0].id).unwrap().state,
        TurnState::Running
    );
}

#[test]
fn access_changes_preserve_an_owner_and_finalized_events_are_immutable() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:owner".into(),
                kind: PrincipalKind::Agent,
                display_name: "Owner Agent".into(),
                agent_id: Some("owner".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    assert_eq!(
        store
            .set_member_access(&conversation.id, &agent.id, MembershipAccess::Owner)
            .unwrap()
            .access,
        MembershipAccess::Owner
    );
    let local_owner = store
        .get(&conversation.id)
        .unwrap()
        .memberships
        .into_iter()
        .find(|membership| membership.principal.id == "human:local")
        .unwrap();
    store
        .set_member_access(&conversation.id, &local_owner.id, MembershipAccess::Member)
        .unwrap();
    assert_eq!(
        store
            .set_member_access(&conversation.id, &agent.id, MembershipAccess::Member)
            .unwrap_err()
            .to_string(),
        "conversation_requires_owner"
    );

    let event = store
        .append_event(
            &conversation.id,
            Some(&agent.id),
            EventKind::Message,
            &[],
            None,
            None,
            false,
        )
        .unwrap();
    store
        .append_event_part(
            &event.id,
            NewEventPart {
                id: String::new(),
                kind: EventPartKind::Text,
                content: "streamed".into(),
            },
        )
        .unwrap();
    store.finalize_event(&event.id).unwrap();
    assert_eq!(
        store
            .append_event_part(
                &event.id,
                NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: "late".into(),
                },
            )
            .unwrap_err()
            .to_string(),
        "event_already_finalized"
    );
}

#[test]
fn event_pages_are_bounded_and_search_uses_persisted_parts() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    for index in 0..105 {
        store
            .append_event(
                &conversation.id,
                None,
                EventKind::Message,
                &[NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: format!("event {index} searchable-token"),
                }],
                None,
                None,
                true,
            )
            .unwrap();
    }
    let first = store
        .page_events(&conversation.id, None, usize::MAX)
        .unwrap();
    assert_eq!(first.events.len(), MAX_EVENT_PAGE_SIZE);
    assert_eq!(first.total_count, 105);
    let second = store
        .page_events(
            &conversation.id,
            first.next_cursor.and_then(|value| value.parse().ok()),
            DEFAULT_EVENT_PAGE_SIZE,
        )
        .unwrap();
    assert_eq!(second.events.len(), 5);
    assert_eq!(store.search("searchable-token", 1).unwrap().len(), 1);
}

#[test]
fn event_pages_use_retained_sequence_anchors_for_latest_older_and_tail() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Sparse pages", owner()).unwrap();
    let append = || {
        store
            .append_event(
                &conversation.id,
                None,
                EventKind::Message,
                &[NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: "retained complete content".into(),
                }],
                None,
                None,
                true,
            )
            .unwrap()
    };
    for _ in 0..65 {
        append();
    }
    store
        .with_connection(|connection| {
            connection.execute(
                "DELETE FROM events WHERE conversation_id=?1 AND sequence % 3 = 0",
                [&conversation.id],
            )?;
            Ok(())
        })
        .unwrap();
    let retained: Vec<i64> = (1..=65).filter(|sequence| sequence % 3 != 0).collect();
    let mut position = EventPagePosition::Latest;
    let mut recovered = Vec::new();
    let mut end = retained.len();
    let mut latest_cursor = None;
    loop {
        let page = store
            .page_events_window(&conversation.id, position, DEFAULT_EVENT_PAGE_SIZE)
            .unwrap();
        let sequences: Vec<_> = page.events.iter().map(|event| event.sequence).collect();
        let start = end.saturating_sub(20);
        assert_eq!(sequences, retained[start..end]);
        assert_eq!(page.total_count, retained.len() as i64);
        assert_eq!(page.next_cursor, sequences.last().map(ToString::to_string));
        assert_eq!(page.has_earlier, start > 0);
        assert!(page.events.iter().all(|event| {
            event.parts.len() == 1 && event.parts[0].content == "retained complete content"
        }));
        if latest_cursor.is_none() {
            latest_cursor = page.next_cursor.clone();
        }
        recovered.splice(0..0, sequences);
        let Some(before) = page.next_before_sequence else {
            assert!(!page.has_earlier);
            break;
        };
        assert_eq!(before, retained[start]);
        position = EventPagePosition::Before(before);
        end = start;
    }
    assert_eq!(recovered, retained);

    // A deleted anchor is still a valid exclusive sequence boundary.
    let page = store
        .page_events_window(&conversation.id, EventPagePosition::Before(36), 20)
        .unwrap();
    assert_eq!(page.events.len(), 20);
    assert_eq!(page.events.last().unwrap().sequence, 35);

    let appended = [append(), append()];
    let tail = store
        .page_events(
            &conversation.id,
            latest_cursor.and_then(|cursor| cursor.parse().ok()),
            20,
        )
        .unwrap();
    assert_eq!(
        tail.events
            .iter()
            .map(|event| &event.id)
            .collect::<Vec<_>>(),
        appended.iter().map(|event| &event.id).collect::<Vec<_>>()
    );
    assert_eq!(tail.total_count, retained.len() as i64 + 2);
    assert!(tail.has_earlier);
    assert_eq!(tail.next_before_sequence, Some(appended[0].sequence));
    let empty = store
        .page_events(&conversation.id, Some(appended[1].sequence), 20)
        .unwrap();
    assert!(empty.events.is_empty());
    assert_eq!(empty.next_cursor, None);
    assert!(!empty.has_earlier);
    assert_eq!(empty.next_before_sequence, None);
}

#[test]
fn event_pages_have_no_earlier_cursor_without_retained_rows() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Empty pages", owner()).unwrap();
    for position in [EventPagePosition::Latest, EventPagePosition::Before(1)] {
        let page = store
            .page_events_window(&conversation.id, position, 20)
            .unwrap();
        assert!(page.events.is_empty());
        assert_eq!(page.total_count, 0);
        assert_eq!(page.next_cursor, None);
        assert!(!page.has_earlier);
        assert_eq!(page.next_before_sequence, None);
    }
}

#[test]
fn export_import_preserves_stable_ids_and_rejects_conflicts_atomically() {
    let source_root = std::env::temp_dir().join(format!("lico-export-{}", Uuid::new_v4()));
    let destination_root = std::env::temp_dir().join(format!("lico-import-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&source_root).unwrap();
    path_security::ensure_private_dir(&destination_root).unwrap();
    let source = ConversationStore::open(&source_root).unwrap();
    let conversation = source.create_conversation("Transfer", owner()).unwrap();
    let agent = source
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:transfer".into(),
                kind: PrincipalKind::Agent,
                display_name: "Transfer Agent".into(),
                agent_id: Some("transfer".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let event = source
        .append_event(
            &conversation.id,
            Some(&agent.id),
            EventKind::Message,
            &[NewEventPart {
                id: String::new(),
                kind: EventPartKind::Reasoning,
                content: "complete structured output".into(),
            }],
            None,
            None,
            true,
        )
        .unwrap();
    let board = source
        .write_room_blackboard(&conversation.id, "portable notes", Some(0), None)
        .unwrap();
    let bundle = source_root.join("bundle.json");
    source
        .export_bundle(&bundle, std::slice::from_ref(&conversation.id))
        .unwrap();

    let destination = ConversationStore::open(&destination_root).unwrap();
    assert_eq!(destination.import_bundle(&bundle).unwrap()["imported"], 1);
    assert_eq!(
        destination.room_blackboard(&conversation.id).unwrap(),
        board
    );
    let imported = destination.get(&conversation.id).unwrap();
    assert_eq!(imported.memberships[1].id, agent.id);
    assert_eq!(
        destination
            .page_events(&conversation.id, None, 50)
            .unwrap()
            .events
            .into_iter()
            .find(|candidate| candidate.id == event.id)
            .unwrap()
            .id,
        event.id,
    );
    assert_eq!(
        destination.import_bundle(&bundle).unwrap()["alreadyPresent"],
        1
    );

    let mut conflicting: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&bundle).unwrap()).unwrap();
    conflicting["conversations"][0]["conversation"]["title"] = serde_json::json!("Conflicting");
    std::fs::write(&bundle, serde_json::to_vec(&conflicting).unwrap()).unwrap();
    assert_eq!(
        destination.import_bundle(&bundle).unwrap_err().to_string(),
        "conversation_import_identity_conflict"
    );
    assert_eq!(destination.get(&conversation.id).unwrap().title, "Transfer");
    let _ = std::fs::remove_dir_all(source_root);
    let _ = std::fs::remove_dir_all(destination_root);
}

#[test]
fn dispatch_runtime_locations_stay_private_and_membership_scoped() {
    let root = std::env::temp_dir().join(format!("lico-dispatch-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&root).unwrap();
    let store = ConversationStore::open(&root).unwrap();
    let conversation = store.create_conversation("Dispatch", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:dispatch".into(),
                kind: PrincipalKind::Agent,
                display_name: "Dispatch Agent".into(),
                agent_id: Some("dispatch".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    let dispatch = store
        .create_dispatch(
            &conversation.id,
            &agent.id,
            "subagent.delegate",
            DispatchSessionMode::New,
        )
        .unwrap();
    assert!(
        store
            .latest_resumable_dispatch(&conversation.id, &agent.id)
            .unwrap()
            .is_none()
    );
    let private_location = "opaque-runtime-session-location";
    store
        .update_dispatch(
            &dispatch.id,
            DispatchState::Completed,
            Some(private_location),
            None,
        )
        .unwrap();
    assert_eq!(
        store
            .latest_resumable_dispatch(&conversation.id, &agent.id)
            .unwrap()
            .unwrap()
            .runtime_conversation_path
            .as_deref(),
        Some(private_location)
    );
    let bundle = root.join("bundle.json");
    store
        .export_bundle(&bundle, std::slice::from_ref(&conversation.id))
        .unwrap();
    assert!(
        !std::fs::read_to_string(bundle)
            .unwrap()
            .contains(private_location)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn dispatch_record_reads_one_identity_and_reports_absent_unknowns() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Workflow", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:workflow-read".into(),
                kind: PrincipalKind::Agent,
                display_name: "Workflow Agent".into(),
                agent_id: Some("workflow-read".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    assert!(
        store
            .dispatch_record("dispatch:workflow-missing")
            .unwrap()
            .is_none()
    );
    let dispatch = store
        .create_dispatch(
            &conversation.id,
            &agent.id,
            "assistant.workflow.dispatch",
            DispatchSessionMode::New,
        )
        .unwrap();
    assert_eq!(
        store.dispatch_record(&dispatch.id).unwrap(),
        Some(dispatch.clone())
    );
    assert!(
        store
            .latest_send_dispatch(&conversation.id, &agent.id)
            .unwrap()
            .is_none(),
        "workflow dispatch is not a send turn"
    );
    let scope = store
        .prepare_runtime_dispatch(
            "workflow-read",
            "",
            "admitted turn text",
            Some(&conversation.id),
            Some(&agent.id),
            Some("event:cause"),
            None,
        )
        .unwrap();
    let send = store
        .latest_send_dispatch(&conversation.id, &agent.id)
        .unwrap()
        .expect("send dispatch");
    assert_eq!(send.id, scope.dispatch_id);
    let event = store
        .agent_turn_event_for_dispatch(&conversation.id, &scope.dispatch_id)
        .unwrap()
        .expect("agent turn event");
    assert_eq!(
        event.author_membership_id.as_deref(),
        Some(agent.id.as_str())
    );
    assert_eq!(
        event.correlation_id.as_deref(),
        Some(scope.dispatch_id.as_str())
    );
    assert!(
        store
            .agent_turn_event_for_dispatch(&conversation.id, "dispatch:missing")
            .unwrap()
            .is_none()
    );
    store
        .update_dispatch(&dispatch.id, DispatchState::Completed, None, None)
        .unwrap();
    assert_eq!(
        store
            .dispatch_record(&dispatch.id)
            .unwrap()
            .map(|record| record.state),
        Some(DispatchState::Completed)
    );
}

#[test]
fn requested_dispatch_identity_is_canonical_and_rejects_a_duplicate_open() {
    let store = ConversationStore::open_in_memory().unwrap();
    let dispatch_id = "assistant-workflow:run:RUN-001:1";
    let scope = store
        .prepare_runtime_dispatch(
            "workflow-agent",
            "native-session-workflow",
            "synthetic workflow input",
            None,
            None,
            Some("assistant.workflow.dispatch"),
            Some(dispatch_id),
        )
        .unwrap();
    assert_eq!(scope.dispatch_id, dispatch_id);
    let record = store.dispatch_record(dispatch_id).unwrap().unwrap();
    assert_eq!(record.id, dispatch_id);
    assert_eq!(record.operation, "send");
    assert_eq!(record.state, DispatchState::Accepted);
    assert!(
        store
            .prepare_runtime_dispatch(
                "workflow-agent",
                "native-session-workflow",
                "synthetic workflow input",
                None,
                None,
                Some("assistant.workflow.dispatch"),
                Some(dispatch_id),
            )
            .is_err()
    );
    assert_eq!(store.dispatch_record(dispatch_id).unwrap(), Some(record));
}
