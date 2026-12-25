use std::path::PathBuf;
use std::sync::Arc;

use paseo_core::registry::{ProjectRegistry, RegistryPaths, WorkspaceRegistry};

use self::agent::AgentService;
use self::events::EventSources;
use self::git::GitRuntimeService;
use self::plugin::PluginService;
use self::usage::UsageService;
use self::usage::plugin_sources::PluginUsageService;
use self::workspace::WorkspaceService;
use crate::integrations::DaemonIntegrations;

pub(crate) mod access;
pub(crate) mod agent;
pub(crate) mod agent_skills;
pub(crate) mod authentication;
pub(crate) mod browser;
// Used by the agent transport once browser tool registration is wired up.
#[allow(dead_code)]
pub mod browser_tools;
pub(crate) mod change_requests;
pub(crate) mod clients;
mod collation;
pub(crate) mod connected_hosts;
pub(crate) mod daemon_config;
mod directory_sync;
pub(crate) mod events;
pub(crate) mod file_download;
pub(crate) mod file_explorer;
pub(crate) mod fs_entries;
pub(crate) mod fs_watch;
pub(crate) mod git;
pub(crate) mod hub;
mod mcp_http;
pub(crate) mod mcp_server;
pub(crate) mod network_tunnel;
pub(crate) mod paseo_tools;
pub(crate) mod plugin;
pub(crate) mod process;
pub(crate) mod provider_installation;
pub(crate) mod push;
pub(crate) mod schedule;
pub(crate) mod structured_generation;
pub(crate) mod suggestions;
pub(crate) mod terminal;
pub(crate) mod text_match;
pub(crate) mod tunnels;
pub(crate) mod upload;
pub(crate) mod usage;
pub(crate) mod workspace;

/// Core expands the configured root relative to this daemon's Paseo home.
fn worktrees_root(paseo_home: &std::path::Path) -> Option<String> {
    paseo_core::read_persisted_config(paseo_home, false)
        .ok()?
        .worktrees?
        .root
}

fn is_paseo_owned_worktree_path(path: &str, paseo_home: &std::path::Path) -> bool {
    workspace::worktree::is_owned_checkout(path, paseo_home, worktrees_root(paseo_home).as_deref())
}

/// Project/workspace registries shared by every service in one daemon.
///
/// `FileBackedRegistry` caches the file after its first load, so each daemon must use a
/// single instance per file (clones share the cache); separate instances would serve stale
/// records and refuse to write after another service changed the file.
pub(crate) struct SharedRegistries {
    pub(crate) projects: ProjectRegistry,
    pub(crate) workspaces: WorkspaceRegistry,
}

impl SharedRegistries {
    pub(crate) fn new(paseo_home: &std::path::Path) -> Self {
        let paths = RegistryPaths::new(paseo_home);
        Self {
            projects: ProjectRegistry::new(&paths.projects_file),
            workspaces: paths.workspace_registry(),
        }
    }
}

pub(crate) mod password;
mod password_attempts;

/// Extra listeners retry until the first successful bind, then serve until shutdown.
pub(crate) struct ExtraListener {
    pub(crate) address: String,
    pub(crate) bound: std::sync::OnceLock<std::net::SocketAddr>,
    /// IPv6 `::` dual-stack mode recorded when the listener was bound.
    pub(crate) dual_stack: std::sync::OnceLock<bool>,
}

pub(crate) struct LaunchState {
    pub(crate) main_tcp: Option<(String, u16)>,
    /// IPv6 `::` dual-stack mode recorded right after the main listener bound.
    pub(crate) main_dual_stack: bool,
    pub(crate) password: Arc<password::PasswordStore>,
    pub(crate) local_credential: String,
    pub(crate) options: crate::DaemonLaunchOptions,
    pub(crate) started_at: String,
    pub(crate) server_info: Arc<paseo_protocol::ServerInfoStatusPayload>,
}

pub(crate) struct DaemonServices {
    pub(crate) password: Arc<password::PasswordStore>,
    launch: LaunchState,
    started: std::time::Instant,
    pub(crate) network: network_tunnel::Network,
    pub(crate) hub: hub::HubService,
    listen: String,
    pub(crate) clients: Arc<clients::Registry>,
    pub(crate) browser: browser::BrowserToolsBroker,
    tool_context: paseo_tools::ToolContext,
    pub(crate) mcp_server: mcp_server::McpServer,
    pub(crate) download_tokens: file_download::TokenStore,
    pub(crate) file_observers: fs_watch::Observers,
    pub(crate) workspace: Arc<WorkspaceService>,
    pub(crate) agent: AgentService,
    pub(crate) change_requests: Arc<change_requests::ChangeRequestWatches>,
    pub(crate) schedule: Arc<schedule::service::ScheduleService>,
    pub(crate) push: Arc<push::PushService>,
    pub(crate) provider_installation: provider_installation::ProviderInstallationService,
    pub(crate) agent_skills: agent_skills::AgentSkills,
    pub(crate) daemon_config: daemon_config::DaemonConfigStore,
    pub(crate) connected_hosts: Arc<connected_hosts::ConnectedHostsService>,
    /// Plugin mutations share this gate and serialize internally. Skill config writes
    /// take exclusive access so both services read the latest config before saving.
    pub(crate) config_gate: Arc<tokio::sync::RwLock<()>>,
    pub(crate) plugin: Arc<PluginService>,
    pub(crate) usage: UsageService,
    pub(crate) plugin_usage: PluginUsageService,
    /// Sessions with `session.events.set_subscription` subscriptions, for the
    /// daemon-wide events (`checkout_status_update`, usage report changes).
    pub(crate) events: Arc<EventSources>,
    /// The daemon's state home (`PASEO_HOME`); uploads live under its `uploads` directory.
    pub(crate) paseo_home: PathBuf,
}

impl DaemonServices {
    pub(crate) fn matches_local_credential(&self, token: &str) -> bool {
        paseo_core::auth::tokens_equal(&self.launch.local_credential, token)
    }

    /// The link that pairs a client with this daemon. `None` while the relay is off.
    pub(crate) fn pairing_offer(&self) -> Result<Option<String>, String> {
        let Some(relay) = self.daemon_config.relay().filter(|relay| relay.enabled) else {
            return Ok(None);
        };
        let key = self.password.access.keys.public_key_b64();
        let offer = relay.offer(self.server_info().server_id.as_str(), key)?;
        Ok(Some(offer.link(&relay.app_base_url)))
    }

    pub(crate) fn launch_options(&self) -> &crate::DaemonLaunchOptions {
        &self.launch.options
    }
    pub(crate) fn bound_listen(&self) -> &str {
        &self.listen
    }
    pub(crate) fn started_at(&self) -> &str {
        &self.launch.started_at
    }
    pub(crate) fn shared_server_info(&self) -> Arc<paseo_protocol::ServerInfoStatusPayload> {
        self.launch.server_info.clone()
    }
    pub(crate) fn server_info(&self) -> &paseo_protocol::ServerInfoStatusPayload {
        &self.launch.server_info
    }

    pub(crate) fn new(
        launch: LaunchState,
        listen: String,
        paseo_home: PathBuf,
        integrations: DaemonIntegrations,
        sender: Arc<dyn crate::integrations::PushSender>,
        skills_home: Option<PathBuf>,
        provider_installation: provider_installation::ProviderInstallationService,
    ) -> paseo_core::database::DatabaseResult<Self> {
        let registries = SharedRegistries::new(&paseo_home);
        let events = Arc::new(EventSources::default());
        let git = GitRuntimeService::with_programs(
            paseo_home.clone(),
            integrations.gh_program.clone(),
            integrations.ssh_program.clone(),
            integrations.glab_program.clone(),
            integrations.tea_program.clone(),
            integrations.git_poll_interval,
            Arc::clone(&events),
            integrations.commit_message_generator,
        );
        let usage = UsageService::new(
            paseo_home.clone(),
            Arc::clone(&integrations.claude_usage),
            Arc::clone(&events),
        );
        // Transport publishes the main listener's local_addr, or a Unix socket path.
        let bound_host = listen
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|addr| addr.ip());
        let mut workspace =
            WorkspaceService::new_with_listener(paseo_home.clone(), &registries, git, bound_host);
        workspace.configure_tunnels(integrations.tunnels);
        workspace.terminals().configure(
            paseo_home.clone(),
            terminal::shell::Host::new(
                launch
                    .password
                    .loopback_addr()
                    .map(|addr| format!("http://{addr}{}", mcp_http::TERMINAL_ACTIVITY_PATH)),
            ),
        );
        let config_gate = Arc::new(tokio::sync::RwLock::new(()));
        let daemon_config = daemon_config::DaemonConfigStore::new(
            paseo_home.clone(),
            config_gate.clone(),
            events.clone(),
            &launch,
        );
        let agent = AgentService::new(
            paseo_home.clone(),
            &registries,
            workspace.update_publisher(),
            usage.clone(),
            daemon_config.clone(),
        );
        workspace.agents = Some(agent.clone());
        let schedule = Arc::new(schedule::service::ScheduleService::new(
            paseo_home.clone(),
            Arc::new(schedule::runner::AgentRunner::new(
                agent.clone(),
                workspace.update_publisher(),
                registries.workspaces.clone(),
            )),
        ));
        agent.set_schedule_service(Arc::downgrade(&schedule));
        schedule.track_heartbeats(&agent);
        let browser = browser::BrowserToolsBroker::default();
        let workspace = Arc::new(workspace);
        let change_requests = change_requests::ChangeRequestWatches::new(
            paseo_home.clone(),
            Arc::new(git::change_request::ForgeChangeRequests::new(
                integrations.gh_program,
                integrations.glab_program,
                integrations.tea_program,
            )),
            agent::change_request_delivery::sink(&agent),
            launch.options.change_request_watch_timing.clone(),
        );
        change_requests.publish_work_to(agent.work_publisher());
        let plugin = Arc::new(PluginService::new(
            paseo_home.clone(),
            Arc::clone(&events),
            daemon_config.clone(),
            agent.clone(),
            integrations.plugin_registry,
        ));
        agent.attach_plugin(Arc::downgrade(&plugin));
        let connected_hosts = connected_hosts::ConnectedHostsService::new(
            &paseo_home,
            &launch.server_info,
            launch.options.connected_hosts_tls_config.clone(),
            integrations.ssh_program.clone(),
        );
        let tool_context = paseo_tools::ToolContext {
            plugin_tools: paseo_tools::plugin_tools::Registry::new(&plugin),
            workspace: paseo_tools::WorkspaceTools {
                service: Arc::downgrade(&workspace),
                change_requests: Arc::downgrade(&change_requests),
            },
            schedule: Arc::downgrade(&schedule),
            config: daemon_config.clone(),
            browser: browser.clone(),
            hosts: Arc::clone(&connected_hosts),
            info: launch.server_info.clone(),
        };
        agent.set_paseo_mcp(tool_context.clone());
        let agent_skills =
            agent_skills::AgentSkills::new(paseo_home.clone(), skills_home, config_gate.clone());
        let skills = agent_skills.clone();
        tokio::spawn(async move {
            if let Err(error) = skills.auto_update().await {
                tracing::warn!(%error, "Failed to update bundled agent skills");
            }
        });
        let mcp_server = mcp_server::McpServer::open(
            &paseo_home,
            tool_context.clone(),
            workspace.tunnels().clone(),
            listen.parse().ok(),
            Arc::clone(&integrations.network_interfaces),
        )?;
        Ok(Self {
            tool_context,
            mcp_server,
            change_requests,
            connected_hosts,
            network: network_tunnel::Network::new(
                integrations.network_interfaces,
                listen.parse().ok(),
                launch.main_dual_stack,
            ),
            hub: hub::HubService::open(
                paseo_home.clone(),
                &launch.server_info,
                Arc::clone(&launch.password),
            ),
            clients: {
                launch.password.clients.set_home(&paseo_home);
                Arc::clone(&launch.password.clients)
            },
            password: Arc::clone(&launch.password),
            launch,
            started: std::time::Instant::now(),
            listen,
            browser,
            download_tokens: Default::default(),
            file_observers: Default::default(),
            agent_skills,
            daemon_config: daemon_config.clone(),
            config_gate,
            workspace,
            agent: agent.clone(),
            schedule,
            push: Arc::new(push::PushService::new(&paseo_home, sender)),
            provider_installation,
            plugin_usage: PluginUsageService::new(
                Arc::clone(&plugin),
                usage.clone(),
                agent.clone(),
            ),
            plugin,
            usage,
            events,
            paseo_home,
        })
    }

    /// Publishes what terminals report: their lists, the status of their workspaces, and
    /// attention. Ends with the services.
    pub(crate) fn follow_terminal_activity(self: &Arc<Self>) {
        let mut changes = self.workspace.terminals().subscribe_activity();
        let services = Arc::downgrade(self);
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                let change = match changes.recv().await {
                    Ok(change) => change,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                };
                let Some(services) = services.upgrade() else {
                    return;
                };
                services.workspace.terminals().notify(&change.cwd);
                if change.changes_status() {
                    services
                        .workspace
                        .update_publisher()
                        .publish_agent_status(&change.workspace_id)
                        .await;
                }
                if let Some(reason) = change.attention() {
                    let refs = services.workspace.active_workspace_refs().await;
                    let legacy = services
                        .workspace
                        .terminals()
                        .legacy_followers(&change, &refs);
                    services
                        .agent
                        .deliver_terminal_attention(&change, reason, &legacy)
                        .await;
                }
            }
        });
    }

    /// Reads the models and usage of the providers again whose account changed.
    pub(crate) fn follow_authentication(self: &Arc<Self>) {
        let mut changes = self.plugin.authentication().changes();
        let services = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(source) = changes.recv().await {
                let Some(services) = services.upgrade() else {
                    return;
                };
                let providers = services.agent.authentication_changed(&source).await;
                services.plugin_usage.invalidate_providers(&providers);
            }
        });
    }

    pub(crate) async fn start_configured_plugins(&self) {
        self.plugin.start_configured_plugins().await;
    }

    pub(crate) async fn restore_change_requests(&self) {
        let storage = self.workspace.update_publisher().agent_storage();
        self.change_requests
            .restore(&|id| matches!(storage.get(id), Ok(Some(record)) if record.archived_at.as_option().is_none()))
            .await;
    }

    pub(crate) async fn shutdown_plugins(&self) {
        self.network.shutdown().await;
        self.connected_hosts.shutdown().await;
        self.plugin.shutdown().await;
    }

    pub(crate) async fn diagnostics(&self) -> String {
        // Only emit known fields. Avoid log contents, config values and arbitrary errors.
        let home = "[redacted]";
        let relay = self.daemon_config.relay();
        let relay = relay.as_ref();
        let of_relay = |own: fn(&paseo_relay::Settings) -> bool| relay.is_some_and(own);
        let tls = |own: fn(&paseo_relay::Settings) -> bool| {
            relay.map_or("n/a".to_owned(), |relay| own(relay).to_string())
        };
        format!(
            "Paseo diagnostics\nDaemon process\n  Version: {}\n  PID: {}\n  Uptime: {}s\n  Platform: {}/{}\n  PASEO_HOME: {home}\n  Default daemon log: {home}/daemon.log\n  Listening: {}\n  Connected clients: {}\nRuntime config\n  Relay enabled: {}\n  Relay endpoint configured: {}\n  Relay public endpoint configured: {}\n  Relay TLS: {}\n  Relay public TLS: {}\n{}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            self.started.elapsed().as_secs(),
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.listen,
            self.clients.live_count(),
            of_relay(|relay| relay.enabled),
            of_relay(|relay| !relay.endpoint.is_empty()),
            of_relay(|relay| !relay.public_endpoint.is_empty()),
            tls(|relay| relay.use_tls),
            tls(|relay| relay.public_use_tls),
            self.agent.diagnostic_summary().await
        )
    }
}
