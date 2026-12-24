//! Accounts, devices, invitations and the policy in `paseo.db` (upstream `AccessStore`).
use paseo_core::auth::random_bytes;
use paseo_core::database::{DatabaseResult, Migration, SchemaModule};
use paseo_core::{DaemonDatabase, open_daemon_database};
use paseo_protocol::{
    AccessAccountEntry, AccessAccountUpdateRequest, AccessAccountUpsertExternalRequest,
    AccessCredentialSummary, AccessInvitationCreateRequest, AccessInvitationSummary,
    AccessInvitationTargetKind, AccessMode, AccessPolicy, DaemonPermission, DeviceKeyAlgorithm,
    EntityMetadata,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Deserialize;
use serde_json::Value;

use super::{AccessError, OWNER};
use crate::integrations::sha256_hex;
use crate::router::{iso8601_utc_from_unix_ms, iso8601_utc_now, unix_time_ms};
use crate::services::workspace::iso8601_to_unix_ms;

const V1: &str = "
CREATE TABLE access_policy (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  mode TEXT NOT NULL CHECK (mode IN ('open', 'protected')),
  relay_requires_auth INTEGER NOT NULL DEFAULT 0 CHECK (relay_requires_auth IN (0, 1)),
  updated_at TEXT NOT NULL
);
CREATE TABLE accounts (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('owner', 'user', 'service')),
  label TEXT NOT NULL,
  avatar_revision TEXT,
  permissions_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE TABLE device_credentials (
  id TEXT PRIMARY KEY,
  account_id TEXT NOT NULL REFERENCES accounts(id),
  alg TEXT NOT NULL CHECK (alg IN ('ed25519')),
  public_key_b64 TEXT NOT NULL UNIQUE,
  label TEXT NOT NULL,
  client_type TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_used_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE INDEX idx_device_credentials_account
  ON device_credentials (account_id);
CREATE TABLE pairing_invitations (
  id TEXT PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  target_kind TEXT NOT NULL CHECK (target_kind IN ('existing_account', 'new_account')),
  target_account_id TEXT REFERENCES accounts(id),
  target_label TEXT,
  target_permissions_json TEXT,
  expires_at TEXT NOT NULL,
  created_by_account_id TEXT NOT NULL REFERENCES accounts(id),
  created_at TEXT NOT NULL,
  consumed_at TEXT
);
CREATE INDEX idx_pairing_invitations_expires
  ON pairing_invitations (expires_at);
";
const V2: &str = "
ALTER TABLE accounts ADD COLUMN service INTEGER NOT NULL DEFAULT 0 CHECK (service IN (0, 1));
UPDATE accounts SET service = 1 WHERE kind = 'service';
ALTER TABLE accounts ADD COLUMN metadata_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE accounts DROP COLUMN kind;
";
const V3: &str = "
ALTER TABLE accounts ADD COLUMN external_provider TEXT;
ALTER TABLE accounts ADD COLUMN external_subject TEXT;
CREATE UNIQUE INDEX idx_accounts_external_subject
  ON accounts (external_provider, external_subject)
  WHERE external_provider IS NOT NULL AND external_subject IS NOT NULL;
";

/// The same tables as upstream's, so either daemon can use the home.
const SCHEMA: SchemaModule = SchemaModule::new(
    "access",
    &[
        Migration::additive(V1),
        Migration::breaking(V2),
        Migration::additive(V3),
    ],
);

const ACCOUNTS: &str = "SELECT id, service, label, avatar_revision, permissions_json, \
    metadata_json, created_at, revoked_at FROM accounts";
const CREDENTIALS: &str = "SELECT id, account_id, public_key_b64, label, client_type, \
    created_at, last_used_at, revoked_at FROM device_credentials";
const INVITATIONS: &str = "SELECT id, target_kind, target_account_id, target_label, \
    target_permissions_json, expires_at, created_by_account_id, created_at, consumed_at \
    FROM pairing_invitations";

/// A refusal keeps what the transaction wrote, so every check comes before the first write.
type Outcome<T> = DatabaseResult<Result<T, AccessError>>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Account {
    pub(crate) id: String,
    pub(crate) service: bool,
    pub(crate) label: String,
    pub(crate) avatar_revision: Option<String>,
    pub(crate) permissions: Vec<DaemonPermission>,
    pub(crate) metadata: EntityMetadata,
    pub(crate) created_at: String,
    pub(crate) revoked: bool,
}

impl Account {
    /// What an account manager sees.
    pub(super) fn entry(&self, credentials: Vec<AccessCredentialSummary>) -> AccessAccountEntry {
        AccessAccountEntry {
            permissions: Some(self.permissions.clone()),
            metadata: Some(self.metadata.clone()),
            created_at: Some(self.created_at.clone()),
            credentials: Some(credentials),
            ..self.public_entry()
        }
    }

    pub(super) fn public_entry(&self) -> AccessAccountEntry {
        AccessAccountEntry {
            id: self.id.clone(),
            service: self.service,
            label: self.label.clone(),
            avatar_revision: self.avatar_revision.clone().into(),
            permissions: None,
            metadata: None,
            created_at: None,
            credentials: None,
        }
    }
}

/// A key a device proved to hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Device {
    pub(crate) public_key_b64: String,
    pub(crate) label: String,
    pub(crate) client_type: String,
}

#[derive(Debug)]
pub(super) struct Updated {
    pub(super) account: Account,
    pub(super) created: bool,
    pub(super) label_changed: bool,
    pub(super) permissions_changed: bool,
}

#[derive(Debug)]
pub(super) struct Redeemed {
    pub(super) invitation_id: String,
    pub(super) created_account: bool,
    pub(super) account: Account,
}

/// An invitation somebody holds the token of.
#[derive(Debug)]
pub(crate) struct Pending {
    pub(crate) kind: AccessInvitationTargetKind,
    pub(crate) account_id: Option<String>,
}

/// Random bytes the size of a public key.
pub(super) fn random_base64() -> DatabaseResult<String> {
    let random: [u8; 32] = random_bytes().map_err(random_failed)?;
    Ok(crate::services::upload::base64_encode(&random))
}

pub(super) struct Store(DaemonDatabase);

fn permissions(raw: Option<&str>) -> Vec<DaemonPermission> {
    let Some(Ok(Value::Array(items))) = raw.map(serde_json::from_str) else {
        return Vec::new();
    };
    // A newer daemon may have stored permissions this one does not know.
    unique(
        items
            .iter()
            .filter_map(|item| DaemonPermission::deserialize(item).ok()),
    )
}

fn unique(items: impl IntoIterator<Item = DaemonPermission>) -> Vec<DaemonPermission> {
    let mut unique = Vec::new();
    for item in items {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    unique
}

/// Replaces top-level keys. `null` removes one.
fn patched(mut metadata: EntityMetadata, patch: Option<EntityMetadata>) -> EntityMetadata {
    for (key, value) in patch.into_iter().flatten() {
        if value.is_null() {
            metadata.remove(&key);
        } else {
            metadata.insert(key, value);
        }
    }
    metadata
}

fn new_id(prefix: &str) -> DatabaseResult<String> {
    let bytes: [u8; 8] = random_bytes().map_err(random_failed)?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{prefix}_{hex}"))
}

fn random_failed(error: std::io::Error) -> paseo_core::database::DatabaseError {
    paseo_core::database::DatabaseError::InvalidInput(format!("No random bytes: {error}"))
}

fn mode_name(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::Open => "open",
        AccessMode::Protected => "protected",
    }
}

fn read_account(row: &Row<'_>) -> rusqlite::Result<Account> {
    let id: String = row.get(0)?;
    let raw: String = row.get(4)?;
    let metadata: String = row.get(5)?;
    Ok(Account {
        permissions: if id == OWNER {
            DaemonPermission::ALL.to_vec()
        } else {
            permissions(Some(&raw))
        },
        id,
        service: row.get(1)?,
        label: row.get(2)?,
        avatar_revision: row.get(3)?,
        metadata: serde_json::from_str(&metadata).unwrap_or_default(),
        created_at: row.get(6)?,
        revoked: row.get::<_, Option<String>>(7)?.is_some(),
    })
}

fn read_credential(row: &Row<'_>) -> rusqlite::Result<AccessCredentialSummary> {
    Ok(AccessCredentialSummary {
        id: row.get(0)?,
        account_id: row.get(1)?,
        alg: DeviceKeyAlgorithm::Ed25519,
        public_key_b64: row.get(2)?,
        label: row.get(3)?,
        client_type: row.get(4)?,
        created_at: row.get(5)?,
        last_used_at: row.get(6)?,
        revoked_at: row.get::<_, Option<String>>(7)?.into(),
    })
}

fn read_invitation(row: &Row<'_>) -> rusqlite::Result<(AccessInvitationSummary, bool)> {
    let kind: String = row.get(1)?;
    let raw: Option<String> = row.get(4)?;
    Ok((
        AccessInvitationSummary {
            id: row.get(0)?,
            target_kind: if kind == "existing_account" {
                AccessInvitationTargetKind::ExistingAccount
            } else {
                AccessInvitationTargetKind::NewAccount
            },
            target_account_id: row.get::<_, Option<String>>(2)?.into(),
            target_label: row.get::<_, Option<String>>(3)?.into(),
            target_permissions: raw.map(|raw| permissions(Some(&raw))).into(),
            expires_at: row.get(5)?,
            created_by_account_id: row.get(6)?,
            created_at: row.get(7)?,
        },
        row.get::<_, Option<String>>(8)?.is_some(),
    ))
}

fn account(sql: &Connection, id: &str) -> DatabaseResult<Option<Account>> {
    Ok(sql
        .query_row(&format!("{ACCOUNTS} WHERE id = ?"), [id], read_account)
        .optional()?)
}

fn live_account(sql: &Connection, id: &str) -> Outcome<Account> {
    Ok(match account(sql, id)? {
        None => Err(AccessError::new("account_not_found", "Account not found")),
        Some(account) if account.revoked => {
            Err(AccessError::new("account_revoked", "Account is revoked"))
        }
        Some(account) => Ok(account),
    })
}

fn external_account(
    sql: &Connection,
    provider: &str,
    subject: &str,
) -> DatabaseResult<Option<Account>> {
    Ok(sql
        .query_row(
            &format!("{ACCOUNTS} WHERE external_provider = ? AND external_subject = ?"),
            [provider, subject],
            read_account,
        )
        .optional()?)
}

fn credential_of(sql: &Connection, key: &str) -> DatabaseResult<Option<AccessCredentialSummary>> {
    Ok(sql
        .query_row(
            &format!("{CREDENTIALS} WHERE public_key_b64 = ?"),
            [key],
            read_credential,
        )
        .optional()?)
}

fn invitation(
    sql: &Connection,
    token: &str,
) -> DatabaseResult<Result<AccessInvitationSummary, AccessError>> {
    let row = sql
        .query_row(
            &format!("{INVITATIONS} WHERE token_hash = ?"),
            [sha256_hex(token.as_bytes())],
            read_invitation,
        )
        .optional()?;
    Ok(match row {
        Some((invitation, false)) => {
            if iso8601_to_unix_ms(&invitation.expires_at).is_none_or(|at| at <= unix_time_ms()) {
                Err(AccessError::new("invite_expired", "Invitation has expired"))
            } else {
                Ok(invitation)
            }
        }
        _ => Err(AccessError::new(
            "invalid_invite",
            "Invitation is invalid or already used",
        )),
    })
}

fn insert_account(
    sql: &Connection,
    account: Account,
    external: Option<(&str, &str)>,
) -> DatabaseResult<Account> {
    sql.execute(
        "INSERT INTO accounts (id, service, label, permissions_json, metadata_json, \
         external_provider, external_subject, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            account.id,
            account.service,
            account.label,
            serde_json::to_string(&account.permissions)?,
            serde_json::to_string(&account.metadata)?,
            external.map(|(provider, _)| provider),
            external.map(|(_, subject)| subject),
            account.created_at,
        ],
    )?;
    Ok(account)
}

/// Whether the key already signs in to another account.
fn taken(existing: Option<&AccessCredentialSummary>, account_id: &str) -> Option<AccessError> {
    existing
        .filter(|own| own.revoked_at.0.is_none() && own.account_id != account_id)
        .map(|_| {
            AccessError::new(
                "device_key_conflict",
                "Device key is already registered to another account",
            )
        })
}

/// Lets a device sign in as an account, and returns the id of its credential.
fn enroll(sql: &Connection, account_id: &str, device: &Device) -> DatabaseResult<String> {
    let now = iso8601_utc_now();
    if let Some(existing) = credential_of(sql, &device.public_key_b64)? {
        if existing.revoked_at.0.is_none() && existing.account_id == account_id {
            sql.execute(
                "UPDATE device_credentials SET label = ?, client_type = ?, last_used_at = ? \
                 WHERE id = ?",
                params![device.label, device.client_type, now, existing.id],
            )?;
            return Ok(existing.id);
        }
        sql.execute(
            "DELETE FROM device_credentials WHERE id = ?",
            [&existing.id],
        )?;
    }
    let id = new_id("cred")?;
    sql.execute(
        "INSERT INTO device_credentials (id, account_id, alg, public_key_b64, label, \
         client_type, created_at, last_used_at) VALUES (?, ?, 'ed25519', ?, ?, ?, ?, ?)",
        params![
            id,
            account_id,
            device.public_key_b64,
            device.label,
            device.client_type,
            now,
            now
        ],
    )?;
    Ok(id)
}

/// The next policy. Once the relay requires an invitation, it always does.
pub(super) fn next_policy(
    current: &AccessPolicy,
    mode: Option<AccessMode>,
    relay: Option<bool>,
) -> (AccessMode, bool) {
    let mode = mode.unwrap_or(current.mode);
    let relay = current.relay_requires_auth || mode == AccessMode::Protected || relay == Some(true);
    (mode, relay)
}

impl Store {
    pub(super) fn open(home: &std::path::Path) -> DatabaseResult<Self> {
        let store = Self(open_daemon_database(
            paseo_core::database_path(home),
            &[SCHEMA],
        )?);
        let now = iso8601_utc_now();
        let owner = serde_json::to_string(&DaemonPermission::ALL)?;
        store.0.write(|sql| {
            sql.execute(
                "INSERT OR IGNORE INTO access_policy (id, mode, relay_requires_auth, updated_at) \
                 VALUES (1, 'open', 0, ?)",
                [&now],
            )?;
            sql.execute(
                "INSERT OR IGNORE INTO accounts (id, label, permissions_json, created_at) \
                 VALUES ('owner', 'Owner', ?, ?)",
                [&owner, &now],
            )?;
            Ok(())
        })?;
        Ok(store)
    }

    pub(super) fn policy(&self) -> DatabaseResult<AccessPolicy> {
        self.0.write(|sql| {
            Ok(sql.query_row(
                "SELECT mode, relay_requires_auth, updated_at FROM access_policy WHERE id = 1",
                [],
                |row| {
                    let mode = if row.get::<_, String>(0)? == "protected" {
                        AccessMode::Protected
                    } else {
                        AccessMode::Open
                    };
                    Ok(AccessPolicy {
                        mode,
                        relay_requires_auth: row.get(1)? || mode == AccessMode::Protected,
                        updated_at: row.get(2)?,
                    })
                },
            )?)
        })
    }

    /// `device` signs in as its account from now on, in the same write.
    pub(super) fn set_policy(
        &self,
        mode: AccessMode,
        relay: bool,
        device: Option<(&str, &Device)>,
    ) -> Outcome<Option<String>> {
        self.0.write(|sql| {
            if let Some((account_id, device)) = device {
                if let Err(error) = live_account(sql, account_id)? {
                    return Ok(Err(error));
                }
                let existing = credential_of(sql, &device.public_key_b64)?;
                if let Some(error) = taken(existing.as_ref(), account_id) {
                    return Ok(Err(error));
                }
            }
            sql.execute(
                "UPDATE access_policy SET mode = ?, relay_requires_auth = ?, updated_at = ? \
                 WHERE id = 1",
                params![mode_name(mode), relay, iso8601_utc_now()],
            )?;
            let enrolled = device.map(|(account_id, device)| enroll(sql, account_id, device));
            Ok(Ok(enrolled.transpose()?))
        })
    }

    /// Every account, revoked ones too. The owner comes first.
    pub(super) fn accounts(&self) -> DatabaseResult<Vec<Account>> {
        self.0.write(|sql| {
            let mut rows = sql.prepare(&format!(
                "{ACCOUNTS} ORDER BY CASE WHEN id = 'owner' THEN 0 ELSE 1 END, created_at"
            ))?;
            let accounts = rows.query_map([], read_account)?;
            Ok(accounts.collect::<Result<_, _>>()?)
        })
    }

    /// The devices that can sign in.
    pub(super) fn credentials(&self) -> DatabaseResult<Vec<AccessCredentialSummary>> {
        self.0.write(|sql| {
            let mut rows = sql.prepare(&format!(
                "{CREDENTIALS} WHERE revoked_at IS NULL ORDER BY created_at"
            ))?;
            let credentials = rows.query_map([], read_credential)?;
            Ok(credentials.collect::<Result<_, _>>()?)
        })
    }

    pub(super) fn invitations(&self) -> DatabaseResult<Vec<AccessInvitationSummary>> {
        self.0.write(|sql| {
            let mut rows = sql.prepare(&format!(
                "{INVITATIONS} WHERE consumed_at IS NULL AND expires_at > ? ORDER BY created_at"
            ))?;
            let invitations = rows.query_map([iso8601_utc_now()], |row| {
                read_invitation(row).map(|(invitation, _)| invitation)
            })?;
            Ok(invitations.collect::<Result<_, _>>()?)
        })
    }

    /// The device with this key and its account. Signing in counts as using the device.
    pub(super) fn signed_in(
        &self,
        public_key_b64: &str,
    ) -> DatabaseResult<Option<(AccessCredentialSummary, Account)>> {
        self.0.write(|sql| {
            let Some(credential) = credential_of(sql, public_key_b64)? else {
                return Ok(None);
            };
            let Some(account) = account(sql, &credential.account_id)? else {
                return Ok(None);
            };
            if credential.revoked_at.0.is_none() && !account.revoked {
                sql.execute(
                    "UPDATE device_credentials SET last_used_at = ? WHERE id = ?",
                    [&iso8601_utc_now(), &credential.id],
                )?;
            }
            Ok(Some((credential, account)))
        })
    }

    /// Someone who knows the password owns the daemon, whatever the device was before.
    pub(super) fn enroll_owner(&self, device: &Device) -> DatabaseResult<String> {
        self.0.write(|sql| enroll(sql, OWNER, device))
    }

    fn save(
        sql: &Connection,
        existing: Account,
        next: Account,
        metadata: Option<EntityMetadata>,
    ) -> DatabaseResult<Updated> {
        let next = Account {
            metadata: patched(existing.metadata, metadata),
            revoked: false,
            ..next
        };
        sql.execute(
            "UPDATE accounts SET label = ?, service = ?, permissions_json = ?, \
             metadata_json = ?, revoked_at = NULL WHERE id = ?",
            params![
                next.label,
                next.service,
                serde_json::to_string(&next.permissions)?,
                serde_json::to_string(&next.metadata)?,
                next.id
            ],
        )?;
        let same = existing.permissions.len() == next.permissions.len()
            && existing
                .permissions
                .iter()
                .all(|own| next.permissions.contains(own));
        Ok(Updated {
            created: false,
            label_changed: existing.label != next.label,
            permissions_changed: existing.revoked || !same,
            account: next,
        })
    }

    pub(super) fn update_account(
        &self,
        id: &str,
        patch: AccessAccountUpdateRequest,
    ) -> Outcome<Updated> {
        self.0.write(|sql| {
            let existing = match live_account(sql, id)? {
                Ok(existing) => existing,
                Err(error) => return Ok(Err(error)),
            };
            let mut next = existing.clone();
            if let Some(permissions) = patch.permissions {
                if id == OWNER {
                    return Ok(Err(AccessError::invalid(
                        "Built-in owner account permissions cannot be changed",
                    )));
                }
                next.permissions = unique(permissions);
            }
            if let Some(label) = patch.label {
                next.label = label.trim().to_owned();
            }
            Ok(Ok(Self::save(sql, existing, next, patch.metadata)?))
        })
    }

    /// The account, unless it is revoked.
    pub(super) fn live_account(&self, id: &str) -> Outcome<Account> {
        self.0.write(|sql| live_account(sql, id))
    }

    pub(super) fn set_avatar_revision(
        &self,
        id: &str,
        revision: Option<&str>,
    ) -> DatabaseResult<()> {
        self.0.write(|sql| {
            sql.execute(
                "UPDATE accounts SET avatar_revision = ? WHERE id = ? AND revoked_at IS NULL",
                params![revision, id],
            )?;
            Ok(())
        })
    }

    /// The account of someone another service knows, also a revoked one.
    pub(super) fn external_account(
        &self,
        provider: &str,
        subject: &str,
    ) -> DatabaseResult<Option<Account>> {
        self.0.write(|sql| external_account(sql, provider, subject))
    }

    pub(super) fn upsert_external(
        &self,
        input: AccessAccountUpsertExternalRequest,
    ) -> Outcome<Updated> {
        let (provider, subject) = (input.provider.trim(), input.subject.trim());
        let label = input.label.trim().to_owned();
        let permissions = unique(input.permissions);
        self.0.write(|sql| {
            let Some(existing) = external_account(sql, provider, subject)? else {
                let account = Account {
                    id: new_id("acc")?,
                    service: input.service == Some(true),
                    label,
                    avatar_revision: None,
                    permissions,
                    metadata: patched(EntityMetadata::new(), input.metadata),
                    created_at: iso8601_utc_now(),
                    revoked: false,
                };
                return Ok(Ok(Updated {
                    account: insert_account(sql, account, Some((provider, subject)))?,
                    created: true,
                    label_changed: false,
                    permissions_changed: false,
                }));
            };
            if existing.revoked && input.allow_reactivate != Some(true) {
                return Ok(Err(AccessError::new(
                    "account_revoked",
                    "Account is revoked",
                )));
            }
            let next = Account {
                label,
                service: input.service.unwrap_or(existing.service),
                permissions,
                ..existing.clone()
            };
            Ok(Ok(Self::save(sql, existing, next, input.metadata)?))
        })
    }

    /// Whether the account was still in use. Its devices and invitations go with it.
    pub(super) fn revoke_account(&self, id: &str) -> DatabaseResult<bool> {
        let now = iso8601_utc_now();
        self.0.write(|sql| {
            let revoked = sql.execute(
                "UPDATE accounts SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
                [now.as_str(), id],
            )? > 0;
            if revoked {
                sql.execute(
                    "UPDATE device_credentials SET revoked_at = ? \
                     WHERE account_id = ? AND revoked_at IS NULL",
                    [now.as_str(), id],
                )?;
                sql.execute(
                    "UPDATE pairing_invitations SET consumed_at = ? \
                     WHERE (target_account_id = ? OR created_by_account_id = ?) \
                     AND consumed_at IS NULL",
                    [now.as_str(), id, id],
                )?;
            }
            Ok(revoked)
        })
    }

    pub(super) fn credential_account(&self, id: &str) -> DatabaseResult<Option<String>> {
        self.0.write(|sql| {
            Ok(sql
                .query_row(
                    "SELECT account_id FROM device_credentials WHERE id = ?",
                    [id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    pub(super) fn revoke_credential(&self, id: &str) -> DatabaseResult<bool> {
        self.0.write(|sql| {
            Ok(sql.execute(
                "UPDATE device_credentials SET revoked_at = ? \
                 WHERE id = ? AND revoked_at IS NULL",
                [iso8601_utc_now().as_str(), id],
            )? > 0)
        })
    }

    /// The invitation and its token, which is not kept.
    pub(super) fn create_invitation(
        &self,
        created_by: &str,
        input: &AccessInvitationCreateRequest,
        expires_in_ms: i64,
    ) -> DatabaseResult<(AccessInvitationSummary, String)> {
        let now = unix_time_ms();
        let random: [u8; 24] = random_bytes().map_err(random_failed)?;
        let token = format!(
            "paseo_inv_{}",
            crate::services::upload::base64_encode(&random)
                .replace('+', "-")
                .replace('/', "_")
        );
        let existing = input.target_kind == AccessInvitationTargetKind::ExistingAccount;
        let permissions =
            (!existing).then(|| unique(input.target_permissions.iter().flatten().copied()));
        let summary = AccessInvitationSummary {
            id: new_id("inv")?,
            target_kind: input.target_kind,
            target_account_id: input.target_account_id.clone().filter(|_| existing).into(),
            target_label: input.target_label.clone().into(),
            target_permissions: permissions.into(),
            expires_at: iso8601_utc_from_unix_ms(now + expires_in_ms),
            created_by_account_id: created_by.to_owned(),
            created_at: iso8601_utc_from_unix_ms(now),
        };
        self.0.write(|sql| {
            sql.execute(
                "INSERT INTO pairing_invitations (id, token_hash, target_kind, \
                 target_account_id, target_label, target_permissions_json, expires_at, \
                 created_by_account_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    summary.id,
                    sha256_hex(token.as_bytes()),
                    if existing {
                        "existing_account"
                    } else {
                        "new_account"
                    },
                    summary.target_account_id.0,
                    summary.target_label.0,
                    summary
                        .target_permissions
                        .0
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?,
                    summary.expires_at,
                    summary.created_by_account_id,
                    summary.created_at,
                ],
            )?;
            Ok(())
        })?;
        Ok((summary, token))
    }

    /// The unused invitation with this id, expired or not.
    pub(super) fn open_invitation(&self, id: &str) -> DatabaseResult<Option<Pending>> {
        self.0.write(|sql| {
            let row = sql
                .query_row(
                    &format!("{INVITATIONS} WHERE id = ? AND consumed_at IS NULL"),
                    [id],
                    read_invitation,
                )
                .optional()?;
            Ok(row.map(|(invitation, _)| Pending {
                kind: invitation.target_kind,
                account_id: invitation.target_account_id.0,
            }))
        })
    }

    pub(super) fn revoke_invitation(&self, id: &str) -> DatabaseResult<bool> {
        self.0.write(|sql| {
            Ok(sql.execute(
                "UPDATE pairing_invitations SET consumed_at = ? \
                 WHERE id = ? AND consumed_at IS NULL",
                [iso8601_utc_now().as_str(), id],
            )? > 0)
        })
    }

    /// The invitation a token redeems, if it still does.
    pub(super) fn invited(&self, token: &str) -> DatabaseResult<Option<Pending>> {
        self.0.write(|sql| {
            Ok(invitation(sql, token)?.ok().map(|invitation| Pending {
                kind: invitation.target_kind,
                account_id: invitation.target_account_id.0,
            }))
        })
    }

    /// Signs the device in to the account of the invitation, once.
    pub(super) fn redeem(&self, token: &str, device: &Device) -> Outcome<Redeemed> {
        let invalid = |message: &str| Ok(Err(AccessError::new("invalid_invite", message)));
        self.0.write(|sql| {
            let invitation = match invitation(sql, token)? {
                Ok(invitation) => invitation,
                Err(error) => return Ok(Err(error)),
            };
            let target = match &invitation.target_account_id.0 {
                Some(id) => match account(sql, id)? {
                    None => return invalid("Target account no longer exists"),
                    Some(account) if account.revoked => {
                        return Ok(Err(AccessError::new(
                            "account_revoked",
                            "Target account has been revoked",
                        )));
                    }
                    Some(account) => Some(account),
                },
                None if invitation.target_kind == AccessInvitationTargetKind::ExistingAccount => {
                    return invalid("Invitation target account is missing");
                }
                None => None,
            };
            let granted = match &target {
                Some(account) => account.permissions.clone(),
                None => invitation.target_permissions.0.clone().unwrap_or_default(),
            };
            if granted.is_empty() && target.is_none() {
                return invalid("Invitation has no valid permissions");
            }
            // An invitation carries the authority of its issuer, and dies with it.
            let held = account(sql, &invitation.created_by_account_id)?
                .filter(|issuer| !issuer.revoked)
                .map(|issuer| issuer.permissions)
                .unwrap_or_default();
            if !held.contains(&DaemonPermission::AccessManage)
                || !granted.iter().all(|permission| held.contains(permission))
            {
                return invalid("Invitation issuer is no longer authorized to grant this access");
            }
            let existing = credential_of(sql, &device.public_key_b64)?;
            let target_id = target.as_ref().map_or("", |account| &account.id);
            if let Some(error) = taken(existing.as_ref(), target_id) {
                return Ok(Err(AccessError::new("invalid_credential", error.message)));
            }

            sql.execute(
                "UPDATE pairing_invitations SET consumed_at = ? WHERE id = ?",
                [iso8601_utc_now(), invitation.id.clone()],
            )?;
            let created_account = target.is_none();
            let account = match target {
                Some(account) => account,
                None => {
                    let label = invitation.target_label.0.unwrap_or_default();
                    let account = Account {
                        id: new_id("acc")?,
                        service: false,
                        label: Some(label.trim())
                            .filter(|label| !label.is_empty())
                            .unwrap_or("Collaborator")
                            .to_owned(),
                        avatar_revision: None,
                        permissions: granted,
                        metadata: EntityMetadata::new(),
                        created_at: iso8601_utc_now(),
                        revoked: false,
                    };
                    insert_account(sql, account, None)?
                }
            };
            enroll(sql, &account.id, device)?;
            Ok(Ok(Redeemed {
                invitation_id: invitation.id,
                created_account,
                account,
            }))
        })
    }
}
