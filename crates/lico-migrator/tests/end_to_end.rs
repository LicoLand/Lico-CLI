use ed25519_dalek::SigningKey as Ed25519SigningKey;
use lico_conversation::store::{
    CURRENT_SCHEMA_VERSION, ConversationStore, canonical_database_path, conversation_store_root,
    legacy_database_path,
};
use lico_conversation::{Principal, PrincipalKind};
use lico_migrator::manifest::{pack_tar_gz_bundle, sha256_hex};
use lico_migrator::verify::{DualSigningKeys, TrustKeySet, sign_manifest};
use lico_migrator::{BUILTIN_PATCH_VERSION, execute_migrate_cli};
use ml_dsa::{Keypair as _, MlDsa87, Seed, SigningKey as MlDsaSigningKey};
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

const STRATEGY_PATCH_WASM: &[u8] = include_bytes!("fixtures/strategy_patch.wasm");

#[test]
fn changed_source_is_refused_before_target_creation() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let path = legacy_database_path(root);
    seed_legacy_db(&path, "original", "Historical", "retained");
    let sources = lico_migrator::discovery::discover_conversation_sources(root);
    assert_eq!(sources.len(), 1);
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE schema_meta SET value='11' WHERE key='version'", [])
        .unwrap();
    let result = lico_migrator::sandbox::run_wasm_migration(
        root,
        &sources[0],
        lico_migrator::BUILTIN_MIGRATOR_WASM,
        BUILTIN_PATCH_VERSION,
        false,
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("migration source changed")
    );
    assert!(!canonical_database_path(root).exists());
}

#[test]
fn status_only_admits_matching_published_sources_and_reads_existing_watermarks() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let directory = conversation_store_root(root);
    for (name, stamp) in [
        ("v11", "11"),
        ("v12", "12"),
        ("v18", "18"),
        ("v19", "20"),
        ("v22", "22"),
    ] {
        let dir = directory.join(name);
        fs::create_dir_all(&dir).unwrap();
        let db = Connection::open(dir.join("conversations.sqlite3")).unwrap();
        db.execute_batch("CREATE TABLE schema_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL)")
            .unwrap();
        db.execute("INSERT INTO schema_meta VALUES ('version',?1)", [stamp])
            .unwrap();
    }
    let alias = directory.join("v21/conversations.sqlite3");
    drop(ConversationStore::open_at_exact_path(&alias).unwrap());
    let db = Connection::open(&alias).unwrap();
    db.execute_batch("CREATE TABLE migration_watermarks(domain TEXT,source_id TEXT,patch_version TEXT,imported_records INTEGER,updated_at INTEGER);
        INSERT INTO migration_watermarks VALUES ('conversation','store-v12','fixture',3,1);").unwrap();
    drop(db);
    for _ in 0..2 {
        let status = execute_migrate_cli(root, &args(&["status"])).unwrap();
        assert_eq!(status["pendingMigrations"].as_array().unwrap().len(), 1);
        assert_eq!(status["pendingMigrations"][0]["sourceId"], "store-v18");
        assert_eq!(status["completedMigrations"][0]["sourceId"], "store-v12");
        assert!(alias.exists());
        assert!(!directory.join("current").exists());
    }
    drop(ConversationStore::open(root).unwrap());
    let status = execute_migrate_cli(root, &args(&["status"])).unwrap();
    assert_eq!(status["completedMigrations"][0]["importedRecords"], 3);
}

fn make_test_signing_material() -> (Ed25519SigningKey, [u8; 32], TrustKeySet) {
    let ed_sk = Ed25519SigningKey::from_bytes(&[0x42u8; 32]);
    let ml_seed = [0x77u8; 32];
    let ml_sk = MlDsaSigningKey::<MlDsa87>::from_seed(
        &Seed::try_from(ml_seed.as_slice()).expect("32-byte seed"),
    );

    let mut trust = TrustKeySet::default();
    trust.insert_ed25519("root-ed-1", &ed_sk.verifying_key());
    trust.insert_ml_dsa87("root-pq-1", &ml_sk.verifying_key());
    (ed_sk, ml_seed, trust)
}

fn write_trust_file(dir: &Path, trust: &TrustKeySet) -> std::path::PathBuf {
    let path = dir.join("trust_keys.json");
    fs::write(&path, serde_json::to_vec_pretty(trust).unwrap()).unwrap();
    path
}

fn seed_legacy_db(db_path: &Path, conv_id: &str, title: &str, msg: &str) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO schema_meta VALUES ('version', '19');
         CREATE TABLE principals(
           id TEXT PRIMARY KEY, kind TEXT NOT NULL, display_name TEXT NOT NULL,
           agent_id TEXT, created_at INTEGER NOT NULL
         );
         CREATE TABLE conversations(
           id TEXT PRIMARY KEY, title TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0,
           pinned INTEGER NOT NULL DEFAULT 0, is_group INTEGER NOT NULL DEFAULT 0,
           strategy_revision TEXT, assistant_membership_id TEXT,
           revision INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
         );
         CREATE TABLE memberships(
           id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, principal_id TEXT NOT NULL,
           access TEXT NOT NULL, status TEXT NOT NULL, joined_at INTEGER NOT NULL, left_at INTEGER
         );
         -- Note: intentionally omits preferred_source_id to emulate published v19 schema!
         CREATE TABLE membership_profiles(
           membership_id TEXT PRIMARY KEY, revision INTEGER NOT NULL,
           responsibility TEXT NOT NULL DEFAULT 'member',
           required_capabilities TEXT NOT NULL DEFAULT '[]',
           preferred_capabilities TEXT NOT NULL DEFAULT '[]',
           skill_references TEXT NOT NULL DEFAULT '[]',
           preferred_model TEXT, preferred_reasoning_effort TEXT,
           preferred_environment TEXT, preferred_permission_mode TEXT,
           preferred_instructions TEXT, preferred_context_window INTEGER,
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE events(
           id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, sequence INTEGER NOT NULL,
           author_membership_id TEXT, kind TEXT NOT NULL, causation_id TEXT, correlation_id TEXT,
           created_at INTEGER NOT NULL, finalized INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE event_parts(
           id TEXT PRIMARY KEY, event_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
           kind TEXT NOT NULL, content TEXT NOT NULL, runtime_cursor INTEGER,
           execution_kind TEXT, created_at INTEGER NOT NULL
         );
         INSERT INTO principals VALUES
           ('human:{conv_id}', 'human', 'Legacy Owner', NULL, 100),
           ('agent:{conv_id}', 'agent', 'Codex', 'codex', 100);
         INSERT INTO conversations(id, title, archived, pinned, is_group, strategy_revision, assistant_membership_id, revision, created_at, updated_at)
           VALUES ('{conv_id}', '{title}', 0, 0, 1, NULL, 'mem-agent-{conv_id}', 1, 100, 200);
         INSERT INTO memberships VALUES
           ('mem-human-{conv_id}', '{conv_id}', 'human:{conv_id}', 'owner', 'active', 100, NULL),
           ('mem-agent-{conv_id}', '{conv_id}', 'agent:{conv_id}', 'member', 'active', 100, NULL);
         INSERT INTO membership_profiles VALUES
           ('mem-agent-{conv_id}', 1, 'assistant', '[]', '[]', '[]', 'gpt-5', 'high', NULL, 'default', 'Be concise', 128000, 200);
         INSERT INTO events VALUES
           ('evt-{conv_id}-1', '{conv_id}', 1, 'mem-human-{conv_id}', 'message', NULL, NULL, 150, 1);
         INSERT INTO event_parts VALUES
           ('part-{conv_id}-1', 'evt-{conv_id}-1', 0, 'text', '{msg}', NULL, NULL, 150);"
    ))
    .unwrap();
    conn.close().unwrap();
}

fn seed_isolated_db(db_path: &Path, conv_id: &str, title: &str, msg: &str) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE schema_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO schema_meta VALUES ('version', '20');
         CREATE TABLE principals(
           id TEXT PRIMARY KEY, kind TEXT NOT NULL, display_name TEXT NOT NULL,
           agent_id TEXT, created_at INTEGER NOT NULL
         );
         CREATE TABLE conversations(
           id TEXT PRIMARY KEY, title TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0,
           pinned INTEGER NOT NULL DEFAULT 0, is_group INTEGER NOT NULL DEFAULT 0,
           strategy_revision TEXT, assistant_membership_id TEXT,
           revision INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
         );
         CREATE TABLE memberships(
           id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, principal_id TEXT NOT NULL,
           access TEXT NOT NULL, status TEXT NOT NULL, joined_at INTEGER NOT NULL, left_at INTEGER
         );
         CREATE TABLE membership_profiles(
           membership_id TEXT PRIMARY KEY, revision INTEGER NOT NULL,
           responsibility TEXT NOT NULL DEFAULT 'member',
           required_capabilities TEXT NOT NULL DEFAULT '[]',
           preferred_capabilities TEXT NOT NULL DEFAULT '[]',
           skill_references TEXT NOT NULL DEFAULT '[]',
           preferred_model TEXT, preferred_reasoning_effort TEXT,
           preferred_environment TEXT, preferred_permission_mode TEXT,
           preferred_instructions TEXT, preferred_context_window INTEGER,
           preferred_source_id TEXT,
           updated_at INTEGER NOT NULL
         );
         CREATE TABLE events(
           id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, sequence INTEGER NOT NULL,
           author_membership_id TEXT, kind TEXT NOT NULL, causation_id TEXT, correlation_id TEXT,
           created_at INTEGER NOT NULL, finalized INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE event_parts(
           id TEXT PRIMARY KEY, event_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
           kind TEXT NOT NULL, content TEXT NOT NULL, runtime_cursor INTEGER,
           execution_kind TEXT, created_at INTEGER NOT NULL
         );
         INSERT INTO principals VALUES ('human:{conv_id}', 'human', 'v20 Owner', NULL, 300);
         INSERT INTO conversations(id, title, archived, pinned, is_group, strategy_revision, assistant_membership_id, revision, created_at, updated_at)
           VALUES ('{conv_id}', '{title}', 0, 1, 1, NULL, NULL, 2, 300, 400);
         INSERT INTO memberships VALUES
           ('mem-human-{conv_id}', '{conv_id}', 'human:{conv_id}', 'owner', 'active', 300, NULL);
         INSERT INTO membership_profiles VALUES
           ('mem-human-{conv_id}', 1, 'member', '[]', '[]', '[]', NULL, NULL, NULL, NULL, NULL, NULL, 'cli', 400);
         INSERT INTO events VALUES
           ('evt-{conv_id}-1', '{conv_id}', 1, 'mem-human-{conv_id}', 'message', NULL, NULL, 350, 1);
         INSERT INTO event_parts VALUES
           ('part-{conv_id}-1', 'evt-{conv_id}-1', 0, 'text', '{msg}', NULL, NULL, 350);"
    ))
    .unwrap();
    conn.close().unwrap();
}

fn file_sha256(path: &Path) -> String {
    sha256_hex(&fs::read(path).unwrap())
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn end_to_end_discovery_hot_patch_verification_and_idempotent_wasm_migration() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // 1. Seed legacy client-state v19 DB AND generation-isolated stores/conversation/v20 DB.
    let legacy_path = legacy_database_path(root);
    let isolated_path = conversation_store_root(root)
        .join("v20")
        .join("conversations.sqlite3");
    seed_legacy_db(
        &legacy_path,
        "conv-v19-old",
        "Historical v19 Room",
        "Hello from v19 history searchable-alpha",
    );
    seed_isolated_db(
        &isolated_path,
        "conv-v20-old",
        "Historical v20 Room",
        "Hello from v20 history searchable-beta",
    );
    let legacy_sha_before = file_sha256(&legacy_path);
    let isolated_sha_before = file_sha256(&isolated_path);

    // Status discovers BOTH unmigrated stores without creating current!
    let status = execute_migrate_cli(root, &args(&["status"])).unwrap();
    assert_eq!(status["schemaVersion"], "licoup.migrate.status.v1");
    assert_eq!(status["currentSchemaVersion"], CURRENT_SCHEMA_VERSION);
    assert_eq!(status["activePatchVersion"], BUILTIN_PATCH_VERSION);
    assert_eq!(status["hotPatchInstalled"], false);
    assert!(!canonical_database_path(root).exists());
    let pending = status["pendingMigrations"].as_array().unwrap();
    assert_eq!(pending.len(), 2);
    let source_ids: Vec<&str> = pending
        .iter()
        .map(|p| p["sourceId"].as_str().unwrap())
        .collect();
    assert!(source_ids.contains(&"legacy-client-state"));
    assert!(source_ids.contains(&"store-v20"));

    // 2. Client boots current and creates a brand-new conversation BEFORE migration runs.
    let store = ConversationStore::open(root).unwrap();
    let owner = Principal {
        id: "human:current-owner".to_owned(),
        kind: PrincipalKind::Human,
        display_name: "New current User".to_owned(),
        agent_id: None,
        created_at_unix_ms: 900,
    };
    let created = store
        .create_group_with_id("conv-current-new", "Brand New current Conversation", owner)
        .unwrap();
    assert_eq!(created.id, "conv-current-new");
    drop(store);

    // 3. Hot-install dual-signed `.licomig` patch v2 and verify tamper rejections!
    let (ed_sk, ml_seed, trust) = make_test_signing_material();
    let trust_path = write_trust_file(tmp.path(), &trust);
    let trust_str = trust_path.to_str().unwrap();

    let signing_keys = DualSigningKeys {
        ed25519_key_id: "root-ed-1",
        ed25519_signing_key: &ed_sk,
        ml_dsa87_key_id: "root-pq-1",
        ml_dsa87_seed: &ml_seed,
    };
    let valid_manifest = sign_manifest(
        "2.0.0",
        "0.5.0",
        vec!["conversation".to_owned()],
        STRATEGY_PATCH_WASM,
        &signing_keys,
    )
    .unwrap();

    // 3a. Tampered Wasm bytes must fail closed.
    let mut tampered_wasm = STRATEGY_PATCH_WASM.to_vec();
    tampered_wasm.push(0x00);
    let tampered_bundle_path = tmp.path().join("tampered-wasm.licomig");
    fs::write(
        &tampered_bundle_path,
        pack_tar_gz_bundle(&valid_manifest, &tampered_wasm).unwrap(),
    )
    .unwrap();
    let err = execute_migrate_cli(
        root,
        &args(&[
            "patch",
            "update",
            "--bundle",
            tampered_bundle_path.to_str().unwrap(),
            "--trust-keys",
            trust_str,
        ]),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");

    // 3b. Valid Ed25519 + corrupted ML-DSA-87 signature must fail closed!
    let mut bad_pq_manifest = valid_manifest.clone();
    bad_pq_manifest.ml_dsa87_signature = {
        use base64::Engine as _;
        let mut raw = base64::engine::general_purpose::STANDARD
            .decode(&valid_manifest.ml_dsa87_signature)
            .unwrap();
        raw[10] ^= 0xFF;
        base64::engine::general_purpose::STANDARD.encode(raw)
    };
    let bad_pq_bundle_path = tmp.path().join("bad-pq.licomig");
    fs::write(
        &bad_pq_bundle_path,
        pack_tar_gz_bundle(&bad_pq_manifest, STRATEGY_PATCH_WASM).unwrap(),
    )
    .unwrap();
    let err = execute_migrate_cli(
        root,
        &args(&[
            "patch",
            "update",
            "--bundle",
            bad_pq_bundle_path.to_str().unwrap(),
            "--trust-keys",
            trust_str,
        ]),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("ml-dsa-87"), "unexpected err: {err}");

    // 3c. Valid ML-DSA-87 + corrupted Ed25519 signature must fail closed!
    let mut bad_ed_manifest = valid_manifest.clone();
    bad_ed_manifest.ed25519_signature = {
        use base64::Engine as _;
        let mut raw = base64::engine::general_purpose::STANDARD
            .decode(&valid_manifest.ed25519_signature)
            .unwrap();
        raw[5] ^= 0xFF;
        base64::engine::general_purpose::STANDARD.encode(raw)
    };
    let bad_ed_bundle_path = tmp.path().join("bad-ed.licomig");
    fs::write(
        &bad_ed_bundle_path,
        pack_tar_gz_bundle(&bad_ed_manifest, STRATEGY_PATCH_WASM).unwrap(),
    )
    .unwrap();
    let err = execute_migrate_cli(
        root,
        &args(&[
            "patch",
            "update",
            "--bundle",
            bad_ed_bundle_path.to_str().unwrap(),
            "--trust-keys",
            trust_str,
        ]),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("ed25519"), "unexpected err: {err}");

    // 3d. Incompatible minClientVersion must fail closed.
    let future_manifest = sign_manifest(
        "9.0.0",
        "99.0.0",
        vec!["conversation".to_owned()],
        STRATEGY_PATCH_WASM,
        &signing_keys,
    )
    .unwrap();
    let future_bundle_path = tmp.path().join("future.licomig");
    fs::write(
        &future_bundle_path,
        pack_tar_gz_bundle(&future_manifest, STRATEGY_PATCH_WASM).unwrap(),
    )
    .unwrap();
    let err = execute_migrate_cli(
        root,
        &args(&[
            "patch",
            "update",
            "--bundle",
            future_bundle_path.to_str().unwrap(),
            "--trust-keys",
            trust_str,
        ]),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("requires client >="), "unexpected err: {err}");

    // 3e. Valid dual-signed v2 bundle succeeds and activates immediately.
    let valid_bundle_path = tmp.path().join("migrator-v2.licomig");
    fs::write(
        &valid_bundle_path,
        pack_tar_gz_bundle(&valid_manifest, STRATEGY_PATCH_WASM).unwrap(),
    )
    .unwrap();
    let update_res = execute_migrate_cli(
        root,
        &args(&[
            "patch",
            "update",
            "--bundle",
            valid_bundle_path.to_str().unwrap(),
            "--trust-keys",
            trust_str,
        ]),
    )
    .unwrap();
    assert_eq!(update_res["activePatchVersion"], "2.0.0");
    assert_eq!(update_res["hotPatchInstalled"], true);

    // Confirm `patch check` reports up-to-date against active 2.0.0.
    let manifest_path = tmp.path().join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&valid_manifest).unwrap(),
    )
    .unwrap();
    let check_res = execute_migrate_cli(
        root,
        &args(&[
            "patch",
            "check",
            "--manifest",
            manifest_path.to_str().unwrap(),
        ]),
    )
    .unwrap();
    assert_eq!(check_res["activePatchVersion"], "2.0.0");
    assert_eq!(check_res["updateAvailable"], false);

    // 4a. Dry-run executes hot-patched Wasm without mutating current.
    let dry_run = execute_migrate_cli(root, &args(&["run", "--dry-run"])).unwrap();
    assert_eq!(dry_run["patchVersion"], "2.0.0");
    assert_eq!(dry_run["dryRun"], true);
    let store = ConversationStore::open(root).unwrap();
    assert_eq!(store.list(false).unwrap().len(), 1);
    drop(store);

    // 4b. Real run executes hot-patched Wasm in wasmi and merges BOTH historical DBs!
    let run_res = execute_migrate_cli(root, &args(&["run"])).unwrap();
    assert_eq!(run_res["schemaVersion"], "licoup.migrate.run.v1");
    assert_eq!(run_res["patchVersion"], "2.0.0");
    assert_eq!(run_res["hotPatchInstalled"], true);
    assert_eq!(
        run_res["migratedDomains"],
        serde_json::json!(["conversation"])
    );

    let results = run_res["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    for r in results {
        assert!(r["importedRecords"].as_i64().unwrap() > 0);
        let logs = r["guestLogs"].as_array().unwrap();
        assert!(
            logs.iter()
                .any(|l| l.as_str().unwrap().contains("hot-patch-migrator-v2")),
            "expected hot-patch v2 guest log, got {logs:?}"
        );
    }

    // Verify source DB files are 100% byte-for-byte unchanged!
    assert_eq!(file_sha256(&legacy_path), legacy_sha_before);
    assert_eq!(file_sha256(&isolated_path), isolated_sha_before);

    // Verify current contains BOTH historical rooms AND the brand-new current room!
    let store = ConversationStore::open(root).unwrap();
    let list = store.list(false).unwrap();
    let titles: Vec<&str> = list.iter().map(|c| c.title.as_str()).collect();
    assert!(titles.contains(&"Brand New current Conversation"));
    assert!(titles.contains(&"Historical v19 Room"));
    assert!(titles.contains(&"Historical v20 Room"));
    assert_eq!(list.len(), 3);

    // Verify hot-patch v2 transformation actually executed in Wasm!
    let conn = Connection::open(store.db_path()).unwrap();
    let legacy_strategy: String = conn
        .query_row(
            "SELECT strategy_revision FROM conversations WHERE id='conv-v19-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_strategy, "hot-patch-v2");
    let isolated_strategy: String = conn
        .query_row(
            "SELECT strategy_revision FROM conversations WHERE id='conv-v20-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(isolated_strategy, "hot-patch-v2");

    // Verify v19 missing preferred_source_id mapped to NULL while v20 kept 'cli'.
    let legacy_src: Option<String> = conn
        .query_row(
            "SELECT preferred_source_id FROM membership_profiles WHERE membership_id='mem-agent-conv-v19-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_src, None);
    let isolated_src: Option<String> = conn
        .query_row(
            "SELECT preferred_source_id FROM membership_profiles WHERE membership_id='mem-human-conv-v20-old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(isolated_src.as_deref(), Some("cli"));

    // Verify FTS search index populated for imported messages.
    let fts_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM event_search WHERE content MATCH 'searchable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fts_hits, 2);

    // Verify watermarks recorded.
    let watermark_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM migration_watermarks WHERE patch_version='2.0.0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(watermark_count, 2);
    drop(conn);
    drop(store);

    // 5. Re-running `migrate run` is 100% idempotent (0 imported, skippedExisting > 0, 0 duplicates).
    let rerun = execute_migrate_cli(root, &args(&["run"])).unwrap();
    for r in rerun["results"].as_array().unwrap() {
        assert_eq!(r["importedRecords"], 0);
        assert!(r["skippedExisting"].as_i64().unwrap() > 0);
    }

    // Status now reports 0 pending migrations and 2 completed!
    let status_after = execute_migrate_cli(root, &args(&["status"])).unwrap();
    assert!(
        status_after["pendingMigrations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        status_after["completedMigrations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn builtin_wasm_migrator_runs_without_hot_patch_and_dismiss_hides_pending() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    let legacy_path = legacy_database_path(root);
    let isolated_path = conversation_store_root(root)
        .join("v20")
        .join("conversations.sqlite3");
    seed_legacy_db(
        &legacy_path,
        "conv-builtin-v19",
        "Builtin v19 Room",
        "Builtin message",
    );
    seed_isolated_db(
        &isolated_path,
        "conv-builtin-v20",
        "V20 Room",
        "V20 message",
    );

    // Dismiss v20 -> only legacy-client-state remains pending.
    let dismiss = execute_migrate_cli(
        root,
        &args(&["dismiss", "--domain", "conversation", "--from", "v20"]),
    )
    .unwrap();
    assert_eq!(dismiss["dismissed"], true);

    let status = execute_migrate_cli(root, &args(&["status"])).unwrap();
    assert_eq!(status["pendingMigrations"].as_array().unwrap().len(), 1);
    assert_eq!(
        status["pendingMigrations"][0]["sourceId"],
        "legacy-client-state"
    );
    assert_eq!(status["dismissedMigrations"].as_array().unwrap().len(), 1);

    // Run builtin migrator only on legacy-client-state.
    let run = execute_migrate_cli(
        root,
        &args(&["run", "--domain", "conversation", "--from", "legacy"]),
    )
    .unwrap();
    assert_eq!(run["patchVersion"], BUILTIN_PATCH_VERSION);
    assert_eq!(run["hotPatchInstalled"], false);
    assert_eq!(run["results"].as_array().unwrap().len(), 1);
    assert!(
        run["results"][0]["guestLogs"][0]
            .as_str()
            .unwrap()
            .contains("builtin-migrator-v1")
    );

    let store = ConversationStore::open(root).unwrap();
    let list = store.list(false).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].title, "Builtin v19 Room");
    // Builtin leaves strategy_revision NULL (no hot-patch v2 transform).
    let conn = Connection::open(store.db_path()).unwrap();
    let strat: Option<String> = conn
        .query_row(
            "SELECT strategy_revision FROM conversations WHERE id='conv-builtin-v19'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(strat, None);
}

#[test]
fn rejects_malicious_licomig_archive_entries() {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use lico_migrator::manifest::extract_tar_gz_bundle;
    use tar::{Builder, EntryType, Header};

    let enc = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(enc);
    let payload = b"evil";
    let mut header = Header::new_gnu();
    let malicious_name = b"../escape.wasm";
    header.as_gnu_mut().unwrap().name[..malicious_name.len()].copy_from_slice(malicious_name);
    header.set_entry_type(EntryType::Regular);
    header.set_size(payload.len() as u64);
    header.set_mode(0o600);
    header.set_cksum();
    builder.append(&header, &payload[..]).unwrap();
    let archive = builder.into_inner().unwrap().finish().unwrap();
    assert!(extract_tar_gz_bundle(&archive).is_err());

    let enc = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(enc);
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_cksum();
    builder
        .append_link(&mut header, "migrator.wasm", "/etc/passwd")
        .unwrap();
    let archive = builder.into_inner().unwrap().finish().unwrap();
    assert!(extract_tar_gz_bundle(&archive).is_err());
}
