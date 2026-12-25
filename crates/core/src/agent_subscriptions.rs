//! Which agents want to hear when another agent settles, in `paseo.db` (upstream
//! `agent-subscriptions/internal/sqlite-store.ts`).
use rusqlite::{Row, params};

use crate::database::{DaemonDatabase, DatabaseResult, Migration, SchemaModule};

const V1: &str = "
CREATE TABLE agent_subscriptions (
  id TEXT PRIMARY KEY,
  subscriber_agent_id TEXT NOT NULL,
  target_agent_id TEXT NOT NULL,
  target_server_id TEXT,
  bound_to_parent INTEGER NOT NULL CHECK (bound_to_parent IN (0, 1)),
  last_notified_turn_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX agent_subscriptions_edge_idx
  ON agent_subscriptions (subscriber_agent_id, target_agent_id, COALESCE(target_server_id, ''));

CREATE INDEX agent_subscriptions_target_idx
  ON agent_subscriptions (target_agent_id, COALESCE(target_server_id, ''));

CREATE INDEX agent_subscriptions_subscriber_idx
  ON agent_subscriptions (subscriber_agent_id);
";

pub const AGENT_SUBSCRIPTIONS_SCHEMA: SchemaModule =
    SchemaModule::new("agent_subscriptions", &[Migration::additive(V1)]);

const COLUMNS: &str = "id, subscriber_agent_id, target_agent_id, target_server_id, \
    bound_to_parent, last_notified_turn_id, created_at, updated_at";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentSubscription {
    pub id: String,
    pub subscriber_agent_id: String,
    pub target_agent_id: String,
    /// `None` for an agent of this daemon.
    pub target_server_id: Option<String>,
    /// The subscription came with creating a child, and goes when the child is detached.
    pub bound_to_parent: bool,
    /// The last outcome the subscriber was told of, or that needed no telling.
    pub last_notified_turn_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn read(row: &Row<'_>) -> rusqlite::Result<AgentSubscription> {
    Ok(AgentSubscription {
        id: row.get(0)?,
        subscriber_agent_id: row.get(1)?,
        target_agent_id: row.get(2)?,
        target_server_id: row.get(3)?,
        bound_to_parent: row.get(4)?,
        last_notified_turn_id: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

/// Open the database with [`AGENT_SUBSCRIPTIONS_SCHEMA`].
pub struct AgentSubscriptionStore<'a>(&'a DaemonDatabase);

impl<'a> AgentSubscriptionStore<'a> {
    pub fn new(database: &'a DaemonDatabase) -> Self {
        Self(database)
    }

    pub fn list(&self) -> DatabaseResult<Vec<AgentSubscription>> {
        self.0.read(|sql| {
            let mut rows = sql.prepare(&format!(
                "SELECT {COLUMNS} FROM agent_subscriptions ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = rows.query_map([], read)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Adds the subscription, or brings the row of the same two agents up to date.
    pub fn save(&self, record: &AgentSubscription) -> DatabaseResult<()> {
        self.0.write(|sql| {
            sql.execute(
                &format!(
                    "INSERT INTO agent_subscriptions ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
                     ON CONFLICT (id) DO UPDATE SET bound_to_parent = excluded.bound_to_parent, \
                     last_notified_turn_id = excluded.last_notified_turn_id, \
                     updated_at = excluded.updated_at"
                ),
                params![
                    record.id,
                    record.subscriber_agent_id,
                    record.target_agent_id,
                    record.target_server_id,
                    record.bound_to_parent,
                    record.last_notified_turn_id,
                    record.created_at,
                    record.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Notes an outcome the subscriber knows of. A removed subscription stays removed.
    pub fn set_last_notified(&self, id: &str, turn: &str, now: &str) -> DatabaseResult<()> {
        self.0.write(|sql| {
            sql.execute(
                "UPDATE agent_subscriptions SET last_notified_turn_id = ?, updated_at = ? \
                 WHERE id = ?",
                params![turn, now, id],
            )?;
            Ok(())
        })
    }

    pub fn remove(&self, ids: &[String]) -> DatabaseResult<()> {
        self.0.write(|sql| {
            for id in ids {
                sql.execute("DELETE FROM agent_subscriptions WHERE id = ?", [id])?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscription_is_saved_brought_up_to_date_and_removed() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("paseo.db");
        let database =
            crate::database::open_daemon_database(path, &[AGENT_SUBSCRIPTIONS_SCHEMA]).unwrap();
        let store = AgentSubscriptionStore::new(&database);
        let mut record = AgentSubscription {
            id: "a".into(),
            subscriber_agent_id: "parent".into(),
            target_agent_id: "child".into(),
            target_server_id: None,
            bound_to_parent: true,
            last_notified_turn_id: None,
            created_at: "1".into(),
            updated_at: "1".into(),
        };
        store.save(&record).unwrap();
        store.set_last_notified("a", "turn", "2").unwrap();
        record.last_notified_turn_id = Some("turn".into());
        record.updated_at = "2".into();
        assert_eq!(store.list().unwrap(), [record.clone()]);
        record.bound_to_parent = false;
        store.save(&record).unwrap();
        assert_eq!(store.list().unwrap(), [record]);
        store.remove(&["a".into()]).unwrap();
        store.set_last_notified("a", "turn", "3").unwrap();
        assert!(store.list().unwrap().is_empty());
    }
}
