use super::*;

#[test]
fn checkpoint_flushes_an_open_store() {
    let store = ConversationStore::open_in_memory().unwrap();
    store.ensure_default_local_group().unwrap();
    store.checkpoint().unwrap();
    assert!(
        store
            .list(false)
            .unwrap()
            .iter()
            .any(|conversation| conversation.is_group)
    );
}

#[test]
fn archive_tree_cascades_marks_native_sessions_and_reopens_silently() {
    let root = std::env::temp_dir().join(format!("licoup-archive-tree-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&root).unwrap();
    let store = ConversationStore::open(&root).unwrap();

    let group = store
        .create_conversation_with_members(
            "Local",
            owner(),
            &[(agent_principal("antigravity"), MembershipAccess::Member)],
        )
        .unwrap();
    let group_agent = membership_of(&group, PrincipalKind::Agent);
    let group_owner = membership_of(&group, PrincipalKind::Human);
    store
        .set_conversation_assistant(
            &group.id,
            &group_owner.id,
            group.revision,
            Some(&group_agent.id),
        )
        .unwrap();
    let group_scope = store
        .prepare_runtime_dispatch(
            "antigravity",
            "native-group",
            "Synthetic request",
            Some(&group.id),
            Some(&group_agent.id),
            None,
            None,
        )
        .unwrap();
    store
        .bind_runtime_session(&group_scope, "antigravity", "native-group", None, None)
        .unwrap();

    let child = store
        .create_conversation_with_members(
            "child",
            owner(),
            &[(agent_principal("antigravity"), MembershipAccess::Member)],
        )
        .unwrap();
    let child_agent = membership_of(&child, PrincipalKind::Agent);
    let child_scope = store
        .prepare_runtime_dispatch(
            "antigravity",
            "native-child",
            "Synthetic request",
            Some(&child.id),
            Some(&child_agent.id),
            None,
            None,
        )
        .unwrap();
    store
        .bind_runtime_session(&child_scope, "antigravity", "native-child", None, None)
        .unwrap();

    let untouched = store
        .create_conversation_with_members(
            "unrelated",
            owner(),
            &[(agent_principal("antigravity"), MembershipAccess::Member)],
        )
        .unwrap();
    let untouched_agent = membership_of(&untouched, PrincipalKind::Agent);
    let untouched_scope = store
        .prepare_runtime_dispatch(
            "antigravity",
            "native-untouched",
            "Synthetic request",
            Some(&untouched.id),
            Some(&untouched_agent.id),
            None,
            None,
        )
        .unwrap();
    store
        .bind_runtime_session(
            &untouched_scope,
            "antigravity",
            "native-untouched",
            None,
            None,
        )
        .unwrap();

    let report = store
        .archive_conversation_tree(&group.id, true, true)
        .unwrap();
    assert_eq!(report.conversation_id, group.id);
    assert!(report.archived_child_ids.is_empty());
    let marked: Vec<&str> = report
        .archived_native_sessions
        .iter()
        .map(|reference| reference.native_session_id.as_str())
        .collect();
    assert_eq!(marked, ["native-group"]);
    assert!(store.get(&group.id).unwrap().archived);
    assert!(!store.get(&child.id).unwrap().archived);
    assert!(!store.get(&untouched.id).unwrap().archived);

    // The successor reopens the group silently: same title and members,
    // assistant preserved, exactly one plain reset notice, and no member
    // joined/left churn.
    let successor_id = report.successor_conversation_id.unwrap();
    let successor = store.get(&successor_id).unwrap();
    assert_eq!(successor.title, "Local");
    assert!(successor.is_group);
    assert!(!successor.archived);
    let successor_agent = membership_of(&successor, PrincipalKind::Agent);
    assert_eq!(
        successor_agent.principal.agent_id.as_deref(),
        Some("antigravity")
    );
    assert_eq!(
        successor.assistant_membership_id.as_deref(),
        Some(successor_agent.id.as_str())
    );
    let events = store.event_page(&successor_id, None, 16).unwrap().events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::ConversationReset);
    assert!(
        !events
            .iter()
            .any(|event| event.kind == EventKind::MembershipChanged)
    );

    // Archived native sessions are readable for catalog filtering; the
    // unrelated session is not marked.
    store.checkpoint().unwrap();
    let marked_ids = ConversationStore::archived_native_session_ids(&root, "antigravity").unwrap();
    assert_eq!(
        marked_ids.iter().map(String::as_str).collect::<Vec<_>>(),
        ["native-group"]
    );

    // Restore is the inverse for browse visibility: the marks owned by the
    // restored conversation come back out.
    store
        .archive_conversation_tree(&group.id, false, false)
        .unwrap();
    assert!(!store.get(&group.id).unwrap().archived);
    store.checkpoint().unwrap();
    assert!(
        ConversationStore::archived_native_session_ids(&root, "antigravity")
            .unwrap()
            .is_empty()
    );

    // Reopen only applies to groups, and never to a restore.
    let direct = store.create_conversation("direct", owner()).unwrap();
    assert!(
        store
            .archive_conversation_tree(&direct.id, true, true)
            .is_err()
    );
    assert!(
        store
            .archive_conversation_tree(&group.id, false, true)
            .is_err()
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn archiving_the_default_local_group_resets_it_in_place() {
    let root = std::env::temp_dir().join(format!("licoup-reset-default-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&root).unwrap();
    let store = ConversationStore::open(&root).unwrap();
    let local = store.ensure_default_local_group().unwrap();
    assert_eq!(local.id, DEFAULT_LOCAL_AGENT_GROUP_ID);
    assert_eq!(local.title, "Prism");
    store
        .write_room_blackboard(&local.id, "reset me", Some(0), None)
        .unwrap();
    let owner_membership = membership_of(&local, PrincipalKind::Human);
    store
        .post_message_with_mentions(
            &local.id,
            Some(&owner_membership.id),
            "remember this",
            None,
            &[],
        )
        .unwrap();
    let report = store
        .archive_conversation_tree(&local.id, true, true)
        .unwrap();

    assert!(report.reset_in_place);
    assert!(report.successor_conversation_id.is_none());
    let reset = store.get(&local.id).unwrap();
    assert_eq!(reset.title, "Prism");
    assert_eq!(store.room_blackboard(&local.id).unwrap().revision, 0);
    assert!(!reset.archived);
    assert!(reset.pinned);
    assert!(reset.is_group);
    // The visible history is cleared and one plain reset notice reopens
    // the same reserved Conversation.
    let events = store.event_page(&local.id, None, 16).unwrap().events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::ConversationReset);
    // The active list still holds exactly one default group: itself.
    assert_eq!(
        store
            .list(false)
            .unwrap()
            .iter()
            .filter(|conversation| conversation.id == DEFAULT_LOCAL_AGENT_GROUP_ID)
            .count(),
        1
    );

    // A plain archive request resets the reserved group the same way.
    store
        .post_message_with_mentions(&local.id, Some(&owner_membership.id), "again", None, &[])
        .unwrap();
    let second = store
        .archive_conversation_tree(&local.id, true, false)
        .unwrap();
    assert!(second.reset_in_place);
    assert!(second.successor_conversation_id.is_none());
    let events = store.event_page(&local.id, None, 16).unwrap().events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::ConversationReset);
    assert!(!store.get(&local.id).unwrap().archived);

    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn conversation_store_commits_with_full_sync() {
    let store = ConversationStore::open_in_memory().unwrap();
    store
        .with_connection(|connection| {
            let synchronous: i64 =
                connection.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
            assert_eq!(synchronous, 2);
            let journal: String =
                connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            assert_eq!(journal.to_ascii_lowercase(), "wal");
            #[cfg(target_os = "macos")]
            {
                let fullfsync: i64 =
                    connection.query_row("PRAGMA fullfsync", [], |row| row.get(0))?;
                assert_eq!(fullfsync, 1);
                let checkpoint_fullfsync: i64 =
                    connection.query_row("PRAGMA checkpoint_fullfsync", [], |row| row.get(0))?;
                assert_eq!(checkpoint_fullfsync, 1);
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn reopening_rebuilds_a_missing_search_index_from_event_parts() {
    let root = std::env::temp_dir().join(format!("lico-search-rebuild-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&root).unwrap();
    let store = ConversationStore::open(&root).unwrap();
    let conversation = store.create_conversation("Search", owner()).unwrap();
    let agent = store
        .add_member(
            &conversation.id,
            Principal {
                id: "agent:search".into(),
                kind: PrincipalKind::Agent,
                display_name: "Search Agent".into(),
                agent_id: Some("search".into()),
                created_at_unix_ms: 1,
            },
            MembershipAccess::Member,
        )
        .unwrap();
    store
        .append_event(
            &conversation.id,
            Some(&agent.id),
            EventKind::Message,
            &[NewEventPart {
                id: String::new(),
                kind: EventPartKind::Text,
                content: "durable search token".into(),
            }],
            None,
            None,
            true,
        )
        .unwrap();
    store
        .with_connection(|connection| {
            connection.execute_batch(
                "DROP TABLE event_search;
                     CREATE VIRTUAL TABLE event_search USING fts5(
                       event_id UNINDEXED, conversation_id UNINDEXED, content
                     );",
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);

    let reopened = ConversationStore::open(&root).unwrap();
    assert_eq!(
        reopened.search("durable search token", 10).unwrap().len(),
        1
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn creates_peer_conversation_and_pages_structured_events() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Project", owner()).unwrap();
    assert!(!conversation.is_group);
    let agent = Principal {
        id: "agent:one".into(),
        kind: PrincipalKind::Agent,
        display_name: "One".into(),
        agent_id: Some("one".into()),
        created_at_unix_ms: 1,
    };
    let member = store
        .add_member(&conversation.id, agent, MembershipAccess::Member)
        .unwrap();
    let event = store
        .append_event(
            &conversation.id,
            Some(&member.id),
            EventKind::Message,
            &[NewEventPart {
                id: String::new(),
                kind: EventPartKind::Text,
                content: "hello".into(),
            }],
            None,
            None,
            true,
        )
        .unwrap();
    assert_eq!(event.sequence, 2);
    assert_eq!(
        store
            .page_events(&conversation.id, None, 50)
            .unwrap()
            .events
            .into_iter()
            .find(|event| event.kind == EventKind::Message)
            .unwrap()
            .parts[0]
            .content,
        "hello"
    );
    assert_eq!(store.get(&conversation.id).unwrap().memberships.len(), 2);
}

/// AC-013: one posted image attachment persists as an image Event Part
/// with its attachment metadata, survives cold recovery, and the
/// serialized Event exposes the attachment to the Dart projection.
#[test]
fn image_part_persists_and_projects_attachment_metadata() {
    let root = std::env::temp_dir().join(format!("lico-image-part-{}", Uuid::new_v4()));
    path_security::ensure_private_dir(&root).unwrap();
    let attachment = ImageAttachment {
        path: "fixtures/mockup.png".into(),
        name: "mockup.png".into(),
        media_type: "image/png".into(),
        byte_size: 12,
    };
    let (event_id, conversation_id) = {
        let store = ConversationStore::open(&root).unwrap();
        let conversation = store.create_conversation("Images", owner()).unwrap();
        let (event, turns) = store
            .post_message_with_attachments(
                &conversation.id,
                None,
                "see the mockup",
                None,
                &[],
                std::slice::from_ref(&attachment),
            )
            .unwrap();
        assert!(turns.is_empty());
        assert_eq!(event.parts.len(), 2);
        assert_eq!(event.parts[0].kind, EventPartKind::Text);
        let image = &event.parts[1];
        assert_eq!(image.kind, EventPartKind::Image);
        assert_eq!(image.image_attachment().as_ref(), Some(&attachment));
        store.checkpoint().unwrap();
        (event.id, conversation.id)
    };

    // Cold recovery: a reopened store reads the same image part back.
    let reopened = ConversationStore::open(&root).unwrap();
    let page = reopened.page_events(&conversation_id, None, 10).unwrap();
    let stored = page
        .events
        .iter()
        .find(|event| event.id == event_id)
        .unwrap();
    assert_eq!(stored.parts.len(), 2);
    let stored_image = stored
        .parts
        .iter()
        .find(|part| part.kind == EventPartKind::Image)
        .unwrap();
    assert_eq!(stored_image.image_attachment().as_ref(), Some(&attachment));

    // The projected message exposes the attachment to Dart: the part kind
    // is "image" and its content carries the attachment metadata JSON.
    let projected = serde_json::to_value(stored).unwrap();
    let parts = projected["parts"].as_array().unwrap();
    let image_json = parts
        .iter()
        .find(|part| part["kind"] == serde_json::json!("image"))
        .unwrap();
    let content: serde_json::Value =
        serde_json::from_str(image_json["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["path"], "fixtures/mockup.png");
    assert_eq!(content["name"], "mockup.png");
    assert_eq!(content["mediaType"], "image/png");
    assert_eq!(content["byteSize"], 12);
    let _ = std::fs::remove_dir_all(root);
}

/// Image parts are not searchable text: the FTS index must keep indexing
/// only text and reasoning content so attachment metadata never leaks
/// into search results.
#[test]
fn image_part_content_stays_out_of_search() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Images", owner()).unwrap();
    store
        .post_message_with_attachments(
            &conversation.id,
            None,
            "ordinary words",
            None,
            &[],
            &[ImageAttachment {
                path: "fixtures/lico-unique-token.png".into(),
                name: "lico-unique-token.png".into(),
                media_type: "image/png".into(),
                byte_size: 1,
            }],
        )
        .unwrap();
    assert_eq!(store.search("ordinary words", 10).unwrap().len(), 1);
    assert!(store.search("lico-unique-token", 10).unwrap().is_empty());
}

/// An image-only post omits the text part, and its stored text reads back
/// empty so dispatch addressing still runs for the attachments.
#[test]
fn image_only_post_stores_no_text_part_and_reads_back_empty() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Images", owner()).unwrap();
    let attachment = ImageAttachment {
        path: "fixtures/only.png".into(),
        name: "only.png".into(),
        media_type: "image/png".into(),
        byte_size: 1,
    };
    let (event, _) = store
        .post_message_with_attachments(
            &conversation.id,
            None,
            "",
            None,
            &[],
            std::slice::from_ref(&attachment),
        )
        .unwrap();
    assert_eq!(event.parts.len(), 1);
    assert_eq!(event.parts[0].kind, EventPartKind::Image);
    assert_eq!(
        store
            .posted_event_text(&conversation.id, &event.id)
            .unwrap(),
        ""
    );
    assert_eq!(
        store
            .posted_event_part_text(&conversation.id, &event.id, &event.parts[0].id)
            .unwrap(),
        ""
    );
}

#[test]
fn posted_event_part_text_reads_only_the_named_part() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Parts", owner()).unwrap();
    let owner = conversation
        .memberships
        .iter()
        .find(|membership| membership.access == MembershipAccess::Owner)
        .unwrap()
        .id
        .clone();
    let event = store
        .append_event(
            &conversation.id,
            Some(&owner),
            EventKind::Message,
            &[
                NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: "FIRST-PART-ONLY".into(),
                },
                NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: "SIBLING-PART-SECRET".into(),
                },
            ],
            None,
            None,
            true,
        )
        .unwrap();
    assert_eq!(
        store
            .posted_event_text(&conversation.id, &event.id)
            .unwrap(),
        "FIRST-PART-ONLY"
    );
    assert_eq!(
        store
            .posted_event_part_text(&conversation.id, &event.id, &event.parts[0].id)
            .unwrap(),
        "FIRST-PART-ONLY"
    );
    assert_eq!(
        store
            .posted_event_part_text(&conversation.id, &event.id, &event.parts[1].id)
            .unwrap(),
        "SIBLING-PART-SECRET"
    );
    assert!(
        store
            .posted_event_part_text(&conversation.id, &event.id, "part:missing")
            .is_err()
    );
}

/// Without attachments the message text stays required.
#[test]
fn post_without_attachments_still_requires_text() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Images", owner()).unwrap();
    for content in ["", "   "] {
        let error = store
            .post_message_with_attachments(&conversation.id, None, content, None, &[], &[])
            .expect_err("text-only posts must keep the required-text rule");
        assert_eq!(error.to_string(), "message_content_invalid");
    }
}

#[test]
fn pooled_connections_are_bounded_and_reused_across_operations() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Pool", owner()).unwrap();
    let agent = Principal {
        id: "agent:one".into(),
        kind: PrincipalKind::Agent,
        display_name: "One".into(),
        agent_id: Some("one".into()),
        created_at_unix_ms: 1,
    };
    let member = store
        .add_member(&conversation.id, agent, MembershipAccess::Member)
        .unwrap();
    for index in 0..3 {
        store
            .append_event(
                &conversation.id,
                Some(&member.id),
                EventKind::Message,
                &[NewEventPart {
                    id: String::new(),
                    kind: EventPartKind::Text,
                    content: format!("seed {index}"),
                }],
                None,
                None,
                true,
            )
            .unwrap();
    }
    let opens_after_warmup = store.counters().opens();
    assert!(
        opens_after_warmup <= DEFAULT_CONVERSATION_POOL_SIZE,
        "pool opened {opens_after_warmup} connections"
    );
    for _ in 0..5 {
        let _ = store.list(false).unwrap();
        let _ = store.get(&conversation.id).unwrap();
        let _ = store.page_events(&conversation.id, None, 50).unwrap();
        let _ = store.search("seed", 50).unwrap();
    }
    assert_eq!(store.counters().opens(), opens_after_warmup);
    assert!(store.counters().opens() <= DEFAULT_CONVERSATION_POOL_SIZE);
}

#[test]
fn page_and_search_query_counts_do_not_grow_with_page_size() {
    let store = ConversationStore::open_in_memory().unwrap();
    let conversation = store.create_conversation("Query", owner()).unwrap();
    let agent = Principal {
        id: "agent:one".into(),
        kind: PrincipalKind::Agent,
        display_name: "One".into(),
        agent_id: Some("one".into()),
        created_at_unix_ms: 1,
    };
    let member = store
        .add_member(&conversation.id, agent, MembershipAccess::Member)
        .unwrap();
    for index in 0..120 {
        store
            .append_event(
                &conversation.id,
                Some(&member.id),
                EventKind::Message,
                &[
                    NewEventPart {
                        id: String::new(),
                        kind: EventPartKind::Text,
                        content: format!("needle {index}"),
                    },
                    NewEventPart {
                        id: String::new(),
                        kind: EventPartKind::Reasoning,
                        content: format!("reasoning {index}"),
                    },
                ],
                None,
                None,
                true,
            )
            .unwrap();
    }
    let mut page_delta: Option<usize> = None;
    for position in [
        EventPagePosition::After(0),
        EventPagePosition::Latest,
        EventPagePosition::Before(121),
    ] {
        for limit in [10usize, 20, 100] {
            let before = store.counters().queries();
            let page = store
                .page_events_window(&conversation.id, position, limit)
                .unwrap();
            let delta = store.counters().queries() - before;
            assert_eq!(page.events.len(), limit.min(120));
            for event in &page.events {
                if event.kind == EventKind::Message {
                    assert_eq!(event.parts.len(), 2);
                }
            }
            assert_eq!(delta, 5, "page of {limit} events must cost 5 statements");
            page_delta = Some(delta);
        }
    }
    let mut search_delta: Option<usize> = None;
    for limit in [10usize, 50, 100] {
        let before = store.counters().queries();
        let events = store.search("needle", limit).unwrap();
        let delta = store.counters().queries() - before;
        assert_eq!(events.len(), limit.min(120));
        assert!(events.iter().all(|event| event.parts.len() == 2));
        assert_eq!(delta, 3, "search of {limit} events must cost 3 statements");
        search_delta = Some(delta);
    }
    assert_eq!(page_delta, Some(5));
    assert_eq!(search_delta, Some(3));
}
