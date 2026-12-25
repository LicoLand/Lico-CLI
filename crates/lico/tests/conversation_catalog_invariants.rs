//! Conversation-catalog invariants: 13 regression tests, one per documented
//! invariant of the native history catalog and loading contract
//! (conversation-catalog-and-loading.md).
//!
//! Each test builds a synthetic fixture (temporary home, synthetic sqlite
//! store, synthetic transcripts) that reproduces the defect class the invariant
//! was introduced for, and asserts the absence of the defect through the
//! public native facade (`lico::domain::conversations::conversation_list`).
//!
//! Fixtures are synthetic only: temp directories below the platform temp root,
//! generated identifiers, and no real user data, real paths, or machine
//! identity.
//!
//! Invariant map:
//!
//! | Test                                                                  | Invariant |
//! | --------------------------------------------------------------------- | --------- |
//! | one_conversation_recorded_in_several_locations_is_one_row             | I1/I2     |
//! | lineage_outside_the_transcript_folds_delegated_work_into_the_parent   | I4        |
//! | a_drifted_schema_still_yields_its_conversations                       | I11       |
//! | root_and_home_directory_records_are_never_bindable_workspaces         | I6        |
//! | a_stale_recorded_directory_is_provenance_only                         | I6        |
//! | a_delegate_claiming_the_parent_identity_is_identified_as_the_child    | I3/I4     |
//! | the_richest_source_wins_and_metadata_carries_over_from_discarded_copies| I2       |
//! | the_catalog_walk_is_complete_and_iterative                             | I10       |
//! | folding_never_changes_the_parent_own_message_count                    | I4/I10    |
//! | a_delegated_task_whose_whole_trace_is_tool_work_still_appears         | I4        |
//! | an_unrecognized_schema_falls_back_to_file_extraction_instead_of_none  | I9/I11    |
//! | the_exact_read_is_narrowed_and_includes_delegated_files               | I8        |
//! | the_projection_cache_only_accelerates_never_changes_semantics         | cache     |

use lico::domain::conversations::conversation_list;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

// ---------------------------------------------------------------------------
// Synthetic fixture helpers (temp roots, sqlite stores, transcripts).
// ---------------------------------------------------------------------------

/// Unique temporary fixture root below the platform temp directory.
fn temp_root(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "lico-catalog-invariants-{label}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn now_seconds() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn now_millis() -> i64 {
    now_seconds() * 1_000
}

fn iso_ago(days: i64) -> String {
    (OffsetDateTime::now_utc() - time::Duration::days(days))
        .format(&Rfc3339)
        .unwrap()
}

/// Home path the read path itself resolves (`HOME`/`USERPROFILE`/
/// `HOMEDRIVE`+`HOMEPATH` only), mirroring the crate's own resolution rule.
fn env_home_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

fn history_request(home: &Path, agent: &str) -> Value {
    json!({"agent": agent, "homeDir": home})
}

fn browse(home: &Path, agent: &str) -> Value {
    let mut params = history_request(home, agent);
    params["limit"] = json!(20);
    conversation_list(&params).unwrap()
}

fn exact_read(home: &Path, agent: &str, session_id: &str) -> Value {
    let mut params = history_request(home, agent);
    params["sessionIds"] = json!([session_id]);
    conversation_list(&params).unwrap()
}

fn read_lazy_child_messages(
    home: &Path,
    agent: &str,
    card: &Value,
    expected_id: &str,
    expected_count: usize,
) -> Vec<Value> {
    assert_eq!(card["childSessionId"], expected_id);
    assert!(card["messages"].as_array().unwrap().is_empty());
    assert_eq!(card["childMessageCount"], expected_count);
    let revision = card["childSourceRevision"].as_str().unwrap();
    assert!(!revision.is_empty());

    let exact = exact_read(home, agent, card["childSessionId"].as_str().unwrap());
    assert_eq!(session_ids(&exact), vec![expected_id.to_string()]);
    let child = &exact["sessions"][0];
    assert_eq!(child["sourceMessageCount"], expected_count);
    assert_eq!(child["sourceRevision"], revision);
    let messages = child["messages"].as_array().unwrap();
    assert_eq!(messages.len(), expected_count);
    assert_eq!(child["messagePage"]["total"], expected_count);
    assert_eq!(child["messagePage"]["returned"], messages.len());
    assert_eq!(child["messagePage"]["hasEarlier"], false);
    messages.clone()
}

fn session_ids(listed: &Value) -> Vec<String> {
    listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|session| session["nativeSessionId"].as_str())
        .map(str::to_string)
        .collect()
}

fn subagent_cards(row: &Value) -> Vec<&Value> {
    row["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["cardType"] == "subagent")
        .collect()
}

fn text_messages(row: &Value) -> Vec<&Value> {
    row["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["cardType"] != "subagent")
        .collect()
}

// -- Codex -----------------------------------------------------------------

fn codex_rollout(home: &Path, session_id: &str, prompt: &str, reply: &str) -> PathBuf {
    let dir = home.join(".codex/sessions/2026/08/01");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-2026-08-01T00-00-00-{session_id}.jsonl"));
    let lines = [
        json!({
            "timestamp": "2026-08-01T00:00:00Z",
            "type": "session_meta",
            "payload": {"id": session_id, "cwd": "/workspace/catalog"}
        }),
        json!({
            "timestamp": "2026-08-01T00:00:01Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "user",
                        "content": [{"type": "input_text", "text": prompt}]}
        }),
        json!({
            "timestamp": "2026-08-01T00:00:02Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": reply}]}
        }),
    ];
    fs::write(
        &path,
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    path
}

struct CodexStateThread<'a> {
    id: &'a str,
    rollout_path: &'a Path,
    title: &'a str,
    cwd: &'a str,
    model: &'a str,
    nickname: Option<&'a str>,
    role: Option<&'a str>,
    first_user_message: Option<&'a str>,
}

fn codex_state_db(
    home: &Path,
    threads: &[CodexStateThread<'_>],
    spawn_edges: &[(&str, &str)],
) -> PathBuf {
    let db = home.join(".codex/state_5.sqlite");
    let connection = Connection::open(&db).unwrap();
    connection
        .execute(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                title TEXT,
                archived INTEGER,
                cwd TEXT,
                model TEXT,
                agent_nickname TEXT,
                agent_role TEXT,
                first_user_message TEXT
            )",
            [],
        )
        .unwrap();
    for thread in threads {
        connection
            .execute(
                "INSERT INTO threads VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![
                    thread.id,
                    thread.rollout_path.to_string_lossy().to_string(),
                    now_seconds() - 20,
                    now_seconds() - 5,
                    thread.title,
                    thread.cwd,
                    thread.model,
                    thread.nickname,
                    thread.role,
                    thread.first_user_message,
                ],
            )
            .unwrap();
    }
    if !spawn_edges.is_empty() {
        connection
            .execute(
                "CREATE TABLE thread_spawn_edges (
                    parent_thread_id TEXT NOT NULL,
                    child_thread_id TEXT NOT NULL,
                    status TEXT NOT NULL
                )",
                [],
            )
            .unwrap();
        for (parent, child) in spawn_edges {
            connection
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'closed')",
                    (*parent, *child),
                )
                .unwrap();
        }
    }
    db
}

fn codex_state_db_unrecognized(home: &Path) {
    let db = home.join(".codex/state_5.sqlite");
    let connection = Connection::open(db).unwrap();
    connection
        .execute("CREATE TABLE threads (id TEXT PRIMARY KEY, note TEXT)", [])
        .unwrap();
}

// -- OpenCode / Kilo (openagent shape) -------------------------------------

/// Session table only, with a wide-format id/time_updated/directory column set.
/// The catalog lists these rows; without message/part tables the rows are
/// metadata-only catalog entries.
fn openagent_metadata_db(path: &Path, sessions: &[(&str, Option<&str>)]) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                time_updated INTEGER,
                time_archived INTEGER,
                directory TEXT
            )",
            [],
        )
        .unwrap();
    for (id, directory) in sessions {
        connection
            .execute(
                "INSERT INTO session VALUES (?1, ?2, NULL, ?3)",
                (id, now_millis(), directory),
            )
            .unwrap();
    }
}

/// Cross-version drifted schema: the `session` table carries none of the
/// optional columns (no title, no directory, no model, no time_created), but
/// message/part tables still hold the conversation content.
fn openagent_drifted_db(path: &Path, session_id: &str, prompt: &str) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                time_updated INTEGER,
                time_archived INTEGER
            )",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session VALUES (?1, ?2, NULL)",
            (session_id, now_millis()),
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
            "INSERT INTO message VALUES ('m-1', ?1, ?2, ?2, ?3)",
            rusqlite::params![
                session_id,
                now_millis(),
                json!({"role": "user", "text": prompt}).to_string()
            ],
        )
        .unwrap();
    connection
        .execute(
            "CREATE TABLE part (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL
            )",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO part VALUES ('p-1', 'm-1', ?1, ?2)",
            rusqlite::params![
                session_id,
                json!({"type": "text", "text": prompt}).to_string()
            ],
        )
        .unwrap();
}

// -- Claude Code -----------------------------------------------------------

fn claude_transcript_lines(records: impl IntoIterator<Item = Value>) -> String {
    let mut lines = records
        .into_iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    lines.push('\n');
    lines
}

fn claude_conversation_record(session_id: &str, kind: &str, text: &str) -> Value {
    json!({
        "type": kind,
        "sessionId": session_id,
        "message": {"role": kind, "content": [{"type": "text", "text": text}]}
    })
}

fn claude_sidechain_record(session_id: &str, agent_id: &str, kind: &str, text: &str) -> Value {
    json!({
        "type": kind,
        "isSidechain": true,
        "sessionId": session_id,
        "agentId": agent_id,
        "message": {"role": kind, "content": [{"type": "text", "text": text}]}
    })
}

fn claude_tool_record(session_id: &str, agent_id: &str, kind: &str, tool_name: &str) -> Value {
    let content_block = if kind == "assistant" {
        json!({"type": "tool_use", "id": "toolu-1", "name": tool_name, "input": {}})
    } else {
        json!({"type": "tool_result", "tool_use_id": "toolu-1", "content": "tool output"})
    };
    json!({
        "type": kind,
        "isSidechain": true,
        "sessionId": session_id,
        "agentId": agent_id,
        "message": {"role": kind, "content": [content_block]}
    })
}

fn claude_project(home: &Path) -> PathBuf {
    let project = home.join(".claude/projects/-workspace-fixture");
    fs::create_dir_all(&project).unwrap();
    project
}

fn claude_conversation(project: &Path, session_id: &str, prompt: &str, reply: &str) {
    fs::write(
        project.join(format!("{session_id}.jsonl")),
        claude_transcript_lines([
            claude_conversation_record(session_id, "user", prompt),
            claude_conversation_record(session_id, "assistant", reply),
        ]),
    )
    .unwrap();
}

fn claude_delegated(project: &Path, session_id: &str, task_id: &str, records: Vec<Value>) {
    let dir = project.join(session_id).join("subagents");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{task_id}.jsonl")),
        claude_transcript_lines(records),
    )
    .unwrap();
}

// -- Kimi Code -------------------------------------------------------------

fn kimi_state(session_dir: &Path, title: &str) {
    fs::create_dir_all(session_dir).unwrap();
    fs::write(
        session_dir.join("state.json"),
        json!({
            "title": title,
            "createdAt": iso_ago(2),
            "updatedAt": iso_ago(1),
            "workDir": "/workspace/kimi"
        })
        .to_string(),
    )
    .unwrap();
}

fn kimi_wire(session_dir: &Path, prompt: &str) {
    let agent_dir = session_dir.join("agents/main");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("wire.jsonl"),
        [
            r#"{"type":"metadata","protocol_version":1}"#.to_string(),
            json!({
                "type": "context.append_message",
                "time": now_millis(),
                "message": {"role": "user", "content": prompt}
            })
            .to_string(),
        ]
        .join("\n"),
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// Invariant: one conversation recorded in several locations is one row.
// ---------------------------------------------------------------------------

#[test]
fn one_conversation_recorded_in_several_locations_is_one_row() {
    // The Codex index and both rollout copies describe one native identity.
    let home = temp_root("multi-store-one-row");
    let conversation_id = "11111111-1111-4111-8111-111111111111";

    let rollout = codex_rollout(
        &home,
        conversation_id,
        "Multi-store prompt",
        "Multi-store reply",
    );
    let copy_dir = home.join(".codex/sessions/2026/08/02");
    fs::create_dir_all(&copy_dir).unwrap();
    fs::copy(&rollout, copy_dir.join(rollout.file_name().unwrap())).unwrap();
    codex_state_db(
        &home,
        &[CodexStateThread {
            id: conversation_id,
            rollout_path: &rollout,
            title: "Indexed thread title",
            cwd: "/workspace/catalog",
            model: "gpt-test",
            nickname: None,
            role: None,
            first_user_message: None,
        }],
        &[],
    );

    let listed = browse(&home, "codex");
    assert_eq!(listed["page"]["totalSessions"], 1);
    assert_eq!(session_ids(&listed), vec![conversation_id.to_string()]);
    let row = &listed["sessions"][0];
    assert_eq!(row["workingDirectory"], "/workspace/catalog");
    assert_eq!(row["model"], "gpt-test", "only the index records the model");
}

// ---------------------------------------------------------------------------
// Invariant: lineage comes from the store's explicit record, which lives
// outside the transcript.
// ---------------------------------------------------------------------------

#[test]
fn lineage_outside_the_transcript_folds_delegated_work_into_the_parent() {
    // Codex records the parent/child edge only in `thread_spawn_edges`; the
    // child rollout mentions no parent anywhere. Reading only transcripts
    // leaves every delegated task as its own top-level conversation.
    let home = temp_root("codex-lineage-not-in-transcript");
    let parent_id = "019f0000-0000-7000-8000-00000000e001";
    let child_id = "019f0000-0000-7000-8000-00000000e002";
    let parent_rollout = codex_rollout(
        &home,
        parent_id,
        "Plan the migration",
        "Delegating the survey",
    );
    let child_rollout = codex_rollout(
        &home,
        child_id,
        "Survey the adapter modules",
        "Survey complete",
    );
    codex_state_db(
        &home,
        &[
            CodexStateThread {
                id: parent_id,
                rollout_path: &parent_rollout,
                title: "Migration plan",
                cwd: "/workspace/catalog",
                model: "gpt-test",
                nickname: None,
                role: None,
                first_user_message: None,
            },
            CodexStateThread {
                id: child_id,
                rollout_path: &child_rollout,
                title: "Adapter survey",
                cwd: "/workspace/catalog",
                model: "gpt-test",
                nickname: Some("survey-agent"),
                role: Some("general-purpose"),
                first_user_message: Some("Survey the adapter modules"),
            },
        ],
        &[(parent_id, child_id)],
    );

    let listed = browse(&home, "codex");
    assert_eq!(
        session_ids(&listed),
        vec![parent_id.to_string()],
        "a delegated thread must not occupy its own browse row"
    );
    let row = &listed["sessions"][0];
    let cards = subagent_cards(row);
    assert_eq!(cards.len(), 1, "expected exactly one delegated task card");
    assert_eq!(cards[0]["cardTitle"], "Survey the adapter modules");
    assert_eq!(
        cards[0]["cardSubtitle"], "general-purpose",
        "the declared agent role comes from the store record, not the transcript"
    );
    let child_messages = read_lazy_child_messages(&home, "codex", cards[0], child_id, 2);
    assert_eq!(
        child_messages
            .iter()
            .map(|message| message["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["Survey the adapter modules", "Survey complete"],
        "expanding the delegated task reads its complete trace"
    );
}

// ---------------------------------------------------------------------------
// Invariant: tolerate third-party schema drift (missing optional columns).
// ---------------------------------------------------------------------------

#[test]
fn a_drifted_schema_still_yields_its_conversations() {
    // A fixed column list against a session table that dropped title,
    // directory, model, and time_created used to make `prepare` fail and
    // degrade into "this agent has no conversations". Missing columns must be
    // projected as NULL and conversations still listed and hydrated.
    let home = temp_root("schema-drift");
    let data_dir = home.join(".local/share/opencode");
    fs::create_dir_all(&data_dir).unwrap();
    openagent_drifted_db(
        &data_dir.join("opencode.db"),
        "ses_drift",
        "Drift-tolerant prompt",
    );

    let listed = browse(&home, "opencode");
    let rows = listed["sessions"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "a drifted schema must not yield zero conversations"
    );
    assert_eq!(rows[0]["nativeSessionId"], "ses_drift");
    assert!(
        rows[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == "Drift-tolerant prompt"),
        "the conversation content still hydrates from the message/part tables"
    );
    assert!(rows[0].get("workingDirectory").is_none());
}

// ---------------------------------------------------------------------------
// Invariant: the filesystem root and the home directory are never bindable.
// ---------------------------------------------------------------------------

#[test]
fn root_and_home_directory_records_are_never_bindable_workspaces() {
    // A store that recorded "/" or the user's home as the working directory
    // of a turn must not hand that value to the client. The bounded admission
    // rule rejects both, on the single shared rule the read path applies.
    let home = temp_root("root-home-not-bindable");
    let data_dir = home.join(".local/share/opencode");
    fs::create_dir_all(&data_dir).unwrap();
    let mut dirs = vec![
        ("ses_root", Some("/".to_string())),
        ("ses_relative", Some("leaky/project".to_string())),
        (
            "ses_media",
            Some("/synthetic/Personal.photoslibrary".to_string()),
        ),
        ("ses_ok", Some("/synthetic/projects/beta".to_string())),
    ];
    if let Some(env_home) = env_home_path() {
        dirs.push(("ses_home", Some(env_home.to_string_lossy().to_string())));
        if let Some(parent) = env_home.parent() {
            dirs.push((
                "ses_home_ancestor",
                Some(parent.to_string_lossy().to_string()),
            ));
        }
    }
    let sessions = dirs
        .iter()
        .map(|(id, dir)| (*id, dir.as_deref()))
        .collect::<Vec<(&str, Option<&str>)>>();
    openagent_metadata_db(&data_dir.join("opencode.db"), &sessions);

    let listed = browse(&home, "opencode");
    let listed_rows = listed["sessions"].as_array().unwrap();
    // Every row is still listed; only the unbounded value is stripped.
    assert_eq!(listed_rows.len(), dirs.len());
    for row in listed_rows {
        let id = row["nativeSessionId"].as_str().unwrap();
        match id {
            "ses_root" | "ses_relative" | "ses_media" | "ses_home" | "ses_home_ancestor" => {
                assert!(
                    row.get("workingDirectory").is_none(),
                    "the recorded directory {id} must never be reported as a bindable workspace"
                );
            }
            "ses_ok" => {
                assert_eq!(row["workingDirectory"], "/synthetic/projects/beta");
            }
            _ => unreachable!("unexpected fixture row"),
        }
    }
}

// ---------------------------------------------------------------------------
// Invariant: a stale recorded directory stays provenance, never a bind.
// ---------------------------------------------------------------------------

#[test]
fn a_stale_recorded_directory_is_provenance_only() {
    // Recorded directories go stale in bulk (deleted checkouts, renamed
    // projects). The read layer may still report the recorded value as
    // provenance, but it must never leak to another conversation's row, and
    // the conversation must stay readable.
    let home = temp_root("stale-directory-provenance");
    let data_dir = home.join(".local/share/kilo");
    fs::create_dir_all(&data_dir).unwrap();
    openagent_metadata_db(
        &data_dir.join("kilo.db"),
        &[
            ("ses_stale", Some("/synthetic/missing/renamed-project")),
            ("ses_scoped", Some("/synthetic/existing/project-alpha")),
        ],
    );

    let listed = browse(&home, "kilo-code");
    let rows = listed["sessions"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "a stale directory must not drop the conversation"
    );
    let stale = rows
        .iter()
        .find(|row| row["nativeSessionId"] == "ses_stale")
        .unwrap();
    let scoped = rows
        .iter()
        .find(|row| row["nativeSessionId"] == "ses_scoped")
        .unwrap();
    // Each row keeps exactly its own recorded directory: stale provenance is
    // never adopted by another conversation as a historical fallback.
    assert_eq!(
        stale["workingDirectory"],
        "/synthetic/missing/renamed-project"
    );
    assert_eq!(
        scoped["workingDirectory"],
        "/synthetic/existing/project-alpha"
    );
}

// ---------------------------------------------------------------------------
// Invariant: the richest source wins; metadata carries over from copies.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Invariant: the catalog walk is complete and iterative.
// ---------------------------------------------------------------------------

/// Independent count of every directory entry under `root`, used to prove the
/// catalog walk observed the complete tree rather than stopping at a bound.
fn count_tree_entries(root: &Path) -> u64 {
    let mut count = 0_u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap().flatten() {
            count += 1;
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                pending.push(entry.path());
            }
        }
    }
    count
}

// ---------------------------------------------------------------------------
// Invariant: folding delegated work never changes the parent's own messages.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Invariant: a delegated task whose whole trace is tool work still appears.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Invariant: schema-less extraction is bounded and falls back; never "none".
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Invariant: the projection cache only accelerates; it never changes
// semantics.
// ---------------------------------------------------------------------------

#[path = "conversation_catalog_invariants/browse_projection.rs"]
mod browse_projection;
