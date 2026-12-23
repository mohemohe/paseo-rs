//! Leased push subscriptions shared by all connections to one daemon.
pub(crate) mod redact;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use paseo_core::{ensure_private_file, write_private_file_atomic};
use paseo_protocol::TerminalAttentionReason;
use paseo_protocol::agent::{AttentionNotification, AttentionReason};
use paseo_protocol::session::NotificationPreferences;
use serde_json::{Value, json};

use super::workspace::iso8601_to_unix_ms;
use crate::integrations::{PushNotification, PushSender};
use crate::router::{iso8601_utc_from_unix_ms, unix_time_ms};

const LEASE_MS: i64 = 48 * 60 * 60 * 1_000;

/// What a push is about, which each device's preferences select by.
#[derive(Clone, Copy)]
pub(crate) enum PushKind<'a> {
    Agent(AttentionReason),
    Terminal(TerminalAttentionReason),
    /// A notification from the plugin with this id.
    Plugin(&'a str),
}

/// The tokens a push goes to.
#[derive(Debug, Default, PartialEq)]
struct Recipients {
    full: Vec<String>,
    /// Devices that hide previews.
    redacted: Vec<String>,
}

pub(crate) struct PushService {
    store: Mutex<TokenStore>,
    sender: Arc<dyn PushSender>,
}

impl PushService {
    pub(crate) fn new(home: &Path, sender: Arc<dyn PushSender>) -> Self {
        Self {
            store: Mutex::new(TokenStore::load(
                home.join("push-tokens.json"),
                unix_time_ms(),
            )),
            sender,
        }
    }

    fn store(&self) -> std::sync::MutexGuard<'_, TokenStore> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn renew(&self, token: &str, preferences: Option<NotificationPreferences>) {
        self.store().renew(token, preferences, unix_time_ms());
    }

    pub(crate) fn revoke(&self, token: &str) {
        let mut store = self.store();
        if let Some(index) = store
            .entries
            .iter()
            .position(|entry| entry.token == token.trim())
        {
            let mut next = store.entries.clone();
            next.remove(index);
            store.persist(next);
        }
    }

    pub(crate) fn send_agent(self: &Arc<Self>, notification: &AttentionNotification) {
        self.send(
            PushKind::Agent(notification.data.reason),
            &PushNotification {
                title: notification.title.clone(),
                body: notification.body.clone(),
                data: json!(notification.data),
            },
        );
    }

    pub(crate) fn send(self: &Arc<Self>, kind: PushKind<'_>, notification: &PushNotification) {
        let Recipients { full, redacted } = self.store().recipients(kind, unix_time_ms());
        self.deliver(&full, notification);
        if !redacted.is_empty() {
            self.deliver(&redacted, &redact::redact(kind, &notification.data));
        }
    }

    fn deliver(self: &Arc<Self>, tokens: &[String], notification: &PushNotification) {
        if !tokens.is_empty() {
            let service = Arc::downgrade(self);
            self.sender.send_with_revocation(
                tokens,
                notification,
                Arc::new(move |token| {
                    if let Some(service) = service.upgrade() {
                        service.revoke(token);
                    }
                }),
            );
        }
    }
}

fn normalize(mut prefs: NotificationPreferences) -> NotificationPreferences {
    prefs.enabled.get_or_insert(true);
    prefs.hide_previews.get_or_insert(false);
    let events = prefs.events.get_or_insert_default();
    events.agent_permission.get_or_insert(true);
    events.agent_error.get_or_insert(true);
    events.agent_finished.get_or_insert(false);
    events.terminal_needs_input.get_or_insert(true);
    events.terminal_finished.get_or_insert(false);
    let plugins = prefs.plugins.get_or_insert_default();
    plugins.enabled.get_or_insert(true);
    let muted = plugins.muted.get_or_insert_default();
    *muted = muted
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    muted.sort();
    muted.dedup();
    prefs
}

#[derive(Clone)]
struct Subscription {
    token: String,
    expires_at: i64,
    preferences: Option<NotificationPreferences>,
}

impl Subscription {
    fn parse(value: &Value) -> Option<Self> {
        let token = value.get("token")?.as_str()?.trim();
        if token.is_empty() {
            return None;
        }
        let expires_at = iso8601_to_unix_ms(value.get("expiresAt")?.as_str()?)?;
        let preferences = match value.get("preferences").filter(|prefs| prefs.is_object()) {
            Some(prefs) => Some(normalize(serde_json::from_value(prefs.clone()).ok()?)),
            None => None,
        };
        Some(Self {
            token: token.to_owned(),
            expires_at,
            preferences,
        })
    }

    fn accepts(&self, kind: PushKind<'_>) -> bool {
        let Some(prefs) = &self.preferences else {
            // Clients predating pushNotificationPreferences opt into finishes.
            return !matches!(kind, PushKind::Agent(AttentionReason::Error));
        };
        if prefs.enabled != Some(true) {
            return false;
        }
        if let PushKind::Plugin(id) = kind {
            return prefs.plugins.as_ref().is_some_and(|plugins| {
                let muted = plugins.muted.iter().flatten().any(|muted| muted == id);
                plugins.enabled == Some(true) && !muted
            });
        }
        prefs.events.as_ref().is_some_and(|events| match kind {
            PushKind::Agent(AttentionReason::Permission) => events.agent_permission == Some(true),
            PushKind::Agent(AttentionReason::Error) => events.agent_error == Some(true),
            PushKind::Agent(AttentionReason::Finished) => events.agent_finished == Some(true),
            PushKind::Terminal(TerminalAttentionReason::NeedsInput) => {
                events.terminal_needs_input == Some(true)
            }
            PushKind::Terminal(TerminalAttentionReason::Finished) => {
                events.terminal_finished == Some(true)
            }
            PushKind::Plugin(_) => false,
        })
    }
}

struct TokenStore {
    path: PathBuf,
    entries: Vec<Subscription>,
}

fn upsert(entries: &mut Vec<Subscription>, entry: Subscription) {
    if let Some(current) = entries.iter_mut().find(|item| item.token == entry.token) {
        *current = entry;
    } else {
        entries.push(entry);
    }
}

impl TokenStore {
    fn load(path: PathBuf, now: i64) -> Self {
        let mut store = Self {
            path,
            entries: Vec::new(),
        };
        ensure_private_file(&store.path);
        let value: Value = match std::fs::read(&store.path)
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(std::io::Error::from))
        {
            Ok(value) => value,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, "Failed to load push tokens");
                }
                return store;
            }
        };
        if let Some(entries) = value["subscriptions"].as_array() {
            for entry in entries.iter().filter_map(Subscription::parse) {
                upsert(&mut store.entries, entry);
            }
        }
        if let Some(tokens) = value["tokens"]
            .as_array()
            .filter(|tokens| !tokens.is_empty())
        {
            let mut next = store.entries.clone();
            for token in tokens
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let expires_at = now + LEASE_MS;
                if let Some(entry) = next.iter_mut().find(|entry| entry.token == token) {
                    entry.expires_at = expires_at;
                } else {
                    next.push(Subscription {
                        token: token.to_owned(),
                        expires_at,
                        preferences: None,
                    });
                }
            }
            store.persist(next);
        }
        store
    }

    fn renew(&mut self, token: &str, preferences: Option<NotificationPreferences>, now: i64) {
        let token = token.trim();
        if token.is_empty() {
            return;
        }
        let current = self.entries.iter().find(|entry| entry.token == token);
        let hidden = current
            .and_then(|entry| entry.preferences.as_ref())
            .and_then(|prefs| prefs.hide_previews);
        let preferences = preferences.map(|mut prefs| {
            // An app predating `hidePreviews` leaves the choice as it was.
            prefs.hide_previews = prefs.hide_previews.or(hidden);
            normalize(prefs)
        });
        if let Some(entry) = current
            && entry.expires_at - now > LEASE_MS / 2
            && (preferences.is_none() || preferences == entry.preferences)
        {
            return;
        }
        let mut next = self.entries.clone();
        upsert(
            &mut next,
            Subscription {
                token: token.to_owned(),
                expires_at: now + LEASE_MS,
                preferences: preferences
                    .or_else(|| current.and_then(|entry| entry.preferences.clone())),
            },
        );
        self.persist(next);
    }

    fn recipients(&mut self, kind: PushKind<'_>, now: i64) -> Recipients {
        if self.entries.iter().any(|entry| entry.expires_at <= now) {
            let mut active = self.entries.clone();
            active.retain(|entry| entry.expires_at > now);
            self.persist(active);
        }
        let mut recipients = Recipients::default();
        for entry in &self.entries {
            if entry.expires_at <= now || !entry.accepts(kind) {
                continue;
            }
            let prefs = entry.preferences.as_ref();
            let hides = prefs.is_some_and(|prefs| prefs.hide_previews == Some(true));
            let tokens = if hides {
                &mut recipients.redacted
            } else {
                &mut recipients.full
            };
            tokens.push(entry.token.clone());
        }
        recipients
    }

    fn persist(&mut self, next: Vec<Subscription>) {
        let subscriptions: Vec<_> = next
            .iter()
            .map(|entry| {
                let mut value = json!({
                    "token": entry.token,
                    "expiresAt": iso8601_utc_from_unix_ms(entry.expires_at)
                });
                if let Some(prefs) = &entry.preferences {
                    value["preferences"] = json!(prefs);
                }
                value
            })
            .collect();
        let payload = json!({ "subscriptions": subscriptions });
        match write_private_file_atomic(&self.path, format!("{payload:#}\n")) {
            Ok(()) => self.entries = next,
            Err(error) => tracing::warn!(%error, "Failed to persist push tokens"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_push_renews_at_half_lease_and_preserves_preferences() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("push-tokens.json");
        let mut store = TokenStore::load(path.clone(), 0);
        store.renew("  phone ", Some(NotificationPreferences::default()), 0);
        store.renew("phone", None, LEASE_MS / 2 - 1);
        assert_eq!(store.entries[0].expires_at, LEASE_MS);
        store.renew("phone", None, LEASE_MS / 2);
        let mut restored = TokenStore::load(path.clone(), LEASE_MS);
        let expires = LEASE_MS + LEASE_MS / 2;
        assert_eq!(restored.entries.len(), 1);
        assert_eq!(restored.entries[0].expires_at, expires);
        assert_eq!(
            restored
                .recipients(PushKind::Agent(AttentionReason::Error), expires - 1)
                .full,
            ["phone"]
        );
        assert!(
            restored
                .recipients(PushKind::Agent(AttentionReason::Finished), expires - 1)
                .full
                .is_empty()
        );
        assert!(
            restored
                .recipients(PushKind::Agent(AttentionReason::Permission), expires)
                .full
                .is_empty()
        );
        assert!(TokenStore::load(path, expires).entries.is_empty());
    }

    #[test]
    fn attention_push_migrates_legacy_tokens_and_filters_preferences() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("push-tokens.json");
        std::fs::write(&path, r#"{"tokens":[" old ", "old", ""]}"#).unwrap();
        let mut store = TokenStore::load(path.clone(), 0);
        store.renew("modern", Some(NotificationPreferences::default()), 1);
        assert_eq!(
            store
                .recipients(PushKind::Agent(AttentionReason::Permission), 1)
                .full,
            ["old", "modern"]
        );
        assert_eq!(
            store
                .recipients(PushKind::Agent(AttentionReason::Error), 1)
                .full,
            ["modern"]
        );
        assert_eq!(
            store
                .recipients(PushKind::Agent(AttentionReason::Finished), 1)
                .full,
            ["old"]
        );
        store.renew(
            "old",
            Some(NotificationPreferences {
                enabled: Some(false),
                ..Default::default()
            }),
            2,
        );
        let mut restored = TokenStore::load(path, 3);
        assert_eq!(
            restored
                .recipients(PushKind::Agent(AttentionReason::Permission), 3)
                .full,
            ["modern"]
        );
        assert!(
            restored
                .recipients(PushKind::Agent(AttentionReason::Finished), 3)
                .full
                .is_empty()
        );
        restored.renew("older", None, 3);
        let needs_input = PushKind::Terminal(TerminalAttentionReason::NeedsInput);
        let finished = PushKind::Terminal(TerminalAttentionReason::Finished);
        assert_eq!(
            restored.recipients(needs_input, 3).full,
            ["modern", "older"]
        );
        assert_eq!(restored.recipients(finished, 3).full, ["older"]);
    }

    #[test]
    fn plugin_pushes_honor_muting_and_hidden_previews() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("push-tokens.json");
        let mut store = TokenStore::load(path.clone(), 0);
        let prefs = |value| Some(serde_json::from_value(value).unwrap());
        store.renew("legacy", None, 0);
        store.renew("muted", prefs(json!({"plugins":{"muted":[" p "]}})), 0);
        store.renew("off", prefs(json!({"plugins":{"enabled":false}})), 0);
        store.renew("hidden", prefs(json!({"hidePreviews":true})), 0);
        // An older app renewing the same token does not turn previews back on.
        store.renew("hidden", prefs(json!({})), 1);
        let mut store = TokenStore::load(path, 2);
        assert_eq!(
            store.recipients(PushKind::Plugin("p"), 2),
            Recipients {
                full: vec!["legacy".into()],
                redacted: vec!["hidden".into()],
            }
        );
        assert_eq!(
            store.recipients(PushKind::Plugin("q"), 2).full,
            ["legacy", "muted"]
        );
        store.renew("hidden", prefs(json!({"hidePreviews":false})), 3);
        assert!(
            store
                .recipients(PushKind::Plugin("p"), 3)
                .redacted
                .is_empty()
        );
    }
}
