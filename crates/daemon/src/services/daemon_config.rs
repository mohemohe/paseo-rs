//! Mutable daemon configuration shared by all sessions.
mod patch;
mod profiles;
mod speech;
mod view;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paseo_core::config::{
    PersistedConfig, default_persisted_config, parse_persisted_config_str,
    read_persisted_config_document, resolve_managed_listen_address,
};
use paseo_core::write_private_file_atomic;
use paseo_protocol::{
    DaemonConfigChangedStatusPayload, DaemonConfigReloadResponsePayload,
    GetDaemonConfigResponsePayload, OtherStatusPayload, SessionEventSubscription,
    SessionOutboundMessage as Response, SetDaemonConfigResponsePayload,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};

use super::events::EventSources;
use super::plugin::PluginService;
use crate::router::SessionContext;
use view::wire_config;

pub(crate) struct DaemonConfigStore {
    home: PathBuf,
    state: Arc<Mutex<Snapshots>>,
    config_gate: Arc<RwLock<()>>,
    events: Arc<EventSources>,
}

struct Snapshots {
    startup: PersistedConfig,
    last: Value,
    view: Value,
}

struct Document {
    raw: Value,
    persisted: PersistedConfig,
    view: Value,
}

impl Document {
    fn read(home: &Path) -> Result<Self, String> {
        match read_persisted_config_document(home).map_err(|e| e.to_string())? {
            Some((raw, parsed)) => Ok(Self {
                raw,
                view: wire_config(&parsed),
                persisted: parsed,
            }),
            None => Ok(Self::missing()),
        }
    }

    fn missing() -> Self {
        // First write seeds the normal defaults. Until then there are no
        // persisted leaves for reload to report as removed.
        let defaults = default_persisted_config();
        Self {
            raw: json!(defaults),
            persisted: PersistedConfig::default(),
            view: wire_config(&defaults),
        }
    }
}

enum Operation {
    Get,
    Set(Value),
    Reload { listen_override: bool },
}

impl DaemonConfigStore {
    pub(super) fn new(
        home: PathBuf,
        config_gate: Arc<RwLock<()>>,
        events: Arc<EventSources>,
    ) -> Self {
        // Startup already runs on the blocking pool. As with the plugin service,
        // an unreadable config must not prevent fixing it and retrying via RPC.
        let initial = Document::read(&home).unwrap_or_else(|_| Document::missing());
        Self {
            home,
            state: Arc::new(Mutex::new(Snapshots {
                last: json!(initial.persisted),
                startup: initial.persisted,
                view: initial.view,
            })),
            config_gate,
            events,
        }
    }

    pub(crate) async fn get(&self, ctx: &SessionContext, id: String) {
        self.handle(ctx, id, Operation::Get, None).await;
    }

    pub(crate) async fn set(
        &self,
        ctx: &SessionContext,
        id: String,
        config: Value,
        plugin: &PluginService,
    ) {
        self.handle(ctx, id, Operation::Set(config), Some(plugin))
            .await;
    }

    pub(crate) async fn reload(&self, ctx: &SessionContext, id: String, listen_override: bool) {
        self.handle(ctx, id, Operation::Reload { listen_override }, None)
            .await;
    }

    async fn handle(
        &self,
        ctx: &SessionContext,
        id: String,
        op: Operation,
        plugin: Option<&PluginService>,
    ) {
        let kind = match op {
            Operation::Get => "get_daemon_config_request",
            Operation::Set(_) => "set_daemon_config_request",
            Operation::Reload { .. } => "daemon.config.reload.request",
        };
        let mut state = self.state.clone().lock_owned().await;
        // Coordinate read-modify-write with the plugin and skill writers too.
        // Move both guards to the blocking task so disconnect cannot unlock a save.
        let gate = if matches!(op, Operation::Set(_)) {
            Some(self.config_gate.clone().write_owned().await)
        } else {
            None
        };
        let home = self.home.clone();
        let request_id = id.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _gate = gate;
            let doc = Document::read(&home)?;
            let mut toggle = false;
            let (response, changed) = match op {
                Operation::Get => (
                    Response::GetDaemonConfigResponse {
                        payload: Box::new(GetDaemonConfigResponsePayload {
                            request_id,
                            config: doc.view,
                        }),
                    },
                    false,
                ),
                Operation::Set(patch) => {
                    let enabled = doc.view["pluginsEnabled"].clone();
                    let (config, changed) = state.set(&home, doc, patch)?;
                    toggle = enabled != config["pluginsEnabled"];
                    (
                        Response::SetDaemonConfigResponse {
                            payload: Box::new(SetDaemonConfigResponsePayload {
                                request_id,
                                config,
                            }),
                        },
                        changed,
                    )
                }
                Operation::Reload { listen_override } => {
                    let changed = state.view != doc.view;
                    let payload = state.reload(request_id, doc, listen_override);
                    (
                        Response::DaemonConfigReloadResponse {
                            payload: Box::new(payload),
                        },
                        changed,
                    )
                }
            };
            Ok((state, response, changed, toggle))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result);
        match result {
            Ok((state, response, changed, toggle)) => {
                // Retain mutation order through response and notification delivery.
                if let Some(plugin) = plugin.filter(|_| toggle)
                    && let Err(error) = plugin.reconcile_plugins(&state.view).await
                {
                    self.broadcast(&state.view).await;
                    ctx.send_handler_error(id, kind, &error).await;
                    return;
                }
                ctx.send_session(response).await;
                if changed {
                    self.broadcast(&state.view).await;
                }
            }
            Err(error) if kind == "daemon.config.reload.request" => {
                ctx.send_rpc_error(id, Some(kind.into()), error, Some("handler_error".into()))
                    .await;
            }
            Err(error) => ctx.send_handler_error(id, kind, &error).await,
        }
    }

    async fn broadcast(&self, config: &Value) {
        let payload = OtherStatusPayload::from(DaemonConfigChangedStatusPayload {
            status: Default::default(),
            config: config.clone(),
        });
        for (ctx, tags) in self
            .events
            .recipients(SessionEventSubscription::StatusDaemonConfigChanged)
        {
            for tag in tags {
                let mut payload = payload.clone();
                if let Some(tag) = tag {
                    payload
                        .fields
                        .insert("subscriptionId".to_owned(), Value::String(tag));
                }
                ctx.send_session(Response::OtherStatus {
                    payload: Box::new(payload),
                })
                .await;
            }
        }
    }
}

impl Snapshots {
    fn set(
        &mut self,
        home: &Path,
        mut doc: Document,
        patch: Value,
    ) -> Result<(Value, bool), String> {
        patch::apply(&mut doc.raw, &patch, &doc.view, &self.view)?;
        let data = serde_json::to_string_pretty(&doc.raw).map_err(|e| e.to_string())? + "\n";
        let parsed = parse_persisted_config_str(&data).map_err(|e| e.to_string())?;
        let next = wire_config(&parsed);
        let before = json!(doc.persisted);
        let persisted = json!(parsed);
        let changed = next != doc.view;
        // Replacing a speech key only changes the redacted view on first use.
        // A legacy profile can also be rewritten with identical visible options.
        let hidden_change =
            speech::credentials_changed(&before["features"], &persisted["features"])
                || (patch.get("agentProfiles").is_some()
                    && persisted["daemon"]["agentProfiles"] != before["daemon"]["agentProfiles"]);
        if changed || hidden_change {
            let file = home.join("config.json");
            write_private_file_atomic(&file, data)
                .map_err(|e| format!("[Config] Failed to write {}: {e}", file.display()))?;
            // Only acknowledge this patch. Concurrent edits already on disk
            // still belong in the next reload's path report.
            record_changes(&mut self.last, &before, &persisted);
            self.view = next.clone();
        }
        Ok((next, changed))
    }

    fn reload(
        &mut self,
        request_id: String,
        doc: Document,
        listen_override: bool,
    ) -> DaemonConfigReloadResponsePayload {
        let mut applied = BTreeSet::new();
        let mut restart = BTreeSet::new();
        let mut controlled = Vec::new();
        let mut paths = Vec::new();
        let persisted = json!(doc.persisted);
        diff(&self.last, &persisted, "", &mut paths);
        for path in paths {
            // Persisted path                 Consumer                         Policy
            // daemon.listen                  TCP listener                    startup/override
            // daemon.usage.enabled           UsageService::list_reports      live
            // agents.skills.selection        AgentSkills::run                live
            // agents.providers.claude        launch, config and catalog      live fields below
            // worktrees.root                 workspace ownership/creation   live
            // plugins*, remaining settings   startup or no runtime reader   restart
            match path.as_str() {
                "$schema" | "version" => {}
                "daemon.listen" => {
                    if listen_override {
                        controlled.push(path);
                    }
                }
                "daemon.usage.enabled"
                    if self.last["daemon"]["usage"]["enabled"]
                        .as_bool()
                        .unwrap_or(true)
                        == doc.view["usage"]["enabled"] => {}
                "daemon.usage.enabled" | "worktrees.root" => {
                    applied.insert(path);
                }
                _ if belongs(&path, "agents.skills.selection") => {
                    applied.insert("agents.skills.selection".to_owned());
                }
                _ if live_provider_field(&path) => {
                    applied.insert("agents.providers".to_owned());
                }
                _ => {
                    let owner = [
                        "agents.providers",
                        "agents.metadataGeneration",
                        "features.dictation",
                        "features.voiceMode",
                    ]
                    .into_iter()
                    .find(|owner| belongs(&path, owner));
                    restart.insert(owner.unwrap_or(&path).to_owned());
                }
            }
        }
        if !listen_override
            && resolve_managed_listen_address(&doc.persisted)
                != resolve_managed_listen_address(&self.startup)
        {
            restart.insert("daemon.listen".to_owned());
        }
        // A compacted owner is fully live only when all its edits are.
        applied.retain(|path| !restart.contains(path));
        self.last = persisted;
        self.view = doc.view;
        DaemonConfigReloadResponsePayload {
            request_id,
            applied_paths: applied.into_iter().collect(),
            restart_required_paths: restart.into_iter().collect(),
            override_controlled_paths: controlled,
        }
    }
}

fn live_provider_field(path: &str) -> bool {
    matches!(
        path.strip_prefix("agents.providers.claude.")
            .and_then(|s| s.split('.').next()),
        Some(
            "command"
                | "enabled"
                | "env"
                | "options"
                | "params"
                | "disallowedTools"
                | "models"
                | "additionalModels"
                | "shownModels"
                | "label"
                | "description"
        )
    )
}

fn belongs(path: &str, owner: &str) -> bool {
    path == owner
        || path
            .strip_prefix(owner)
            .is_some_and(|suffix| suffix.starts_with('.'))
}

// Upstream diffPaths walks the leaves of added/removed records. Arrays are atomic.
fn diff(before: &Value, after: &Value, prefix: &str, paths: &mut Vec<String>) {
    if before == after {
        return;
    }
    if !before.is_object() && !after.is_object() {
        paths.push(prefix.to_owned());
        return;
    }
    let keys: BTreeSet<_> = [before, after]
        .into_iter()
        .filter_map(Value::as_object)
        .flat_map(|o| o.keys())
        .collect();
    for key in keys {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        diff(&before[key], &after[key], &path, paths);
    }
}

fn record_changes(last: &mut Value, before: &Value, after: &Value) {
    if before == after {
        return;
    }
    let (Some(old), Some(new)) = (before.as_object(), after.as_object()) else {
        *last = after.clone();
        return;
    };
    if !last.is_object() {
        *last = json!({});
    }
    let target = last.as_object_mut().unwrap();
    for key in old.keys() {
        if !new.contains_key(key) {
            target.remove(key);
        }
    }
    for (key, value) in new {
        if old.get(key) != Some(value) {
            record_changes(
                target.entry(key).or_insert(Value::Null),
                &before[key],
                value,
            );
        }
    }
}
