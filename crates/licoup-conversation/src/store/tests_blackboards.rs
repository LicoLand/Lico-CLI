use super::*;
use serde_json::json;
use std::sync::Barrier;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("licoup-board-{}", Uuid::new_v4()));
        path_security::ensure_private_dir(&root).unwrap();
        Self(root)
    }

    fn store(&self, name: &str) -> ConversationStore {
        let root = self.0.join(name);
        path_security::ensure_private_dir(&root).unwrap();
        ConversationStore::open(&root).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn patch(key: &str, content: Option<&str>, expected: u64) -> SectionPatch {
    SectionPatch {
        conversation_id: DEFAULT_LOCAL_AGENT_GROUP_ID.into(),
        key: key.into(),
        content: content.map(str::to_owned),
        remove: content.is_none(),
        expected_section_revision: Some(expected),
        ..SectionPatch::default()
    }
}

fn race(store: &ConversationStore, edits: [SectionPatch; 2]) -> [StoreResult<RoomBlackboard>; 2] {
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let barrier = &barrier;
        let handles = edits.map(|edit| {
            scope.spawn(move || {
                barrier.wait();
                store.patch_room_blackboard(&edit)
            })
        });
        handles.map(|handle| handle.join().unwrap())
    })
}

#[test]
fn concurrent_edits_use_independent_tokens_but_same_key_and_global_cas_conflict() {
    let fixture = Fixture::new();
    let store = fixture.store("room");
    let room = store.ensure_default_local_group().unwrap();
    let mut revisions = race(
        &store,
        [patch("b", Some("two"), 0), patch("a", Some("one"), 0)],
    )
    .map(|r| r.unwrap().revision);
    revisions.sort_unstable();
    assert_eq!(revisions, [1, 2]);
    let board = store.room_blackboard(&room.id).unwrap();
    assert_eq!(board.sections[0].key, "a");
    assert_eq!(board.sections[1].key, "b");
    assert_eq!(
        board.rendered_content().unwrap(),
        "[Section: a]\none\n\n[Section: b]\ntwo"
    );
    let mut stale = patch("new", Some("stale"), 0);
    stale.expected_revision = Some(1);
    assert_eq!(
        store.patch_room_blackboard(&stale).unwrap_err().to_string(),
        "blackboard_revision_conflict"
    );
    let token = board.sections[0].revision;
    let results = race(
        &store,
        [
            patch("a", Some("left"), token),
            patch("a", Some("right"), token),
        ],
    );
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let error = results.into_iter().find_map(Result::err).unwrap();
    assert_eq!(error.to_string(), "blackboard_section_conflict");
    let latest = store.room_blackboard(&room.id).unwrap();
    assert_eq!(latest.revision, 3);
    assert_eq!(latest.sections[0].revision, 3);
    assert_eq!(latest.sections[1], board.sections[1]);
    assert_eq!(store.get(&room.id).unwrap().revision, room.revision + 3);
}

#[test]
fn whole_writes_and_clear_invalidate_live_keys_without_reviving_deleted_content() {
    let fixture = Fixture::new();
    let store = fixture.store("room");
    let room = store.ensure_default_local_group().unwrap();
    store
        .patch_room_blackboard(&patch("a", Some("first"), 0))
        .unwrap();
    store.patch_room_blackboard(&patch("a", None, 1)).unwrap();
    store
        .patch_room_blackboard(&patch("b", Some("second"), 0))
        .unwrap();
    let replaced = store
        .write_room_blackboard(&room.id, "base", Some(3), None)
        .unwrap();
    assert_eq!(replaced.rendered_content().unwrap(), "base");
    assert_eq!(replaced.sections[0].revision, 2);
    assert_eq!(replaced.sections[1].revision, 4);
    assert!(replaced.sections.iter().all(|s| s.content.is_none()));
    for (key, stale) in [("a", 0), ("a", 1), ("b", 3)] {
        assert_eq!(
            store
                .patch_room_blackboard(&patch(key, Some("old"), stale))
                .unwrap_err()
                .to_string(),
            "blackboard_section_conflict"
        );
    }
    let live = store
        .patch_room_blackboard(&patch("a", Some("new"), 2))
        .unwrap();
    assert_eq!(
        live.format_blackboard_context().unwrap().unwrap(),
        "[Room Shared Blackboard — revision 5]\nbase\n\n[Section: a]\nnew\n[End Room Shared Blackboard]"
    );
    let clear = store
        .write_room_blackboard(&room.id, "", Some(5), None)
        .unwrap();
    assert_eq!(clear.sections[0].revision, 6);
    assert_eq!(clear.sections[1].revision, 4);
    assert_eq!(clear.format_blackboard_context().unwrap(), None);
    store
        .archive_conversation_tree(&room.id, true, true)
        .unwrap();
    let reset = store.room_blackboard(&room.id).unwrap();
    assert_eq!(reset.revision, 0);
    assert!(reset.sections.is_empty());
    store
        .patch_room_blackboard(&patch("a", Some("reset"), 0))
        .unwrap();
}

#[test]
fn rendered_utf8_budget_counts_headers_and_rolls_back_the_entire_edit() {
    let fixture = Fixture::new();
    let store = fixture.store("room");
    let room = store.ensure_default_local_group().unwrap();
    let header = "\n\n[Section: work]\n";
    let base = "x".repeat(MAX_BLACKBOARD_BYTES - header.len() - "界".len());
    store
        .write_room_blackboard(&room.id, &base, Some(0), None)
        .unwrap();
    let full = store
        .patch_room_blackboard(&patch("work", Some("界"), 0))
        .unwrap();
    assert_eq!(full.rendered_content().unwrap().len(), MAX_BLACKBOARD_BYTES);
    for edit in [patch("work", Some("界!"), 2), patch("empty", Some(""), 0)] {
        assert_eq!(
            store.patch_room_blackboard(&edit).unwrap_err().to_string(),
            "blackboard_too_large"
        );
    }
    assert_eq!(store.get(&room.id).unwrap().revision, room.revision + 2);
    assert_eq!(store.room_blackboard(&room.id).unwrap(), full);
    let removed = store
        .patch_room_blackboard(&patch("work", None, 2))
        .unwrap();
    assert_eq!(removed.rendered_content().unwrap(), base);
}

#[test]
fn section_patch_rejects_invalid_keys_content_and_untrusted_author_claims() {
    let fixture = Fixture::new();
    let store = fixture.store("room");
    let room = store.ensure_default_local_group().unwrap();
    let mut both = patch("x", Some(""), 0);
    both.remove = true;
    let mut neither = patch("x", None, 0);
    neither.remove = false;
    for edit in [
        both,
        neither,
        patch("x", Some("\0"), 0),
        patch("", None, 0),
        patch("é", None, 0),
        patch("a b", None, 0),
        patch(&"a".repeat(129), None, 0),
    ] {
        assert_eq!(
            store.patch_room_blackboard(&edit).unwrap_err().to_string(),
            "invalid_request"
        );
    }
    for name in ["authorMembershipId", "delegatedRunId"] {
        let mut args = json!({"conversationId":room.id, "key":"x","content":"ok"});
        args[name] = json!("forged");
        assert!(serde_json::from_value::<SectionPatch>(args).is_err());
    }
    let mut edit = patch(&"A_0.-:ab".repeat(16), Some(""), 0);
    edit.author_membership_id = Some("missing".into());
    assert_eq!(
        store.patch_room_blackboard(&edit).unwrap_err().to_string(),
        "blackboard_write_forbidden"
    );
    edit.author_membership_id = Some(room.memberships[0].id.clone());
    let board = store.patch_room_blackboard(&edit).unwrap();
    assert_eq!(board.updated_by_membership_id, edit.author_membership_id);
    assert_eq!(board.sections[0].content.as_deref(), Some(""));
}

#[test]
fn delegated_edits_require_the_live_seat_and_its_own_section() {
    let fixture = Fixture::new();
    let store = fixture.store("room");
    store.ensure_continuity_migrated().unwrap();
    let room = store.ensure_default_local_group().unwrap();
    let add_agent = |id: &str| {
        store
            .add_member(
                &room.id,
                Principal {
                    id: format!("agent:{id}"),
                    kind: PrincipalKind::Agent,
                    display_name: id.into(),
                    agent_id: Some(id.into()),
                    created_at_unix_ms: 1,
                },
                MembershipAccess::Member,
            )
            .unwrap()
            .id
    };
    let assistant = add_agent("guide");
    let seat = add_agent("worker");
    store
        .set_conversation_assistant(
            &room.id,
            &room.memberships[0].id,
            store.get(&room.id).unwrap().revision,
            Some(&assistant),
        )
        .unwrap();
    store.with_connection(|db| {
        db.execute(
            "INSERT INTO prism_runs(id,conversation_id,root_id,actor_id,assistant_id,designation_epoch,
                seat_id,agent_id,session_handle,request_hash,posture,mode,state,notice_event_id,
                created_at,updated_at,lineage_digest)
             SELECT 'summon:test',id,'summon:test',assistant_membership_id,assistant_membership_id,
                designation_epoch,?2,'worker','prism:test','hash','workcard','await','running',
                'notice',1,1,'digest' FROM conversations WHERE id=?1",
            params![room.id, seat])?;
        Ok(())
    }).unwrap();
    let mut edit = patch("run:summon:test", Some("note"), 0);
    edit.author_membership_id = Some(seat.clone());
    assert_eq!(
        store.patch_room_blackboard(&edit).unwrap_err().to_string(),
        "blackboard_write_forbidden"
    );
    edit.delegated_run_id = Some("summon:test".into());
    let mut wrong = edit.clone();
    wrong.key = "run:summon:other".into();
    assert_eq!(
        store.patch_room_blackboard(&wrong).unwrap_err().to_string(),
        "prism_scope_denied"
    );
    wrong = edit.clone();
    wrong.author_membership_id = Some(assistant.clone());
    assert_eq!(
        store.patch_room_blackboard(&wrong).unwrap_err().to_string(),
        "prism_scope_denied"
    );
    let board = store.patch_room_blackboard(&edit).unwrap();
    assert_eq!(
        board.updated_by_membership_id.as_deref(),
        Some(seat.as_str())
    );
    store
        .with_connection(|db| {
            db.execute(
                "UPDATE prism_runs SET state='completed',settled_at=2 WHERE id='summon:test'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    edit.expected_section_revision = Some(1);
    assert_eq!(
        store.patch_room_blackboard(&edit).unwrap_err().to_string(),
        "prism_scope_denied"
    );
    edit.delegated_run_id = None;
    edit.author_membership_id = Some(assistant);
    assert_eq!(store.patch_room_blackboard(&edit).unwrap().revision, 2);
}

#[test]
fn bundles_round_trip_live_and_deleted_tokens_and_support_pre_section_boards() {
    let fixture = Fixture::new();
    let store = fixture.store("source");
    let room = store.ensure_default_local_group().unwrap();
    store
        .write_room_blackboard(&room.id, "base", None, None)
        .unwrap();
    store
        .patch_room_blackboard(&patch("gone", Some("private draft"), 0))
        .unwrap();
    store
        .patch_room_blackboard(&patch("gone", None, 2))
        .unwrap();
    let mut edit = patch("task", Some("kept"), 0);
    edit.author_membership_id = Some(room.memberships[0].id.clone());
    let board = store.patch_room_blackboard(&edit).unwrap();
    let path = fixture.0.join("bundle.json");
    store
        .export_bundle(&path, std::slice::from_ref(&room.id))
        .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("private draft"));
    let mut bundle: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        bundle["conversations"][0]["blackboard"]["sections"][0],
        json!({"key":"gone","content":null,"revision":3})
    );
    let target = fixture.store("target");
    assert_eq!(target.import_bundle(&path).unwrap()["imported"], 1);
    drop(target);
    let target = fixture.store("target");
    assert_eq!(target.room_blackboard(&room.id).unwrap(), board);
    assert_eq!(target.import_bundle(&path).unwrap()["alreadyPresent"], 1);
    bundle["conversations"][0]["blackboard"]["sections"][1]["content"] = json!("changed");
    std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    assert_eq!(
        target.import_bundle(&path).unwrap_err().to_string(),
        "conversation_import_identity_conflict"
    );
    assert_eq!(
        target
            .patch_room_blackboard(&patch("gone", Some("old"), 0))
            .unwrap_err()
            .to_string(),
        "blackboard_section_conflict"
    );
    assert_eq!(
        target
            .patch_room_blackboard(&patch("gone", Some("new"), 3))
            .unwrap()
            .revision,
        5
    );
    bundle["conversations"][0]["blackboard"]
        .as_object_mut()
        .unwrap()
        .remove("sections");
    std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let legacy = fixture.store("legacy");
    legacy.import_bundle(&path).unwrap();
    let old = legacy.room_blackboard(&room.id).unwrap();
    assert_eq!(old.content, "base");
    assert!(old.sections.is_empty());
}

#[test]
fn invalid_import_never_commits_partial_board_or_conversation() {
    let fixture = Fixture::new();
    let store = fixture.store("source");
    let room = store.ensure_default_local_group().unwrap();
    store
        .patch_room_blackboard(&patch("a", Some("valid"), 0))
        .unwrap();
    let path = fixture.0.join("bundle.json");
    store
        .export_bundle(&path, std::slice::from_ref(&room.id))
        .unwrap();
    let mut bundle: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let target = fixture.store("target");
    for sections in [
        json!([{"key":"a","revision":1}]),
        json!([{"key":"a","content":null,"revision":0}]),
        json!([{"key":"a","content":"late","revision":2}]),
        json!([{"key":"a/","content":"","revision":1}]),
        json!([{"key":"a","content":"x","revision":1},{"key":"a","content":null,"revision":1}]),
        json!([{"key":"a","content":"\0","revision":1}]),
        json!([{"key":"a","content":"x".repeat(MAX_BLACKBOARD_BYTES),"revision":1}]),
    ] {
        bundle["conversations"][0]["blackboard"]["sections"] = sections;
        std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
        assert!(target.import_bundle(&path).is_err());
        assert_eq!(
            target.get(&room.id).unwrap_err().to_string(),
            "conversation_not_found"
        );
    }
}
