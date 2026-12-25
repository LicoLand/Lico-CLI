use super::*;

#[test]
fn the_richest_source_wins_and_metadata_carries_over_from_discarded_copies() {
    // Copilot's IDE store knows the workspace; its separate transcript has the content.
    let home = temp_root("rich-source-wins");
    let conversation_id = "11111111-1111-4111-8111-111111111111";
    let store = home.join("Library/Application Support/Code/User/workspaceStorage/store-a");
    let transcripts = store.join("GitHub.copilot-chat/transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let transcript = transcripts.join(format!("{conversation_id}.jsonl"));
    fs::write(
        &transcript,
        [
            json!({"type": "session.start", "data": {"sessionId": conversation_id}}),
            json!({"type": "user.message", "data": {"content": "Rich source prompt"}}),
            json!({"type": "assistant.message", "data": {"content": "Rich source reply"}}),
        ]
        .map(|event| event.to_string())
        .join("\n"),
    )
    .unwrap();
    let connection = Connection::open(store.join("state.vscdb")).unwrap();
    connection
        .execute_batch("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT)")
        .unwrap();
    let metadata = json!({"chatSessions": [{
        "sessionId": conversation_id,
        "cwd": "/workspace/from-chat-meta",
        "updatedAt": now_millis() + 60_000
    }]});
    connection
        .execute(
            "INSERT INTO ItemTable VALUES ('github.copilot-chat.chatSessions', ?1)",
            [metadata.to_string()],
        )
        .unwrap();

    let listed = browse(&home, "copilot");
    let rows = listed["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["nativeSessionId"], conversation_id);
    assert_eq!(
        row["sourcePath"],
        json!(transcript),
        "the entry with content wins over the metadata-only copy"
    );
    assert!(
        row["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == "Rich source reply"),
        "the richest source's content reaches the row"
    );
    assert_eq!(
        row["workingDirectory"], "/workspace/from-chat-meta",
        "the metadata the discarded copy knew is carried over"
    );
}

#[test]
fn the_catalog_walk_is_complete_and_iterative() {
    // Kimi Code keeps a `state.json` per session directory; the catalog walks
    // the complete session tree iteratively. A session nested beyond the
    // retired depth terminal is still Agent-owned history: it is catalogued
    // with its recorded identity, hydrates its own content, and the scan
    // reports every file and directory entry the full tree actually has.
    let home = temp_root("complete-walk");
    let sessions = home.join(".kimi-code/sessions");
    let shallow = sessions.join("wd-0/proj-a");
    kimi_state(&shallow, "Shallow fixture");
    kimi_wire(&shallow, "Kimi shallow prompt");
    // Eight nested directories: past every retired depth bound, the walk must
    // still descend, catalogue the recorded identity, and stream its content.
    let deep = sessions.join("deep-0/d1/d2/d3/d4/d5/d6/d7");
    kimi_state(&deep, "Deep fixture");
    kimi_wire(&deep, "Kimi deep prompt");

    let listed = browse(&home, "kimi-code");
    let mut ids = session_ids(&listed);
    ids.sort();
    assert_eq!(
        ids,
        vec!["d7".to_string(), "proj-a".to_string()],
        "every session directory in the complete tree is catalogued by its recorded identity"
    );
    let rows = listed["sessions"].as_array().unwrap();
    let shallow_row = rows
        .iter()
        .find(|row| row["nativeSessionId"] == "proj-a")
        .unwrap();
    assert_eq!(shallow_row["title"], "Shallow fixture");
    assert!(
        shallow_row["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == "Kimi shallow prompt"),
        "the shallow session hydrates its wire content"
    );
    let deep_row = rows
        .iter()
        .find(|row| row["nativeSessionId"] == "d7")
        .unwrap();
    assert_eq!(deep_row["title"], "Deep fixture");
    assert_eq!(deep_row["workingDirectory"], "/workspace/kimi");
    assert!(
        deep_row["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == "Kimi deep prompt"),
        "a session beyond the retired depth terminal still hydrates its content"
    );
    assert_eq!(
        listed["sources"]["filesSeen"], 2,
        "both session state files are seen"
    );
    let entries_seen = listed["sources"]["directoryEntriesSeen"].as_u64().unwrap();
    assert_eq!(
        entries_seen,
        count_tree_entries(&sessions),
        "the walk covers the complete tree with no depth terminal"
    );
}

#[test]
fn folding_never_changes_the_parent_own_message_count() {
    // Claude Code writes the child task transcripts with the *conversation's*
    // identity. Folding them in must attach a card, never splice child
    // messages into the parent's thread or drop the parent's own messages.
    // The parent's own conversation count is exactly what its transcript
    // recorded.
    let home = temp_root("fold-preserves-parent-count");
    let session_id = "cd2442dd-a04c-4503-8ce3-1d114047ce63";
    let project = claude_project(&home);
    claude_conversation(
        &project,
        session_id,
        "Deploy the release checklist",
        "Release deployed",
    );
    claude_delegated(
        &project,
        session_id,
        "agent-a7975e289d9a63743",
        vec![
            claude_sidechain_record(
                session_id,
                "agent-a7975e289d9a63743",
                "user",
                "Index the documentation",
            ),
            claude_sidechain_record(
                session_id,
                "agent-a7975e289d9a63743",
                "assistant",
                "Documentation indexed",
            ),
        ],
    );

    let listed = browse(&home, "claude-code");
    assert_eq!(listed["page"]["totalSessions"], 1);
    let row = &listed["sessions"][0];
    let thread = text_messages(row);
    assert_eq!(
        thread.len(),
        2,
        "the parent's own message count must be exactly the transcript's: {:?}",
        thread
    );
    assert_eq!(thread[0]["text"], "Deploy the release checklist");
    assert_eq!(thread[1]["text"], "Release deployed");
    let cards = subagent_cards(row);
    assert_eq!(cards.len(), 1);
    let child_messages =
        read_lazy_child_messages(&home, "claude-code", cards[0], "agent-a7975e289d9a63743", 2);
    assert_eq!(
        child_messages
            .iter()
            .map(|message| message["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["Index the documentation", "Documentation indexed"],
        "expanding the card reads the child without changing the parent's thread"
    );
    assert!(
        thread
            .iter()
            .all(|message| message["text"] != "Index the documentation"),
        "folding must not splice child messages into the parent thread"
    );
}

#[test]
fn a_delegated_task_whose_whole_trace_is_tool_work_still_appears() {
    // An explore/verify subagent often produces nothing but tool steps.
    // The lazy card must survive without embedded prose, and its exact child
    // read must retain the recorded tool invocation and result.
    let home = temp_root("pure-tool-delegate-valid");
    let session_id = "cd2442dd-a04c-4503-8ce3-1d114047ce63";
    let project = claude_project(&home);
    claude_conversation(
        &project,
        session_id,
        "Verify the transport profile",
        "Profile verified",
    );
    claude_delegated(
        &project,
        session_id,
        "agent-tool-task",
        vec![
            claude_tool_record(session_id, "agent-tool-task", "assistant", "Read"),
            claude_tool_record(session_id, "agent-tool-task", "user", "grep"),
        ],
    );

    let listed = browse(&home, "claude-code");
    assert_eq!(listed["page"]["totalSessions"], 1);
    let row = &listed["sessions"][0];
    let cards = subagent_cards(row);
    assert_eq!(
        cards.len(),
        1,
        "a tool-work-only delegated task must still appear as a card"
    );
    assert_eq!(
        cards[0]["subagentToolCallCount"], 2,
        "the card reports the tool steps it recorded"
    );
    let child_messages =
        read_lazy_child_messages(&home, "claude-code", cards[0], "agent-tool-task", 2);
    assert_eq!(child_messages[0]["role"], "tool_call");
    assert_eq!(child_messages[1]["role"], "tool_result");
    assert_eq!(child_messages[1]["text"], "tool output");
}

#[test]
fn an_unrecognized_schema_falls_back_to_file_extraction_instead_of_none() {
    // A Codex state database whose schema the client does not recognize must
    // not degrade into "this agent has no conversations": the catalog records
    // the skip reason and the conversation still reaches the list through
    // its rollout file.
    let home = temp_root("schema-fallback");
    let session_id = "019f0000-0000-7000-8000-0000000000e5";
    codex_rollout(&home, session_id, "Fallback prompt", "Fallback reply");
    codex_state_db_unrecognized(&home);

    let listed = browse(&home, "codex");
    assert_eq!(session_ids(&listed), vec![session_id.to_string()]);
    assert!(
        listed["sources"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|skip| skip["reason"] == "codex_state_schema_unrecognized"),
        "the rejected database is reported, not silently swallowed"
    );
    assert!(
        listed["sessions"][0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == "Fallback reply"),
        "the conversation still hydrates from the rollout file"
    );
}

#[test]
fn the_projection_cache_only_accelerates_never_changes_semantics() {
    let home = temp_root("cache-semantics");
    let session_id = "019f0000-0000-7000-8000-0000000000e1";
    let rollout = codex_rollout(&home, session_id, "Cache prompt", "Cache reply");
    codex_state_db(
        &home,
        &[CodexStateThread {
            id: session_id,
            rollout_path: &rollout,
            title: "Cache thread",
            cwd: "/workspace/catalog",
            model: "gpt-test",
            nickname: None,
            role: None,
            first_user_message: None,
        }],
        &[],
    );
    let cache_root = temp_root("cache-root");
    let params = || {
        json!({
            "agent": "codex",
            "homeDir": home.to_string_lossy().to_string(),
            "limit": 20,
            "historyProjectionCacheRoot": cache_root.to_string_lossy().to_string()
        })
    };

    let first = conversation_list(&params()).unwrap();
    let second = conversation_list(&params()).unwrap();
    assert_eq!(
        first["sessions"], second["sessions"],
        "a warm cache serves the same page, byte for byte"
    );
    assert_eq!(first["page"], second["page"]);
    assert!(
        cache_root.join("history-projections.json").is_file(),
        "the cache is written beneath the requested root"
    );

    // Modified sources must miss and re-parse: a cache that freezes old
    // content changes semantics.
    let updated = format!(
        "{}\n{}\n",
        json!({
            "timestamp": "2026-08-01T00:00:00Z",
            "type": "session_meta",
            "payload": {"id": session_id, "cwd": "/workspace/catalog"}
        }),
        json!({
            "timestamp": "2026-08-01T00:00:01Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "user",
                        "content": [{"type": "input_text", "text": "Cache prompt"}]}
        })
    );
    fs::write(&rollout, updated).unwrap();
    let modified = SystemTime::now() + Duration::from_secs(10);
    let file = fs::File::open(&rollout).unwrap();
    file.set_modified(modified).unwrap();
    drop(file);

    let third = conversation_list(&params()).unwrap();
    let third_messages = third["sessions"][0]["messages"].as_array().unwrap();
    assert!(
        !third_messages
            .iter()
            .any(|message| message["text"] == "Cache reply"),
        "changed sources are re-parsed, never served from a stale cache"
    );
    assert_ne!(
        third["sessions"], first["sessions"],
        "a cache must never freeze old content after the source changed"
    );
}
