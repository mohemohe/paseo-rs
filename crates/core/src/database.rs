use std::cell::{Cell, Ref, RefCell};
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{
    AndThenRows, Connection, MappedRows, OptionalExtension, Params, Row, Rows, Statement,
};

use crate::private_files::{create_private_file_if_missing, ensure_private_file};

pub const DATABASE_FILENAME: &str = "paseo.db";
pub const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
pub const JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
pub const SQLITE_DEFAULT_AUTOCHECKPOINT_PAGES: i64 = 1000;
pub const OFF_THREAD_AUTOCHECKPOINT_BACKSTOP_PAGES: i64 = 10_000;

const SCHEMA_VERSIONS_DDL: &str = "CREATE TABLE IF NOT EXISTS schema_versions (module TEXT PRIMARY KEY, version INTEGER NOT NULL, min_reader_version INTEGER NOT NULL)";

pub type DatabaseResult<T> = Result<T, DatabaseError>;

#[derive(Debug)]
pub enum DatabaseError {
    Closed,
    Open {
        path: PathBuf,
        message: String,
    },
    SchemaTooNew {
        path: PathBuf,
        module: String,
        min_reader_version: i64,
        known_version: i64,
    },
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Io {
        operation: &'static str,
        path: PathBuf,
        message: String,
    },
    InvalidInput(String),
    UnknownTimeline {
        agent_id: String,
        subagent_id: Option<String>,
    },
    InvalidQueueRecipient(String),
}

impl fmt::Display for DatabaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => write!(formatter, "The database is closed"),
            Self::Open { path, message } => write!(
                formatter,
                "Failed to open the Paseo database at {}: {message}",
                path.display()
            ),
            Self::SchemaTooNew {
                path,
                module,
                min_reader_version,
                known_version,
            } => write!(
                formatter,
                "The Paseo database at {} was changed by a newer Paseo: store '{}' needs schema version {}, this daemon knows version {}. Update Paseo to use it.",
                path.display(),
                module,
                min_reader_version,
                known_version
            ),
            Self::Sqlite(error) => write!(formatter, "SQLite error: {error}"),
            Self::Json(error) => write!(formatter, "JSON error: {error}"),
            Self::Io {
                operation,
                path,
                message,
            } => write!(
                formatter,
                "Failed to {operation} {}: {message}",
                path.display()
            ),
            Self::InvalidInput(message) => write!(formatter, "{message}"),
            Self::UnknownTimeline {
                agent_id,
                subagent_id,
            } => match subagent_id {
                Some(subagent_id) => write!(
                    formatter,
                    "Unknown timeline: agent {agent_id}, subagent {subagent_id}"
                ),
                None => write!(formatter, "Unknown timeline: agent {agent_id}"),
            },
            Self::InvalidQueueRecipient(recipient_id) => write!(
                formatter,
                "Invalid agent queue recipient id: {recipient_id}"
            ),
        }
    }
}

impl Error for DatabaseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for DatabaseError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for DatabaseError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Migration {
    pub sql: &'static str,
    pub breaking: bool,
}

impl Migration {
    pub const fn additive(sql: &'static str) -> Self {
        Self {
            sql,
            breaking: false,
        }
    }

    pub const fn breaking(sql: &'static str) -> Self {
        Self {
            sql,
            breaking: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SchemaModule {
    pub name: &'static str,
    pub migrations: &'static [Migration],
}

impl SchemaModule {
    pub const fn new(name: &'static str, migrations: &'static [Migration]) -> Self {
        Self { name, migrations }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TransactionState {
    None,
    Read,
    Write,
}

fn is_readonly_pragma(sql: &str) -> bool {
    let trimmed = sql.trim_start();
    if !trimmed
        .as_bytes()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"pragma"))
    {
        return false;
    }
    let rest = trimmed[6..].trim_start();
    let name_end = rest
        .find(|character: char| {
            character.is_ascii_whitespace() || matches!(character, '(' | '=' | ';')
        })
        .unwrap_or(rest.len());
    if name_end == 0 {
        return false;
    }
    let name = rest[..name_end].to_ascii_lowercase();
    let arguments = rest[name_end..].trim();
    let no_arguments = arguments.is_empty() || arguments == ";";
    match name.as_str() {
        "journal_mode"
        | "foreign_keys"
        | "synchronous"
        | "auto_vacuum"
        | "page_size"
        | "page_count"
        | "user_version"
        | "schema_version"
        | "application_id"
        | "busy_timeout"
        | "checkpoint_fullfsync"
        | "fullfsync"
        | "temp_store"
        | "journal_size_limit"
        | "wal_autocheckpoint" => no_arguments,
        "compile_options" | "database_list" | "integrity_check" | "quick_check" | "table_info"
        | "index_list" | "index_info" => !arguments.starts_with('='),
        _ => false,
    }
}

fn is_readonly_pragma_action(pragma_name: &str, pragma_value: Option<&str>) -> bool {
    match pragma_name.to_ascii_lowercase().as_str() {
        "compile_options" | "database_list" | "integrity_check" | "quick_check" | "table_info"
        | "index_list" | "index_info" => true,
        "journal_mode"
        | "foreign_keys"
        | "synchronous"
        | "auto_vacuum"
        | "page_size"
        | "page_count"
        | "user_version"
        | "schema_version"
        | "application_id"
        | "busy_timeout"
        | "checkpoint_fullfsync"
        | "fullfsync"
        | "temp_store"
        | "journal_size_limit"
        | "wal_autocheckpoint" => pragma_value.is_none(),
        _ => false,
    }
}

fn authorize_read_action(action: AuthAction<'_>, classifying_statement: bool) -> Authorization {
    if classifying_statement
        && matches!(
            action,
            AuthAction::Insert { .. } | AuthAction::Delete { .. } | AuthAction::Update { .. }
        )
    {
        return Authorization::Allow;
    }
    match action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Pragma {
            pragma_name,
            pragma_value,
        } if is_readonly_pragma_action(pragma_name, pragma_value) => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

const STATEMENT_PREPARATION_SCOPE: usize = 1usize << (usize::BITS as usize - 1);

struct ReadAuthorizationScope {
    depth: Arc<AtomicUsize>,
}

impl ReadAuthorizationScope {
    fn enter(depth: &Arc<AtomicUsize>) -> Self {
        depth.fetch_add(1, Ordering::SeqCst);
        Self {
            depth: depth.clone(),
        }
    }
}

impl Drop for ReadAuthorizationScope {
    fn drop(&mut self) {
        self.depth.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ReadStatementPreparationScope {
    depth: Arc<AtomicUsize>,
}

impl ReadStatementPreparationScope {
    fn enter(depth: &Arc<AtomicUsize>) -> Self {
        depth.fetch_add(STATEMENT_PREPARATION_SCOPE, Ordering::SeqCst);
        Self {
            depth: depth.clone(),
        }
    }
}

impl Drop for ReadStatementPreparationScope {
    fn drop(&mut self) {
        self.depth
            .fetch_sub(STATEMENT_PREPARATION_SCOPE, Ordering::SeqCst);
    }
}

/// Query-only handle passed to read transaction callbacks.
///
/// SQLite classifies prepared SELECT-like statements as read-only. `PRAGMA` is the
/// exception: SQLite reports every pragma as non-readonly, so only a small set of
/// inspection pragmas is admitted. Write statements are rejected when prepared and
/// the returned statement wrapper exposes query execution only.
pub struct ReadSql<'a> {
    connection: &'a Connection,
    read_authorization_depth: Arc<AtomicUsize>,
}

impl<'a> ReadSql<'a> {
    fn new(connection: &'a Connection, read_authorization_depth: &Arc<AtomicUsize>) -> Self {
        Self {
            connection,
            read_authorization_depth: read_authorization_depth.clone(),
        }
    }

    pub fn prepare(&self, sql: &str) -> DatabaseResult<ReadStatement<'a>> {
        let _preparation = ReadStatementPreparationScope::enter(&self.read_authorization_depth);
        let statement = self.connection.prepare(sql)?;
        if !statement.readonly() && !is_readonly_pragma(sql) {
            return Err(DatabaseError::InvalidInput(
                "Read transactions only accept read-only SQL statements".to_owned(),
            ));
        }
        Ok(ReadStatement { statement })
    }

    pub fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> DatabaseResult<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        let mut statement = self.prepare(sql)?;
        Ok(statement.query_row(params, f)?)
    }

    pub(crate) fn connection(&self) -> &'a Connection {
        self.connection
    }
}

pub struct ReadStatement<'a> {
    statement: Statement<'a>,
}

impl<'a> ReadStatement<'a> {
    pub fn query<P: Params>(&mut self, params: P) -> rusqlite::Result<Rows<'_>> {
        self.statement.query(params)
    }

    pub fn query_map<T, P, F>(&mut self, params: P, f: F) -> rusqlite::Result<MappedRows<'_, F>>
    where
        P: Params,
        F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.statement.query_map(params, f)
    }

    pub fn query_and_then<T, E, P, F>(
        &mut self,
        params: P,
        f: F,
    ) -> rusqlite::Result<AndThenRows<'_, F>>
    where
        P: Params,
        E: From<rusqlite::Error>,
        F: FnMut(&Row<'_>) -> rusqlite::Result<T, E>,
    {
        self.statement.query_and_then(params, f)
    }

    pub fn query_row<T, P, F>(&mut self, params: P, f: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.statement.query_row(params, f)
    }

    pub fn query_one<T, P, F>(&mut self, params: P, f: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.statement.query_one(params, f)
    }

    pub fn exists<P: Params>(&mut self, params: P) -> rusqlite::Result<bool> {
        self.statement.exists(params)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalCheckpointStatus {
    pub busy: i64,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
}

/// A synchronous SQLite database using the daemon's transaction and migration rules.
///
/// Write callbacks receive the borrowed rusqlite connection for the duration of the callback;
/// read callbacks receive a query-only `ReadSql` handle. Rust's lifetime rules already prevent
/// retaining either handle after the transaction ends. Nested writes become savepoints, nested
/// reads join the active transaction, and writes inside reads are rejected. All callbacks must be
/// synchronous; this type never resumes execution across an await.
pub struct DaemonDatabase {
    connection: RefCell<Option<Connection>>,
    state: Cell<TransactionState>,
    savepoints: Cell<u64>,
    closed: Cell<bool>,
    read_authorization_depth: Arc<AtomicUsize>,
}

impl DaemonDatabase {
    pub fn write<T>(
        &self,
        callback: impl FnOnce(&Connection) -> DatabaseResult<T>,
    ) -> DatabaseResult<T> {
        self.assert_open()?;
        match self.state.get() {
            TransactionState::Read => Err(DatabaseError::InvalidInput(
                "Cannot write inside a read transaction".to_owned(),
            )),
            TransactionState::Write => self.savepoint(callback),
            TransactionState::None => {
                self.transaction(TransactionState::Write, "BEGIN IMMEDIATE", callback)
            }
        }
    }

    pub fn read<T>(
        &self,
        callback: impl for<'a> FnOnce(ReadSql<'a>) -> DatabaseResult<T>,
    ) -> DatabaseResult<T> {
        self.assert_open()?;
        if self.state.get() != TransactionState::None {
            let connection = self.connection()?;
            let _authorization = ReadAuthorizationScope::enter(&self.read_authorization_depth);
            return callback(ReadSql::new(&connection, &self.read_authorization_depth));
        }
        self.transaction(TransactionState::Read, "BEGIN", |connection| {
            let _authorization = ReadAuthorizationScope::enter(&self.read_authorization_depth);
            callback(ReadSql::new(connection, &self.read_authorization_depth))
        })
    }

    pub fn close(&self) -> DatabaseResult<()> {
        if self.closed.get() {
            return Ok(());
        }
        if self.state.get() != TransactionState::None {
            return Err(DatabaseError::InvalidInput(
                "Cannot close the database inside a transaction".to_owned(),
            ));
        }
        self.closed.set(true);
        let connection = self
            .connection
            .borrow_mut()
            .take()
            .ok_or(DatabaseError::Closed)?;
        let _ = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            row.get::<_, i64>(0)
        });
        match connection.close() {
            Ok(()) => Ok(()),
            Err((connection, error)) => {
                *self.connection.borrow_mut() = Some(connection);
                self.closed.set(false);
                Err(error.into())
            }
        }
    }

    /// Run one upstream-compatible passive WAL checkpoint on this connection.
    ///
    /// The worker-thread scheduler is deliberately not hidden inside the core type: embedders can
    /// call this from their own checkpoint task. `PASSIVE` does not block or wait for readers and
    /// writers, which is the property normal daemon operation relies on.
    pub fn checkpoint_wal_passive(&self) -> DatabaseResult<WalCheckpointStatus> {
        self.assert_open()?;
        let connection = self.connection()?;
        let (busy, log_frames, checkpointed_frames) =
            connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        Ok(WalCheckpointStatus {
            busy,
            log_frames,
            checkpointed_frames,
        })
    }

    pub fn journal_mode(&self) -> DatabaseResult<String> {
        self.assert_open()?;
        let connection = self.connection()?;
        Ok(connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?)
    }

    fn transaction<T>(
        &self,
        state: TransactionState,
        begin: &str,
        callback: impl FnOnce(&Connection) -> DatabaseResult<T>,
    ) -> DatabaseResult<T> {
        let connection = self.connection()?;
        connection.execute_batch(begin)?;
        self.state.set(state);
        let result = match catch_unwind(AssertUnwindSafe(|| callback(&connection))) {
            Ok(result) => result,
            Err(payload) => {
                if !connection.is_autocommit() {
                    let _ = connection.execute_batch("ROLLBACK");
                }
                self.state.set(TransactionState::None);
                resume_unwind(payload);
            }
        };

        match result {
            Ok(value) => {
                if let Err(error) = connection.execute_batch("COMMIT") {
                    if !connection.is_autocommit() {
                        let _ = connection.execute_batch("ROLLBACK");
                    }
                    self.state.set(TransactionState::None);
                    return Err(error.into());
                }
                self.state.set(TransactionState::None);
                Ok(value)
            }
            Err(error) => {
                if !connection.is_autocommit() {
                    let _ = connection.execute_batch("ROLLBACK");
                }
                self.state.set(TransactionState::None);
                Err(error)
            }
        }
    }

    fn savepoint<T>(
        &self,
        callback: impl FnOnce(&Connection) -> DatabaseResult<T>,
    ) -> DatabaseResult<T> {
        let connection = self.connection()?;
        let number = self.savepoints.get() + 1;
        self.savepoints.set(number);
        let name = format!("paseo_{number}");
        connection.execute_batch(&format!("SAVEPOINT {name}"))?;
        let result = match catch_unwind(AssertUnwindSafe(|| callback(&connection))) {
            Ok(result) => result,
            Err(payload) => {
                if !connection.is_autocommit() {
                    let _ = connection.execute_batch(&format!("ROLLBACK TO {name}"));
                    let _ = connection.execute_batch(&format!("RELEASE {name}"));
                }
                self.savepoints.set(self.savepoints.get().saturating_sub(1));
                resume_unwind(payload);
            }
        };

        self.savepoints.set(self.savepoints.get().saturating_sub(1));
        match result {
            Ok(value) => {
                connection.execute_batch(&format!("RELEASE {name}"))?;
                Ok(value)
            }
            Err(error) => {
                if !connection.is_autocommit() {
                    let _ = connection.execute_batch(&format!("ROLLBACK TO {name}"));
                    let _ = connection.execute_batch(&format!("RELEASE {name}"));
                }
                Err(error)
            }
        }
    }

    fn assert_open(&self) -> DatabaseResult<()> {
        if self.closed.get() || self.connection.borrow().is_none() {
            Err(DatabaseError::Closed)
        } else {
            Ok(())
        }
    }

    fn connection(&self) -> DatabaseResult<Ref<'_, Connection>> {
        if self.closed.get() {
            return Err(DatabaseError::Closed);
        }
        let guard = self.connection.borrow();
        if guard.is_none() {
            return Err(DatabaseError::Closed);
        }
        Ok(Ref::map(guard, |slot| {
            slot.as_ref().expect("connection presence checked")
        }))
    }
}

pub fn database_path(paseo_home: impl AsRef<Path>) -> PathBuf {
    paseo_home.as_ref().join(DATABASE_FILENAME)
}

pub fn open_paseo_database(
    paseo_home: impl AsRef<Path>,
    modules: &[SchemaModule],
) -> DatabaseResult<DaemonDatabase> {
    open_daemon_database(database_path(paseo_home), modules)
}

pub fn open_daemon_database(
    path: impl AsRef<Path>,
    modules: &[SchemaModule],
) -> DatabaseResult<DaemonDatabase> {
    let path = path.as_ref().to_path_buf();
    match open_daemon_database_inner(&path, modules) {
        Ok(database) => Ok(database),
        Err(error @ DatabaseError::SchemaTooNew { .. }) => Err(error),
        Err(error) => Err(DatabaseError::Open {
            path,
            message: error.to_string(),
        }),
    }
}

fn open_daemon_database_inner(
    path: &Path,
    modules: &[SchemaModule],
) -> DatabaseResult<DaemonDatabase> {
    let is_file = path != Path::new(":memory:") && !path.as_os_str().is_empty();
    if is_file {
        create_private_file_if_missing(path).map_err(|error| DatabaseError::Io {
            operation: "create",
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    let read_authorization_depth = Arc::new(AtomicUsize::new(0));
    let authorizer_depth = read_authorization_depth.clone();
    connection.authorizer(Some(move |context: AuthContext<'_>| {
        let depth = authorizer_depth.load(Ordering::SeqCst);
        if depth == 0 {
            Authorization::Allow
        } else {
            authorize_read_action(context.action, (depth & STATEMENT_PREPARATION_SCOPE) != 0)
        }
    }))?;
    assert_compatible_schema(&connection, path, modules)?;
    if is_file {
        ensure_private_database_files(path);
    }
    if is_empty_database(&connection)? {
        connection.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
    }
    let journal_mode = enable_wal_mode(&connection)?;
    connection.execute_batch(&format!(
        "PRAGMA synchronous = NORMAL;\
         PRAGMA checkpoint_fullfsync = ON;\
         PRAGMA foreign_keys = ON;\
         PRAGMA temp_store = MEMORY;\
         PRAGMA journal_size_limit = {JOURNAL_SIZE_LIMIT_BYTES}"
    ))?;
    let database = DaemonDatabase {
        connection: RefCell::new(Some(connection)),
        state: Cell::new(TransactionState::None),
        savepoints: Cell::new(0),
        closed: Cell::new(false),
        read_authorization_depth,
    };
    migrate(&database, path, modules)?;
    if is_file {
        ensure_private_database_files(path);
        if journal_mode == "wal" {
            database.write(|connection| {
                connection.execute_batch(&format!(
                    "PRAGMA wal_autocheckpoint = {OFF_THREAD_AUTOCHECKPOINT_BACKSTOP_PAGES}"
                ))?;
                Ok(())
            })?;
        }
    }
    Ok(database)
}

fn ensure_private_database_files(file_path: &Path) {
    for file in [
        file_path.to_path_buf(),
        sidecar_path(file_path, "-wal"),
        sidecar_path(file_path, "-shm"),
    ] {
        ensure_private_file(&file);
    }
}

fn sidecar_path(file_path: &Path, suffix: &str) -> PathBuf {
    let mut value = OsString::from(file_path.as_os_str());
    value.push(suffix);
    PathBuf::from(value)
}

fn is_empty_database(connection: &Connection) -> DatabaseResult<bool> {
    Ok(connection.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))? == 0)
}

fn enable_wal_mode(connection: &Connection) -> DatabaseResult<String> {
    let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    Ok(mode.to_ascii_lowercase())
}

const MAX_SAFE_SCHEMA_VERSION: i64 = (1_i64 << 53) - 1;

fn validate_schema_version(
    module: &SchemaModule,
    version: i64,
    min_reader_version: i64,
) -> DatabaseResult<()> {
    if version <= 0
        || min_reader_version <= 0
        || version > MAX_SAFE_SCHEMA_VERSION
        || min_reader_version > MAX_SAFE_SCHEMA_VERSION
        || min_reader_version > version
    {
        return Err(DatabaseError::InvalidInput(format!(
            "Invalid schema_versions row for '{}': version={version}, min_reader_version={min_reader_version}",
            module.name
        )));
    }
    Ok(())
}

fn assert_compatible_schema(
    connection: &Connection,
    path: &Path,
    modules: &[SchemaModule],
) -> DatabaseResult<()> {
    let has_versions_table = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_versions'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some();
    if !has_versions_table {
        return Ok(());
    }
    for module in modules {
        let stored = connection
            .query_row(
                "SELECT version, min_reader_version FROM schema_versions WHERE module = ?",
                [module.name],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        if let Some((version, min_reader_version)) = stored {
            validate_schema_version(module, version, min_reader_version)?;
            let known_version = module.migrations.len() as i64;
            if min_reader_version > known_version {
                return Err(DatabaseError::SchemaTooNew {
                    path: path.to_path_buf(),
                    module: module.name.to_owned(),
                    min_reader_version,
                    known_version,
                });
            }
        }
    }
    Ok(())
}

fn migrate(database: &DaemonDatabase, file: &Path, modules: &[SchemaModule]) -> DatabaseResult<()> {
    database.write(|connection| {
        connection.execute_batch(SCHEMA_VERSIONS_DDL)?;
        let mut names = std::collections::HashSet::new();
        for module in modules {
            if !names.insert(module.name) {
                return Err(DatabaseError::InvalidInput(format!(
                    "Schema module '{}' is listed twice",
                    module.name
                )));
            }
            migrate_module(connection, file, module)?;
        }
        Ok(())
    })
}

fn migrate_module(
    connection: &Connection,
    file: &Path,
    module: &SchemaModule,
) -> DatabaseResult<()> {
    let known = module.migrations.len() as i64;
    let stored = connection
        .query_row(
            "SELECT version, min_reader_version FROM schema_versions WHERE module = ?",
            [module.name],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    if let Some((version, min_reader_version)) = stored {
        validate_schema_version(module, version, min_reader_version)?;
        if min_reader_version > known {
            return Err(DatabaseError::SchemaTooNew {
                path: file.to_path_buf(),
                module: module.name.to_owned(),
                min_reader_version,
                known_version: known,
            });
        }
    }
    let from = stored.map(|(version, _)| version).unwrap_or(0);
    if from >= known {
        return Ok(());
    }
    let mut min_reader_version = stored.map(|(_, version)| version).unwrap_or(0).max(1);
    for index in from..known {
        let migration = &module.migrations[index as usize];
        connection.execute_batch(migration.sql)?;
        if migration.breaking {
            min_reader_version = index + 1;
        }
    }
    connection.execute(
        "INSERT INTO schema_versions (module, version, min_reader_version) VALUES (?, ?, ?) \
         ON CONFLICT (module) DO UPDATE SET version = excluded.version, \
         min_reader_version = excluded.min_reader_version",
        (module.name, known, min_reader_version),
    )?;
    Ok(())
}
