use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::database::{DaemonDatabase, DatabaseError, DatabaseResult, Migration, SchemaModule};
use crate::utf16_json::{IntoUtf16Text, LosslessJson, Utf16Text};

pub const MAX_AGENT_QUEUE_DEPTH: i64 = 100;

const SCHEMA_V1: &str = "
CREATE TABLE agent_message_queue_recipients (
  recipient_id TEXT PRIMARY KEY,
  next_seq INTEGER NOT NULL CHECK (next_seq >= 1)
);

CREATE TABLE agent_message_queue_items (
  recipient_id TEXT NOT NULL REFERENCES agent_message_queue_recipients (recipient_id) ON DELETE CASCADE,
  id_json TEXT NOT NULL,
  seq INTEGER NOT NULL CHECK (seq >= 1),
  enqueued_at TEXT NOT NULL,
  text_json TEXT NOT NULL,
  attachments_json TEXT NOT NULL,
  source_json TEXT,
  session_mode_json TEXT,
  provider_switch_json TEXT,
  unarchive INTEGER NOT NULL CHECK (unarchive IN (0, 1)),
  clear_pending_permissions INTEGER NOT NULL CHECK (clear_pending_permissions IN (0, 1)),
  urgency TEXT CHECK (urgency IS NULL OR urgency IN ('steer', 'interrupt')),
  held INTEGER NOT NULL CHECK (held IN (0, 1)),
  state TEXT NOT NULL CHECK (state IN ('queued', 'dispatching')),
  dispatch_attempted_at TEXT,
  fingerprint_json TEXT,
  PRIMARY KEY (recipient_id, id_json),
  UNIQUE (recipient_id, seq)
);
";

static AGENT_MESSAGE_QUEUE_MIGRATIONS: &[Migration] = &[
    Migration::additive(SCHEMA_V1),
    // Who sent a message, so that a queued one keeps its sender across restarts.
    Migration::additive("ALTER TABLE agent_message_queue_items ADD COLUMN author_json TEXT"),
];

/// The exact upstream `agent_message_queues` schema module.
pub const AGENT_MESSAGE_QUEUE_SCHEMA: SchemaModule =
    SchemaModule::new("agent_message_queues", AGENT_MESSAGE_QUEUE_MIGRATIONS);

const ITEM_COLUMNS: &str = "recipient_id, id_json, seq, enqueued_at, text_json, attachments_json, source_json, session_mode_json, provider_switch_json, unarchive, clear_pending_permissions, urgency, held, state, dispatch_attempted_at, fingerprint_json, author_json";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedMessageState {
    Queued,
    Dispatching,
}

impl QueuedMessageState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Dispatching => "dispatching",
        }
    }

    fn parse(value: &str) -> DatabaseResult<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "dispatching" => Ok(Self::Dispatching),
            _ => Err(DatabaseError::InvalidInput(format!(
                "Invalid queued message state in SQLite: {value}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedMessageUrgency {
    Steer,
    Interrupt,
}

impl QueuedMessageUrgency {
    fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::Interrupt => "interrupt",
        }
    }

    fn parse(value: &str) -> DatabaseResult<Self> {
        match value {
            "steer" => Ok(Self::Steer),
            "interrupt" => Ok(Self::Interrupt),
            _ => Err(DatabaseError::InvalidInput(format!(
                "Invalid queued message urgency in SQLite: {value}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedQueuedMessage {
    pub id: Utf16Text,
    pub recipient_id: String,
    pub seq: i64,
    pub enqueued_at: String,
    pub text: Utf16Text,
    pub attachments: Vec<LosslessJson>,
    pub source: Option<LosslessJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<Utf16Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_switch: Option<LosslessJson>,
    pub unarchive: bool,
    pub clear_pending_permissions: bool,
    pub urgency: Option<QueuedMessageUrgency>,
    pub held: bool,
    pub state: QueuedMessageState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch_attempted_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Utf16Text>,
    /// Upstream `QueuedMessageSender`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<LosslessJson>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnqueueStoreInput {
    pub id: Utf16Text,
    pub recipient_id: String,
    pub enqueued_at: String,
    pub text: Utf16Text,
    pub attachments: Vec<LosslessJson>,
    pub source: Option<LosslessJson>,
    pub author: Option<LosslessJson>,
    pub session_mode: Option<Utf16Text>,
    pub provider_switch: Option<LosslessJson>,
    pub unarchive: bool,
    pub clear_pending_permissions: bool,
    pub urgency: Option<QueuedMessageUrgency>,
    pub held: bool,
    pub fingerprint: Option<Utf16Text>,
    pub insert_before_id: Option<Utf16Text>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EnqueueStoreResult {
    Inserted { record: PersistedQueuedMessage },
    Duplicate { record: PersistedQueuedMessage },
    Conflict,
    Full { limit: i64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum PromoteStoreResult {
    Promoted {
        promoted: Vec<PersistedQueuedMessage>,
        items: Vec<PersistedQueuedMessage>,
    },
    NotFound,
    AlreadyDispatching,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WithdrawStoreResult {
    Withdrawn { item: Box<PersistedQueuedMessage> },
    NotFound,
    AlreadyDispatching,
}

#[derive(Debug)]
struct QueueItemRow {
    recipient_id: String,
    id_json: String,
    seq: i64,
    enqueued_at: String,
    text_json: String,
    attachments_json: String,
    source_json: Option<String>,
    session_mode_json: Option<String>,
    provider_switch_json: Option<String>,
    unarchive: i64,
    clear_pending_permissions: i64,
    urgency: Option<String>,
    held: i64,
    state: String,
    dispatch_attempted_at: Option<String>,
    fingerprint_json: Option<String>,
    author_json: Option<String>,
}

fn encode_text(value: &Utf16Text) -> DatabaseResult<String> {
    Ok(value.to_json_string())
}

fn decode_text(value: &str) -> DatabaseResult<Utf16Text> {
    Utf16Text::parse_json_string(value).map_err(DatabaseError::InvalidInput)
}

fn decode_payload(value: &str) -> DatabaseResult<LosslessJson> {
    LosslessJson::parse(value).map_err(DatabaseError::InvalidInput)
}

fn deserialize_row(row: QueueItemRow) -> DatabaseResult<PersistedQueuedMessage> {
    Ok(PersistedQueuedMessage {
        id: decode_text(&row.id_json)?,
        recipient_id: row.recipient_id,
        seq: row.seq,
        enqueued_at: row.enqueued_at,
        text: decode_text(&row.text_json)?,
        attachments: LosslessJson::parse_array(&row.attachments_json)
            .map_err(DatabaseError::InvalidInput)?,
        source: row.source_json.as_deref().map(decode_payload).transpose()?,
        session_mode: row
            .session_mode_json
            .as_deref()
            .map(decode_text)
            .transpose()?,
        provider_switch: row
            .provider_switch_json
            .as_deref()
            .map(decode_payload)
            .transpose()?,
        unarchive: row.unarchive == 1,
        clear_pending_permissions: row.clear_pending_permissions == 1,
        urgency: row
            .urgency
            .as_deref()
            .map(QueuedMessageUrgency::parse)
            .transpose()?,
        held: row.held == 1,
        state: QueuedMessageState::parse(&row.state)?,
        dispatch_attempted_at: row.dispatch_attempted_at,
        fingerprint: row
            .fingerprint_json
            .as_deref()
            .map(decode_text)
            .transpose()?,
        author: row.author_json.as_deref().map(decode_payload).transpose()?,
    })
}

fn read_item_row(row: &Row<'_>) -> rusqlite::Result<QueueItemRow> {
    Ok(QueueItemRow {
        recipient_id: row.get(0)?,
        id_json: row.get(1)?,
        seq: row.get(2)?,
        enqueued_at: row.get(3)?,
        text_json: row.get(4)?,
        attachments_json: row.get(5)?,
        source_json: row.get(6)?,
        session_mode_json: row.get(7)?,
        provider_switch_json: row.get(8)?,
        unarchive: row.get(9)?,
        clear_pending_permissions: row.get(10)?,
        urgency: row.get(11)?,
        held: row.get(12)?,
        state: row.get(13)?,
        dispatch_attempted_at: row.get(14)?,
        fingerprint_json: row.get(15)?,
        author_json: row.get(16)?,
    })
}

fn query_item(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> DatabaseResult<Option<PersistedQueuedMessage>> {
    connection
        .query_row(sql, parameters, read_item_row)
        .optional()?
        .map(deserialize_row)
        .transpose()
}

fn query_items(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> DatabaseResult<Vec<PersistedQueuedMessage>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(parameters, read_item_row)?;
    let mut items = Vec::new();
    for row in rows {
        items.push(deserialize_row(row?)?);
    }
    Ok(items)
}

fn assert_valid_recipient_id(recipient_id: &str) -> DatabaseResult<()> {
    if !recipient_id.is_empty()
        && recipient_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        Ok(())
    } else {
        Err(DatabaseError::InvalidQueueRecipient(
            recipient_id.to_owned(),
        ))
    }
}

fn assert_non_empty(value: impl AsRef<str>, message: &str) -> DatabaseResult<()> {
    if value.as_ref().is_empty() {
        Err(DatabaseError::InvalidInput(message.to_owned()))
    } else {
        Ok(())
    }
}

fn allocate_sequence(
    connection: &Connection,
    recipient_id: &str,
    insert_before_id: Option<&Utf16Text>,
) -> DatabaseResult<(i64, i64)> {
    let current_next_seq = connection
        .query_row(
            "SELECT next_seq FROM agent_message_queue_recipients WHERE recipient_id = ?",
            [recipient_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(1);
    let target_seq = match insert_before_id {
        Some(insert_before_id) => connection
            .query_row(
                "SELECT seq FROM agent_message_queue_items WHERE recipient_id = ? AND id_json = ?",
                params![recipient_id, encode_text(insert_before_id)?],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
        None => None,
    };
    let Some(target_seq) = target_seq else {
        return Ok((current_next_seq, current_next_seq + 1));
    };

    let mut statement = connection.prepare(
        "SELECT id_json, seq FROM agent_message_queue_items \
         WHERE recipient_id = ? AND seq >= ? ORDER BY seq ASC",
    )?;
    let rows = statement.query_map(params![recipient_id, target_seq], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut previous_seq = target_seq;
    let mut shifts = Vec::new();
    for row in rows {
        let (id_json, seq) = row?;
        let shifted_seq = seq.max(previous_seq + 1);
        if shifted_seq != seq {
            shifts.push((id_json, shifted_seq));
        }
        previous_seq = shifted_seq;
    }
    for (id_json, next_seq) in shifts.iter().rev() {
        connection.execute(
            "UPDATE agent_message_queue_items SET seq = ? WHERE recipient_id = ? AND id_json = ?",
            params![next_seq, recipient_id, id_json],
        )?;
    }
    Ok((target_seq, (current_next_seq + 1).max(previous_seq + 1)))
}

fn build_inserted_record(message: &EnqueueStoreInput, seq: i64) -> PersistedQueuedMessage {
    PersistedQueuedMessage {
        id: message.id.clone(),
        recipient_id: message.recipient_id.clone(),
        seq,
        enqueued_at: message.enqueued_at.clone(),
        text: message.text.clone(),
        attachments: message.attachments.clone(),
        source: message.source.clone(),
        session_mode: message.session_mode.clone(),
        provider_switch: message.provider_switch.clone(),
        unarchive: message.unarchive,
        clear_pending_permissions: message.clear_pending_permissions,
        urgency: message.urgency,
        held: message.held,
        state: QueuedMessageState::Queued,
        dispatch_attempted_at: None,
        fingerprint: message.fingerprint.clone(),
        author: message.author.clone(),
    }
}

fn insert_queue_row(
    connection: &Connection,
    record: &PersistedQueuedMessage,
) -> DatabaseResult<()> {
    let id_json = encode_text(&record.id)?;
    let text_json = encode_text(&record.text)?;
    let attachments_json = LosslessJson::encode_array(&record.attachments);
    let source_json = record.source.as_ref().map(|value| value.raw().to_owned());
    let session_mode_json = record.session_mode.as_ref().map(encode_text).transpose()?;
    let provider_switch_json = record
        .provider_switch
        .as_ref()
        .map(|value| value.raw().to_owned());
    let fingerprint_json = record.fingerprint.as_ref().map(encode_text).transpose()?;
    let urgency = record.urgency.map(QueuedMessageUrgency::as_str);
    connection.execute(
        &format!(
            "INSERT INTO agent_message_queue_items ({ITEM_COLUMNS}) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        ),
        params![
            record.recipient_id,
            id_json,
            record.seq,
            record.enqueued_at,
            text_json,
            attachments_json,
            source_json,
            session_mode_json,
            provider_switch_json,
            i64::from(record.unarchive),
            i64::from(record.clear_pending_permissions),
            urgency,
            i64::from(record.held),
            record.state.as_str(),
            Option::<String>::None,
            fingerprint_json,
            record.author.as_ref().map(LosslessJson::raw),
        ],
    )?;
    Ok(())
}

fn enqueue_in_transaction(
    connection: &Connection,
    message: &EnqueueStoreInput,
) -> DatabaseResult<EnqueueStoreResult> {
    let encoded_id = encode_text(&message.id)?;
    let existing = query_item(
        connection,
        &format!(
            "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
             WHERE recipient_id = ? AND id_json = ?"
        ),
        params![message.recipient_id, encoded_id],
    )?;
    if let Some(existing) = existing {
        if existing.fingerprint != message.fingerprint {
            return Ok(EnqueueStoreResult::Conflict);
        }
        return Ok(EnqueueStoreResult::Duplicate { record: existing });
    }

    let count = connection.query_row(
        "SELECT COUNT(*) AS count FROM agent_message_queue_items WHERE recipient_id = ?",
        [message.recipient_id.as_str()],
        |row| row.get::<_, i64>(0),
    )?;
    if count >= MAX_AGENT_QUEUE_DEPTH {
        return Ok(EnqueueStoreResult::Full {
            limit: MAX_AGENT_QUEUE_DEPTH,
        });
    }

    let (seq, next_seq) = allocate_sequence(
        connection,
        &message.recipient_id,
        message.insert_before_id.as_ref(),
    )?;
    connection.execute(
        "INSERT INTO agent_message_queue_recipients (recipient_id, next_seq) VALUES (?, ?) \
         ON CONFLICT (recipient_id) DO UPDATE SET next_seq = excluded.next_seq",
        params![message.recipient_id, next_seq],
    )?;
    let record = build_inserted_record(message, seq);
    insert_queue_row(connection, &record)?;
    Ok(EnqueueStoreResult::Inserted { record })
}

/// Construct the durable SQLite queued-prompt store. Open the database with
/// [`AGENT_MESSAGE_QUEUE_SCHEMA`] before calling this function.
pub fn create_sqlite_agent_message_queue_store(
    database: &DaemonDatabase,
) -> SqliteAgentMessageQueueStore<'_> {
    SqliteAgentMessageQueueStore::new(database)
}

/// Durable SQLite queued-prompt store. Open the database with
/// [`AGENT_MESSAGE_QUEUE_SCHEMA`] before constructing this store.
pub struct SqliteAgentMessageQueueStore<'a> {
    database: &'a DaemonDatabase,
}

impl<'a> SqliteAgentMessageQueueStore<'a> {
    pub fn new(database: &'a DaemonDatabase) -> Self {
        Self { database }
    }

    pub fn list_all(&self) -> DatabaseResult<Vec<PersistedQueuedMessage>> {
        self.database.read(|sql| {
            query_items(
                sql.connection(),
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
                     ORDER BY recipient_id ASC, seq ASC"
                ),
                [],
            )
        })
    }

    /// Who receives each message that is to be delivered, its id, and where it comes from.
    /// Held messages wait for a person and are left out.
    pub fn pending_sources(
        &self,
    ) -> DatabaseResult<Vec<(String, Utf16Text, Option<LosslessJson>)>> {
        self.database.read(|sql| {
            let mut rows = sql.prepare(
                "SELECT recipient_id, id_json, source_json FROM agent_message_queue_items \
                 WHERE held = 0",
            )?;
            let rows = rows.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            rows.map(|row| {
                let (recipient, id, source) = row?;
                let source = source.as_deref().map(decode_payload).transpose()?;
                Ok((recipient, decode_text(&id)?, source))
            })
            .collect()
        })
    }

    pub fn list_by_recipient(
        &self,
        recipient_id: &str,
    ) -> DatabaseResult<Vec<PersistedQueuedMessage>> {
        assert_valid_recipient_id(recipient_id)?;
        self.database.read(|sql| {
            query_items(
                sql.connection(),
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
                     WHERE recipient_id = ? ORDER BY seq ASC"
                ),
                [recipient_id],
            )
        })
    }

    pub fn enqueue(&self, input: &EnqueueStoreInput) -> DatabaseResult<EnqueueStoreResult> {
        assert_valid_recipient_id(&input.recipient_id)?;
        assert_non_empty(input.id.lossy(), "Queued message id must be non-empty")?;
        assert_non_empty(
            &input.enqueued_at,
            "Queued message enqueuedAt must be non-empty",
        )?;
        self.database
            .write(|connection| enqueue_in_transaction(connection, input))
    }

    pub fn mark_dispatching<I, Id>(
        &self,
        recipient_id: &str,
        ids: I,
        attempted_at: &str,
    ) -> DatabaseResult<Vec<PersistedQueuedMessage>>
    where
        I: IntoIterator<Item = Id>,
        Id: IntoUtf16Text,
    {
        assert_valid_recipient_id(recipient_id)?;
        let ids = ids
            .into_iter()
            .map(IntoUtf16Text::into_utf16_text)
            .collect::<HashSet<_>>();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.database.write(|connection| {
            let has_items = connection
                .query_row(
                    "SELECT 1 AS present FROM agent_message_queue_items \
                     WHERE recipient_id = ? LIMIT 1",
                    [recipient_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some();
            if !has_items {
                return Ok(Vec::new());
            }
            assert_non_empty(attempted_at, "attemptedAt must be non-empty")?;
            let mut transitioned = Vec::new();
            for id in &ids {
                if let Some(updated) = query_item(
                    connection,
                    &format!(
                        "UPDATE agent_message_queue_items \
                         SET state = 'dispatching', dispatch_attempted_at = ? \
                         WHERE recipient_id = ? AND id_json = ? AND state = 'queued' \
                         RETURNING {ITEM_COLUMNS}"
                    ),
                    params![attempted_at, recipient_id, encode_text(id)?],
                )? {
                    transitioned.push(updated);
                }
            }
            transitioned.sort_by_key(|item| item.seq);
            Ok(transitioned)
        })
    }

    pub fn revert_dispatching<I, Id>(&self, recipient_id: &str, ids: I) -> DatabaseResult<()>
    where
        I: IntoIterator<Item = Id>,
        Id: IntoUtf16Text,
    {
        assert_valid_recipient_id(recipient_id)?;
        let ids = ids
            .into_iter()
            .map(IntoUtf16Text::into_utf16_text)
            .collect::<HashSet<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        self.database.write(|connection| {
            for id in &ids {
                connection.execute(
                    "UPDATE agent_message_queue_items \
                     SET state = 'queued', dispatch_attempted_at = NULL \
                     WHERE recipient_id = ? AND id_json = ? AND state = 'dispatching'",
                    params![recipient_id, encode_text(id)?],
                )?;
            }
            Ok(())
        })
    }

    pub fn mark_held(&self, recipient_id: &str) -> DatabaseResult<Vec<PersistedQueuedMessage>> {
        assert_valid_recipient_id(recipient_id)?;
        self.database.write(|connection| {
            connection.execute(
                "UPDATE agent_message_queue_items \
                 SET held = 1, urgency = NULL \
                 WHERE recipient_id = ? AND (held = 0 OR urgency IS NOT NULL)",
                [recipient_id],
            )?;
            query_items(
                connection,
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
                     WHERE recipient_id = ? ORDER BY seq ASC"
                ),
                [recipient_id],
            )
        })
    }

    pub fn clear_held(&self, recipient_id: &str) -> DatabaseResult<()> {
        assert_valid_recipient_id(recipient_id)?;
        self.database.write(|connection| {
            connection.execute(
                "UPDATE agent_message_queue_items SET held = 0 WHERE recipient_id = ? AND held = 1",
                [recipient_id],
            )?;
            Ok(())
        })
    }

    pub fn clear_urgency<I, Id>(&self, recipient_id: &str, ids: I) -> DatabaseResult<()>
    where
        I: IntoIterator<Item = Id>,
        Id: IntoUtf16Text,
    {
        assert_valid_recipient_id(recipient_id)?;
        let ids = ids
            .into_iter()
            .map(IntoUtf16Text::into_utf16_text)
            .collect::<HashSet<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        self.database.write(|connection| {
            for id in &ids {
                connection.execute(
                    "UPDATE agent_message_queue_items \
                     SET urgency = NULL \
                     WHERE recipient_id = ? AND id_json = ? AND urgency IS NOT NULL",
                    params![recipient_id, encode_text(id)?],
                )?;
            }
            Ok(())
        })
    }

    pub fn promote(
        &self,
        recipient_id: &str,
        target_id: impl IntoUtf16Text,
        urgency: QueuedMessageUrgency,
    ) -> DatabaseResult<PromoteStoreResult> {
        assert_valid_recipient_id(recipient_id)?;
        let target_id = target_id.into_utf16_text();
        self.database.write(|connection| {
            let target = connection
                .query_row(
                    "SELECT seq, state FROM agent_message_queue_items \
                     WHERE recipient_id = ? AND id_json = ?",
                    params![recipient_id, encode_text(&target_id)?],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            let Some((target_seq, target_state)) = target else {
                return Ok(PromoteStoreResult::NotFound);
            };
            if target_state == "dispatching" {
                return Ok(PromoteStoreResult::AlreadyDispatching);
            }
            connection.execute(
                "UPDATE agent_message_queue_items \
                 SET held = 0, urgency = ? \
                 WHERE recipient_id = ? AND seq <= ? AND state = 'queued'",
                params![urgency.as_str(), recipient_id, target_seq],
            )?;
            let items = query_items(
                connection,
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
                     WHERE recipient_id = ? ORDER BY seq ASC"
                ),
                [recipient_id],
            )?;
            let promoted = items
                .iter()
                .filter(|item| item.seq <= target_seq && item.state == QueuedMessageState::Queued)
                .cloned()
                .collect();
            Ok(PromoteStoreResult::Promoted { promoted, items })
        })
    }

    pub fn withdraw(
        &self,
        recipient_id: &str,
        id: impl IntoUtf16Text,
    ) -> DatabaseResult<WithdrawStoreResult> {
        assert_valid_recipient_id(recipient_id)?;
        let id = id.into_utf16_text();
        let encoded_id = encode_text(&id)?;
        self.database.write(|connection| {
            let candidate = query_item(
                connection,
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
                     WHERE recipient_id = ? AND id_json = ?"
                ),
                params![recipient_id, encoded_id],
            )?;
            let Some(candidate) = candidate else {
                return Ok(WithdrawStoreResult::NotFound);
            };
            if candidate.state == QueuedMessageState::Dispatching {
                return Ok(WithdrawStoreResult::AlreadyDispatching);
            }
            connection.execute(
                "DELETE FROM agent_message_queue_items WHERE recipient_id = ? AND id_json = ?",
                params![recipient_id, encoded_id],
            )?;
            Ok(WithdrawStoreResult::Withdrawn {
                item: Box::new(candidate),
            })
        })
    }

    pub fn remove<I, Id>(&self, recipient_id: &str, ids: I) -> DatabaseResult<()>
    where
        I: IntoIterator<Item = Id>,
        Id: IntoUtf16Text,
    {
        assert_valid_recipient_id(recipient_id)?;
        let ids = ids
            .into_iter()
            .map(IntoUtf16Text::into_utf16_text)
            .collect::<HashSet<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        self.database.write(|connection| {
            for id in &ids {
                connection.execute(
                    "DELETE FROM agent_message_queue_items WHERE recipient_id = ? AND id_json = ?",
                    params![recipient_id, encode_text(id)?],
                )?;
            }
            Ok(())
        })
    }

    pub fn clear_recipient(
        &self,
        recipient_id: &str,
    ) -> DatabaseResult<Vec<PersistedQueuedMessage>> {
        assert_valid_recipient_id(recipient_id)?;
        self.database.write(|connection| {
            let rows = query_items(
                connection,
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM agent_message_queue_items \
                     WHERE recipient_id = ? ORDER BY seq ASC"
                ),
                [recipient_id],
            )?;
            if rows.is_empty() {
                return Ok(Vec::new());
            }
            connection.execute(
                "DELETE FROM agent_message_queue_items WHERE recipient_id = ?",
                [recipient_id],
            )?;
            Ok(rows)
        })
    }
}
