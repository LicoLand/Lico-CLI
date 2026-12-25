use super::{
    Conversation, ConversationArchiveReport, ConversationClearReport, ConversationDispatch,
    ConversationEvent, ConversationSummary, DEFAULT_LOCAL_AGENT_GROUP_ID,
    DEFAULT_LOCAL_AGENT_GROUP_TITLE, DirectTurn, DispatchSessionMode, DispatchState, EventKind,
    EventPage, EventPart, EventPartKind, ImageAttachment, LICOUP_GUIDE_SKILL_ID, Membership,
    MembershipAccess, Principal, PrincipalKind, PrivateRuntimeBinding, ProfileIntent,
    ProfileIntentUpdate, ProfileResponsibility, RuntimeBinding, SourceLink, TurnState,
};
use anyhow::{Result, anyhow};
use rusqlite::{
    Connection, OptionalExtension, Row, Statement, TransactionBehavior, params, params_from_iter,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-counters"))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

mod admission;
mod admission_keys;
mod blackboards;
pub use blackboards::{RoomBlackboard, RoomSection, SectionPatch};
mod continuity_seam;
mod conversations;
mod dispatches;
mod events;
mod execution;
mod lifecycle;
mod native_sessions;
mod path_security;
mod prism;
mod prism_wakes;
pub use prism::*;
mod recovery;
mod schema;
mod specialists;

#[cfg(test)]
use schema::CONVERSATION_SCHEMA_TABLES;
use schema::{configure_connection, initialize_schema, preflight_schema};

pub use admission::{
    LocalWorkBlocker, LocalWorkKind, MAX_UNFINISHED_LOCAL_WORK, UnfinishedLocalWork,
    local_work_database_path, read_unfinished_local_work,
};
pub use admission_keys::EventAppendOutcome;
pub use continuity_seam::ContinuityUnitOfWork;
pub use conversations::ConversationRepository;
pub use dispatches::{DispatchRepository, MAX_SUBAGENT_INVOCATION_DEPTH};
pub use events::{EventPagePosition, EventRepository};
pub use execution::{
    ExecutionRecord, NativeExecutionReference, NativeExecutionReferenceIndex,
    RuntimeExecutionSnapshot, RuntimeFrameRecord,
};
pub use native_sessions::NativeSessionReference;
pub use recovery::{ColdRecoverableConversationStore, ColdRecoveryReport};
pub use schema::validate_migration_source;

pub const DEFAULT_EVENT_PAGE_SIZE: usize = 20;
pub const MAX_EVENT_PAGE_SIZE: usize = 100;
/// Bounded conversation SQLite pool size. Long-running processes reuse at
/// most this many configured connections; acquisition blocks on a condition
/// variable instead of opening unbounded connections.
pub const DEFAULT_CONVERSATION_POOL_SIZE: usize = 4;
pub type StoreError = anyhow::Error;
pub type StoreResult<T> = Result<T, StoreError>;

pub const STORES_DIR: &str = "stores";
pub const CONVERSATION_STORE_DIR: &str = "conversation";
pub const QUARANTINED_DIR: &str = "quarantined";
pub const DATABASE_FILE: &str = "conversations.sqlite3";
include!(concat!(env!("OUT_DIR"), "/store_format.rs"));

pub fn published_directory(version: &str) -> Option<&'static str> {
    PUBLISHED_IMPORTS
        .iter()
        .find_map(|&(schema, directory)| (version == schema).then_some(directory))
}

pub fn conversation_store_root(portable_root: &Path) -> PathBuf {
    portable_root.join(STORES_DIR).join(CONVERSATION_STORE_DIR)
}

pub fn canonical_database_path(portable_root: &Path) -> PathBuf {
    let root = conversation_store_root(portable_root);
    let current = root.join(CURRENT_DIRECTORY).join(DATABASE_FILE);
    let alias = root.join(CURRENT_ALIAS);
    if !current.exists()
        && std::fs::symlink_metadata(&alias).is_ok_and(|meta| meta.is_dir())
        && std::fs::symlink_metadata(alias.join(DATABASE_FILE)).is_ok_and(|meta| meta.is_file())
    {
        return alias.join(DATABASE_FILE);
    }
    current
}

fn adopt_current_alias(root: &Path) -> StoreResult<bool> {
    let alias = root.join(CURRENT_ALIAS);
    match std::fs::symlink_metadata(&alias) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(meta) => anyhow::ensure!(meta.is_dir(), "conversation_alias_not_directory"),
    }
    if std::fs::read_dir(&alias)?.next().is_none() {
        return Ok(false);
    }
    let current = root.join(CURRENT_DIRECTORY);
    if let Ok(meta) = std::fs::symlink_metadata(&current) {
        anyhow::ensure!(
            meta.is_dir() && std::fs::read_dir(&current)?.next().is_none(),
            "conversation_store_path_conflict"
        );
    }
    let database = alias.join(DATABASE_FILE);
    anyhow::ensure!(
        path_security::validate_existing_private_file(&database)?,
        "conversation_alias_missing_database"
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        path_security::validate_existing_private_file(&sidecar_path(&database, suffix))?;
    }
    {
        let connection =
            Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // Never relocate a database while another owner holds a SQLite lock.
        connection.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")?;
        anyhow::ensure!(
            preflight_schema(&connection)?.as_deref() == Some(CURRENT_SCHEMA_VERSION),
            "conversation_alias_schema_mismatch"
        );
        connection.execute_batch("ROLLBACK;")?;
    }
    // The directory is the atomic unit: WAL, shared memory and retained files
    // must never be separated from the database by a partial move.
    std::fs::rename(&alias, &current)?;
    Ok(true)
}

pub fn legacy_database_path(portable_root: &Path) -> PathBuf {
    portable_root
        .join("client-state")
        .join("conversations")
        .join(DATABASE_FILE)
}

pub fn quarantine_root(portable_root: &Path) -> PathBuf {
    conversation_store_root(portable_root).join(QUARANTINED_DIR)
}

/// Resolve the portable data root from a conversation database path.
///
/// Root resolution does not grant import permission for a historical path.
pub fn resolve_portable_root_from_db_path(db_path: &Path) -> Option<PathBuf> {
    let parent = db_path.parent()?;
    let grand = parent.parent()?;
    let dir_name = parent.file_name()?.to_str()?;
    if grand.file_name().and_then(|s| s.to_str()) == Some(CONVERSATION_STORE_DIR)
        && (dir_name == CURRENT_DIRECTORY
            || dir_name
                .strip_prefix('v')
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())))
    {
        let great_grand = grand.parent()?;
        if great_grand.file_name().and_then(|s| s.to_str()) == Some(STORES_DIR) {
            return great_grand.parent().map(Path::to_path_buf);
        }
    }
    if dir_name == "conversations"
        && grand.file_name().and_then(|s| s.to_str()) == Some("client-state")
    {
        return grand.parent().map(Path::to_path_buf);
    }
    None
}

#[derive(Clone, Debug)]
pub struct ConversationStore {
    data_root: Option<PathBuf>,
    pool: Arc<ConversationPool>,
    governance: Arc<OnceLock<Arc<crate::governance::GovernanceHub>>>,
}

/// Owned bounded SQLite state for one long-running Conversation authority.
/// Connections are configured (WAL, foreign keys, timeout, hardening) once at
/// creation and are checked out only for local database work; a checkout can
/// never escape into agent, network, or subprocess callbacks because it is
/// scoped to the `with_connection` closure.
#[derive(Debug)]
struct ConversationPool {
    db_path: PathBuf,
    state: Mutex<PoolState>,
    available: Condvar,
    #[cfg(any(test, feature = "test-counters"))]
    counters: Arc<ConversationCounters>,
}

#[derive(Debug, Default)]
struct PoolState {
    idle: Vec<Connection>,
    in_flight: usize,
    opened: usize,
}

/// Privacy-safe counters for the focused suite: connection opens, SQL query
/// statements, pool leases, and in-flight direct turns. They never carry
/// content, paths, credentials, or runtime data, and their read accessors are
/// test-only so production never reports them.
#[cfg(any(test, feature = "test-counters"))]
#[derive(Debug, Default)]
#[doc(hidden)]
pub struct ConversationCounters {
    opens: AtomicUsize,
    queries: AtomicUsize,
    leases: AtomicUsize,
    peak_in_flight: AtomicUsize,
    in_flight_turns: AtomicUsize,
    peak_in_flight_turns: AtomicUsize,
}

#[cfg(any(test, feature = "test-counters"))]
impl ConversationCounters {
    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::Relaxed)
    }

    pub fn queries(&self) -> usize {
        self.queries.load(Ordering::Relaxed)
    }

    pub fn leases(&self) -> usize {
        self.leases.load(Ordering::Relaxed)
    }

    pub fn peak_in_flight(&self) -> usize {
        self.peak_in_flight.load(Ordering::Relaxed)
    }

    pub fn in_flight_turns(&self) -> usize {
        self.in_flight_turns.load(Ordering::Relaxed)
    }

    pub fn peak_in_flight_turns(&self) -> usize {
        self.peak_in_flight_turns.load(Ordering::Relaxed)
    }

    pub fn begin_turn(&self) {
        let in_flight = self.in_flight_turns.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak_in_flight_turns
            .fetch_max(in_flight, Ordering::Relaxed);
    }

    pub fn end_turn(&self) {
        self.in_flight_turns.fetch_sub(1, Ordering::Relaxed);
    }
}

/// RAII checkout of one pooled connection. Returning the connection to the
/// pool happens on drop, so a lease can never span a runtime callback.
struct PooledConnection {
    pool: Arc<ConversationPool>,
    connection: Option<Connection>,
}

impl Deref for PooledConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.connection.as_ref().expect("pooled connection present")
    }
}

impl DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection.as_mut().expect("pooled connection present")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            self.pool.release(connection);
        }
    }
}

impl ConversationPool {
    fn new(db_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            db_path,
            state: Mutex::new(PoolState::default()),
            available: Condvar::new(),
            #[cfg(any(test, feature = "test-counters"))]
            counters: Arc::new(ConversationCounters::default()),
        })
    }

    fn acquire(self: &Arc<Self>) -> StoreResult<PooledConnection> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let connection = loop {
            if let Some(connection) = state.idle.pop() {
                break connection;
            }
            if state.in_flight < DEFAULT_CONVERSATION_POOL_SIZE {
                let connection = match open_pooled_connection(&self.db_path) {
                    Ok(connection) => connection,
                    Err(error) => {
                        self.available.notify_all();
                        return Err(error);
                    }
                };
                state.opened += 1;
                #[cfg(any(test, feature = "test-counters"))]
                self.counters.opens.fetch_add(1, Ordering::Relaxed);
                break connection;
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        };
        state.in_flight += 1;
        #[cfg(any(test, feature = "test-counters"))]
        {
            self.counters.leases.fetch_add(1, Ordering::Relaxed);
            self.counters
                .peak_in_flight
                .fetch_max(state.in_flight, Ordering::Relaxed);
        }
        Ok(PooledConnection {
            pool: Arc::clone(self),
            connection: Some(connection),
        })
    }

    fn release(&self, connection: Connection) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.idle.push(connection);
        state.in_flight -= 1;
        self.available.notify_one();
    }
}

fn open_pooled_connection(db_path: &Path) -> StoreResult<Connection> {
    path_security::validate_existing_private_file(db_path)?;
    let connection = Connection::open(db_path)
        .map_err(|error| anyhow!("conversation_database_open_failed: {error}"))?;
    preflight_schema(&connection)?;
    configure_connection(&connection)?;
    path_security::harden_private_path(db_path)?;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        path_security::harden_private_path(Path::new(&sidecar))?;
    }
    Ok(connection)
}

fn has_regular_db_or_sidecar(db_path: &Path) -> bool {
    let mut found_regular = false;
    for suffix in ["", "-wal", "-shm"] {
        let candidate = sidecar_path(db_path, suffix);
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            Ok(meta) if meta.file_type().is_file() => found_regular = true,
            Ok(_) => return false,
            Err(_) => {}
        }
    }
    found_regular
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        return db_path.to_path_buf();
    }
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn quarantine_corrupt_generation(
    portable_root: &Path,
    db_path: &Path,
    reason: &str,
) -> StoreResult<PathBuf> {
    let q_root = quarantine_root(portable_root);
    path_security::ensure_private_dir(&q_root)?;
    let ts_ms = now_ms();
    let base_name = format!("{CURRENT_DIRECTORY}-{ts_ms}");
    let mut target_dir = q_root.join(&base_name);
    let mut attempt: u32 = 1;
    while target_dir.exists() {
        target_dir = q_root.join(format!("{base_name}-{attempt}"));
        attempt += 1;
    }
    path_security::ensure_private_dir(&target_dir)?;

    let mut moved_files = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let src = sidecar_path(db_path, suffix);
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            continue;
        }
        let file_name = format!("{DATABASE_FILE}{suffix}");
        let dst = target_dir.join(&file_name);
        std::fs::rename(&src, &dst)?;
        path_security::harden_private_path(&dst)?;
        moved_files.push(file_name);
    }

    let metadata = serde_json::json!({
        "schemaVersion": CURRENT_SCHEMA_VERSION,
        "quarantinedAtUnixMs": ts_ms,
        "reason": reason,
        "movedFiles": moved_files,
    });
    let metadata_json = serde_json::to_string_pretty(&metadata)?;
    path_security::atomic_write_private_text(&target_dir.join("quarantine.json"), &metadata_json)?;
    Ok(target_dir)
}

fn preflight_database_path(db_path: &Path) -> StoreResult<()> {
    let exists = path_security::validate_existing_private_file(db_path)?;
    let mut sidecars_exist = false;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        sidecars_exist |= path_security::validate_existing_private_file(Path::new(&sidecar))?;
    }
    if !exists {
        if sidecars_exist {
            return Err(anyhow!("conversation_database_sidecar_without_database"));
        }
        return Ok(());
    }

    let connection =
        Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| anyhow!("conversation_database_preflight_failed"))?;
    // Every recorded schema version opens in place: initialization is
    // idempotent and never rewrites a version it does not recognize.
    preflight_schema(&connection)?;
    Ok(())
}

/// Query-counting view over one checked-out connection. It counts every SQL
/// statement preparation or execution on the pooled connection so the focused
/// suite can prove query counts are independent of page size.
struct CountedConnection<'a> {
    connection: &'a mut Connection,
    #[cfg(any(test, feature = "test-counters"))]
    counters: &'a ConversationCounters,
}

impl<'a> CountedConnection<'a> {
    fn new(
        connection: &'a mut Connection,
        #[cfg(any(test, feature = "test-counters"))] counters: &'a ConversationCounters,
    ) -> Self {
        Self {
            connection,
            #[cfg(any(test, feature = "test-counters"))]
            counters,
        }
    }

    fn count(&self) {
        #[cfg(any(test, feature = "test-counters"))]
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.count();
        self.connection.query_row(sql, params, f)
    }

    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.count();
        self.connection.execute(sql, params)
    }

    fn transaction_with_behavior(
        &mut self,
        behavior: TransactionBehavior,
    ) -> rusqlite::Result<CountedTransaction<'_>> {
        self.count();
        let transaction = self.connection.transaction_with_behavior(behavior)?;
        Ok(CountedTransaction {
            transaction,
            #[cfg(any(test, feature = "test-counters"))]
            counters: self.counters,
        })
    }

    fn unchecked_transaction(&mut self) -> rusqlite::Result<CountedTransaction<'_>> {
        self.count();
        let transaction = self.connection.unchecked_transaction()?;
        Ok(CountedTransaction {
            transaction,
            #[cfg(any(test, feature = "test-counters"))]
            counters: self.counters,
        })
    }
}

impl<'a> Deref for CountedConnection<'a> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.connection
    }
}

impl<'a> DerefMut for CountedConnection<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection
    }
}

struct CountedTransaction<'a> {
    transaction: rusqlite::Transaction<'a>,
    #[cfg(any(test, feature = "test-counters"))]
    counters: &'a ConversationCounters,
}

impl<'a> CountedTransaction<'a> {
    fn count(&self) {
        #[cfg(any(test, feature = "test-counters"))]
        self.counters.queries.fetch_add(1, Ordering::Relaxed);
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.count();
        self.transaction.query_row(sql, params, f)
    }

    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.count();
        self.transaction.execute(sql, params)
    }

    fn commit(self) -> rusqlite::Result<()> {
        self.count();
        self.transaction.commit()
    }
}

impl Deref for CountedTransaction<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.transaction
    }
}

/// Counting view shared by checked-out connections and their transactions so
/// inner helpers accept either without bypassing statement counting. Every
/// SQL statement prepared or executed through this view increments the
/// privacy-safe query counter once; the counter carries no content.
trait CountedSqlite {
    fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>>;
    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>;
    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize>;
}

impl CountedSqlite for Connection {
    // A read-only connection has no counter: readers that must not open,
    // initialise or recover the canonical store still share the same SQL.
    fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        self.prepare(sql)
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.query_row(sql, params, f)
    }

    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.execute(sql, params)
    }
}

impl CountedSqlite for CountedConnection<'_> {
    fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        self.count();
        self.connection.prepare(sql)
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.count();
        self.connection.query_row(sql, params, f)
    }

    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.count();
        self.connection.execute(sql, params)
    }
}

impl CountedSqlite for CountedTransaction<'_> {
    fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        self.count();
        self.transaction.prepare(sql)
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.count();
        self.transaction.query_row(sql, params, f)
    }

    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.count();
        self.transaction.execute(sql, params)
    }
}

/// One stored image part reference: the durable part identity plus its
/// decoded attachment metadata, carried to member dispatch so the wire id
/// traces back to the canonical Event Part.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageAttachmentReference {
    pub part_id: String,
    pub attachment: ImageAttachment,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectTurnExecutionContext {
    pub turn: DirectTurn,
    pub agent_id: String,
    pub source_content: String,
    pub source_attachments: Vec<ImageAttachmentReference>,
    pub is_assistant: bool,
    pub preferred_model: Option<String>,
    pub preferred_reasoning_effort: Option<String>,
    /// The Agent's runtime install source this turn binds to (`desktop-app`,
    /// `cli`, …). Absent or stale: the highest-priority healthy source.
    pub preferred_source_id: Option<String>,
    pub preferred_permission_mode: Option<String>,
    pub preferred_instructions: Option<String>,
    pub preferred_context_window: Option<u64>,
    pub runtime_session_id: Option<String>,
    pub runtime_conversation_path: Option<String>,
    pub working_directory: Option<String>,
}

impl DirectTurnExecutionContext {
    /// Private request-only guidance for the canonical Assistant membership.
    /// The value is derived at dispatch time and is never stored as Event text.
    pub fn private_instructions(&self) -> Option<&'static str> {
        self.is_assistant.then(super::direct_assistant_guidance)
    }
}

/// Private canonical ownership for one persistent desktop Agent turn. The
/// dispatch id is also the opaque transport handle; conversation and
/// membership ids are required on every later attach or control operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversationRuntimeScope {
    pub dispatch_id: String,
    pub conversation_id: String,
    pub membership_id: String,
    pub event_id: String,
}

impl ConversationStore {
    fn admit_arrival(&self) -> anyhow::Result<Option<std::fs::File>> {
        self.data_root
            .as_deref()
            .map(lico_foundation::platform::maintenance::admit_arrival)
            .transpose()
    }

    pub fn open(portable_root: &Path) -> StoreResult<Self> {
        let stores_dir = portable_root.join(STORES_DIR);
        let conversation_root = conversation_store_root(portable_root);
        let generation_dir = conversation_root.join(CURRENT_DIRECTORY);
        let db_path = generation_dir.join(DATABASE_FILE);
        path_security::ensure_private_dir(&stores_dir)?;
        path_security::ensure_private_dir(&conversation_root)?;
        let lock = lico_foundation::platform::file_security::open_private_lock_file(
            &conversation_root.join("open.lock"),
        )?;
        lock.lock()?;
        let adopted = adopt_current_alias(&conversation_root)?;
        path_security::ensure_private_dir(&generation_dir)?;

        match Self::try_open_generation(portable_root, &db_path) {
            Ok(store) => Ok(store),
            Err(error) if !adopted && has_regular_db_or_sidecar(&db_path) => {
                quarantine_corrupt_generation(portable_root, &db_path, &error.to_string())?;
                Self::try_open_generation(portable_root, &db_path)
            }
            Err(error) => Err(error),
        }
    }

    fn try_open_generation(portable_root: &Path, db_path: &Path) -> StoreResult<Self> {
        preflight_database_path(db_path)?;
        let store = Self {
            data_root: Some(portable_root.to_path_buf()),
            pool: ConversationPool::new(db_path.to_path_buf()),
            governance: Arc::new(OnceLock::new()),
        };
        store.with_connection(|connection| initialize_schema(connection))?;
        store.cold_recover()?;
        Ok(store)
    }

    /// Open a canonical Conversation store at an exact SQLite file path without
    /// quarantine or generation redirection. Intended for explicit migration
    /// tooling and isolated store tests.
    pub fn open_at_exact_path(db_path: &Path) -> StoreResult<Self> {
        if let Some(parent) = db_path.parent() {
            path_security::ensure_private_dir(parent)?;
        }
        preflight_database_path(db_path)?;
        let store = Self {
            data_root: None,
            pool: ConversationPool::new(db_path.to_path_buf()),
            governance: Arc::new(OnceLock::new()),
        };
        store.with_connection(|connection| initialize_schema(connection))?;
        store.cold_recover()?;
        Ok(store)
    }

    /// Upgrade a published canonical store at the legacy path to the current
    /// format. Ordinary readers use [`Self::open`], which opens only the
    /// generation-isolated store and never touches prior generations.
    #[doc(hidden)]
    pub fn open_for_migration(portable_root: &Path) -> StoreResult<Self> {
        let db_path = legacy_database_path(portable_root);
        let root = db_path
            .parent()
            .ok_or_else(|| anyhow!("conversation_database_parent_missing"))?;
        preflight_database_path(&db_path)?;
        path_security::ensure_private_dir(&portable_root.join("client-state"))?;
        path_security::ensure_private_dir(root)?;
        let store = Self {
            data_root: Some(portable_root.to_path_buf()),
            pool: ConversationPool::new(db_path),
            governance: Arc::new(OnceLock::new()),
        };
        store.with_connection(|connection| initialize_schema(connection))?;
        store.cold_recover()?;
        Ok(store)
    }

    /// Open an isolated in-memory store for deterministic domain tests.
    pub fn open_in_memory() -> StoreResult<Self> {
        let path =
            std::env::temp_dir().join(format!("lico-conversation-{}.sqlite3", Uuid::new_v4()));
        let store = Self {
            data_root: None,
            pool: ConversationPool::new(path),
            governance: Arc::new(OnceLock::new()),
        };
        store.with_connection(|connection| initialize_schema(connection))?;
        Ok(store)
    }

    /// Lazily open or return the shared `Telostate` + `AgentOps-Runtime`
    /// governance authority bound to this store's `portable_root` (or an
    /// isolated in-memory authority for `open_in_memory()` stores).
    pub fn governance(&self) -> StoreResult<Arc<crate::governance::GovernanceHub>> {
        if let Some(existing) = self.governance.get() {
            return Ok(Arc::clone(existing));
        }
        let initialized = match self.data_root.as_deref() {
            Some(root) => crate::governance::GovernanceHub::open_for_portable_root(root)?,
            None => crate::governance::GovernanceHub::open_in_memory()?,
        };
        let _ = self.governance.set(Arc::clone(&initialized));
        Ok(self.governance.get().cloned().unwrap_or(initialized))
    }

    /// Return the store's portable root when backed by disk.
    pub fn portable_root(&self) -> Option<&Path> {
        self.data_root.as_deref()
    }

    /// Flush WAL into the main file and fsync before resetting the log.
    /// `synchronous=FULL` makes this checkpoint durable; TRUNCATE then drops
    /// the WAL so a later SIGKILL cannot replay a torn main file.
    pub fn checkpoint(&self) -> StoreResult<()> {
        self.with_connection(|connection| {
            connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(())
        })
    }

    /// Reuse the idempotent reserved-default-group normalization after a
    /// legacy import may have adopted the historical default group, before
    /// the legacy completion marker is written. Naturally idempotent: events
    /// already removed stay absent, already-active memberships stay active,
    /// already-contiguous sequences are rewritten to the same values, and the
    /// retired default title is migrated once to the current product name.
    #[doc(hidden)]
    pub fn normalize_reserved_default_group_after_legacy_import(&self) -> StoreResult<()> {
        self.with_connection(|connection| normalize_reserved_group_after_legacy_import(connection))
    }

    /// Ensure the reserved Prism group exists in the canonical
    /// Conversation store. Legacy imports are adopted into the stable identity
    /// instead of creating a second group or reopening the retired JSON store.
    #[doc(hidden)]
    pub fn ensure_default_local_group(&self) -> StoreResult<Conversation> {
        self.with_connection(ensure_default_local_group_inner)
    }

    pub fn db_path(&self) -> &Path {
        &self.pool.db_path
    }

    fn with_connection<T>(
        &self,
        operation: impl FnOnce(&mut CountedConnection<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut connection = self.pool.acquire()?;
        let mut counted = CountedConnection::new(
            &mut connection,
            #[cfg(any(test, feature = "test-counters"))]
            &self.pool.counters,
        );
        operation(&mut counted)
    }

    /// Test-only view of the pool counters shared by every clone of this
    /// store, so the focused suite can assert reuse and query bounds.
    #[cfg(any(test, feature = "test-counters"))]
    #[doc(hidden)]
    pub fn counters(&self) -> &Arc<ConversationCounters> {
        &self.pool.counters
    }

    pub fn ensure_principal(&self, principal: &Principal) -> StoreResult<()> {
        validate_identifier(&principal.id, "principal_id")?;
        validate_required_text(&principal.display_name, "principal_display_name")?;
        self.with_connection(|connection| upsert_principal(connection, principal))
    }
}

pub struct MessageTargets<'a> {
    pub membership_ids: &'a [String],
    pub specialists: &'a [(Principal, ProfileIntentUpdate)],
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewEventPart {
    #[serde(default)]
    pub id: String,
    pub kind: EventPartKind,
    pub content: String,
}

impl NewEventPart {
    /// One image part whose content is the canonical attachment metadata
    /// encoding. Admission and validation happen before this write door.
    pub fn image(attachment: &ImageAttachment) -> Self {
        Self {
            id: String::new(),
            kind: EventPartKind::Image,
            content: attachment.part_content(),
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[path = "runtime_dispatch.rs"]
mod runtime_dispatch;

#[path = "membership_profiles.rs"]
mod membership_profiles;

#[path = "event_writes.rs"]
mod event_writes;

#[path = "bindings_and_export.rs"]
mod bindings_and_export;

#[path = "group_queries.rs"]
mod group_queries;
use group_queries::{
    all_events_inner, ensure_column, ensure_default_local_group_inner, list_inner, memberships,
    normalize_reserved_group_after_legacy_import,
};

#[path = "event_queries.rs"]
mod event_queries;
use event_queries::{
    direct_turn_execution_context, enqueue_mention_turns_in_transaction, ensure_conversation,
    event_by_id, get_inner, image_attachment_for_part, image_attachments_for_event, insert_event,
    page_events_inner, page_events_window_inner, search_inner, upsert_principal,
    validate_import_entry,
};

#[path = "member_updates.rs"]
mod member_updates;
use member_updates::{
    archive_continuity_children, clear_native_sessions_archived, delete_conversation_events,
    insert_import_entry, mark_native_sessions_archived, refuse_in_flight_group_work,
    reopen_group_conversation, reset_reserved_default_group, rotate_assistant_membership,
    table_exists,
};

#[path = "row_mapping.rs"]
mod row_mapping;
use row_mapping::{
    append_domain_event, bump_revision, decode, direct_turn_from_row, dispatch_by_id,
    dispatch_from_row, ensure_local_owner, ensure_membership_profile_default, enum_wire,
    event_from_row, insert_runtime_event_part, load_trusted_response_mode, membership_from_row,
    new_id, normalized_skill_references, now_ms, parse_profile_responsibility, part_from_row,
    profile_intent_from_row, runtime_frame_is_user_speech, runtime_frame_parts,
    runtime_semantic_parts, runtime_source_identity, runtime_terminal_diagnostic,
    set_profile_responsibility, source_link_from_row, summary_from_row, validate_identifier,
    validate_required_text, validate_text,
};
