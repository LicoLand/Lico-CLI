use super::test_support::*;

#[test]
fn normalized_openagent_tokens_keep_additive_cache_and_reasoning() {
    let usage = extract_token_usage(&json!({
        "tokens": {
            "input": 60,
            "output": 5,
            "reasoning": 2,
            "cache": {"read": 30, "write": 10},
            "total": 67
        }
    }))
    .expect("normalized usage");

    assert_eq!(usage["promptTokens"], 100);
    assert_eq!(usage["cachedInputTokens"], 30);
    assert_eq!(usage["completionTokens"], 7);
    assert_eq!(usage["totalTokens"], 107);
}

#[test]
#[cfg(unix)]
fn opencode_adapter_imports_sqlite_message_parts() {
    let dir = temp_dir("opencode-sqlite-history");
    let database = dir.join("opencode.db");
    create_openagent_fixture_database(&database, "OpenCode prompt");

    let listed = conversation_list(&json!({
        "agent": "opencode",
        "root": dir.to_string_lossy()
    }))
    .unwrap();

    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["adapterId"], "opencode");
    assert_eq!(sessions[0]["title"], "OpenCode prompt");
    assert_eq!(sessions[0]["model"], "gpt-test");
    assert_eq!(sessions[0]["workingDirectory"], "/workspace/opencode");
    let messages = sessions[0]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["text"], "OpenCode prompt");
    assert_eq!(messages[1]["role"], "agent");
    assert_eq!(messages[1]["text"], "OpenCode answer");
}

#[test]
fn kilo_code_adapter_imports_sqlite_message_parts() {
    let dir = temp_dir("kilo-sqlite-history");
    let database = dir.join("kilo.db");
    create_openagent_fixture_database(&database, "Kilo prompt");

    let listed = conversation_list(&json!({
        "agent": "kilo-code",
        "root": dir.to_string_lossy()
    }))
    .unwrap();

    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["adapterId"], "kilo-code");
    assert_eq!(sessions[0]["title"], "Kilo prompt");
    let messages = sessions[0]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["text"], "Kilo prompt");
    assert_eq!(messages[1]["role"], "agent");
}

#[test]
fn openagent_sqlite_scan_does_not_truncate_after_one_thousand_sessions() {
    let dir = temp_dir("openagent-sqlite-unbounded-sessions");
    let database = dir.join("opencode.db");
    create_openagent_fixture_database(&database, "OpenCode prompt 0");
    let mut connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE INDEX message_session_id ON message(session_id);\
             CREATE INDEX part_session_id ON part(session_id);",
        )
        .unwrap();
    let transaction = connection.transaction().unwrap();
    for index in 1..=1_000 {
        let session_id = format!("ses_{index:04}");
        let message_id = format!("msg_{index:04}");
        let prompt = format!("OpenCode prompt {index}");
        transaction
            .execute(
                "INSERT INTO session VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                (
                    &session_id,
                    &prompt,
                    "/workspace/opencode",
                    "/workspace/opencode",
                    "build",
                    "gpt-test",
                    1_787_616_000_000i64 + index,
                    1_787_616_060_000i64 + index,
                    1i64,
                    2i64,
                    0i64,
                    0i64,
                    0i64,
                ),
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    &message_id,
                    &session_id,
                    1_787_616_000_000i64 + index,
                    1_787_616_000_000i64 + index,
                    json!({
                        "role": "user",
                        "time": {"created": 1_787_616_000_000i64 + index},
                        "tokens": {"total": 3, "input": 1, "output": 2}
                    })
                    .to_string(),
                ),
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    format!("part_{index:04}"),
                    &message_id,
                    &session_id,
                    1_787_616_000_000i64 + index,
                    1_787_616_000_000i64 + index,
                    json!({"type": "text", "text": prompt}).to_string(),
                ),
            )
            .unwrap();
    }
    transaction.commit().unwrap();

    let listed = conversation_list(&json!({
        "agent": "opencode",
        "root": dir.to_string_lossy()
    }))
    .unwrap();

    assert_eq!(listed["page"]["totalSessions"], 1_001);
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1_001);
}

#[test]
fn sqlite_history_preserves_user_record_rows() {
    let dir = temp_dir("sqlite-history");
    let database = dir.join("state.vscdb");
    {
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "CREATE TABLE ItemTable (key TEXT NOT NULL, value TEXT NOT NULL)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
                ["chat.first", "user message: First native conversation turn"],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
                [
                    "chat.second",
                    "assistant message: Second native conversation turn",
                ],
            )
            .unwrap();
    }

    let listed = conversation_list(&json!({
        "agent": "code",
        "root": dir.to_string_lossy()
    }))
    .unwrap();

    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let total_messages = sessions
        .iter()
        .map(|session| session["messages"].as_array().unwrap().len())
        .sum::<usize>();
    assert_eq!(total_messages, 1);
    assert!(
        sessions
            .iter()
            .any(|session| session["nativeSessionId"] == "chat.first")
    );
}

#[test]
#[cfg(unix)]
fn openagent_store_without_agent_or_token_columns_still_yields_its_conversations() {
    let dir = temp_dir("openagent-narrow-schema");
    let database = dir.join("kilo.db");
    {
        let connection = Connection::open(&database).unwrap();
        // The shipped Kilo Code and OpenCode schema has no `agent`, `model`, or
        // token columns at all.
        connection
            .execute(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    parent_id TEXT,
                    slug TEXT,
                    directory TEXT NOT NULL,
                    title TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL,
                    time_archived INTEGER
                )",
                [],
            )
            .unwrap();
        connection
            .execute(
                "CREATE TABLE message (
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    time_created INTEGER,
                    time_updated INTEGER,
                    data TEXT NOT NULL
                )",
                [],
            )
            .unwrap();
        connection
            .execute(
                "CREATE TABLE part (
                    id TEXT PRIMARY KEY,
                    message_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    time_created INTEGER,
                    time_updated INTEGER,
                    data TEXT NOT NULL
                )",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session VALUES ('ses_narrow', 'prj_1', NULL, 'slug', \
                 '/workspace/narrow', 'Narrow schema prompt', 1787616000000, 1787616060000, NULL)",
                [],
            )
            .unwrap();
        for (message_id, part_id, role, text) in [
            ("msg_1", "prt_1", "user", "Narrow schema prompt"),
            ("msg_2", "prt_2", "assistant", "Narrow schema reply"),
        ] {
            connection
                .execute(
                    "INSERT INTO message VALUES (?1, 'ses_narrow', 1787616000000, 1787616000000, ?2)",
                    (message_id, json!({"role": role}).to_string()),
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO part VALUES (?1, ?2, 'ses_narrow', 1787616000000, 1787616000000, ?3)",
                    (
                        part_id,
                        message_id,
                        json!({"type": "text", "text": text}).to_string(),
                    ),
                )
                .unwrap();
        }
    }

    let listed = conversation_list(&json!({
        "agent": "kilo-code",
        "root": dir.to_string_lossy()
    }))
    .unwrap();

    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["nativeSessionId"], "ses_narrow");
    assert_eq!(
        sessions[0]["workingDirectory"], "/workspace/narrow",
        "the narrow schema still records the project directory"
    );
    let messages = sessions[0]["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        2,
        "a narrower schema must not silently drop the conversation content"
    );
    assert_eq!(messages[0]["text"], "Narrow schema prompt");
}

#[test]
fn openagent_store_never_reports_an_unbounded_project_directory() {
    let dir = temp_dir("openagent-unbounded-directory");
    let database = dir.join("kilo.db");
    create_openagent_fixture_database(&database, "Unbounded prompt");
    {
        let connection = Connection::open(&database).unwrap();
        connection
            .execute("UPDATE session SET directory = '/'", [])
            .unwrap();
    }

    let listed = conversation_list(&json!({
        "agent": "kilo-code",
        "root": dir.to_string_lossy()
    }))
    .unwrap();

    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(
        sessions[0].get("workingDirectory").is_none(),
        "the filesystem root must never become a bindable project directory"
    );
}
