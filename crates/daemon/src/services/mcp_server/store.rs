//! Bearer tokens in `paseo.db`: those the owner created and those issued to apps the owner
//! approved (upstream `CredentialStore`). The same tables as upstream's.
use std::collections::HashMap;
use std::path::Path;

use paseo_core::auth::{random_bytes, tokens_equal};
use paseo_core::database::{DatabaseError, DatabaseResult, Migration, SchemaModule};
use paseo_core::{DaemonDatabase, open_daemon_database};
use paseo_protocol::{DaemonPermission, McpServerAuthKind, McpServerCredential};
use rusqlite::{OptionalExtension, Row, params};

use super::{base64url_decode, base64url_encode};
use crate::integrations::sha256_hex;
use crate::router::iso8601_utc_from_unix_ms;
use crate::services::workspace::iso8601_to_unix_ms;

const V1: &str = "
CREATE TABLE mcp_server_credentials (
  id TEXT PRIMARY KEY,
  label TEXT NOT NULL,
  secret_hash TEXT NOT NULL,
  permissions_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_used_at TEXT,
  expires_at TEXT
);
";
const V2: &str = "
ALTER TABLE mcp_server_credentials ADD COLUMN auth_kind TEXT NOT NULL DEFAULT 'token';
ALTER TABLE mcp_server_credentials ADD COLUMN redirect_host TEXT;
CREATE TABLE mcp_server_oauth_keys (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  signing_key TEXT NOT NULL,
  created_at TEXT NOT NULL
);
";
const SCHEMA: SchemaModule = SchemaModule::new(
    "mcp_server",
    &[Migration::additive(V1), Migration::additive(V2)],
);

const COLUMNS: &str = "id, label, secret_hash, permissions_json, created_at, last_used_at, \
    expires_at, auth_kind, redirect_host";
const MAX_CREDENTIALS: i64 = 200;
/// Last-used times are for display. Writing each one would add a write per tool call.
const LAST_USED_WRITE_INTERVAL_MS: i64 = 60_000;
const DAMAGED_KEY: &str = "The stored OAuth signing key is damaged. Delete the \
    mcp_server_oauth_keys row in paseo.db to create a new one; apps then sign in again.";

pub(super) struct Store {
    database: DaemonDatabase,
    last_used_written: HashMap<String, i64>,
}

pub(super) struct Issue<'a> {
    pub label: &'a str,
    pub kind: McpServerAuthKind,
    pub permissions: &'a [DaemonPermission],
    pub expires_at: Option<String>,
    /// Where a signed-in app's browser returned.
    pub redirect_host: Option<String>,
}

#[derive(Debug)]
pub(super) enum IssueError {
    Limit,
    Database(DatabaseError),
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit => write!(
                f,
                "MCP Server keeps at most {MAX_CREDENTIALS} tokens and sign-ins. Revoke one first."
            ),
            Self::Database(error) => error.fmt(f),
        }
    }
}

pub(super) struct Used {
    pub permissions: Vec<DaemonPermission>,
    /// Whether the use was saved, which changes what the list shows.
    pub recorded: bool,
}

struct Stored {
    credential: McpServerCredential,
    kind: McpServerAuthKind,
    secret_hash: String,
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A row this daemon cannot read, such as one naming a permission it does not know, is `None`. It
/// grants nothing and stays as it is.
fn read(row: &Row<'_>) -> rusqlite::Result<Option<Stored>> {
    let id: String = row.get(0)?;
    let secret_hash: String = row.get(2)?;
    let permissions: String = row.get(3)?;
    let expires_at: Option<String> = row.get(6)?;
    let kind = match row.get::<_, String>(7)?.as_str() {
        "token" => Some(McpServerAuthKind::Token),
        "oauth" => Some(McpServerAuthKind::Oauth),
        _ => None,
    };
    let (Some(kind), Ok(permissions), true) = (
        kind,
        serde_json::from_str(&permissions),
        hex(&id, 16)
            && hex(&secret_hash, 64)
            && expires_at
                .as_deref()
                .is_none_or(|at| iso8601_to_unix_ms(at).is_some()),
    ) else {
        tracing::warn!(credential = %id, "MCP Server ignores a stored token it cannot read");
        return Ok(None);
    };
    Ok(Some(Stored {
        credential: McpServerCredential {
            id,
            label: row.get(1)?,
            auth_kind: Some(kind),
            redirect_host: row
                .get::<_, Option<String>>(8)?
                .map_or(paseo_protocol::OptionalNullable::Null, |host| {
                    paseo_protocol::OptionalNullable::Value(host)
                }),
            permissions,
            created_at: row.get(4)?,
            last_used_at: row.get::<_, Option<String>>(5)?.into(),
            expires_at: expires_at.into(),
        },
        kind,
        secret_hash,
    }))
}

fn random<const N: usize>() -> DatabaseResult<[u8; N]> {
    random_bytes().map_err(|error| DatabaseError::InvalidInput(format!("No random bytes: {error}")))
}

/// The secret is base64url, which may itself contain `_`.
fn parse(token: &str) -> Option<(&str, &str)> {
    let (id, secret) = token.strip_prefix("pmcp_")?.split_once('_')?;
    (hex(id, 16)
        && secret.len() == 43
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some((id, secret))
}

impl Store {
    pub(super) fn open(home: &Path) -> DatabaseResult<Self> {
        Ok(Self {
            database: open_daemon_database(paseo_core::database_path(home), &[SCHEMA])?,
            last_used_written: HashMap::new(),
        })
    }

    /// Newest first. Rows this daemon cannot read are left out.
    pub(super) fn list(&self) -> DatabaseResult<Vec<McpServerCredential>> {
        self.database.read(|sql| {
            let mut statement = sql.prepare(&format!(
                "SELECT {COLUMNS} FROM mcp_server_credentials ORDER BY created_at DESC, id"
            ))?;
            let rows = statement.query_map([], read)?;
            let stored: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
            Ok(stored
                .into_iter()
                .flatten()
                .map(|stored| stored.credential)
                .collect())
        })
    }

    /// The token is returned only here. The database keeps its hash.
    pub(super) fn issue(
        &self,
        input: Issue<'_>,
        now: i64,
    ) -> Result<(McpServerCredential, String), IssueError> {
        let mut permissions = Vec::new();
        for permission in input.permissions {
            if !permissions.contains(permission) {
                permissions.push(*permission);
            }
        }
        let issued = self.database.write(|sql| {
            let count: i64 =
                sql.query_row("SELECT COUNT(*) FROM mcp_server_credentials", [], |row| {
                    row.get(0)
                })?;
            if count >= MAX_CREDENTIALS {
                return Ok(None);
            }
            let id: String = random::<8>()?.iter().map(|b| format!("{b:02x}")).collect();
            let secret = base64url_encode(&random::<32>()?);
            let created_at = iso8601_utc_from_unix_ms(now);
            sql.execute(
                &format!(
                    "INSERT INTO mcp_server_credentials ({COLUMNS}) \
                     VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?)"
                ),
                params![
                    id,
                    input.label,
                    sha256_hex(secret.as_bytes()),
                    serde_json::to_string(&permissions)?,
                    created_at,
                    input.expires_at,
                    match input.kind {
                        McpServerAuthKind::Token => "token",
                        McpServerAuthKind::Oauth => "oauth",
                    },
                    input.redirect_host,
                ],
            )?;
            let token = format!("pmcp_{id}_{secret}");
            Ok(Some((id, token, created_at)))
        });
        let (id, token, created_at) = issued
            .map_err(IssueError::Database)?
            .ok_or(IssueError::Limit)?;
        Ok((
            McpServerCredential {
                id,
                label: input.label.to_owned(),
                auth_kind: Some(input.kind),
                redirect_host: input
                    .redirect_host
                    .map_or(paseo_protocol::OptionalNullable::Null, |host| {
                        paseo_protocol::OptionalNullable::Value(host)
                    }),
                permissions,
                created_at,
                last_used_at: None.into(),
                expires_at: input.expires_at.into(),
            },
            token,
        ))
    }

    /// What `token` grants. A token of a kind the owner turned off proves nothing, and its use is
    /// not recorded.
    pub(super) fn authenticate(
        &mut self,
        token: &str,
        accepts: impl Fn(McpServerAuthKind) -> bool,
        now: i64,
    ) -> DatabaseResult<Option<Used>> {
        let Some((id, secret)) = parse(token) else {
            return Ok(None);
        };
        let stored = self.database.read(|sql| {
            Ok(sql
                .prepare(&format!(
                    "SELECT {COLUMNS} FROM mcp_server_credentials WHERE id = ?"
                ))?
                .query_row([id], read)
                .optional()?
                .flatten())
        })?;
        let Some(stored) = stored.filter(|stored| {
            tokens_equal(&sha256_hex(secret.as_bytes()), &stored.secret_hash)
                && accepts(stored.kind)
                && stored
                    .credential
                    .expires_at
                    .as_option()
                    .is_none_or(|at| iso8601_to_unix_ms(at).is_some_and(|at| at > now))
        }) else {
            return Ok(None);
        };
        Ok(Some(Used {
            permissions: stored.credential.permissions,
            recorded: self.record_use(id, now),
        }))
    }

    /// The token already proved itself, so a failed write does not refuse the request.
    fn record_use(&mut self, id: &str, now: i64) -> bool {
        if self
            .last_used_written
            .get(id)
            .is_some_and(|at| now - at < LAST_USED_WRITE_INTERVAL_MS)
        {
            return false;
        }
        self.last_used_written.insert(id.to_owned(), now);
        let written = self.database.write(|sql| {
            Ok(sql.execute(
                "UPDATE mcp_server_credentials SET last_used_at = ? WHERE id = ?",
                [iso8601_utc_from_unix_ms(now).as_str(), id],
            )?)
        });
        written.map(|changes| changes > 0).unwrap_or_else(|error| {
            tracing::warn!(credential = %id, %error, "MCP Server could not record a token's use");
            false
        })
    }

    pub(super) fn revoke(&mut self, id: &str) -> DatabaseResult<bool> {
        let changes = self.database.write(|sql| {
            Ok(sql.execute("DELETE FROM mcp_server_credentials WHERE id = ?", [id])?)
        })?;
        self.last_used_written.remove(id);
        Ok(changes > 0)
    }

    /// The key that signs OAuth client IDs. The first call creates it. A new key signs every
    /// registered app out, so a damaged one fails instead of being replaced.
    pub(super) fn signing_key(&self, now: i64) -> Result<[u8; 32], String> {
        let key = self.database.write(|sql| {
            let stored: Option<String> = sql
                .query_row(
                    "SELECT signing_key FROM mcp_server_oauth_keys WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(stored) = stored {
                return Ok(base64url_decode(&stored)
                    .filter(|key| base64url_encode(key) == stored)
                    .and_then(|key| key.try_into().ok()));
            }
            let key = random::<32>()?;
            sql.execute(
                "INSERT INTO mcp_server_oauth_keys (id, signing_key, created_at) VALUES (1, ?, ?)",
                [base64url_encode(&key), iso8601_utc_from_unix_ms(now)],
            )?;
            Ok(Some(key))
        });
        match key {
            Ok(Some(key)) => Ok(key),
            Ok(None) => {
                tracing::error!("MCP Server refuses a damaged OAuth signing key");
                Err(DAMAGED_KEY.into())
            }
            Err(error) => {
                tracing::error!(%error, "MCP Server could not load its OAuth signing key");
                Err("Sign-in is unavailable. See the daemon log.".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DaemonPermission as P;

    fn issue(store: &Store, kind: McpServerAuthKind, expires_at: Option<&str>) -> (String, String) {
        let (credential, token) = store
            .issue(
                Issue {
                    label: "CI",
                    kind,
                    permissions: &[P::DaemonRead, P::DaemonRead],
                    expires_at: expires_at.map(str::to_owned),
                    redirect_host: None,
                },
                1_000,
            )
            .unwrap();
        assert_eq!(credential.permissions, [P::DaemonRead]);
        (credential.id, token)
    }

    #[test]
    fn a_token_works_until_it_expires_or_is_revoked_and_survives_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path()).unwrap();
        let (id, token) = issue(&store, McpServerAuthKind::Token, None);
        let (_, brief) = issue(
            &store,
            McpServerAuthKind::Token,
            Some("1970-01-01T00:00:05.000Z"),
        );
        drop(store);
        let mut store = Store::open(home.path()).unwrap();
        let any = |_| true;
        let used = store.authenticate(&token, any, 2_000).unwrap().unwrap();
        assert!(used.recorded && used.permissions == [P::DaemonRead]);
        // Uses within a minute are not written again.
        let again = store.authenticate(&token, any, 30_000).unwrap().unwrap();
        assert!(!again.recorded);
        assert!(store.authenticate(&brief, any, 4_999).unwrap().is_some());
        assert!(store.authenticate(&brief, any, 5_000).unwrap().is_none());
        let oauth_only = |kind| kind == McpServerAuthKind::Oauth;
        let refused = store.authenticate(&token, oauth_only, 2_000).unwrap();
        assert!(refused.is_none());
        let mut wrong = token.clone();
        wrong.replace_range(
            token.len() - 1..,
            if token.ends_with('A') { "B" } else { "A" },
        );
        assert!(store.authenticate(&wrong, any, 2_000).unwrap().is_none());
        assert!(store.revoke(&id).unwrap() && !store.revoke(&id).unwrap());
        assert!(store.authenticate(&token, any, 2_000).unwrap().is_none());
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn a_row_with_an_unknown_permission_grants_nothing_and_stays() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let (_, token) = issue(&store, McpServerAuthKind::Token, None);
        let set = |store: &Store, value: &str| {
            store
                .database
                .write(|sql| {
                    Ok(sql.execute(
                        "UPDATE mcp_server_credentials SET permissions_json = ?",
                        [value],
                    )?)
                })
                .unwrap();
        };
        set(&store, r#"["daemon.read","future.manage"]"#);
        assert!(store.list().unwrap().is_empty());
        assert!(store.authenticate(&token, |_| true, 1).unwrap().is_none());
        set(&store, r#"["daemon.read"]"#);
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn the_signing_key_is_kept_and_a_damaged_one_is_not_replaced() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path()).unwrap();
        let key = store.signing_key(1).unwrap();
        assert_eq!(store.signing_key(2).unwrap(), key);
        store
            .database
            .write(|sql| Ok(sql.execute("UPDATE mcp_server_oauth_keys SET signing_key = 'x'", [])?))
            .unwrap();
        assert_eq!(store.signing_key(3).unwrap_err(), DAMAGED_KEY);
    }
}
