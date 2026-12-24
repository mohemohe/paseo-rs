//! Mutable daemon configuration shared by all sessions.
mod patch;
mod profiles;
mod speech;
mod view;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paseo_core::config::{
    DaemonMcpServerConfig, PersistedConfig, RequestPolicy, RequestPolicyEnv,
    default_persisted_config, parse_persisted_config_str, read_persisted_config_document,
    resolve_managed_listen_address,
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

#[derive(Clone)]
pub(crate) struct DaemonConfigStore {
    pub(super) provider_changes: Arc<tokio::sync::Notify>,
    pub(crate) policy: tokio::sync::watch::Receiver<RequestPolicy>,
    pub(super) archive_after_merge: tokio::sync::watch::Receiver<bool>,
    pub(super) idle_runtime_cleanup: tokio::sync::watch::Receiver<bool>,
    home: PathBuf,
    state: Arc<Mutex<Snapshots>>,
    config_gate: Arc<RwLock<()>>,
    events: Arc<EventSources>,
    pub(super) password: Arc<super::password::PasswordStore>,
    server_info: Arc<paseo_protocol::ServerInfoStatusPayload>,
    agent_hooks: Option<paseo_core::agent_hooks::AgentHookFiles>,
    pub(super) opencode_service: bool,
    /// As at the start of the daemon, which only ever follows `relay_enabled`.
    relay: Option<paseo_relay::Settings>,
    pub(crate) relay_enabled: tokio::sync::watch::Receiver<bool>,
}

struct Relay {
    enabled: tokio::sync::watch::Sender<bool>,
    /// What the config asks for, which takes effect with [`Self::apply`].
    wanted: bool,
    overrides: paseo_relay::Overrides,
    /// What a config without the setting means.
    fallback: bool,
}

struct Snapshots {
    relay: Relay,
    policy: tokio::sync::watch::Sender<RequestPolicy>,
    archive_after_merge: tokio::sync::watch::Sender<bool>,
    idle_runtime_cleanup: tokio::sync::watch::Sender<bool>,
    main_tcp: Option<(String, u16)>,
    request_policy_env: RequestPolicyEnv,
    plugins_enabled: bool,
    /// Whether the agent hooks are installed, as far as this daemon knows.
    agent_hooks: bool,
    /// The provider of each agent that was handed the Paseo MCP server, for calls it makes
    /// before its record is saved.
    launched_agents: HashMap<String, String>,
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
        // Match the defaults seeded by the first config save on either side of a reload.
        let mut defaults = default_persisted_config();
        let raw = json!(defaults);
        // Only a save actually persists the seeded listen address.
        defaults.daemon.get_or_insert_default().listen = None;
        Self {
            raw,
            view: wire_config(&defaults),
            persisted: defaults,
        }
    }

    fn validated_data(&self) -> Result<(String, PersistedConfig), String> {
        let data = serde_json::to_string_pretty(&self.raw).map_err(|e| e.to_string())? + "\n";
        let parsed = parse_persisted_config_str(&data).map_err(|e| e.to_string())?;
        Ok((data, parsed))
    }

    fn save(home: &Path, data: String) -> Result<(), String> {
        let file = home.join("config.json");
        write_private_file_atomic(&file, data)
            .map_err(|e| format!("[Config] Failed to write {}: {e}", file.display()))
    }
}

enum Operation {
    Get,
    Set(Value),
    Reload { listen_override: bool },
}

impl DaemonConfigStore {
    pub(super) async fn plugin_read_guard(&self) -> Arc<tokio::sync::OwnedRwLockReadGuard<()>> {
        Arc::new(self.config_gate.clone().read_owned().await)
    }

    /// The caller holds the exclusive config gate on a blocking worker.
    pub(super) fn persist_password(&self, hash: Option<&str>) -> Result<(), String> {
        let mut state = self.state.blocking_lock();
        let mut doc = Document::read(&self.home)?;
        if let Some(hash) = hash {
            doc.raw["daemon"]["auth"]["password"] = json!(hash);
        } else if let Some(daemon) = doc.raw["daemon"].as_object_mut() {
            // The validated daemon.auth schema has only the password field.
            daemon.remove("auth");
            if daemon.is_empty() {
                doc.raw.as_object_mut().unwrap().remove("daemon");
            }
        }
        let (data, parsed) = doc.validated_data()?;
        Document::save(&self.home, data)?;
        // Acknowledge just this live mutation for subsequent reloads.
        let auth = parsed.daemon.and_then(|daemon| daemon.auth);
        state.startup.daemon.get_or_insert_default().auth = auth.clone();
        if let Some(auth) = auth {
            state.last["daemon"]["auth"] = json!(auth);
        } else if let Some(daemon) = state.last["daemon"].as_object_mut() {
            daemon.remove("auth");
        }
        Ok(())
    }

    pub(super) fn new(
        home: PathBuf,
        config_gate: Arc<RwLock<()>>,
        events: Arc<EventSources>,
        launch: &super::LaunchState,
    ) -> Self {
        // Startup already runs on the blocking pool. As with the plugin service,
        // an unreadable config must not prevent fixing it and retrying via RPC.
        let initial = Document::read(&home).unwrap_or_else(|_| Document::missing());
        let (sender, policy) = tokio::sync::watch::channel(RequestPolicy::resolve(
            &initial.persisted,
            launch.main_tcp.as_ref().map(|(h, p)| (h.as_str(), *p)),
            &launch.options.request_policy_env,
        ));
        let (merge, archive_after_merge) =
            tokio::sync::watch::channel(initial.view["autoArchiveAfterMerge"] == true);
        let (cleanup, idle_runtime_cleanup) =
            tokio::sync::watch::channel(initial.view["idleRuntimeCleanup"] == true);
        let overrides = launch.options.relay.clone();
        let relay = overrides
            .as_ref()
            .map(|overrides| paseo_relay::Settings::resolve(&initial.persisted, overrides));
        let (enabled, relay_enabled) =
            tokio::sync::watch::channel(relay.as_ref().is_some_and(|relay| relay.enabled));
        let agent_hooks = launch.options.agent_hooks.clone();
        let hooks_enabled = initial.view["enableTerminalAgentHooks"] == true;
        if hooks_enabled {
            apply_agent_hooks(agent_hooks.as_ref(), true);
        }
        let relay_state = Relay {
            wanted: *relay_enabled.borrow(),
            enabled,
            overrides: overrides.unwrap_or_default(),
            fallback: paseo_relay::saved_enabled(&initial.persisted).is_none(),
        };
        let mut view = initial.view;
        relay_state.show(&mut view, &initial.persisted);
        Self {
            agent_hooks,
            opencode_service: launch.options.opencode_service,
            relay,
            relay_enabled,
            provider_changes: Arc::default(),
            policy,
            archive_after_merge,
            idle_runtime_cleanup,
            home,
            state: Arc::new(Mutex::new(Snapshots {
                relay: relay_state,
                launched_agents: HashMap::new(),
                policy: sender,
                archive_after_merge: merge,
                idle_runtime_cleanup: cleanup,
                main_tcp: launch.main_tcp.clone(),
                request_policy_env: launch.options.request_policy_env.clone(),
                plugins_enabled: initial.persisted.plugins_enabled.unwrap_or(false),
                agent_hooks: hooks_enabled,
                last: json!(initial.persisted),
                startup: initial.persisted,
                view,
            })),
            config_gate,
            events,
            password: launch.password.clone(),
            server_info: launch.server_info.clone(),
        }
    }

    /// How clients reach the daemon over a relay. `None` when it was started without one.
    pub(crate) fn relay(&self) -> Option<paseo_relay::Settings> {
        let mut relay = self.relay.clone()?;
        relay.enabled = *self.relay_enabled.borrow();
        Some(relay)
    }

    pub(super) async fn restart_prompt(&self) -> Option<String> {
        let state = self.state.lock().await;
        if state.view["resumeOnStartup"] != true {
            return None;
        }
        state.view["resumePrompt"].as_str().map(str::to_owned)
    }

    pub(super) async fn append_system_prompt(&self) -> Option<String> {
        self.state.lock().await.last["daemon"]["appendSystemPrompt"]
            .as_str()
            .map(str::to_owned)
    }

    /// The saved MCP Server settings, as last read or written.
    pub(super) async fn mcp_server(&self) -> DaemonMcpServerConfig {
        let saved = self.state.lock().await.last["daemon"]["mcpServer"].clone();
        serde_json::from_value(saved).unwrap_or_default()
    }

    /// Reads, changes and saves the MCP Server settings as one step, so overlapping changes each
    /// apply to the result of the one before. A `change` that fails saves nothing.
    pub(super) async fn update_mcp_server<E: From<String> + Send + 'static>(
        &self,
        change: impl FnOnce(&DaemonMcpServerConfig) -> Result<DaemonMcpServerConfig, E> + Send + 'static,
    ) -> Result<(), E> {
        let gate = self.config_gate.clone().write_owned().await;
        let mut state = self.state.clone().lock_owned().await;
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            let _gate = gate;
            let mut doc = Document::read(&home)?;
            let current = doc.persisted.daemon.take().and_then(|d| d.mcp_server);
            let next = change(&current.unwrap_or_default())?;
            doc.raw["daemon"]["mcpServer"] = json!(next);
            let (data, _) = doc.validated_data()?;
            Document::save(&home, data)?;
            state.last["daemon"]["mcpServer"] = json!(next);
            state.startup.daemon.get_or_insert_default().mcp_server = Some(next);
            Ok(())
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string().into()))
    }

    pub(super) async fn update_listen(
        &self,
        update: impl FnOnce(Option<&str>) -> Result<String, String> + Send + 'static,
    ) -> Result<(), String> {
        let gate = self.config_gate.clone().write_owned().await;
        let mut state = self.state.clone().lock_owned().await;
        let home = self.home.clone();
        tokio::task::spawn_blocking(move || {
            let _gate = gate;
            let document = read_persisted_config_document(&home).map_err(|e| e.to_string())?;
            let next = update(
                document
                    .as_ref()
                    .and_then(|(raw, _)| raw["daemon"]["listen"].as_str()),
            )?;
            let mut raw =
                document.map_or_else(|| json!(default_persisted_config()), |(raw, _)| raw);
            raw["daemon"]["listen"] = json!(next);
            let data = serde_json::to_string_pretty(&raw).map_err(|e| e.to_string())? + "\n";
            parse_persisted_config_str(&data).map_err(|e| e.to_string())?;
            write_private_file_atomic(&home.join("config.json"), data)
                .map_err(|e| e.to_string())?;
            state.last["daemon"]["listen"] = json!(next);
            // Live extras need no restart. Keep pending main-listener edits visible.
            let startup = resolve_managed_listen_address(&state.startup);
            if paseo_core::get_main_listen_address(&startup)
                == paseo_core::get_main_listen_address(&next)
            {
                state.startup.daemon.get_or_insert_default().listen = Some(next);
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    // The caller holds the config gate and the lifecycle lock for this ID.
    pub(super) async fn plugin_applied(
        &self,
        id: &str,
        source: Option<&paseo_core::config::PluginSourceConfig>,
    ) {
        let mut state = self.state.lock().await;
        let plugins = state.startup.plugins.get_or_insert_with(Default::default);
        if let Some(source) = source {
            plugins.insert(id.to_owned(), source.clone());
            state.last["plugins"][id] = json!(source);
            state.view["plugins"][id] = json!(source);
        } else {
            plugins.remove(id);
            if let Some(last) = state.last["plugins"].as_object_mut() {
                last.remove(id);
            }
            if let Some(view) = state.view["plugins"].as_object_mut() {
                view.remove(id);
            }
        }
    }

    /// Whether the running daemon depends on this plugin. Edits of `config.json` do not count
    /// until a restart, even after a reload.
    pub(super) async fn requires_plugin(&self, id: &str) -> bool {
        let state = self.state.lock().await;
        state.plugins_enabled
            && state
                .startup
                .plugins
                .as_ref()
                .and_then(|plugins| plugins.get(id))
                .is_some_and(paseo_core::config::PluginSourceConfig::is_enabled_required)
    }

    pub(crate) async fn get(&self, ctx: &SessionContext, id: String) {
        self.handle(ctx, id, Operation::Get, None, None).await;
    }

    /// Whether the configuration was applied.
    pub(crate) async fn set(
        &self,
        ctx: &SessionContext,
        id: String,
        config: Value,
        plugin: &PluginService,
    ) -> bool {
        self.handle(ctx, id, Operation::Set(config), Some(plugin), None)
            .await
    }

    /// Whether the configuration was applied, as for `set`.
    pub(crate) async fn reload(
        &self,
        ctx: &SessionContext,
        id: String,
        services: &super::DaemonServices,
    ) -> bool {
        // Match password.set lock order so a slow hash cannot overwrite a reload.
        let _mutation = self.password.mutations.lock().await;
        let listen_override = services.launch_options().listen_override;
        // Tailscale also takes the listener lock before the config gate.
        let listeners = if listen_override {
            None
        } else {
            Some(services.network.begin_reload().await)
        };
        self.handle(
            ctx,
            id,
            Operation::Reload { listen_override },
            Some(&services.plugin),
            listeners,
        )
        .await
    }

    async fn handle(
        &self,
        ctx: &SessionContext,
        id: String,
        op: Operation,
        plugin: Option<&PluginService>,
        listeners: Option<super::network_tunnel::ListenerReload<'_>>,
    ) -> bool {
        let kind = match op {
            Operation::Get => "get_daemon_config_request",
            Operation::Set(_) => "set_daemon_config_request",
            Operation::Reload { .. } => "daemon.config.reload.request",
        };
        // Plugin mutations hold the gate while recording their applied entries.
        // Always acquire it before snapshots and retain it through reconciliation.
        let gate = if !matches!(op, Operation::Get) {
            Some(self.config_gate.clone().write_owned().await)
        } else {
            None
        };
        let mut state = self.state.clone().lock_owned().await;
        let home = self.home.clone();
        let config_store = self.clone();
        let request_id = id.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut doc = Document::read(&home)?;
            state.relay.show(&mut doc.view, &doc.persisted);
            let mut toggle = false;
            let mut password_update = None;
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
                    let sets_hooks = patch.get("enableTerminalAgentHooks").is_some();
                    let (config, changed) = state.set(&home, doc, patch)?;
                    let hooks = config["enableTerminalAgentHooks"] == true;
                    if sets_hooks {
                        state.switch_agent_hooks(config_store.agent_hooks.as_ref(), hooks);
                    }
                    toggle = state.plugins_enabled
                        != config["pluginsEnabled"].as_bool().unwrap_or(false);
                    if toggle {
                        state.view = config.clone();
                    }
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
                    if let Some(listen) = doc
                        .persisted
                        .daemon
                        .as_ref()
                        .and_then(|d| d.listen.as_deref())
                    {
                        paseo_core::config::validate_listen_syntax(listen)
                            .map_err(|reason| format!("Invalid daemon.listen: {reason}"))?;
                    }
                    if doc.persisted.plugins_enabled != Some(true) {
                        patch::may_disable_plugins(&json!(state.startup.plugins))?;
                    }
                    toggle =
                        state.plugins_enabled != doc.persisted.plugins_enabled.unwrap_or(false);
                    let changed = state.view != doc.view;
                    if !config_store.password.managed_by_env() {
                        let hash = doc
                            .persisted
                            .daemon
                            .as_ref()
                            .and_then(|daemon| daemon.auth.as_ref())
                            .and_then(|auth| auth.password.clone());
                        if hash != config_store.password.hash() {
                            password_update = Some(hash);
                        }
                    }
                    let hooks = doc.view["enableTerminalAgentHooks"] == true;
                    state.switch_agent_hooks(config_store.agent_hooks.as_ref(), hooks);
                    let payload = state.reload(
                        request_id,
                        doc,
                        listen_override,
                        password_update.is_some(),
                        config_store.password.managed_by_env(),
                    );
                    (
                        Response::DaemonConfigReloadResponse {
                            payload: Box::new(payload),
                        },
                        changed,
                    )
                }
            };
            Ok((state, response, changed, toggle, gate, password_update))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result);
        match result {
            Ok((mut state, mut response, changed, toggle, _gate, password_update)) => {
                // Keep removed connections alive until the response has been queued.
                let (removed, disconnect) =
                    if let (Some(listeners), Response::DaemonConfigReloadResponse { payload }) =
                        (listeners, &mut response)
                    {
                        listeners
                            .apply(
                                ctx.local_endpoint,
                                state.last["daemon"]["listen"].as_str(),
                                payload,
                            )
                            .await
                    } else {
                        (Vec::new(), false)
                    };
                // Retain mutation order through response and notification delivery.
                if let Some(hash) = password_update {
                    self.password.install(hash, None);
                    self.password.record(None);
                    self.broadcast_server_info().await;
                }
                if let Some(plugin) = plugin.filter(|_| toggle) {
                    if let Err(error) = plugin.reconcile_plugins(&state.view).await {
                        ctx.send_handler_error(id, kind, &error).await;
                        state.relay.apply();
                        return true;
                    }
                    state.plugins_enabled = !state.plugins_enabled;
                }
                if changed || matches!(response, Response::DaemonConfigReloadResponse { .. }) {
                    self.provider_changes.notify_one();
                }
                ctx.send_session(response).await;
                if disconnect {
                    // As in tailscale.set, drain the reply before ending the reader.
                    ctx.outbound().send_close(1001, "Listener stopped").await;
                } else if ctx.peer == super::clients::Peer::Relay && !state.relay.wanted {
                    ctx.outbound().send_close(1001, "Relay stopped").await;
                }
                state.relay.apply();
                drop(removed);
                if changed || toggle {
                    self.broadcast(&state.view).await;
                }
                true
            }
            Err(error) => {
                if kind == "daemon.config.reload.request" {
                    let code = Some("handler_error".into());
                    ctx.send_rpc_error(id, Some(kind.into()), error, code).await;
                } else {
                    ctx.send_handler_error(id, kind, &error).await;
                }
                false
            }
        }
    }

    // Password.set runs on the blocking pool under the config gate.
    pub(super) fn install_password(
        &self,
        hash: Option<String>,
        requester: &SessionContext,
    ) -> Option<u64> {
        let count = self
            .password
            .install(hash, Some(requester.connection_id()))?;
        self.password.record(Some(requester));
        tokio::runtime::Handle::current().block_on(self.broadcast_server_info());
        Some(count)
    }

    pub(super) async fn broadcast_server_info(&self) {
        let configured = self.password.configured();
        for (ctx, tags) in self
            .events
            .recipients(SessionEventSubscription::StatusServerInfo)
        {
            if self.password.is_registered(ctx.connection_id()) {
                self.send_server_info(&ctx, tags, configured).await;
            }
        }
    }

    /// Sends one session what changed about it, if it listens.
    pub(crate) async fn tell_server_info(&self, ctx: &SessionContext) {
        let tags = super::events::selected(ctx, SessionEventSubscription::StatusServerInfo);
        self.send_server_info(ctx, tags, self.password.configured())
            .await;
    }

    async fn send_server_info(
        &self,
        ctx: &SessionContext,
        tags: Vec<Option<String>>,
        configured: bool,
    ) {
        for tag in tags {
            let mut payload = self.server_info.as_ref().clone();
            payload.password_configured = Some(configured);
            payload.permissions = ctx.effective_permissions();
            payload.source_id = Some(ctx.hosts.source().to_owned());
            payload.extra.extend(ctx.current_account());
            if let Some(tag) = tag {
                payload
                    .extra
                    .insert("subscriptionId".into(), Value::String(tag));
            }
            ctx.send_session(Response::Status {
                payload: Box::new(payload),
            })
            .await;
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

/// Upstream `applyTerminalAgentHookSetting`. A failure must not fail the setting.
fn apply_agent_hooks(files: Option<&paseo_core::agent_hooks::AgentHookFiles>, install: bool) {
    let Some(files) = files else { return };
    let failed = if install {
        files.install()
    } else {
        files.uninstall()
    };
    for (agent, error) in failed {
        tracing::warn!(agent, %error, install, "Failed to update terminal activity hooks");
    }
}

impl Relay {
    fn is_enabled(&self, config: &PersistedConfig) -> bool {
        self.overrides.enabled(config, self.fallback)
    }

    fn apply(&self) {
        let wanted = self.wanted;
        self.enabled
            .send_if_modified(|current| std::mem::replace(current, wanted) != wanted);
    }

    /// Clients see what is in effect, which is not always what is saved.
    fn show(&self, view: &mut Value, config: &PersistedConfig) {
        view["relay"]["enabled"] = json!(self.is_enabled(config));
    }
}

impl Snapshots {
    fn switch_agent_hooks(
        &mut self,
        files: Option<&paseo_core::agent_hooks::AgentHookFiles>,
        enabled: bool,
    ) {
        if std::mem::replace(&mut self.agent_hooks, enabled) != enabled {
            apply_agent_hooks(files, enabled);
        }
    }

    fn update_policy(&mut self, config: &PersistedConfig) {
        let merge = config
            .daemon
            .as_ref()
            .and_then(|d| d.auto_archive_after_merge)
            .unwrap_or(false);
        self.archive_after_merge
            .send_if_modified(|current| std::mem::replace(current, merge) != merge);
        let enabled = config
            .agents
            .as_ref()
            .and_then(|agents| agents.idle_runtime_cleanup)
            .unwrap_or(true);
        self.idle_runtime_cleanup
            .send_if_modified(|current| std::mem::replace(current, enabled) != enabled);
        self.relay.wanted = self.relay.is_enabled(config);
        self.policy.send_replace(RequestPolicy::resolve(
            config,
            self.main_tcp.as_ref().map(|(h, p)| (h.as_str(), *p)),
            &self.request_policy_env,
        ));
    }

    fn set(
        &mut self,
        home: &Path,
        mut doc: Document,
        patch: Value,
    ) -> Result<(Value, bool), String> {
        if self.relay.overrides.enabled.is_some() && patch["relay"].get("enabled").is_some() {
            return Err(
                "Relay is controlled by a daemon launch override. Remove PASEO_RELAY_ENABLED or \
                 the relay CLI flag before changing it here."
                    .to_owned(),
            );
        }
        patch::apply(&mut doc.raw, &patch, &doc.view)?;
        let (data, parsed) = doc.validated_data()?;
        let mut next = wire_config(&parsed);
        self.relay.show(&mut next, &parsed);
        if self.plugins_enabled && next["pluginsEnabled"] != true {
            patch::may_disable_plugins(&json!(self.startup.plugins))?;
        }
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
            Document::save(home, data)?;
            self.update_policy(&parsed);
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
        password_changed: bool,
        password_override: bool,
    ) -> DaemonConfigReloadResponsePayload {
        let mut applied = BTreeSet::new();
        let mut restart = BTreeSet::new();
        let mut controlled = Vec::new();
        let mut paths = Vec::new();
        let persisted = json!(doc.persisted);
        if self.plugins_enabled != doc.persisted.plugins_enabled.unwrap_or(false) {
            applied.insert("pluginsEnabled".to_owned());
        }
        if password_changed {
            applied.insert("daemon.auth.password".to_owned());
        }
        // Empty provider overrides have no leaves for diff to visit.
        if providers_changed(&self.last, &persisted) {
            applied.insert("agents.providers".to_owned());
        }
        diff(&self.last, &persisted, "", &mut paths);
        let overridden = self.relay.overrides.controlled();
        for path in paths {
            if (path == "daemon.listen" && listen_override)
                || overridden.contains(&&*path)
                || (path == "daemon.auth.password" && password_override)
            {
                controlled.push(path);
            } else if let Some(owner) = live_owner(&path) {
                if path == "daemon.usage.enabled"
                    && self.last["daemon"]["usage"]["enabled"]
                        .as_bool()
                        .unwrap_or(true)
                        == doc.view["usage"]["enabled"]
                {
                    continue;
                }
                applied.insert(owner.to_owned());
            }
        }

        // A save or reload cannot advance the baseline for startup-only settings.
        let mut pending = Vec::new();
        diff(&json!(self.startup), &persisted, "", &mut pending);
        for path in pending {
            if matches!(
                path.as_str(),
                "$schema" | "version" | "daemon.listen" | "daemon.auth.password" | "pluginsEnabled"
            ) || overridden.contains(&&*path)
                || live_owner(&path).is_some()
            {
                continue;
            }
            let owner = [
                "agents.metadataGeneration",
                "features.dictation",
                "features.voiceMode",
            ]
            .into_iter()
            .find(|owner| belongs(&path, owner));
            restart.insert(owner.unwrap_or(&path).to_owned());
        }
        // Compare persisted mains even when the launcher bound an ephemeral port.
        if !listen_override
            && paseo_core::get_main_listen_address(&resolve_managed_listen_address(&doc.persisted))
                != paseo_core::get_main_listen_address(&resolve_managed_listen_address(
                    &self.startup,
                ))
        {
            restart.insert("daemon.listen".to_owned());
        }
        // A compacted owner is fully live only when all its edits are.
        applied.retain(|path| !restart.contains(path));
        self.update_policy(&doc.persisted);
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

fn providers_changed(before: &Value, after: &Value) -> bool {
    let empty = serde_json::Map::new();
    before["agents"]["providers"].as_object().unwrap_or(&empty)
        != after["agents"]["providers"].as_object().unwrap_or(&empty)
}

#[test]
fn missing_and_empty_provider_maps_are_equivalent() {
    let missing = json!({});
    let empty = json!({"agents": {"providers": {}}});
    let entry = json!({"agents": {"providers": {"claude": {}}}});
    assert!(!providers_changed(&missing, &empty));
    assert!(!providers_changed(&empty, &missing));
    assert!(providers_changed(&empty, &entry));
}

fn live_owner(path: &str) -> Option<&str> {
    match path {
        "daemon.appendSystemPrompt"
        | "daemon.autoArchiveAfterMerge"
        | "daemon.enableTerminalAgentHooks"
        | "daemon.hostnames"
        | "daemon.cors.allowedOrigins"
        | "daemon.usage.enabled"
        | "daemon.relay.enabled"
        | "daemon.relay.requireProtectedSecurity"
        | "agents.idleRuntimeCleanup"
        | "agents.resumeOnStartup"
        | "agents.resumePrompt"
        | "worktrees.root" => Some(path),
        _ if belongs(path, "agents.skills.selection") => Some("agents.skills.selection"),
        _ if belongs(path, "agents.providers") => Some("agents.providers"),
        _ => None,
    }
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
