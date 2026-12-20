use super::*;
use crate::client_conversation::{EventPartKind, MembershipStatus, PrincipalKind};

// Shared data includes domains this crate does not own. Only the independent
// Conversation layout is used here; the native tests exercise the full root.
#[allow(dead_code)]
mod released_source {
    include!("../../../../tests/fixtures/client_state_migration/released_source.rs");
    include!("../../../../tests/fixtures/client_state_migration/owner_layouts.rs");
}

fn owner() -> Principal {
    Principal {
        id: "human:local".into(),
        kind: PrincipalKind::Human,
        display_name: "You".into(),
        agent_id: None,
        created_at_unix_ms: 1,
    }
}

fn agent_principal(agent_id: &str) -> Principal {
    Principal {
        id: format!("agent:{agent_id}"),
        kind: PrincipalKind::Agent,
        display_name: agent_id.into(),
        agent_id: Some(agent_id.into()),
        created_at_unix_ms: 1,
    }
}

fn membership_of(conversation: &Conversation, kind: PrincipalKind) -> Membership {
    conversation
        .memberships
        .iter()
        .find(|membership| membership.principal.kind == kind)
        .unwrap()
        .clone()
}

// ---- durable reserved-group cutover (schema v2 -> v3) ----

fn seed_v2_database(connection: &Connection, block_version_three: bool) {
    if block_version_three {
        connection
            .execute_batch(
                "CREATE TABLE schema_meta (
                       key TEXT PRIMARY KEY, value TEXT NOT NULL, CHECK(value <> '3')
                     );",
            )
            .unwrap();
    } else {
        connection
            .execute_batch(
                "CREATE TABLE schema_meta (
                       key TEXT PRIMARY KEY, value TEXT NOT NULL
                     );",
            )
            .unwrap();
    }
    connection
        .execute(
            "INSERT INTO schema_meta(key, value) VALUES ('version', '2')",
            [],
        )
        .unwrap();
    connection
        .execute_batch(CONVERSATION_SCHEMA_TABLES)
        .unwrap();

    for (id, kind, name, agent_id, created) in [
        ("human:local", "human", "You", None::<&str>, 100),
        ("agent:one", "agent", "One", Some("one"), 200),
        ("agent:two", "agent", "Two", Some("two"), 300),
    ] {
        connection
            .execute(
                "INSERT INTO principals(id, kind, display_name, agent_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, kind, name, agent_id, created],
            )
            .unwrap();
    }
    for (id, title, archived, pinned, is_group, revision, created, updated) in [
        ("legacy-reserved-group", "Lico", 0, 1, 0, 7, 1000, 9000),
        ("custom-group", "Custom Group", 0, 0, 1, 3, 1000, 8000),
    ] {
        connection
            .execute(
                "INSERT INTO conversations(id, title, archived, pinned, is_group,
                     revision, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    id, title, archived, pinned, is_group, revision, created, updated
                ],
            )
            .unwrap();
    }
    for (id, conversation_id, principal_id, access, status, joined, left) in [
        (
            "m-owner",
            "legacy-reserved-group",
            "human:local",
            "owner",
            "active",
            1000,
            None::<i64>,
        ),
        (
            "m-one",
            "legacy-reserved-group",
            "agent:one",
            "member",
            "active",
            2000,
            None,
        ),
        (
            "m-two",
            "legacy-reserved-group",
            "agent:two",
            "member",
            "left",
            3000,
            Some(9000),
        ),
        (
            "mc-owner",
            "custom-group",
            "human:local",
            "owner",
            "active",
            1000,
            None,
        ),
        (
            "mc-one",
            "custom-group",
            "agent:one",
            "member",
            "active",
            2000,
            None,
        ),
        (
            "mc-two",
            "custom-group",
            "agent:two",
            "member",
            "left",
            3000,
            Some(8000),
        ),
    ] {
        connection
            .execute(
                "INSERT INTO memberships(id, conversation_id, principal_id, access,
                     status, joined_at, left_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    conversation_id,
                    principal_id,
                    access,
                    status,
                    joined,
                    left
                ],
            )
            .unwrap();
    }

    let event = |id: &str,
                 conversation_id: &str,
                 sequence: i64,
                 author: Option<&str>,
                 kind: &str,
                 created_at: i64| {
        connection
            .execute(
                "INSERT INTO events(id, conversation_id, sequence, author_membership_id,
                     kind, causation_id, correlation_id, created_at, finalized)
                     VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, 1)",
                params![id, conversation_id, sequence, author, kind, created_at],
            )
            .unwrap();
    };
    let metadata_part = |event_id: &str, content: &str, created_at: i64| {
        connection
            .execute(
                "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
                     VALUES (?1, ?2, 0, 'metadata', ?3, ?4)",
                params![format!("{event_id}-part"), event_id, content, created_at],
            )
            .unwrap();
    };
    let message_part = |event_id: &str, conversation_id: &str, content: &str, created_at: i64| {
        connection
            .execute(
                "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
                         VALUES (?1, ?2, 0, 'text', ?3, ?4)",
                params![format!("{event_id}-part"), event_id, content, created_at],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO event_search(event_id, conversation_id, content)
                         VALUES (?1, ?2, ?3)",
                params![event_id, conversation_id, content],
            )
            .unwrap();
    };

    event(
        "e1",
        "legacy-reserved-group",
        1,
        Some("m-owner"),
        "message",
        1100,
    );
    message_part("e1", "legacy-reserved-group", "first hello", 1100);
    event(
        "e2",
        "legacy-reserved-group",
        2,
        None,
        "membership-changed",
        2000,
    );
    metadata_part(
        "e2",
        r#"{"membershipId":"m-one","principalId":"agent:one","change":"joined"}"#,
        2000,
    );
    event(
        "e3",
        "legacy-reserved-group",
        3,
        None,
        "membership-changed",
        3000,
    );
    metadata_part(
        "e3",
        r#"{"membershipId":"m-two","principalId":"agent:two","change":"joined"}"#,
        3000,
    );
    event(
        "e4",
        "legacy-reserved-group",
        4,
        Some("m-owner"),
        "message",
        4000,
    );
    message_part("e4", "legacy-reserved-group", "middle message", 4000);
    event(
        "e5",
        "legacy-reserved-group",
        5,
        None,
        "membership-changed",
        9000,
    );
    metadata_part(
        "e5",
        r#"{"membershipId":"m-two","principalId":"agent:two","change":"left"}"#,
        9000,
    );
    event(
        "e6",
        "legacy-reserved-group",
        6,
        None,
        "membership-changed",
        9100,
    );
    metadata_part(
        "e6",
        r#"{"membershipId":"m-x","principalId":"agent:ghost","change":"left","reason":"retired"}"#,
        9100,
    );
    event(
        "e7",
        "legacy-reserved-group",
        7,
        None,
        "membership-changed",
        9200,
    );
    metadata_part(
        "e7",
        r#"{"membershipId":"m-two","change":"access-set","access":"member"}"#,
        9200,
    );
    event(
        "e8",
        "legacy-reserved-group",
        8,
        Some("m-one"),
        "message",
        9300,
    );
    message_part("e8", "legacy-reserved-group", "final hello", 9300);
    event(
        "e9",
        "legacy-reserved-group",
        9,
        Some("m-owner"),
        "membership-changed",
        9400,
    );
    metadata_part(
        "e9",
        r#"{"membershipId":"m-one","principalId":"agent:one","change":"joined"}"#,
        9400,
    );
    event(
        "e10",
        "legacy-reserved-group",
        10,
        None,
        "membership-changed",
        9500,
    );
    metadata_part(
        "e10",
        r#"{"membershipId":"m-one","principalId":"agent:one","change":"joined"}"#,
        9500,
    );
    connection
        .execute(
            "INSERT INTO event_parts(id, event_id, ordinal, kind, content, created_at)
                 VALUES ('e10-extra', 'e10', 1, 'text', 'preserve this near-match', 9500)",
            [],
        )
        .unwrap();
    event(
        "e11",
        "legacy-reserved-group",
        11,
        None,
        "membership-changed",
        9600,
    );
    metadata_part(
        "e11",
        r#"{"membershipId":"m-one","principalId":"agent:two","change":"joined"}"#,
        9600,
    );
    event(
        "e12",
        "legacy-reserved-group",
        12,
        None,
        "membership-changed",
        9700,
    );
    metadata_part(
        "e12",
        r#"{"membershipId":"m-owner","principalId":"human:local","change":"joined"}"#,
        9700,
    );

    event("ce1", "custom-group", 1, Some("mc-owner"), "message", 1100);
    message_part("ce1", "custom-group", "custom message", 1100);
    event("ce2", "custom-group", 2, None, "membership-changed", 2000);
    metadata_part(
        "ce2",
        r#"{"membershipId":"mc-two","principalId":"agent:two","change":"joined"}"#,
        2000,
    );

    connection
        .execute(
            "INSERT INTO migration_provenance(source_kind, source_identity, conversation_id)
                 VALUES ('group', 'lico-group-default', 'legacy-reserved-group')",
            [],
        )
        .unwrap();
}

fn fixture_database(root: &Path) -> std::path::PathBuf {
    root.join("client-state")
        .join("conversations")
        .join("conversations.sqlite3")
}

fn assert_open_preserves_unrecognized_schema(
    root: &Path,
    seeded_version: &str,
    open: fn(&Path) -> StoreResult<ConversationStore>,
    expect_owner_tables_in_legacy: bool,
) {
    let database = fixture_database(root);
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE retained_fixture(value TEXT NOT NULL);
                 INSERT INTO retained_fixture VALUES ('synthetic retained data');",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO schema_meta VALUES ('version', ?1)",
            [seeded_version],
        )
        .unwrap();
    drop(connection);

    let store = open(root).unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let connection = Connection::open(&database).unwrap();
    // A version this build does not recognize belongs to another owner:
    // the marker and every unrecognized row survive verbatim while this
    // build's missing tables are created around them.
    let version: String = connection
        .query_row(
            "SELECT value FROM schema_meta WHERE key='version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, seeded_version);
    let retained: String = connection
        .query_row("SELECT value FROM retained_fixture", [], |row| row.get(0))
        .unwrap();
    assert_eq!(retained, "synthetic retained data");
    let owner_tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name='conversations'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner_tables, i64::from(expect_owner_tables_in_legacy));
    drop(connection);
}

fn open_fixture_connection(root: &Path) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(fixture_database(root)).unwrap();
    configure_connection(&connection).unwrap();
    connection
}

fn snapshot_group(root: &Path, conversation_id: &str) -> String {
    let connection = open_fixture_connection(root);
    let mut out = String::new();
    let queries: Vec<(&str, &str)> = vec![
        (
            "conversations",
            "SELECT id, title, archived, pinned, is_group, revision, created_at, updated_at
                 FROM conversations WHERE id=?1",
        ),
        (
            "memberships",
            "SELECT id, conversation_id, principal_id, access, status, joined_at, left_at
                 FROM memberships WHERE conversation_id=?1 ORDER BY id",
        ),
        (
            "events",
            "SELECT id, conversation_id, sequence, author_membership_id, kind, causation_id,
                 correlation_id, created_at, finalized
                 FROM events WHERE conversation_id=?1 ORDER BY sequence, id",
        ),
        (
            "event_parts",
            "SELECT id, event_id, ordinal, kind, content, created_at FROM event_parts
                 WHERE event_id IN (SELECT id FROM events WHERE conversation_id=?1)
                 ORDER BY event_id, ordinal, id",
        ),
        (
            "event_search",
            "SELECT event_id, conversation_id, content FROM event_search
                 WHERE conversation_id=?1 ORDER BY event_id",
        ),
    ];
    for (table, sql) in queries {
        let mut statement = connection.prepare(sql).unwrap();
        let mut rows = statement.query(params![conversation_id]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let mut values = Vec::new();
            for index in 0..row.as_ref().column_count() {
                values.push(format!(
                    "{:?}",
                    row.get::<_, rusqlite::types::Value>(index).unwrap()
                ));
            }
            out.push_str(&format!(
                "{table}|{}
",
                values.join("|")
            ));
        }
    }
    out
}

fn snapshot_database(root: &Path) -> String {
    let connection = open_fixture_connection(root);
    let mut out = String::new();
    let tables = [
        "principals",
        "conversations",
        "memberships",
        "events",
        "event_parts",
        "event_search",
        "source_links",
        "runtime_bindings",
        "conversation_dispatches",
        "subagent_dispatch_claims",
        "subagent_mcp_inbound",
        "migration_provenance",
        "schema_meta",
    ];
    for table in tables {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let mut values = Vec::new();
            for index in 0..row.as_ref().column_count() {
                values.push(format!(
                    "{:?}",
                    row.get::<_, rusqlite::types::Value>(index).unwrap()
                ));
            }
            out.push_str(&format!(
                "{table}|{}
",
                values.join("|")
            ));
        }
    }
    out
}

fn schema_version(root: &Path) -> String {
    let connection = open_fixture_connection(root);
    connection
        .query_row(
            "SELECT value FROM schema_meta WHERE key='version'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn agent(agent_id: &str, display_name: &str) -> Principal {
    Principal {
        id: agent_id.into(),
        kind: PrincipalKind::Agent,
        display_name: display_name.into(),
        agent_id: Some(agent_id.into()),
        created_at_unix_ms: 1,
    }
}

#[path = "tests_events.rs"]
mod events;

#[path = "tests_paging.rs"]
mod paging;

#[path = "tests_schema_open.rs"]
mod schema_open;

#[path = "tests_migrations.rs"]
mod migrations;

#[path = "tests_runtime.rs"]
mod runtime;

#[path = "tests_profiles.rs"]
mod profiles;
