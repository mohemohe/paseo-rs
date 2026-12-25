//! Paseo home resolution and upstream-compatible local state primitives.
//!
//! This crate implements the local persistence slice: `PASEO_HOME` resolution,
//! private and atomic files, the current persisted `config.json` schema, listen
//! target parsing, the daemon `paseo.pid` singleton lifecycle, file-backed
//! project/workspace registries, agent JSON records, the core git worktree
//! placement primitives needed by the MVP, and the upstream-compatible SQLite
//! timeline and queued-prompt persistence used by daemon session history.
//!
//! The implementation is synchronous. Process identity, liveness, clock, boot
//! identity, hostname, and retry sleeping are injectable for pid-lock tests so
//! deterministic tests never signal unrelated real processes.
#![forbid(unsafe_code)]

pub mod agent_hooks;
pub mod agent_message_queue;
pub mod agent_storage;
pub mod agent_subscriptions;
pub mod agent_work;
pub mod atomic_file;
pub mod auth;
pub mod bounded_command;
pub mod config;
pub mod database;
pub mod device_key;
pub mod git_remote;
pub mod home;
pub mod http_client;
pub mod http_url;
pub mod listeners;
pub mod machine_kind;
pub mod managed_workspace;
pub mod paseo_config;
pub mod paths;
pub mod pid_lock;
pub mod private_files;
pub mod process;
pub mod provider_history;
pub mod registry;
pub mod since;
pub mod storage_json;
pub mod timeline;
pub mod tls;
pub mod workspace_provisioning;

mod serde_helpers;
mod utf16_json;

pub use agent_message_queue::{
    AGENT_MESSAGE_QUEUE_SCHEMA, EnqueueStoreInput, EnqueueStoreResult, MAX_AGENT_QUEUE_DEPTH,
    PersistedQueuedMessage, PromoteStoreResult, QueuedMessageState, QueuedMessageUrgency,
    SqliteAgentMessageQueueStore, WithdrawStoreResult, create_sqlite_agent_message_queue_store,
};
pub use atomic_file::{
    AtomicFileOperations, AtomicPlatform, SystemAtomicFileOperations, write_file_atomic,
    write_file_atomic_with, write_json_file_atomic, write_json_file_atomic_with,
};
pub use config::{
    AgentsConfig, AppConfig, ConfigError, DaemonConfig, FeaturesConfig, LogConfig,
    ParsedPersistedConfig, PersistedConfig, PluginSourceConfig, ProviderOverride, WorktreesConfig,
    load_persisted_config, parse_persisted_config_str, read_persisted_config,
    save_persisted_config,
};
pub use database::{
    BUSY_TIMEOUT, DATABASE_FILENAME, DaemonDatabase, DatabaseError, DatabaseResult,
    JOURNAL_SIZE_LIMIT_BYTES, Migration, OFF_THREAD_AUTOCHECKPOINT_BACKSTOP_PAGES, ReadSql,
    ReadStatement, SchemaModule, WalCheckpointStatus, database_path, open_daemon_database,
    open_paseo_database,
};
pub use home::{PaseoHome, resolve_paseo_home, resolve_paseo_home_with};
pub use listeners::{
    ListenTarget, format_host_for_http_url, format_listen_target, get_main_listen_address,
    parse_listen_string, split_listen,
};
pub use pid_lock::{
    AcquirePidLockOutcome, NativePidLockSystem, PidLockError, PidLockHeartbeat, PidLockInfo,
    PidLockStatus, PidLockSystem, PidLockUpdate, acquire_pid_lock, acquire_pid_lock_with,
    get_pid_lock_info, get_pid_lock_info_with, is_locked, is_locked_with,
    is_pid_lock_owner_running, is_same_pid_lock, parse_pid_lock_info, refresh_pid_lock,
    refresh_pid_lock_with, release_pid_lock, release_pid_lock_with, start_pid_lock_heartbeat,
    update_pid_lock, update_pid_lock_with, written_during_this_boot,
};
pub use private_files::{
    PRIVATE_DIRECTORY_MODE, PRIVATE_FILE_MODE, create_private_file_if_missing,
    ensure_private_directory, ensure_private_file, write_new_private_file_atomic,
    write_private_file_atomic,
};
pub use timeline::{
    ProjectedTimelineRow, SqliteTimelineBackend, TIMELINE_SCHEMA, TimelineAppendResult,
    TimelineChild, TimelineCommitProviderSwitchResult, TimelineCursor, TimelineEntry,
    TimelineFetchDirection, TimelineFetchOptions, TimelineFetchResult, TimelineHead,
    TimelineRetireResult, TimelineRetirement, TimelineRow, TimelineScope, TimelineSeed,
    TimelineSeqRange, TimelineWindow, create_sqlite_timeline_backend,
};
pub use utf16_json::{IntoUtf16Text, LosslessJson, Utf16Text};

#[cfg(test)]
#[path = "../../../tests/support/paths.rs"]
mod test_paths;
