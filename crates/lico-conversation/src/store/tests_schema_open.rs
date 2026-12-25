use super::*;
use sha2::{Digest, Sha256};
use std::time::Instant;

fn sha256_file(path: &Path) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    Sha256::digest(&bytes).to_vec()
}

fn db_schema_version(path: &Path) -> String {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    conn.query_row(
        "SELECT value FROM schema_meta WHERE key='version'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn current_alias_is_readable_before_open_and_adopted_atomically() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let directory = conversation_store_root(root);
    let alias = directory.join("v21");
    let prior = alias.join(DATABASE_FILE);
    let store = ConversationStore::open_at_exact_path(&prior).unwrap();
    let room = store.create_conversation("Retained room", owner()).unwrap();
    drop(store);
    std::fs::write(alias.join("retained"), "unrelated").unwrap();
    assert_eq!(canonical_database_path(root), prior);
    assert!(!directory.join("current").exists());
    let active = directory.join("current").join(DATABASE_FILE);
    for _ in 0..2 {
        let store = ConversationStore::open(root).unwrap();
        assert_eq!(store.db_path(), active);
        assert_eq!(store.get(&room.id).unwrap().title, "Retained room");
        assert_eq!(
            resolve_portable_root_from_db_path(store.db_path()).as_deref(),
            Some(root)
        );
    }
    assert!(!alias.exists());
    assert_eq!(
        std::fs::read_to_string(directory.join("current/retained")).unwrap(),
        "unrelated"
    );
}

#[test]
fn conflicting_or_invalid_alias_does_not_replace_or_initialize_a_database() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let directory = conversation_store_root(root);
    let prior = directory.join("v21").join(DATABASE_FILE);
    let active = directory.join("current").join(DATABASE_FILE);
    std::fs::create_dir_all(prior.parent().unwrap()).unwrap();
    std::fs::write(&prior, b"invalid database").unwrap();
    assert!(ConversationStore::open(root).is_err());
    assert!(!active.exists());
    assert_eq!(std::fs::read(&prior).unwrap(), b"invalid database");
    drop(ConversationStore::open_at_exact_path(&active).unwrap());
    let before = sha256_file(&active);
    assert!(ConversationStore::open(root).is_err());
    assert_eq!(sha256_file(&active), before);
    assert_eq!(std::fs::read(&prior).unwrap(), b"invalid database");
    assert!(!quarantine_root(root).exists());
}

#[test]
fn active_alias_writer_blocks_relocation_until_commit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let directory = conversation_store_root(root);
    let prior = directory.join("v21").join(DATABASE_FILE);
    drop(ConversationStore::open_at_exact_path(&prior).unwrap());
    let writer = Connection::open(&prior).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE; CREATE TABLE pending(value TEXT); INSERT INTO pending VALUES ('kept');").unwrap();
    assert!(ConversationStore::open(root).is_err());
    assert!(!directory.join("current").exists());
    writer.execute_batch("COMMIT;").unwrap();
    drop(writer);
    let store = ConversationStore::open(root).unwrap();
    let value = Connection::open(store.db_path())
        .unwrap()
        .query_row("SELECT value FROM pending", [], |row| {
            row.get::<_, String>(0)
        })
        .unwrap();
    assert_eq!(value, "kept");
}

#[test]
fn unpublished_snapshots_are_not_import_sources_or_replayed_as_migrations() {
    for version in ["1", "2", "5", "6", "11", "17", "999"] {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE schema_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE runs(value TEXT); INSERT INTO runs VALUES ('retained');",
            )
            .unwrap();
        connection
            .execute("INSERT INTO schema_meta VALUES ('version',?1)", [version])
            .unwrap();
        assert!(validate_migration_source(&connection).is_err());
        initialize_schema(&mut connection).unwrap();
        let retained: String = connection
            .query_row("SELECT value FROM runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(retained, "retained");
        let stamp: String = connection
            .query_row(
                "SELECT value FROM schema_meta WHERE key='version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamp, version);
    }
}

#[test]
fn open_preserves_unpublished_schema_rows_while_initializing() {
    let root = std::env::temp_dir().join(format!("lico-conv-unsupported-{}", Uuid::new_v4()));
    assert_open_preserves_unrecognized_schema(&root, "13", ConversationStore::open, false);
    assert!(canonical_database_path(&root).is_file());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_isolates_current_generation_and_leaves_prior_stores_untouched() {
    let root = std::env::temp_dir().join(format!("lico-conv-isolated-{}", Uuid::new_v4()));

    // Seed legacy client-state v19, generation-isolated v19, and v20 stores.
    let legacy_path = legacy_database_path(&root);
    let prior_path = conversation_store_root(&root)
        .join("v19")
        .join(DATABASE_FILE);
    let recent_path = conversation_store_root(&root)
        .join("v20")
        .join(DATABASE_FILE);

    for (path, version, title) in [
        (&legacy_path, "19", "Legacy v19 Room"),
        (&prior_path, "19", "Isolated v19 Room"),
        (&recent_path, "20", "Isolated v20 Room"),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(path).unwrap();
        let ddl = released_source::supported_conversation_schema(19);
        conn.execute_batch(&ddl).unwrap();
        conn.execute(
            "INSERT INTO schema_meta(key, value) VALUES ('version', ?1)",
            params![version],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations(id, title, pinned, is_group, created_at, updated_at)
             VALUES (?1, ?2, 0, 1, 100, 200)",
            params![format!("conv-{version}"), title],
        )
        .unwrap();
        conn.close().unwrap();
    }

    let legacy_hash_before = sha256_file(&legacy_path);
    let prior_hash_before = sha256_file(&prior_path);
    let recent_hash_before = sha256_file(&recent_path);

    let start = Instant::now();
    let store = ConversationStore::open(&root).unwrap();
    let elapsed = start.elapsed();

    assert_eq!(store.db_path(), canonical_database_path(&root));
    assert_eq!(db_schema_version(store.db_path()), CURRENT_SCHEMA_VERSION);
    assert!(
        store.list(false).unwrap().is_empty(),
        "fresh current store must not auto-open or block on legacy generations"
    );
    assert!(
        elapsed.as_millis() < 2_000,
        "fresh generation open should be fast, took {elapsed:?}"
    );
    assert_eq!(sha256_file(&legacy_path), legacy_hash_before);
    assert_eq!(sha256_file(&prior_path), prior_hash_before);
    assert_eq!(sha256_file(&recent_path), recent_hash_before);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(store.db_path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(store.db_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_quarantines_corrupt_current_generation_and_boots_fresh() {
    let root = std::env::temp_dir().join(format!("lico-conv-corrupt-current-{}", Uuid::new_v4()));
    let db_path = canonical_database_path(&root);
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let corrupt_bytes = b"not a valid sqlite database payload -- preserve every byte";
    let wal_bytes = b"synthetic wal sidecar bytes";
    std::fs::write(&db_path, corrupt_bytes).unwrap();
    std::fs::write(sidecar_path(&db_path, "-wal"), wal_bytes).unwrap();

    let store = ConversationStore::open(&root).unwrap();
    assert_eq!(store.db_path(), db_path);
    assert_eq!(db_schema_version(&db_path), CURRENT_SCHEMA_VERSION);
    let owner = Principal {
        id: "human:local".to_owned(),
        kind: PrincipalKind::Human,
        display_name: "Local User".to_owned(),
        agent_id: None,
        created_at_unix_ms: 1,
    };
    let created = store
        .create_group_with_id("conv-fresh", "Fresh Post-Quarantine Room", owner)
        .unwrap();
    assert_eq!(created.title, "Fresh Post-Quarantine Room");

    let q_root = quarantine_root(&root);
    let entries: Vec<_> = std::fs::read_dir(&q_root)
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(entries.len(), 1);
    let q_dir = entries[0].path();
    assert!(
        q_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("{CURRENT_DIRECTORY}-"))
    );
    assert_eq!(
        std::fs::read(q_dir.join(DATABASE_FILE)).unwrap(),
        corrupt_bytes
    );
    assert_eq!(
        std::fs::read(q_dir.join(format!("{DATABASE_FILE}-wal"))).unwrap(),
        wal_bytes
    );
    assert!(q_dir.join("quarantine.json").is_file());

    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_quarantines_incomplete_or_missing_column_current_generation_and_boots_fresh() {
    for case in ["incomplete_tables", "missing_column"] {
        let root = std::env::temp_dir().join(format!(
            "lico-conv-incompat-current-{case}-{}",
            Uuid::new_v4()
        ));
        let db_path = canonical_database_path(&root);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let mut conn = Connection::open(&db_path).unwrap();
        if case == "incomplete_tables" {
            conn.execute_batch(&format!(
                "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO schema_meta VALUES ('version', '{CURRENT_SCHEMA_VERSION}');
                 CREATE TABLE retained_fixture(value TEXT NOT NULL);
                 INSERT INTO retained_fixture VALUES ('synthetic retained data');"
            ))
            .unwrap();
        } else {
            initialize_schema(&mut conn).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=DELETE;
                 CREATE TABLE retained_fixture(value TEXT NOT NULL);
                 INSERT INTO retained_fixture VALUES ('synthetic retained data');
                 ALTER TABLE events DROP COLUMN finalized;",
            )
            .unwrap();
        }
        drop(conn);
        let original_bytes = std::fs::read(&db_path).unwrap();

        let store = ConversationStore::open(&root).unwrap();
        assert_eq!(db_schema_version(&db_path), CURRENT_SCHEMA_VERSION);
        assert!(store.list(false).unwrap().is_empty());

        let q_entries: Vec<_> = std::fs::read_dir(quarantine_root(&root))
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(q_entries.len(), 1, "case={case}");
        let preserved = q_entries[0].path().join(DATABASE_FILE);
        assert_eq!(
            std::fs::read(&preserved).unwrap(),
            original_bytes,
            "case={case} must preserve every byte untouched"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn open_quarantines_orphaned_sqlite_sidecars_and_boots_fresh() {
    for suffix in ["-wal", "-shm"] {
        let root = std::env::temp_dir().join(format!(
            "lico-conv-orphan-current-{}-{}",
            suffix.trim_start_matches('-'),
            Uuid::new_v4()
        ));
        let db_path = canonical_database_path(&root);
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let sidecar = sidecar_path(&db_path, suffix);
        std::fs::write(&sidecar, b"synthetic retained sidecar").unwrap();

        let store = ConversationStore::open(&root).unwrap();
        assert_eq!(db_schema_version(&db_path), CURRENT_SCHEMA_VERSION);
        let q_entries: Vec<_> = std::fs::read_dir(quarantine_root(&root))
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(q_entries.len(), 1);
        assert_eq!(
            std::fs::read(q_entries[0].path().join(format!("{DATABASE_FILE}{suffix}"))).unwrap(),
            b"synthetic retained sidecar"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn open_initializes_existing_empty_or_unrelated_store_without_losing_rows() {
    for seed in [
        "",
        "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL); INSERT INTO schema_meta VALUES ('format', 'synthetic'); CREATE TABLE retained_fixture(value TEXT NOT NULL); INSERT INTO retained_fixture VALUES ('synthetic retained data');",
    ] {
        let root = std::env::temp_dir().join(format!("lico-conv-empty-{}", Uuid::new_v4()));
        let database = canonical_database_path(&root);
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let connection = Connection::open(&database).unwrap();
        connection.execute_batch(seed).unwrap();
        drop(connection);
        let store = ConversationStore::open(&root).unwrap();
        store.checkpoint().unwrap();
        let connection = Connection::open(&database).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT value FROM schema_meta WHERE key='version'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            CURRENT_SCHEMA_VERSION
        );
        if !seed.is_empty() {
            assert_eq!(
                connection
                    .query_row("SELECT value FROM retained_fixture", [], |row| row
                        .get::<_, String>(0))
                    .unwrap(),
                "synthetic retained data"
            );
        }
        drop(connection);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn migration_open_upgrades_published_schema_without_admission() {
    let root = std::env::temp_dir().join(format!("lico-conv-admission-{}", Uuid::new_v4()));
    std::fs::create_dir_all(fixture_database(&root).parent().unwrap()).unwrap();
    let fixture = open_fixture_connection(&root);
    fixture
        .execute_batch(&released_source::supported_conversation_schema(12))
        .unwrap();
    fixture
        .execute_batch("INSERT INTO schema_meta(key, value) VALUES ('version', '12');")
        .unwrap();
    fixture.close().unwrap();

    let store = ConversationStore::open_for_migration(&root).unwrap();
    assert_eq!(schema_version(&root), CURRENT_SCHEMA_VERSION);
    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn migration_open_upgrades_published_store_without_preferred_source_id() {
    let root = std::env::temp_dir().join(format!("lico-conv-v19-upgrade-{}", Uuid::new_v4()));
    std::fs::create_dir_all(fixture_database(&root).parent().unwrap()).unwrap();
    let fixture = open_fixture_connection(&root);
    fixture
        .execute_batch(&released_source::supported_conversation_schema(19))
        .unwrap();
    fixture
        .execute_batch(
            "INSERT INTO schema_meta(key, value) VALUES ('version', '19');
             INSERT INTO principals(id, kind, display_name, agent_id, created_at)
               VALUES ('human:local', 'human', 'Local User', NULL, 1),
                      ('agent:codex', 'agent', 'Codex', 'codex', 1);
             INSERT INTO conversations(id, title, pinned, is_group, created_at, updated_at)
               VALUES ('conv-v19', 'Retained v0.4.0 Room', 0, 1, 100, 200);
             INSERT INTO memberships(id, conversation_id, principal_id, access, status, joined_at)
               VALUES ('mem-human', 'conv-v19', 'human:local', 'owner', 'active', 100),
                      ('mem-agent', 'conv-v19', 'agent:codex', 'member', 'active', 100);
             INSERT INTO membership_profiles(
               membership_id, revision, responsibility, required_capabilities,
               preferred_capabilities, skill_references, preferred_model,
               preferred_reasoning_effort, preferred_environment,
               preferred_permission_mode, preferred_instructions,
               preferred_context_window, updated_at
             ) VALUES (
               'mem-agent', 1, 'member', '[]', '[]', '[]', 'gpt-5',
               'high', NULL, 'default', 'Keep concise', 128000, 200
             );",
        )
        .unwrap();
    fixture.close().unwrap();

    let store = ConversationStore::open_for_migration(&root).unwrap();
    assert_eq!(schema_version(&root), CURRENT_SCHEMA_VERSION);
    let conversation = store.get("conv-v19").unwrap();
    assert_eq!(conversation.title, "Retained v0.4.0 Room");
    let has_source_col: bool = store
        .with_connection(|conn| {
            let mut stmt = conn.prepare("PRAGMA table_info(membership_profiles)")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<std::collections::BTreeSet<_>>>()?;
            Ok(cols.contains("preferred_source_id"))
        })
        .unwrap();
    assert!(
        has_source_col,
        "upgraded v19 store must carry preferred_source_id"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_preserves_rows_in_a_wal_backed_unsupported_schema() {
    let root = std::env::temp_dir().join(format!("lico-conv-wal-{}", Uuid::new_v4()));
    let database = fixture_database(&root);
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let connection = Connection::open(&database).unwrap();
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
    connection
        .execute_batch(
            "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO schema_meta VALUES ('version', '13');
                 CREATE TABLE retained_fixture(value TEXT NOT NULL);
                 INSERT INTO retained_fixture VALUES ('synthetic retained data');",
        )
        .unwrap();
    drop(connection);

    let store = ConversationStore::open(&root).unwrap();
    store.checkpoint().unwrap();
    drop(store);

    let connection = Connection::open(&database).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT value FROM schema_meta WHERE key='version'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "13"
    );
    assert_eq!(
        connection
            .query_row("SELECT value FROM retained_fixture", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "synthetic retained data"
    );
    drop(connection);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn migration_open_preserves_unpublished_schema_rows_while_initializing() {
    let root = std::env::temp_dir().join(format!("lico-conv-migration-{}", Uuid::new_v4()));
    assert_open_preserves_unrecognized_schema(
        &root,
        "17",
        ConversationStore::open_for_migration,
        true,
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_at_exact_path_opens_without_quarantine_or_redirection() {
    let root = std::env::temp_dir().join(format!("lico-conv-exact-{}", Uuid::new_v4()));
    let exact = root.join("custom").join("exact.sqlite3");
    let store = ConversationStore::open_at_exact_path(&exact).unwrap();
    assert_eq!(store.db_path(), exact);
    assert_eq!(db_schema_version(&exact), CURRENT_SCHEMA_VERSION);
    let _ = std::fs::remove_dir_all(&root);
}
