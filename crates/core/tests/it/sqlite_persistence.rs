use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use paseo_core::agent_message_queue::{
    AGENT_MESSAGE_QUEUE_SCHEMA, EnqueueStoreInput, EnqueueStoreResult, PersistedQueuedMessage,
    PromoteStoreResult, QueuedMessageState, QueuedMessageUrgency, SqliteAgentMessageQueueStore,
    WithdrawStoreResult,
};
use paseo_core::database::{
    DatabaseError, Migration, OFF_THREAD_AUTOCHECKPOINT_BACKSTOP_PAGES, SchemaModule,
    open_daemon_database, open_paseo_database,
};
use paseo_core::timeline::{
    SqliteTimelineBackend, TIMELINE_SCHEMA, TimelineEntry, TimelineFetchDirection,
    TimelineFetchOptions, TimelineScope, TimelineSeed,
};
use paseo_core::{LosslessJson, Utf16Text};
use rusqlite::params;
use serde_json::{Map as JsonMap, Value, json};

const NOTES_V1: &str = "CREATE TABLE notes_items (id INTEGER PRIMARY KEY, text TEXT NOT NULL)";
const NOTES_V2: &str = "ALTER TABLE notes_items ADD COLUMN pinned INTEGER";
static NOTES_ONLY: &[Migration] = &[Migration::additive(NOTES_V1)];
static NOTES_WITH_V2: &[Migration] =
    &[Migration::additive(NOTES_V1), Migration::additive(NOTES_V2)];
const NOTES: SchemaModule = SchemaModule::new("notes", NOTES_ONLY);
const NOTES_V2_MODULE: SchemaModule = SchemaModule::new("notes", NOTES_WITH_V2);

fn both_store_modules() -> [SchemaModule; 2] {
    [TIMELINE_SCHEMA, AGENT_MESSAGE_QUEUE_SCHEMA]
}

fn temp_home() -> tempfile::TempDir {
    tempfile::tempdir().expect("temporary PASEO_HOME")
}

fn input(recipient_id: &str, id: &str, text: &str) -> EnqueueStoreInput {
    EnqueueStoreInput {
        author: Some(paseo_core::LosslessJson::from_value(
            json!({"accountId": "owner", "permissionCeiling": []}),
        )),
        id: id.into(),
        recipient_id: recipient_id.to_owned(),
        enqueued_at: "2026-01-01T00:00:00.000Z".to_owned(),
        text: text.into(),
        attachments: Vec::new(),
        source: None,
        session_mode: None,
        provider_switch: None,
        unarchive: false,
        clear_pending_permissions: false,
        urgency: None,
        held: false,
        fingerprint: Some(format!("fp-{id}").into()),
        insert_before_id: None,
    }
}

fn user_message(text: &str, client_message_id: &str) -> TimelineEntry {
    TimelineEntry::new(json!({
        "type": "user_message",
        "text": text,
        "clientMessageId": client_message_id,
        "attachments": []
    }))
}

fn assistant_chunk(text: &str, turn_id: &str) -> TimelineEntry {
    let mut entry = TimelineEntry::new(json!({
        "type": "assistant_message",
        "text": text,
        "messageId": "message-1"
    }));
    entry.turn_id = Some(turn_id.to_owned());
    entry
}

fn nested_object_value(depth: usize) -> Value {
    let mut nested = Value::String("leaf".to_owned());
    for _ in 0..depth {
        let mut object = JsonMap::new();
        object.insert("next".to_owned(), nested);
        nested = Value::Object(object);
    }
    nested
}

// Move each level into its parent. json!([nested]) recursively serializes the
// entire subtree on each iteration, before the timeline sees the input.
fn nested_array_value(depth: usize) -> Value {
    let mut nested = Value::String("leaf".to_owned());
    for _ in 0..depth {
        nested = Value::Array(vec![nested]);
    }
    nested
}

fn branching_deep_array_value(depth: usize, width: usize) -> Value {
    let mut nested = Value::String("leaf".to_owned());
    for level in 0..depth {
        let mut values = Vec::with_capacity(width + 1);
        values.push(nested);
        for branch in 0..width {
            let mut object = JsonMap::new();
            object.insert(
                "branch".to_owned(),
                Value::from((level * width + branch) as u64),
            );
            values.push(Value::Object(object));
        }
        nested = Value::Array(values);
    }
    nested
}

fn deep_tool_entry(call_id: &str, result: Value) -> TimelineEntry {
    let mut detail = JsonMap::new();
    detail.insert("type".to_owned(), json!("shell"));
    detail.insert("command".to_owned(), json!("echo deep"));
    detail.insert("result".to_owned(), result);
    let mut item = JsonMap::new();
    item.insert("type".to_owned(), json!("tool_call"));
    item.insert("callId".to_owned(), json!(call_id));
    item.insert("name".to_owned(), json!("bash"));
    item.insert("status".to_owned(), json!("completed"));
    item.insert("detail".to_owned(), Value::Object(detail));
    TimelineEntry::new(Value::Object(item))
}

fn overwrite_first_projected_row(database: &paseo_core::database::DaemonDatabase, row_json: &str) {
    database
        .write(|sql| {
            assert_eq!(
                sql.execute(
                    "UPDATE timeline_rows SET row = ? WHERE seq_start = 1 AND scope_id IN (SELECT id FROM timeline_scopes WHERE agent_id = 'agent-1' AND subagent_id IS NULL)",
                    [row_json],
                )?,
                1
            );
            Ok(())
        })
        .expect("overwrite first projected row");
}

fn open_notes(path: &Path) -> paseo_core::database::DaemonDatabase {
    open_daemon_database(path, &[NOTES]).expect("notes database opens")
}

fn expect_open_error(
    result: paseo_core::database::DatabaseResult<paseo_core::database::DaemonDatabase>,
) -> DatabaseError {
    match result {
        Ok(_) => panic!("database open unexpectedly succeeded"),
        Err(error) => error,
    }
}

#[test]
fn fresh_database_uses_upstream_pragmas_schema_versions_and_private_modes() {
    let temp = temp_home();
    let database = open_paseo_database(temp.path(), &both_store_modules()).expect("database opens");

    database
        .read(|sql| {
            let journal: String = sql.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            let foreign_keys: i64 = sql.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
            let synchronous: i64 = sql.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
            let checkpoint_fullfsync: i64 =
                sql.query_row("PRAGMA checkpoint_fullfsync", [], |row| row.get(0))?;
            let temp_store: i64 = sql.query_row("PRAGMA temp_store", [], |row| row.get(0))?;
            let busy_timeout: i64 = sql.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
            let auto_vacuum: i64 = sql.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
            let autocheckpoint: i64 =
                sql.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))?;
            assert_eq!(journal, "wal");
            assert_eq!(foreign_keys, 1);
            assert_eq!(synchronous, 1);
            assert_eq!(checkpoint_fullfsync, 1);
            assert_eq!(temp_store, 2);
            assert_eq!(busy_timeout, 5000);
            assert_eq!(auto_vacuum, 2);
            assert_eq!(autocheckpoint, OFF_THREAD_AUTOCHECKPOINT_BACKSTOP_PAGES);

            let versions: Vec<(String, i64, i64)> = {
                let mut statement = sql.prepare(
                    "SELECT module, version, min_reader_version FROM schema_versions ORDER BY module",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
                let mut versions = Vec::new();
                for row in rows {
                    versions.push(row?);
                }
                versions
            };
            assert_eq!(
                versions,
                vec![
                    ("agent_message_queues".to_owned(), 2, 1),
                    ("timeline".to_owned(), 2, 2),
                ]
            );
            Ok(())
        })
        .expect("pragma assertions");

    database
        .write(|sql| {
            sql.execute("INSERT INTO notes_items (text) VALUES ('secret')", [])?;
            Ok(())
        })
        .expect_err("notes table must not exist in store-only database");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [
            temp.path().join("paseo.db"),
            temp.path().join("paseo.db-wal"),
            temp.path().join("paseo.db-shm"),
        ] {
            if file.exists() {
                assert_eq!(
                    fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }
    database.close().expect("close");
}

#[test]
fn reopen_keeps_rows_and_runs_only_pending_migrations() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let database = open_notes(&path);
        database
            .write(|sql| {
                sql.execute("INSERT INTO notes_items (text) VALUES ('kept')", [])?;
                Ok(())
            })
            .expect("insert");
        database.close().expect("close");
    }
    let reopened = open_daemon_database(&path, &[NOTES_V2_MODULE]).expect("reopen and migrate");
    reopened
        .read(|sql| {
            let text: String =
                sql.query_row("SELECT text FROM notes_items", [], |row| row.get(0))?;
            let pinned: Option<i64> =
                sql.query_row("SELECT pinned FROM notes_items", [], |row| row.get(0))?;
            assert_eq!(text, "kept");
            assert_eq!(pinned, None);
            let version: i64 = sql.query_row(
                "SELECT version FROM schema_versions WHERE module = 'notes'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(version, 2);
            Ok(())
        })
        .expect("read migrated rows");
}

#[test]
fn failed_migration_rolls_every_module_change_back() {
    const FAILING_V2: &str = "CREATE TABLE notes_extra (id INTEGER); CREATE TABLE broken (";
    static FAILING_MIGRATIONS: &[Migration] = &[
        Migration::additive(NOTES_V1),
        Migration::additive(FAILING_V2),
    ];
    const FAILING: SchemaModule = SchemaModule::new("notes", FAILING_MIGRATIONS);

    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    let error = expect_open_error(open_daemon_database(&path, &[FAILING]));
    assert!(matches!(error, DatabaseError::Open { .. }));
    let database = open_daemon_database(&path, &[]).expect("database can open after rollback");
    database
        .read(|sql| {
            let extra_tables: i64 = sql.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('notes_items', 'notes_extra')",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(extra_tables, 0);
            Ok(())
        })
        .expect("rollback assertions");
}

#[test]
fn timeline_v1_database_migrates_through_breaking_v2_append_only() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("v1 fixture connection");
        connection
            .execute_batch(
                "CREATE TABLE schema_versions (module TEXT PRIMARY KEY, version INTEGER NOT NULL, min_reader_version INTEGER NOT NULL);",
            )
            .expect("create version table");
        connection
            .execute_batch(TIMELINE_SCHEMA.migrations[0].sql)
            .expect("timeline v1 fixture");
        connection
            .execute(
                "INSERT INTO schema_versions (module, version, min_reader_version) VALUES ('timeline', 1, 1)",
                [],
            )
            .expect("record v1");
    }
    let database = open_daemon_database(&path, &[TIMELINE_SCHEMA]).expect("v1 database migrates");
    database
        .read(|sql| {
            let (version, min_reader): (i64, i64) = sql.query_row(
                "SELECT version, min_reader_version FROM schema_versions WHERE module = 'timeline'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!((version, min_reader), (2, 2));
            let v2_columns: i64 = sql.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('timeline_scopes') \
                 WHERE name IN ('provider_switch', 'active_segment_start_seq')",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(v2_columns, 2);
            Ok(())
        })
        .expect("inspect migrated v2 schema");
}

#[test]
fn additive_newer_schema_is_preserved_and_unknown_modules_are_ignored() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let newer = open_daemon_database(&path, &[NOTES_V2_MODULE]).expect("newer open");
        newer
            .write(|sql| {
                sql.execute("INSERT INTO notes_items (text, pinned) VALUES ('kept', 1)", [])?;
                sql.execute(
                    "INSERT INTO schema_versions (module, version, min_reader_version) VALUES ('unknown_future_module', 3, 3)",
                    [],
                )?;
                Ok(())
            })
            .expect("write newer row");
        newer.close().expect("close newer");
    }
    let older = open_notes(&path);
    older
        .read(|sql| {
            let text: String =
                sql.query_row("SELECT text FROM notes_items", [], |row| row.get(0))?;
            assert_eq!(text, "kept");
            let (version, min_reader): (i64, i64) = sql.query_row(
                "SELECT version, min_reader_version FROM schema_versions WHERE module = 'notes'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!((version, min_reader), (2, 1));
            let unknown_rows: i64 = sql.query_row(
                "SELECT COUNT(*) FROM schema_versions WHERE module = 'unknown_future_module'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(unknown_rows, 1);
            Ok(())
        })
        .expect("additive newer schema remains readable");
}

#[test]
fn too_new_schema_is_rejected_without_mutating_or_deleting_database() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("fixture connection");
        connection.execute_batch(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE schema_versions (
               module TEXT PRIMARY KEY, version INTEGER NOT NULL, min_reader_version INTEGER NOT NULL
             );
             INSERT INTO schema_versions (module, version, min_reader_version) VALUES ('notes', 2, 2);",
        ).expect("future schema fixture");
    }
    let before = fs::read(&path).expect("database bytes before rejection");
    let error = expect_open_error(open_daemon_database(&path, &[NOTES]));
    assert!(matches!(error, DatabaseError::SchemaTooNew { .. }));
    assert_eq!(
        fs::read(&path).expect("database bytes after rejection"),
        before
    );
    assert!(!path.with_file_name("paseo.db-wal").exists());
    assert!(!path.with_file_name("paseo.db-shm").exists());
    assert!(path.exists());
}

#[test]
fn invalid_schema_version_rows_fail_open_without_panicking() {
    for (version, min_reader_version) in [(-1, -1), (i64::MAX, 1), (2, 3), (0, 1), (1, 0)] {
        let temp = temp_home();
        let path = temp.path().join("paseo.db");
        {
            let connection = rusqlite::Connection::open(&path).expect("fixture connection");
            connection
                .execute_batch(&format!(
                    "CREATE TABLE schema_versions (
                       module TEXT PRIMARY KEY, version INTEGER NOT NULL,
                       min_reader_version INTEGER NOT NULL
                     );
                     INSERT INTO schema_versions (module, version, min_reader_version)
                     VALUES ('notes', {version}, {min_reader_version});"
                ))
                .expect("invalid schema fixture");
        }
        let error = expect_open_error(open_daemon_database(&path, &[NOTES]));
        match error {
            DatabaseError::Open { message, .. } => {
                assert!(message.contains("Invalid schema_versions row"));
            }
            other => panic!("expected open error, got {other}"),
        }
    }
}

#[test]
fn corrupt_database_fails_open_and_is_not_recreated() {
    let temp = temp_home();
    let path = temp.path().join("corrupt.db");
    fs::write(&path, "this is deliberately not a sqlite database").expect("corrupt bytes");
    let before = fs::read(&path).expect("corrupt bytes before");
    let error = expect_open_error(open_daemon_database(&path, &[NOTES]));
    assert!(matches!(error, DatabaseError::Open { .. }));
    assert_eq!(fs::read(&path).expect("corrupt bytes after"), before);
}

#[test]
fn transactions_roll_back_and_nested_writes_use_savepoints() {
    let temp = temp_home();
    let database = open_notes(&temp.path().join("paseo.db"));
    let failed: Result<(), DatabaseError> = database.write(|sql| {
        sql.execute("INSERT INTO notes_items (text) VALUES ('lost')", [])?;
        Err(DatabaseError::InvalidInput("failure".to_owned()))
    });
    assert!(matches!(failed, Err(DatabaseError::InvalidInput(_))));

    database
        .write(|outer| {
            outer.execute("INSERT INTO notes_items (text) VALUES ('outer')", [])?;
            let nested: Result<(), DatabaseError> = database.write(|inner| {
                inner.execute("INSERT INTO notes_items (text) VALUES ('inner')", [])?;
                Err(DatabaseError::InvalidInput("nested failure".to_owned()))
            });
            assert!(matches!(nested, Err(DatabaseError::InvalidInput(_))));
            database.write(|inner| {
                inner.execute("INSERT INTO notes_items (text) VALUES ('second')", [])?;
                Ok(())
            })?;
            database.read(|reader| {
                let count: i64 =
                    reader.query_row("SELECT COUNT(*) FROM notes_items", [], |row| row.get(0))?;
                assert_eq!(count, 2);
                Ok(())
            })?;
            Ok(())
        })
        .expect("outer write commits");

    database
        .read(|sql| {
            let mut statement = sql.prepare("SELECT text FROM notes_items ORDER BY id")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let texts = rows.collect::<Result<Vec<_>, _>>()?;
            assert_eq!(texts, vec!["outer", "second"]);
            Ok(())
        })
        .expect("read committed rows");

    let write_in_read = database.read(|_| {
        database.write(|sql| {
            sql.execute("INSERT INTO notes_items (text) VALUES ('late')", [])?;
            Ok(())
        })
    });
    assert!(matches!(write_in_read, Err(DatabaseError::InvalidInput(_))));

    database.close().expect("close");
    assert!(matches!(
        database.read(|_| Ok(())),
        Err(DatabaseError::Closed)
    ));
}

#[test]
fn read_transactions_reject_write_statements_including_nested_reads() {
    let temp = temp_home();
    let database = open_notes(&temp.path().join("paseo.db"));

    let rejection = database.read(|sql| {
        sql.prepare("INSERT INTO notes_items (text) VALUES ('rejected')")?;
        Ok(())
    });
    assert!(matches!(rejection, Err(DatabaseError::InvalidInput(_))));

    let nested = database
        .read(|sql| {
            let count: i64 =
                sql.query_row("SELECT COUNT(*) FROM notes_items", [], |row| row.get(0))?;
            assert_eq!(count, 0);
            Ok(database.read(|nested_sql| {
                nested_sql.prepare("DELETE FROM notes_items")?;
                Ok(())
            }))
        })
        .expect("outer read remains usable");
    assert!(matches!(nested, Err(DatabaseError::InvalidInput(_))));

    database
        .read(|sql| {
            let count: i64 =
                sql.query_row("SELECT COUNT(*) FROM notes_items", [], |row| row.get(0))?;
            assert_eq!(count, 0);
            Ok(())
        })
        .expect("attempted writes leave database unchanged");
}

#[test]
fn read_transactions_reject_transaction_control_and_connection_state_changes() {
    let temp = temp_home();
    let database = open_notes(&temp.path().join("paseo.db"));

    for sql in [
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT rejected",
        "PRAGMA foreign_keys = OFF",
        "ATTACH DATABASE ':memory:' AS rejected",
    ] {
        let result = database.read(|sql_handle| {
            sql_handle.prepare(sql)?;
            Ok(())
        });
        assert!(
            result.is_err(),
            "{sql} must be rejected in a read transaction"
        );
    }

    let nested_rejection = database
        .read(|sql| {
            let count: i64 =
                sql.query_row("SELECT COUNT(*) FROM notes_items", [], |row| row.get(0))?;
            assert_eq!(count, 0);
            Ok(database.read(|nested_sql| {
                nested_sql.prepare("COMMIT")?;
                Ok(())
            }))
        })
        .expect("outer read remains usable after nested rejection");
    assert!(nested_rejection.is_err());

    database
        .write(|sql| {
            sql.execute("INSERT INTO notes_items (text) VALUES ('outer')", [])?;
            let nested_commit = database.read(|nested_sql| {
                nested_sql.prepare("COMMIT")?;
                Ok(())
            });
            assert!(nested_commit.is_err());
            sql.execute("INSERT INTO notes_items (text) VALUES ('legitimate')", [])?;
            Ok(())
        })
        .expect("outer write's own legitimate commit is not blocked");

    database
        .read(|sql| {
            let mut statement = sql.prepare("SELECT text FROM notes_items ORDER BY id")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let texts = rows.collect::<Result<Vec<_>, _>>()?;
            assert_eq!(texts, vec!["outer", "legitimate"]);
            Ok(())
        })
        .expect("both outer writes commit exactly once");

    database
        .read(|sql| {
            sql.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?;
            sql.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?;
            Ok(())
        })
        .expect("read-only pragmas remain available");
}

#[test]
fn malformed_zero_schema_version_rows_are_not_overwritten() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("fixture connection");
        connection
            .execute_batch(
                "CREATE TABLE notes_items (id INTEGER PRIMARY KEY, text TEXT NOT NULL);
                 CREATE TABLE schema_versions (
                   module TEXT PRIMARY KEY,
                   version INTEGER NOT NULL,
                   min_reader_version INTEGER NOT NULL
                 );
                 INSERT INTO schema_versions VALUES ('notes', 0, 0);",
            )
            .expect("seed malformed zero version row");
    }

    let result = open_daemon_database(&path, &[NOTES]);
    match result {
        Err(DatabaseError::Open { message, .. }) => {
            assert!(message.contains("Invalid schema_versions row"));
        }
        Err(other) => panic!("expected malformed zero-version open error, got {other}"),
        Ok(_) => panic!("malformed zero-version row unexpectedly opened"),
    }

    let connection = rusqlite::Connection::open(&path).expect("inspect fixture");
    let mut statement = connection
        .prepare("SELECT version, min_reader_version FROM schema_versions WHERE module = 'notes'")
        .expect("prepare version query");
    let versions: Vec<(i64, i64)> = statement
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .expect("query versions")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect versions");
    assert_eq!(versions, vec![(0, 0)]);
}

#[test]
fn current_sql_fixture_reopens_with_no_schema_changes() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let connection = rusqlite::Connection::open(&path).expect("fixture connection");
        connection
            .execute_batch(include_str!(
                "../../../../tests/fixtures/state/sqlite/current_schema.sql"
            ))
            .expect("current schema fixture executes");
    }
    let database = open_daemon_database(&path, &both_store_modules()).expect("fixture reopens");
    database
        .read(|sql| {
            let migrations: i64 = sql.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN (
                   'timeline_scopes', 'timeline_rows', 'timeline_text', 'timeline_source_ranges',
                   'timeline_retirements', 'timeline_retired_keys', 'agent_message_queue_recipients',
                   'agent_message_queue_items'
                 )",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(migrations, 8);
            Ok(())
        })
        .expect("fixture tables exist");
}

#[test]
fn queue_lifecycle_is_deterministic_and_survives_reopen() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    {
        let database = open_daemon_database(&path, &[AGENT_MESSAGE_QUEUE_SCHEMA]).expect("open");
        let queue = SqliteAgentMessageQueueStore::new(&database);

        let first = queue
            .enqueue(&input("agent-1", "one", "first"))
            .expect("enqueue first");
        let EnqueueStoreResult::Inserted {
            record: first_record,
        } = first
        else {
            panic!("first insert expected");
        };
        assert_eq!(first_record.seq, 1);

        let duplicate = queue
            .enqueue(&input("agent-1", "one", "changed text"))
            .expect("duplicate");
        assert!(matches!(duplicate, EnqueueStoreResult::Duplicate { .. }));

        let mut conflict_input = input("agent-1", "one", "first");
        conflict_input.fingerprint = Some("different".into());
        assert!(matches!(
            queue.enqueue(&conflict_input).expect("conflict"),
            EnqueueStoreResult::Conflict
        ));

        let mut second = input("agent-1", "two", "second");
        second.held = true;
        queue.enqueue(&second).expect("enqueue second");
        let mut inserted = input("agent-1", "inserted", "inserted");
        inserted.insert_before_id = Some("two".into());
        let inserted = queue.enqueue(&inserted).expect("insert before");
        let EnqueueStoreResult::Inserted {
            record: inserted_record,
        } = inserted
        else {
            panic!("insert-before insert expected");
        };
        assert_eq!(inserted_record.seq, 2);

        let promoted = queue
            .promote("agent-1", "inserted", QueuedMessageUrgency::Steer)
            .expect("promote");
        let PromoteStoreResult::Promoted { promoted, items } = promoted else {
            panic!("promote expected");
        };
        assert_eq!(promoted.len(), 2);
        assert!(items.iter().all(|item| !item.held || item.seq > 2));

        let dispatching = queue
            .mark_dispatching(
                "agent-1",
                &["one".to_owned(), "inserted".to_owned()],
                "2026-01-01T00:00:01.000Z",
            )
            .expect("mark dispatching");
        assert_eq!(dispatching.len(), 2);
        assert!(matches!(
            queue.withdraw("agent-1", "one").expect("withdraw conflict"),
            WithdrawStoreResult::AlreadyDispatching
        ));
        queue
            .revert_dispatching("agent-1", &["one".to_owned(), "inserted".to_owned()])
            .expect("retry reverts dispatching");
        let retried = queue.list_by_recipient("agent-1").expect("list retried");
        assert!(
            retried
                .iter()
                .take(2)
                .all(|item| item.state == QueuedMessageState::Queued)
        );
        assert!(
            retried
                .iter()
                .take(2)
                .all(|item| item.dispatch_attempted_at.is_none())
        );

        queue
            .remove("agent-1", &["one".to_owned()])
            .expect("ack removes one");
        queue.clear_recipient("agent-1").expect("clear");
        let after_clear = queue
            .enqueue(&input("agent-1", "three", "third"))
            .expect("enqueue after clear");
        let EnqueueStoreResult::Inserted { record } = after_clear else {
            panic!("insert expected after clear");
        };
        assert!(
            record.seq > inserted_record.seq,
            "recipient seq must never regress"
        );
        database.close().expect("close");
    }

    let reopened = open_daemon_database(&path, &[AGENT_MESSAGE_QUEUE_SCHEMA]).expect("reopen");
    let queue = SqliteAgentMessageQueueStore::new(&reopened);
    let rows = queue.list_by_recipient("agent-1").expect("list reopened");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "three");
    assert!(rows[0].seq >= 4);
}

#[test]
fn queue_payload_strings_are_json_encoded_and_nul_safe() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[AGENT_MESSAGE_QUEUE_SCHEMA])
            .expect("open");
    let queue = SqliteAgentMessageQueueStore::new(&database);
    let mut message = input("agent-1", "nul-id", "line\0nul");
    message.session_mode = Some("mode\0x".into());
    message.attachments = vec![json!({"type":"text","text":"payload\0here"}).into()];
    queue.enqueue(&message).expect("enqueue nul payload");

    database
        .read(|sql| {
            let (id_json, text_json, session_json, attachments_json): (
                String,
                String,
                String,
                String,
            ) = sql.query_row(
                "SELECT id_json, text_json, session_mode_json, attachments_json \
                     FROM agent_message_queue_items",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            assert_eq!(id_json, serde_json::to_string("nul-id").unwrap());
            assert!(text_json.contains("\\u0000"));
            assert!(session_json.contains("\\u0000"));
            assert!(attachments_json.contains("\\u0000"));
            assert!(!text_json.contains('\0'));
            Ok(())
        })
        .expect("raw JSON payload assertions");
    let rows = queue
        .list_by_recipient("agent-1")
        .expect("decode nul payload");
    assert_eq!(rows[0].text, "line\0nul");
    assert_eq!(
        rows[0].session_mode.as_ref().map(|value| value.lossy()),
        Some("mode\0x")
    );

    let large = format!("{}漢字😀", "x".repeat(70 * 1024));
    queue
        .enqueue(&input("agent-1", "large-cjk", &large))
        .expect("enqueue large CJK payload");
    let rows = queue
        .list_by_recipient("agent-1")
        .expect("decode large CJK payload");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].text, large);
}

#[test]
fn queue_exact_utf16_ids_withdraw_independent_surrogates_and_payload_roundtrips() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[AGENT_MESSAGE_QUEUE_SCHEMA])
            .expect("open");
    let queue = SqliteAgentMessageQueueStore::new(&database);
    let high_id = Utf16Text::from_units(vec![0xd800]);
    let low_id = Utf16Text::from_units(vec![0xdc00]);

    let mut first = input("agent-1", "surrogate", "seed");
    first.id = high_id.clone();
    first.text = Utf16Text::from_units(vec![0x61, 0xd800]);
    first.attachments =
        vec![LosslessJson::parse(r#"{"text":"payload \ud800"}"#).expect("exact attachment JSON")];
    first.session_mode = Some(high_id.clone());
    queue.enqueue(&first).expect("enqueue high-surrogate id");

    let mut second = input("agent-1", "surrogate", "seed");
    second.id = low_id.clone();
    queue.enqueue(&second).expect("enqueue low-surrogate id");

    let rows = queue.list_by_recipient("agent-1").expect("list exact rows");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.id.lossy() == "\u{fffd}"));
    assert_eq!(rows[0].id.units(), &[0xd800_u16]);
    assert_eq!(rows[1].id.units(), &[0xdc00_u16]);

    let withdrawn = queue
        .withdraw("agent-1", high_id.clone())
        .expect("withdraw exact high-surrogate id");
    let WithdrawStoreResult::Withdrawn { item } = withdrawn else {
        panic!("exact id must withdraw its own row");
    };
    assert_eq!(item.id.units(), &[0xd800_u16]);
    assert_eq!(item.text.units(), &[0x61_u16, 0xd800_u16]);
    assert!(item.attachments[0].raw().contains(r#"\ud800"#));
    assert_eq!(
        item.attachments[0].lossy_value()["text"],
        json!("payload \u{fffd}")
    );

    let remaining = queue.list_by_recipient("agent-1").expect("remaining row");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id.units(), &[0xdc00_u16]);
    database
        .read(|sql| {
            let attachments_json: String = sql.query_row(
                "SELECT attachments_json FROM agent_message_queue_items WHERE id_json = ?",
                [low_id.to_json_string()],
                |row| row.get(0),
            )?;
            assert_eq!(attachments_json, "[]");
            Ok(())
        })
        .expect("remaining row payload is untouched");
}

#[test]
fn queue_record_serde_roundtrip_preserves_tokens_and_withdraws_original_row() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[AGENT_MESSAGE_QUEUE_SCHEMA])
            .expect("open");
    let queue = SqliteAgentMessageQueueStore::new(&database);
    let exact_id = Utf16Text::from_units(vec![0x61, 0xd800]);
    let exact_text = Utf16Text::from_units(vec![0x70, 0xdc00]);
    let attachment_raw = r#"{"text":"attachment \ud800","pair":"\ud83d\ude00"}"#;
    let source_raw = r#"{"type":"test","token":"\udc00"}"#;

    let mut message = input("agent-1", "serde-exact", "seed");
    message.id = exact_id.clone();
    message.text = exact_text.clone();
    message.attachments = vec![LosslessJson::parse(attachment_raw).expect("attachment JSON")];
    message.source = Some(LosslessJson::parse(source_raw).expect("source JSON"));
    message.session_mode = Some(Utf16Text::from_units(vec![0xdbff]));
    message.fingerprint = Some(Utf16Text::from_units(vec![0xdfff]));
    queue.enqueue(&message).expect("enqueue exact serde row");

    let row = queue
        .list_by_recipient("agent-1")
        .expect("list exact serde row")
        .into_iter()
        .next()
        .expect("one row");
    let serialized = serde_json::to_string(&row).expect("serialize exact queue record");
    assert!(serialized.contains(r#""id":"a\ud800""#));
    assert!(serialized.contains(r#""text":"p\udc00""#));
    assert!(serialized.contains(attachment_raw));
    assert!(serialized.contains(source_raw));
    assert!(serialized.contains(r#""sessionMode":"\udbff""#));
    assert!(serialized.contains(r#""fingerprint":"\udfff""#));
    assert!(!serialized.contains('\u{fffd}'));

    let decoded: PersistedQueuedMessage =
        serde_json::from_str(&serialized).expect("deserialize exact queue record");
    assert_eq!(decoded.id.units(), exact_id.units());
    assert_eq!(decoded.text.units(), exact_text.units());
    assert_eq!(decoded.attachments[0].raw(), attachment_raw);
    assert_eq!(decoded.source.as_ref().expect("source").raw(), source_raw);

    let withdrawn = queue
        .withdraw("agent-1", decoded.id)
        .expect("withdraw deserialized exact id");
    let WithdrawStoreResult::Withdrawn { item } = withdrawn else {
        panic!("deserialized exact id must withdraw the original row");
    };
    assert_eq!(item.id.units(), exact_id.units());
    assert!(
        queue
            .list_by_recipient("agent-1")
            .expect("queue empty after exact withdraw")
            .is_empty()
    );
}

#[test]
fn queue_lone_surrogate_rows_remain_readable_without_rewriting_storage() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[AGENT_MESSAGE_QUEUE_SCHEMA])
            .expect("open");
    database
        .write(|sql| {
            sql.execute(
                "INSERT INTO agent_message_queue_recipients (recipient_id, next_seq) VALUES (?, 2)",
                ["agent-1"],
            )?;
            sql.execute(
                "INSERT INTO agent_message_queue_items (
                   recipient_id, id_json, seq, enqueued_at, text_json, attachments_json,
                   source_json, session_mode_json, provider_switch_json, unarchive,
                   clear_pending_permissions, urgency, held, state, dispatch_attempted_at,
                   fingerprint_json
                 ) VALUES (?, ?, 1, ?, ?, ?, NULL, ?, NULL, 0, 0, NULL, 0, 'queued', NULL, ?)",
                params![
                    "agent-1",
                    "\"\\ud800\"",
                    "2026-01-01T00:00:00.000Z",
                    "\"lone \\udc00\"",
                    "[{\"type\":\"text\",\"text\":\"payload \\ud800\"}]",
                    "\"\\udbff\"",
                    "\"\\udfff\"",
                ],
            )?;
            Ok(())
        })
        .expect("insert upstream lone-surrogate fixture");

    let queue = SqliteAgentMessageQueueStore::new(&database);
    let rows = queue
        .list_by_recipient("agent-1")
        .expect("one lone-surrogate row does not break listing");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id.lossy(), "\u{fffd}");
    assert_eq!(rows[0].text.lossy(), "lone \u{fffd}");
    assert_eq!(rows[0].id.units(), &[0xd800_u16]);
    assert_eq!(
        rows[0].text.units(),
        &[0x6c_u16, 0x6f, 0x6e, 0x65, 0x20, 0xdc00]
    );
    assert_eq!(
        rows[0].session_mode.as_ref().map(|value| value.lossy()),
        Some("\u{fffd}")
    );
    assert_eq!(
        rows[0].fingerprint.as_ref().map(|value| value.lossy()),
        Some("\u{fffd}")
    );
    assert_eq!(
        rows[0].attachments[0].lossy_value()["text"],
        json!("payload \u{fffd}")
    );

    database
        .read(|sql| {
            let (id_json, text_json): (String, String) = sql.query_row(
                "SELECT id_json, text_json FROM agent_message_queue_items",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(id_json, "\"\\ud800\"");
            assert_eq!(text_json, "\"lone \\udc00\"");
            Ok(())
        })
        .expect("stored UTF-16 JSON remains unchanged");
}

#[test]
fn timeline_appends_projects_orders_and_survives_reopen() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    let scope = TimelineScope::root("agent-1");
    let epoch;
    {
        let database = open_daemon_database(&path, &[TIMELINE_SCHEMA]).expect("open");
        let timeline = SqliteTimelineBackend::new(&database);
        let head = timeline
            .create(&scope, &TimelineSeed::default())
            .expect("create");
        epoch = head.epoch.clone();
        timeline
            .append(&scope, &[user_message("please work", "client-1")])
            .expect("append user");
        timeline
            .append(
                &scope,
                &[
                    assistant_chunk("hello ", "turn-1"),
                    assistant_chunk("world", "turn-1"),
                ],
            )
            .expect("append assistant chunks");
        let rows = timeline.read_rows(&scope).expect("read rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].row.item["type"], json!("user_message"));
        assert_eq!(rows[1].row.item["type"], json!("assistant_message"));
        assert_eq!(rows[1].row.item["text"], json!("hello world"));
        assert_eq!(rows[1].seq_start, 2);
        assert_eq!(rows[1].seq_end, 3);
        assert_eq!(rows[1].row.seq, 3);
        assert_eq!(
            timeline
                .last_assistant_message(&scope, None)
                .unwrap()
                .as_deref(),
            Some("hello world")
        );

        let fetched = timeline
            .fetch(
                &scope,
                &TimelineFetchOptions {
                    direction: Some(TimelineFetchDirection::Tail),
                    limit: Some(10),
                    ..TimelineFetchOptions::default()
                },
            )
            .expect("fetch tail");
        assert_eq!(fetched.epoch, epoch);
        assert!(!fetched.reset);
        assert_eq!(fetched.rows.len(), 2);
        assert_eq!(fetched.start_seq, Some(1));
        assert_eq!(fetched.end_seq, Some(3));
        database.close().expect("close");
    }

    let reopened = open_daemon_database(&path, &[TIMELINE_SCHEMA]).expect("reopen");
    let timeline = SqliteTimelineBackend::new(&reopened);
    let rows = timeline.read_rows(&scope).expect("read after reopen");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].row.item["text"], json!("hello world"));
}

#[test]
fn timeline_joins_utf16_code_units_before_decoding_split_emoji() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    timeline
        .append(
            &scope,
            &[
                assistant_chunk("a", "turn-1"),
                assistant_chunk("b", "turn-1"),
            ],
        )
        .expect("append chunks");
    database
        .write(|sql| {
            sql.execute(
                "UPDATE timeline_text SET text_json = ? WHERE seq = 1",
                ["\"\\ud83d\""],
            )?;
            sql.execute(
                "UPDATE timeline_text SET text_json = ? WHERE seq = 2",
                ["\"\\ude00\""],
            )?;
            Ok(())
        })
        .expect("write split surrogate-pair chunks");

    let rows = timeline.read_rows(&scope).expect("read split emoji");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].row.item["text"], json!("😀"));
}

#[test]
fn last_assistant_message_joins_utf16_units_across_notifications() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");

    let mut notification = TimelineEntry::new(json!({
        "type":"notification",
        "text":"interrupted"
    }));
    notification.turn_id = Some("turn-1".to_owned());
    timeline
        .append(
            &scope,
            &[
                assistant_chunk("a", "turn-1"),
                notification,
                assistant_chunk("b", "turn-1"),
            ],
        )
        .expect("append notification-separated chunks");
    database
        .write(|sql| {
            sql.execute(
                "UPDATE timeline_text SET text_json = ? WHERE seq = 1",
                ["\"\\ud83d\""],
            )?;
            sql.execute(
                "UPDATE timeline_text SET text_json = ? WHERE seq = 3",
                ["\"\\ude00\""],
            )?;
            Ok(())
        })
        .expect("write split surrogate-pair chunks");

    assert_eq!(
        timeline
            .last_assistant_message(&scope, None)
            .expect("last assistant message"),
        Some("😀".to_owned())
    );
}

#[test]
fn explicit_empty_turn_ids_continue_tool_only_turns() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let mut first = TimelineEntry::new(json!({
        "type":"tool_call",
        "callId":"empty-call-1",
        "name":"bash",
        "status":"completed",
        "detail":{"type":"shell","command":"echo one","output":"one"}
    }));
    first.turn_id = Some(String::new());
    let mut second = TimelineEntry::new(json!({
        "type":"tool_call",
        "callId":"empty-call-2",
        "name":"bash",
        "status":"completed",
        "detail":{"type":"shell","command":"echo two","output":"two"}
    }));
    second.turn_id = Some(String::new());
    timeline
        .append(&scope, &[first, second])
        .expect("append empty-turn tool calls");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                whole_turns: true,
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch whole empty turn");
    assert_eq!(page.rows.len(), 2);
    assert!(
        page.rows
            .iter()
            .all(|row| row.row.turn_id.as_deref() == Some(""))
    );
}

#[test]
fn distinct_explicit_turn_ids_do_not_merge_tool_only_turns() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let mut first = TimelineEntry::new(json!({
        "type":"tool_call",
        "callId":"call-1",
        "name":"bash",
        "status":"completed",
        "detail":{"type":"shell","command":"echo one","output":"one"}
    }));
    first.turn_id = Some("turn-1".to_owned());
    let mut second = TimelineEntry::new(json!({
        "type":"tool_call",
        "callId":"call-2",
        "name":"bash",
        "status":"completed",
        "detail":{"type":"shell","command":"echo two","output":"two"}
    }));
    second.turn_id = Some("turn-2".to_owned());
    timeline
        .append(&scope, &[first, second])
        .expect("append adjacent tool-only turns");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                whole_turns: true,
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch whole turn");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].row.turn_id.as_deref(), Some("turn-2"));
}

#[test]
fn fetch_limits_array_heavy_tool_items_without_changing_full_history_reads() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let entries = (0..5_000)
        .map(|index| json!({"index": index, "value": "x"}))
        .collect::<Vec<_>>();
    timeline
        .append(
            &scope,
            &[TimelineEntry::new(json!({
                "type":"tool_call",
                "callId":"array-heavy",
                "name":"bash",
                "status":"completed",
                "detail":{"type":"shell","command":"echo entries","entries":entries}
            }))],
        )
        .expect("append array-heavy tool call");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch bounded array-heavy item");
    assert_eq!(page.rows.len(), 1);
    let limited_entries = page.rows[0].row.item["detail"]["entries"]
        .as_array()
        .expect("entries remain an array");
    assert!(limited_entries.len() < 5_000);
    assert_eq!(limited_entries[0]["index"], json!(0));
    assert!(
        limited_entries
            .iter()
            .enumerate()
            .all(|(index, entry)| entry["index"] == json!(index))
    );
    assert!(
        !limited_entries
            .iter()
            .any(|entry| { entry.as_str().is_some_and(|entry| entry.starts_with("…[")) })
    );

    let full_rows = timeline.read_rows(&scope).expect("full history read");
    assert_eq!(
        full_rows[0].row.item["detail"]["entries"]
            .as_array()
            .expect("full entries")
            .len(),
        5_000
    );
}

#[test]
fn integer_overflow_numbers_in_stored_rows_read_and_fetch_as_finite_floats() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    timeline
        .append(
            &scope,
            &[TimelineEntry::new(json!({
                "type":"tool_call",
                "callId":"large-number",
                "name":"bash",
                "status":"completed",
                "detail":{"type":"shell","limit":0}
            }))],
        )
        .expect("append numeric row");
    overwrite_first_projected_row(
        &database,
        r#"{"seq":1,"timestamp":"2026-01-01T00:00:00.000Z","item":{"type":"tool_call","callId":"large-number","name":"bash","status":"completed","detail":{"type":"shell","limit":100000000000000000000}},"seqStart":1,"seqEnd":1,"sourceSeqRanges":[{"startSeq":1,"endSeq":1}],"collapsed":[]}"#,
    );

    let rows = timeline
        .read_rows(&scope)
        .expect("read integer-overflow row");
    assert_eq!(rows[0].row.item["detail"]["limit"].as_f64(), Some(1e20));
    let serialized = serde_json::to_string(&rows[0]).expect("serialize full row");
    assert!(serialized.contains("100000000000000000000"));

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch integer-overflow row");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(
        page.rows[0].row.item["detail"]["limit"].as_f64(),
        Some(1e20)
    );
}

#[test]
fn lossless_object_keys_stay_distinct_in_full_history_and_fetch() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    timeline
        .append(
            &scope,
            &[TimelineEntry::new(json!({
                "type":"tool_call",
                "callId":"lossless-keys",
                "name":"bash",
                "status":"completed",
                "detail":{"type":"shell"}
            }))],
        )
        .expect("append key row");
    overwrite_first_projected_row(
        &database,
        r#"{"seq":1,"timestamp":"2026-01-01T00:00:00.000Z","item":{"type":"tool_call","callId":"lossless-keys","name":"bash","status":"completed","detail":{"type":"shell","\ud800":"lone","\ufffd":"literal"}},"seqStart":1,"seqEnd":1,"sourceSeqRanges":[{"startSeq":1,"endSeq":1}],"collapsed":[]}"#,
    );

    let rows = timeline.read_rows(&scope).expect("read lossless-key row");
    assert_eq!(
        rows[0].row.item["detail"]
            .as_object()
            .expect("detail object")
            .len(),
        3
    );

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch lossless-key row");
    assert_eq!(page.rows.len(), 1);
    assert_eq!(
        page.rows[0].row.item["detail"]
            .as_object()
            .expect("fetched detail object")
            .len(),
        3
    );
    let serialized = serde_json::to_string(&page.rows[0]).expect("serialize fetched row");
    assert!(serialized.contains(r#""\ud800":"lone""#));
    assert!(serialized.contains("\"\u{fffd}\":\"literal\""));
}

#[test]
fn mutating_loaded_tool_item_serializes_current_name_and_keeps_exact_utf16() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    timeline
        .append(
            &scope,
            &[TimelineEntry::new(json!({
                "type":"tool_call",
                "callId":"mutable-exact",
                "name":"bash",
                "status":"completed",
                "detail":{"type":"shell","output":"placeholder"}
            }))],
        )
        .expect("append mutable exact row");
    overwrite_first_projected_row(
        &database,
        r#"{"seq":1,"timestamp":"2026-01-01T00:00:00.000Z","item":{"type":"tool_call","callId":"mutable-exact","name":"bash","status":"completed","detail":{"type":"shell","output":"exact \ud800"}},"seqStart":1,"seqEnd":1,"sourceSeqRanges":[{"startSeq":1,"endSeq":1}],"collapsed":[]}"#,
    );

    let mut row = timeline
        .read_rows(&scope)
        .expect("read mutable exact row")
        .into_iter()
        .next()
        .expect("one row");
    row.row
        .item
        .as_object_mut()
        .expect("tool item object")
        .insert("name".to_owned(), json!("renamed"));
    let serialized = serde_json::to_string(&row).expect("serialize mutated row");
    assert!(serialized.contains(r#""name":"renamed""#));
    assert!(serialized.contains(r#""output":"exact \ud800""#));
    assert!(!serialized.contains('\u{fffd}'));
}

#[test]
fn deeply_nested_arrays_append_fetch_and_read_full_history() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    timeline
        .append(
            &scope,
            &[deep_tool_entry("deep-array", nested_array_value(130))],
        )
        .expect("append deep row");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch deep row");
    assert_eq!(page.rows.len(), 1);
    let serialized = serde_json::to_string(&page.rows[0]).expect("serialize fetched deep row");
    assert!(serialized.contains("…[truncated]"));
    assert!(!serialized.contains("leaf"));

    let rows = timeline.read_rows(&scope).expect("full deep history read");
    assert_eq!(rows.len(), 1);
    let mut current = &rows[0].row.item["detail"]["result"];
    let mut depth = 0;
    while let Some(array) = current.as_array() {
        depth += 1;
        current = &array[0];
    }
    assert_eq!(depth, 130);
    assert_eq!(current, &json!("leaf"));
}

#[test]
fn three_thousand_nested_arrays_fetch_bounded_and_full_history_stays_complete() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let depth = 3_000;
    timeline
        .append(
            &scope,
            &[deep_tool_entry(
                "deep-array-3000",
                nested_array_value(depth),
            )],
        )
        .expect("append very deep row");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch very deep row");
    assert_eq!(page.rows.len(), 1);
    let serialized = serde_json::to_string(&page.rows[0]).expect("serialize fetched deep row");
    assert!(serialized.contains("…[truncated]"));
    assert!(!serialized.contains("leaf"));

    let rows = timeline
        .read_rows(&scope)
        .expect("full very deep history read");
    assert_eq!(rows.len(), 1);
    let mut current = &rows[0].row.item["detail"]["result"];
    let mut parsed_depth = 0;
    while let Some(array) = current.as_array() {
        parsed_depth += 1;
        current = &array[0];
    }
    assert_eq!(parsed_depth, depth);
    assert_eq!(current, &json!("leaf"));
}

#[test]
fn twelve_thousand_nested_objects_read_mutate_serialize_and_drop_iteratively() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let depth = 12_000;
    timeline
        .append(
            &scope,
            &[deep_tool_entry(
                "deep-object-12000",
                nested_object_value(depth),
            )],
        )
        .expect("append 12000-deep object row");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch 12000-deep object row");
    assert_eq!(page.rows.len(), 1);
    let fetched = serde_json::to_string(&page.rows[0]).expect("serialize fetched object row");
    assert!(fetched.contains("…[truncated]"));
    assert!(!fetched.contains("leaf"));
    assert!(fetched.len() < 16 * 1024);

    let mut rows = timeline
        .read_rows(&scope)
        .expect("read 12000-deep object history");
    assert_eq!(rows.len(), 1);
    let mut current = &rows[0].row.item["detail"]["result"];
    let mut parsed_depth = 0;
    while let Some(object) = current.as_object() {
        parsed_depth += 1;
        current = &object["next"];
    }
    assert_eq!(parsed_depth, depth);
    assert_eq!(current, &json!("leaf"));

    rows[0]
        .row
        .item
        .as_object_mut()
        .expect("tool item object")
        .insert("name".to_owned(), json!("renamed-deep-object"));
    let serialized = serde_json::to_string(&rows[0]).expect("serialize mutated deep object row");
    assert!(serialized.contains(r#""name":"renamed-deep-object""#));
    assert_eq!(serialized.matches(r#""next""#).count(), depth);
    assert!(serialized.contains("leaf"));
    drop(rows);
}

#[test]
fn twelve_thousand_nested_arrays_fetch_bounded_read_serialize_and_drop_iteratively() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let depth = 12_000;
    timeline
        .append(
            &scope,
            &[deep_tool_entry(
                "deep-array-12000",
                nested_array_value(depth),
            )],
        )
        .expect("append 12000-deep array row");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch 12000-deep array row");
    assert_eq!(page.rows.len(), 1);
    let fetched = serde_json::to_string(&page.rows[0]).expect("serialize fetched array row");
    assert!(fetched.contains("…[truncated]"));
    assert!(!fetched.contains("leaf"));
    assert!(fetched.len() < 16 * 1024);

    let rows = timeline
        .read_rows(&scope)
        .expect("read 12000-deep array history");
    assert_eq!(rows.len(), 1);
    let mut current = &rows[0].row.item["detail"]["result"];
    let mut parsed_depth = 0;
    while let Some(array) = current.as_array() {
        parsed_depth += 1;
        current = &array[0];
    }
    assert_eq!(parsed_depth, depth);
    assert_eq!(current, &json!("leaf"));
    let serialized = serde_json::to_string(&rows[0]).expect("serialize deep array row");
    assert!(serialized.contains("leaf"));
    drop(rows);
}

#[test]
fn branching_deep_arrays_stay_memory_bounded_and_drop_iteratively() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let depth = 1_024;
    let width = 8;
    timeline
        .append(
            &scope,
            &[deep_tool_entry(
                "branching-deep-array",
                branching_deep_array_value(depth, width),
            )],
        )
        .expect("append branching deep array row");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch branching deep array row");
    assert_eq!(page.rows.len(), 1);
    let fetched = serde_json::to_string(&page.rows[0]).expect("serialize bounded array row");
    assert!(fetched.contains("…[truncated]"));
    assert!(!fetched.contains("leaf"));
    assert!(fetched.len() < 16 * 1024);

    let rows = timeline
        .read_rows(&scope)
        .expect("read branching deep array history");
    assert_eq!(rows.len(), 1);
    let mut current = &rows[0].row.item["detail"]["result"];
    let mut parsed_depth = 0;
    while let Some(array) = current.as_array() {
        assert_eq!(array.len(), width + 1);
        parsed_depth += 1;
        current = &array[0];
    }
    assert_eq!(parsed_depth, depth);
    assert_eq!(current, &json!("leaf"));
    let serialized = serde_json::to_string(&rows[0]).expect("serialize branching deep array row");
    assert!(serialized.contains("leaf"));
    drop(rows);
}

#[test]
fn fetched_surrogate_split_prefix_serializes_as_exact_utf16_escape() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    timeline
        .append(
            &scope,
            &[assistant_chunk(&"😀".repeat(150_000), "turn-emoji")],
        )
        .expect("append emoji text");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch emoji text");
    assert_eq!(page.rows.len(), 1);
    let serialized = serde_json::to_string(&page.rows[0]).expect("serialize fetched row");
    assert!(serialized.contains("\\ud83d…[truncated 53.1 KB]"));
    assert!(!serialized.contains('\u{fffd}'));
}

#[test]
fn fetch_limits_many_chunk_items_without_changing_full_history_reads() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");
    let chunk = "x".repeat(2_000);
    let entries = (0..140)
        .map(|_| assistant_chunk(&chunk, "turn-big"))
        .collect::<Vec<_>>();
    timeline
        .append(&scope, &entries)
        .expect("append many chunks");

    let page = timeline
        .fetch(
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                limit: Some(1),
                ..TimelineFetchOptions::default()
            },
        )
        .expect("fetch bounded page");
    assert_eq!(page.rows.len(), 1);
    let limited = page.rows[0].row.item["text"].as_str().expect("text");
    assert!(limited.contains("…[truncated "));
    assert_eq!(limited.encode_utf16().count(), 245_673);
    assert_eq!(
        limited.bytes().take_while(|byte| *byte == b'x').count(),
        245_653
    );

    let full_rows = timeline.read_rows(&scope).expect("full history read");
    let full = full_rows[0].row.item["text"].as_str().expect("full text");
    assert_eq!(full.len(), 280_000);
    assert!(!full.contains("…[truncated "));
}

#[test]
fn timeline_tool_identity_merges_and_retirement_drops_late_output() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[TIMELINE_SCHEMA]).expect("open");
    let timeline = SqliteTimelineBackend::new(&database);
    let scope = TimelineScope::root("agent-1");
    timeline
        .create(&scope, &TimelineSeed::default())
        .expect("create");

    let mut running = TimelineEntry::new(json!({
        "type":"tool_call",
        "callId":"call-1",
        "name":"bash",
        "status":"running",
        "detail":{"type":"unknown"}
    }));
    running.turn_id = Some("turn-1".to_owned());
    timeline
        .append(&scope, &[running])
        .expect("append running tool");
    let mut completed = TimelineEntry::new(json!({
        "type":"tool_call",
        "callId":"call-1",
        "name":"bash",
        "status":"completed",
        "detail":{"type":"shell","command":"echo ok","output":"ok"}
    }));
    completed.turn_id = Some("turn-1".to_owned());
    timeline
        .append(&scope, &[completed.clone()])
        .expect("append completed tool");

    let rows = timeline.read_rows(&scope).expect("merged rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq_start, 1);
    assert_eq!(rows[0].seq_end, 2);
    assert_eq!(rows[0].row.item["status"], json!("completed"));
    assert_eq!(rows[0].row.item["detail"]["type"], json!("shell"));
    assert_eq!(rows[0].collapsed, vec!["tool_lifecycle".to_owned()]);

    let retired = timeline
        .retire(&scope, 1, |_, _| Vec::new())
        .expect("retire rows");
    assert_eq!(retired.retired_rows.len(), 1);
    assert!(
        timeline
            .read_rows(&scope)
            .expect("active after retire")
            .is_empty()
    );
    assert!(
        timeline
            .is_retired(&scope, &completed)
            .expect("late output is retired")
    );
}

#[test]
fn passive_wal_checkpoint_api_is_explicit_and_nonblocking() {
    let temp = temp_home();
    let database = open_notes(&temp.path().join("paseo.db"));
    database
        .write(|sql| {
            sql.execute("INSERT INTO notes_items (text) VALUES ('checkpointed')", [])?;
            Ok(())
        })
        .expect("write checkpoint input");
    let status = database
        .checkpoint_wal_passive()
        .expect("passive checkpoint");
    assert_eq!(status.busy, 0);
    assert!(status.log_frames >= status.checkpointed_frames);
    assert!(status.checkpointed_frames >= 0);
}

#[test]
fn concurrent_writers_use_sqlite_busy_timeout_without_losing_commits() {
    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    let first = open_notes(&path);
    let second = open_notes(&path);
    let writer = thread::spawn(move || {
        second
            .write(|sql| {
                sql.execute("INSERT INTO notes_items (text) VALUES ('second')", [])?;
                Ok(())
            })
            .is_ok()
    });
    first
        .write(|sql| {
            sql.execute("INSERT INTO notes_items (text) VALUES ('first')", [])?;
            thread::sleep(Duration::from_millis(100));
            Ok(())
        })
        .expect("first writer commits");
    assert!(
        writer.join().expect("writer thread"),
        "second writer waits then succeeds"
    );
    first
        .read(|sql| {
            let count: i64 =
                sql.query_row("SELECT COUNT(*) FROM notes_items", [], |row| row.get(0))?;
            assert_eq!(count, 2);
            Ok(())
        })
        .expect("both commits visible");
}

#[test]
fn invalid_recipient_ids_are_rejected_before_sql() {
    let temp = temp_home();
    let database =
        open_daemon_database(temp.path().join("paseo.db"), &[AGENT_MESSAGE_QUEUE_SCHEMA])
            .expect("open");
    let queue = SqliteAgentMessageQueueStore::new(&database);
    assert!(matches!(
        queue.list_by_recipient("bad/id"),
        Err(DatabaseError::InvalidQueueRecipient(_))
    ));
    assert!(matches!(
        queue.list_by_recipient(""),
        Err(DatabaseError::InvalidQueueRecipient(_))
    ));
}

#[test]
fn timeline_import_if_absent_preserves_existing_history_across_reopen() {
    use paseo_core::timeline::TimelineImportOutcome::{Imported, Kept};

    let temp = temp_home();
    let path = temp.path().join("paseo.db");
    let scope = TimelineScope::root("import");
    let timestamp = "2025-04-03T02:01:00.123Z";
    let database = open_daemon_database(&path, &[TIMELINE_SCHEMA]).unwrap();
    let timeline = SqliteTimelineBackend::new(&database);
    let mut entry = user_message("original", "a");
    entry.timestamp = Some(timestamp.into());
    let running = TimelineEntry::new(json!({
        "type":"tool_call", "callId":"t", "name":"bash", "status":"running",
        "detail":{"type":"unknown"}
    }));
    let completed = deep_tool_entry("t", json!("done"));
    assert_eq!(
        timeline
            .import_if_absent(&scope, vec![entry, running, completed])
            .unwrap(),
        Imported { count: 2 }
    );
    let head = timeline.head(&scope).unwrap();
    database.close().unwrap();

    let reopened = open_daemon_database(&path, &[TIMELINE_SCHEMA]).unwrap();
    let timeline = SqliteTimelineBackend::new(&reopened);
    assert_eq!(
        timeline
            .import_if_absent(&scope, vec![user_message("replacement", "b")])
            .unwrap(),
        Kept
    );
    assert_eq!(timeline.head(&scope).unwrap(), head);
    let rows = timeline.read_rows(&scope).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].row.timestamp, timestamp);
    assert_eq!(rows[0].row.item["text"], "original");
}
