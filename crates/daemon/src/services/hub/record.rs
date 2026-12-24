//! What the daemon keeps about its Hub, in the file upstream keeps it in.
use std::path::{Path, PathBuf};

use paseo_core::private_files::{ensure_private_file, write_private_file_atomic};
use paseo_protocol::DaemonPermission;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::router::{iso8601_utc_now, unix_time_ms};

const FILE_NAME: &str = "hub-relationship.json";
const VERSION: u64 = 2;
const LEGACY_EXECUTION_SCOPE: &str = "hub.execution.*";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Relationship {
    pub(crate) daemon_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) idempotency_key: Option<String>,
    pub(crate) hub_origin: String,
    pub(super) created_at: String,
    pub(crate) permissions: Vec<DaemonPermission>,
}

impl Relationship {
    pub(super) fn new(hub_origin: String, permissions: Vec<DaemonPermission>) -> Self {
        Self {
            daemon_id: uuid::Uuid::new_v4().to_string(),
            idempotency_key: Some(uuid::Uuid::new_v4().to_string()),
            hub_origin,
            created_at: iso8601_utc_now(),
            permissions,
        }
    }

    pub(super) fn without_key(&self) -> Self {
        Self {
            idempotency_key: None,
            ..self.clone()
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Credential {
    pub(crate) secret: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Enrollment {
    pub(super) token: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Identity {
    pub(super) server_id: String,
    pub(super) daemon_key_fingerprint: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Transport {
    #[serde(rename_all = "camelCase")]
    DirectWebsocket { web_socket_url: String },
}

impl Transport {
    pub(super) fn url(&self) -> &str {
        let Self::DirectWebsocket { web_socket_url } = self;
        web_socket_url
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Pending {
    pub(crate) relationship: Relationship,
    pub(super) credential: Credential,
    pub(super) enrollment: Enrollment,
    pub(super) identity: Identity,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub(crate) struct Active {
    pub(crate) relationship: Relationship,
    pub(crate) credential: Credential,
    pub(super) transport: Transport,
}

impl Active {
    pub(crate) fn web_socket_url(&self) -> &str {
        self.transport.url()
    }

    /// Whom its sessions act for.
    pub(crate) fn principal_id(&self) -> String {
        let id = &self.relationship.daemon_id;
        format!("hub:{id}:{}", super::verifier(&self.credential.secret))
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub(super) enum Record {
    Pending(Pending),
    Active(Active),
    Disconnecting {
        relationship: Relationship,
        credential: Credential,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<Transport>,
    },
    Revoked {
        relationship: Relationship,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<Transport>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl Record {
    pub(super) fn relationship(&self) -> &Relationship {
        match self {
            Self::Pending(Pending { relationship, .. })
            | Self::Active(Active { relationship, .. })
            | Self::Disconnecting { relationship, .. }
            | Self::Revoked { relationship, .. } => relationship,
        }
    }

    pub(super) fn transport(&self) -> Option<&Transport> {
        match self {
            Self::Pending(_) => None,
            Self::Active(active) => Some(&active.transport),
            Self::Disconnecting { transport, .. } | Self::Revoked { transport, .. } => {
                transport.as_ref()
            }
        }
    }

    pub(super) fn path(home: &Path) -> PathBuf {
        home.join(FILE_NAME)
    }

    pub(super) fn save(&self, home: &Path) -> Result<(), String> {
        let mut value = serde_json::to_value(self).map_err(|error| error.to_string())?;
        value["version"] = json!(VERSION);
        let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
        write_private_file_atomic(&Self::path(home), text + "\n")
            .map_err(|error| format!("Failed to save the Hub relationship: {error}"))
    }

    /// A file that makes no sense is moved out of the way.
    pub(super) fn load(home: &Path) -> Option<Self> {
        let path = Self::path(home);
        if !path.exists() {
            return None;
        }
        let read = std::fs::read_to_string(&path)
            .map_err(|error| error.to_string())
            .and_then(|text| Self::parse(&text));
        match read {
            Ok((record, migrated)) => {
                if migrated && let Err(error) = record.save(home) {
                    tracing::warn!(%error, "Failed to persist the migrated Hub relationship");
                }
                ensure_private_file(&path);
                Some(record)
            }
            Err(error) => {
                let name = format!(
                    "hub-relationship.invalid-{}-{}.json",
                    unix_time_ms(),
                    uuid::Uuid::new_v4()
                );
                let quarantine = home.join(name);
                if let Err(error) = std::fs::rename(&path, &quarantine) {
                    tracing::error!(%error, "Failed to move the invalid Hub relationship away");
                }
                ensure_private_file(&quarantine);
                tracing::error!(%error, ?quarantine, "Quarantined an invalid Hub relationship");
                None
            }
        }
    }

    /// Also tells whether an older version wrote it.
    fn parse(text: &str) -> Result<(Self, bool), String> {
        let mut value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
        let migrated = migrate(&mut value);
        if value["version"] != json!(VERSION) {
            return Err("unknown version".to_owned());
        }
        let record: Self = serde_json::from_value(value).map_err(|error| error.to_string())?;
        let relationship = record.relationship();
        let origin = &relationship.hub_origin;
        normalize_url(origin)?;
        if relationship.idempotency_key.is_none() && !matches!(record, Self::Revoked { .. }) {
            return Err("missing idempotencyKey".to_owned());
        }
        if let Some(transport) = record.transport() {
            check_web_socket_url(origin, transport.url())?;
        }
        Ok((record, migrated))
    }
}

/// Upstream `migrateLegacyRecord`.
fn migrate(value: &mut Value) -> bool {
    let mut migrated = false;
    let scopes = value["relationship"]["scopes"].as_array().cloned();
    if value["version"] == 1
        && let Some(scopes) = scopes
        && let Some(relationship) = value["relationship"].as_object_mut()
    {
        let executes = scopes.iter().any(|scope| scope == LEGACY_EXECUTION_SCOPE);
        let permissions = if executes {
            json!([DaemonPermission::HubExecute])
        } else {
            json!([])
        };
        relationship.remove("scopes");
        relationship.insert("permissions".to_owned(), permissions);
        value["version"] = json!(VERSION);
        migrated = true;
    }
    if value["state"] == "pending"
        && let Some(identity) = value["identity"].as_object_mut()
        && !identity.contains_key("daemonKeyFingerprint")
        && let Some(Value::String(key)) = identity.remove("daemonPublicKey")
    {
        let is_fingerprint = key.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        });
        let fingerprint = if is_fingerprint {
            key
        } else {
            key_fingerprint(&key)
        };
        identity.insert("daemonKeyFingerprint".to_owned(), json!(fingerprint));
        migrated = true;
    }
    migrated
}

/// Upstream `daemonKeyFingerprint`.
pub(super) fn key_fingerprint(public_key_b64: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(public_key_b64))
}

/// Upstream `normalizeHubUrl`.
pub(super) fn normalize_url(value: &str) -> Result<String, String> {
    let url = Url::parse(value).map_err(|_| "Invalid Hub URL".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Hub URL must use HTTP or HTTPS".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Hub URL cannot include credentials".to_owned());
    }
    if url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        return Err("Hub URL cannot include a query or fragment".to_owned());
    }
    Ok(url.as_str().trim_end_matches(['?', '#', '/']).to_owned())
}

/// The Hub may only send the daemon to itself.
pub(super) fn check_web_socket_url(origin: &str, web_socket_url: &str) -> Result<(), String> {
    let hub = Url::parse(origin).map_err(|error| error.to_string())?;
    let socket = Url::parse(web_socket_url).map_err(|error| error.to_string())?;
    let scheme = match hub.scheme() {
        "https" => "wss",
        _ => "ws",
    };
    let place = |url: &Url| {
        let host = url.host_str().map(str::to_owned);
        (host, url.port_or_known_default())
    };
    if socket.scheme() != scheme || place(&socket) != place(&hub) {
        return Err("Hub WebSocket URL must match the Hub origin".to_owned());
    }
    if socket
        .fragment()
        .is_some_and(|fragment| !fragment.is_empty())
    {
        return Err("Hub WebSocket URL cannot include a fragment".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_of_older_versions_are_migrated() {
        let home = tempfile::tempdir().unwrap();
        let path = Record::path(home.path());
        let old = json!({
            "version": 1,
            "state": "pending",
            "relationship": {"daemonId": "d", "idempotencyKey": "k", "createdAt": "now",
                "hubOrigin": "https://hub.example", "scopes": ["hub.execution.*", "other"]},
            "credential": {"secret": "s"},
            "enrollment": {"token": "t"},
            "identity": {"serverId": "srv", "daemonPublicKey": "raw key"},
        });
        std::fs::write(&path, old.to_string()).unwrap();
        let loaded = Record::load(home.path()).unwrap();
        assert_eq!(
            loaded.relationship().permissions,
            [DaemonPermission::HubExecute]
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 2);
        assert_eq!(saved["state"], "pending");
        assert_eq!(saved["relationship"].get("scopes"), None);
        assert_eq!(
            saved["identity"],
            json!({"serverId": "srv", "daemonKeyFingerprint": key_fingerprint("raw key")})
        );
        assert!(Record::load(home.path()).unwrap() == loaded);
    }

    #[test]
    fn an_invalid_record_is_moved_away() {
        let home = tempfile::tempdir().unwrap();
        let path = Record::path(home.path());
        let elsewhere = json!({
            "version": 2,
            "state": "active",
            "relationship": {"daemonId": "d", "idempotencyKey": "k", "createdAt": "now",
                "hubOrigin": "https://hub.example", "permissions": []},
            "credential": {"secret": "s"},
            "transport": {"kind": "direct_websocket", "webSocketUrl": "wss://other.example/ws"},
        });
        std::fs::write(&path, elsewhere.to_string()).unwrap();
        assert!(Record::load(home.path()).is_none());
        assert!(!path.exists());
        let moved = std::fs::read_dir(home.path()).unwrap().next().unwrap();
        let name = moved.unwrap().file_name().into_string().unwrap();
        assert!(name.starts_with("hub-relationship.invalid-"), "{name}");
    }

    #[test]
    fn hub_urls_are_normalized() {
        assert_eq!(
            normalize_url("HTTPS://Hub.example:443/").unwrap(),
            "https://hub.example"
        );
        assert_eq!(
            normalize_url("http://hub.example:81/a/").unwrap(),
            "http://hub.example:81/a"
        );
        for refused in [
            "hub.example",
            "ws://hub.example",
            "https://me@hub.example",
            "https://hub.example/?a",
            "https://hub.example/#a",
        ] {
            assert!(normalize_url(refused).is_err(), "{refused}");
        }
    }
}
