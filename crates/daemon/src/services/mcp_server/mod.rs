//! MCP Server: Paseo's top-level tools over HTTP at `/mcp` for clients outside Paseo (upstream
//! `PaseoMcpServer`). Each client uses a revocable Bearer token with explicit permissions: one the
//! owner created, or one issued over OAuth to an app the owner approved. A tunnel reaches a
//! loopback listener that serves only these routes, never the rest of the daemon.
mod approvals;
mod http;
mod oauth;
mod origins;
mod pages;
mod session;
mod store;

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use paseo_core::config::DaemonMcpServerConfig;
use paseo_core::database::DatabaseResult;
use paseo_protocol::{
    DaemonPermission, McpServerAccess, McpServerAuthKind, McpServerAuthSettings,
    McpServerConfigPatch, McpServerCredential, McpServerStatus, McpServerTunnelStatus,
    OptionalNullable, TunnelExposure, TunnelExposureOpenRequestPayload, TunnelState,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;

use super::paseo_tools::ToolContext;
use super::tunnels::TunnelService;
use super::workspace::iso8601_to_unix_ms;
use crate::integrations::NetworkInterfaces;
use crate::router::{iso8601_utc_from_unix_ms, unix_time_ms};
use approvals::{Approvals, OpenError, Outcome};
use oauth::OAuthServer;
pub(super) use oauth::hmac_sha256;
use store::{Issue, IssueError, Store};

pub(super) use super::workspace::cursor::{base64url_decode, base64url_encode};

const EXPOSURE_ID: &str = "mcp-server";
const TUNNEL_REQUIRES_AUTH: &str = "Keep Bearer tokens or OAuth on while a tunnel is set.";
const UNREQUESTED_CLOSE: &str = "The tunnel provider closed the tunnel";

#[derive(Debug)]
pub(crate) struct McpServerError {
    code: &'static str,
    message: String,
}

impl McpServerError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<String> for McpServerError {
    fn from(message: String) -> Self {
        Self::new("mcp_server_error", message)
    }
}

/// How requests get their permissions.
#[derive(Clone, Debug, PartialEq)]
struct Auth {
    bearer_tokens: bool,
    oauth: bool,
    default_permissions: Vec<DaemonPermission>,
}

impl Auth {
    fn of(config: &DaemonMcpServerConfig) -> Self {
        let auth = config.auth.clone().unwrap_or_default();
        Self {
            bearer_tokens: auth.bearer_tokens.unwrap_or(true),
            oauth: auth.oauth.unwrap_or(false),
            default_permissions: auth
                .default_permissions
                .unwrap_or_default()
                .into_iter()
                .filter_map(|name| DaemonPermission::deserialize(Value::String(name)).ok())
                .collect(),
        }
    }

    /// With every method off, each request gets the default permissions.
    fn is_open(&self) -> bool {
        !self.bearer_tokens && !self.oauth
    }

    fn accepts(&self, kind: McpServerAuthKind) -> bool {
        match kind {
            McpServerAuthKind::Token => self.bearer_tokens,
            McpServerAuthKind::Oauth => self.oauth,
        }
    }
}

/// The loopback listener a tunnel forwards to.
struct TunnelListener {
    port: u16,
    task: JoinHandle<()>,
}

struct Live {
    /// Whether `/mcp` accepts requests.
    active: bool,
    /// What requests go by. Changes only once a removed tunnel is closed.
    auth: Auth,
    tunnel: Option<McpServerTunnelStatus>,
    listener: Option<TunnelListener>,
    stopped: bool,
}

struct Inner {
    store: Mutex<Store>,
    approvals: Mutex<Approvals>,
    /// Made on first use, so a daemon that never signs an app in stores no key.
    oauth: Mutex<Option<Arc<OAuthServer>>>,
    live: Mutex<Live>,
    /// One reconcile at a time.
    applying: tokio::sync::Mutex<()>,
    tools: ToolContext,
    tunnels: TunnelService,
    /// The daemon's main TCP address. `None` on a Unix socket.
    listen: Option<SocketAddr>,
    interfaces: Arc<dyn NetworkInterfaces>,
    status_changes: watch::Sender<()>,
    access_changes: watch::Sender<()>,
}

#[derive(Clone)]
pub(crate) struct McpServer(Arc<Inner>);

fn tunnel_provider(config: &DaemonMcpServerConfig) -> Option<&str> {
    config
        .tunnel_provider_id
        .as_deref()
        .filter(|id| !id.is_empty())
}

/// The config file skips the checks of `configure`, so a saved URL that fails them counts as unset.
fn public_url(config: &DaemonMcpServerConfig) -> Option<String> {
    origins::normalize_public_url(config.public_url.as_deref()?).ok()
}

fn assert_subset(
    granted: &[DaemonPermission],
    holder: &[DaemonPermission],
) -> Result<(), McpServerError> {
    let missing: Vec<_> = granted
        .iter()
        .filter(|permission| !holder.contains(permission))
        .filter_map(|permission| {
            let name = serde_json::to_value(permission).ok()?;
            name.as_str().map(str::to_owned)
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(McpServerError::new(
        "permission_denied",
        format!(
            "You cannot grant permissions you do not hold: {}.",
            missing.join(", ")
        ),
    ))
}

/// Network settings need `tunnel.manage`. Who may connect needs `access.manage`.
fn assert_can_configure(
    patch: &McpServerConfigPatch,
    grantor: &[DaemonPermission],
) -> Result<(), McpServerError> {
    let network = patch.enabled.is_some()
        || !patch.tunnel_provider_id.is_missing()
        || !patch.public_url.is_missing();
    if network && !grantor.contains(&DaemonPermission::TunnelManage) {
        return Err(McpServerError::new(
            "permission_denied",
            "You do not have permission to change MCP Server network settings.",
        ));
    }
    let Some(auth) = &patch.auth else {
        return Ok(());
    };
    if !grantor.contains(&DaemonPermission::AccessManage) {
        return Err(McpServerError::new(
            "permission_denied",
            "You do not have permission to change MCP Server authentication settings.",
        ));
    }
    assert_subset(
        auth.default_permissions.as_deref().unwrap_or_default(),
        grantor,
    )
}

fn merge(current: &DaemonMcpServerConfig, patch: McpServerConfigPatch) -> DaemonMcpServerConfig {
    let mut next = current.clone();
    if patch.enabled.is_some() {
        next.enabled = patch.enabled;
    }
    if !patch.tunnel_provider_id.is_missing() {
        next.tunnel_provider_id = patch.tunnel_provider_id.into_option();
    }
    if !patch.public_url.is_missing() {
        next.public_url = patch.public_url.into_option();
    }
    if let Some(patch) = patch.auth {
        let auth = next.auth.get_or_insert_default();
        auth.bearer_tokens = patch.bearer_tokens.or(auth.bearer_tokens);
        auth.oauth = patch.oauth.or(auth.oauth);
        if let Some(permissions) = patch.default_permissions {
            let mut names = Vec::new();
            for permission in permissions {
                if let Ok(Value::String(name)) = serde_json::to_value(permission)
                    && !names.contains(&name)
                {
                    names.push(name);
                }
            }
            auth.default_permissions = Some(names);
        }
    }
    next
}

/// Whether `next` hands the default permissions to anyone new: it turns the last auth method off,
/// or opens another address while all are off. Whoever does that must hold those permissions.
fn exposes_defaults(current: &DaemonMcpServerConfig, next: &DaemonMcpServerConfig) -> bool {
    if next.enabled != Some(true) || !Auth::of(next).is_open() {
        return false;
    }
    let new = |next: &Option<String>, current: &Option<String>| next.is_some() && next != current;
    !Auth::of(current).is_open()
        || current.enabled != Some(true)
        || new(&next.tunnel_provider_id, &current.tunnel_provider_id)
        || new(&next.public_url, &current.public_url)
}

fn failed_tunnel(provider_id: &str, error: impl Into<String>) -> McpServerTunnelStatus {
    McpServerTunnelStatus {
        error: Some(error.into()).into(),
        state: TunnelState::Error,
        ..closed_tunnel(provider_id)
    }
}

/// The saved tunnel stays visible while MCP Server is off, so the owner sees it will return.
fn closed_tunnel(provider_id: &str) -> McpServerTunnelStatus {
    McpServerTunnelStatus {
        provider_id: provider_id.to_owned(),
        state: TunnelState::Closed,
        url: None.into(),
        stability: None.into(),
        detail: None.into(),
        error: None.into(),
    }
}

impl McpServer {
    pub(super) fn open(
        home: &Path,
        tools: ToolContext,
        tunnels: TunnelService,
        listen: Option<SocketAddr>,
        interfaces: Arc<dyn NetworkInterfaces>,
    ) -> DatabaseResult<Self> {
        Ok(Self(Arc::new(Inner {
            store: Mutex::new(Store::open(home)?),
            approvals: Mutex::default(),
            oauth: Mutex::default(),
            live: Mutex::new(Live {
                active: false,
                auth: Auth::of(&DaemonMcpServerConfig::default()),
                tunnel: None,
                listener: None,
                stopped: false,
            }),
            applying: tokio::sync::Mutex::default(),
            tools,
            tunnels,
            listen,
            interfaces,
            status_changes: watch::channel(()).0,
            access_changes: watch::channel(()).0,
        })))
    }

    pub(crate) async fn start(&self) {
        let mut exposures = self.0.tunnels.subscribe(EXPOSURE_ID);
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            while let Some(exposure) = exposures.recv().await {
                let Some(inner) = Weak::upgrade(&weak) else {
                    return;
                };
                if exposure.id == EXPOSURE_ID {
                    Self(inner).track_exposure(exposure).await;
                }
            }
        });
        self.apply().await;
    }

    pub(crate) async fn stop(&self) {
        {
            let mut live = self.0.live.lock().unwrap();
            live.stopped = true;
            live.active = false;
        }
        let _turn = self.0.applying.lock().await;
        self.0.tunnels.close(EXPOSURE_ID).await;
        self.close_listener().await;
        self.0.approvals.lock().unwrap().clear();
    }

    async fn status(&self) -> McpServerStatus {
        let config = self.0.tools.config().mcp_server().await;
        let auth = Auth::of(&config);
        let tunnel = self.0.live.lock().unwrap().tunnel.clone();
        McpServerStatus {
            enabled: config.enabled == Some(true),
            mcp_urls: self.urls(&config, tunnel.as_ref()),
            tunnel: tunnel.into(),
            public_url: public_url(&config).into(),
            auth: McpServerAuthSettings {
                bearer_tokens: auth.bearer_tokens,
                oauth: Some(auth.oauth),
                default_permissions: auth.default_permissions,
            },
        }
    }

    fn urls(
        &self,
        config: &DaemonMcpServerConfig,
        tunnel: Option<&McpServerTunnelStatus>,
    ) -> Vec<String> {
        let mut origins: Vec<String> = Vec::new();
        if config.enabled != Some(true) {
            return origins;
        }
        origins.extend(public_url(config));
        origins.extend(tunnel.and_then(tunnel_origin));
        if let Some(listen) = self.0.listen {
            let mut ip = listen.ip();
            if ip.is_unspecified() {
                let lan = self.interface_addresses();
                origins.extend(
                    lan.into_iter()
                        .filter(|ip| ip.is_ipv4() && !ip.is_loopback())
                        .map(|ip| origins::http_origin(ip, listen.port())),
                );
                ip = std::net::Ipv4Addr::LOCALHOST.into();
            }
            origins.push(origins::http_origin(ip, listen.port()));
        }
        let mut urls = Vec::new();
        for origin in origins {
            let url = format!("{origin}/mcp");
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    }

    fn interface_addresses(&self) -> Vec<IpAddr> {
        let interfaces = self.0.interfaces.list();
        interfaces.into_iter().flat_map(|item| item.addrs).collect()
    }

    /// Changes only the fields in `patch`. `grantor` holds the permissions of whoever asks.
    async fn configure(
        &self,
        mut patch: McpServerConfigPatch,
        grantor: Vec<DaemonPermission>,
    ) -> Result<McpServerStatus, McpServerError> {
        assert_can_configure(&patch, &grantor)?;
        if let OptionalNullable::Value(url) = &mut patch.public_url {
            *url = origins::normalize_public_url(url)
                .map_err(|message| McpServerError::new("invalid_config", message))?;
        }
        let change = move |current: &DaemonMcpServerConfig| {
            let next = merge(current, patch);
            let auth = Auth::of(&next);
            if tunnel_provider(&next).is_some() && auth.is_open() {
                return Err(McpServerError::new("invalid_config", TUNNEL_REQUIRES_AUTH));
            }
            if exposes_defaults(current, &next) {
                assert_subset(&auth.default_permissions, &grantor)?;
            }
            Ok(next)
        };
        let server = self.clone();
        // Saved settings take effect even when the client that sent them is gone.
        tokio::spawn(async move {
            server.0.tools.config().update_mcp_server(change).await?;
            server.apply().await;
            Ok(server.status().await)
        })
        .await
        .map_err(|error| McpServerError::from(error.to_string()))?
    }

    fn access(&self) -> Result<McpServerAccess, McpServerError> {
        let credentials = self.0.store.lock().unwrap().list();
        Ok(McpServerAccess {
            credentials: credentials.map_err(|error| McpServerError::from(error.to_string()))?,
            approvals: Some(self.0.approvals.lock().unwrap().list(unix_time_ms())),
        })
    }

    /// The new token and its text, which nobody can read again.
    fn create_token(
        &self,
        label: &str,
        permissions: &[DaemonPermission],
        expires_at: Option<&str>,
        grantor: &[DaemonPermission],
    ) -> Result<(McpServerCredential, String), McpServerError> {
        assert_subset(permissions, grantor)?;
        // SQLite text ends at a NUL, so such a label would be saved cut short.
        if label.contains('\0') {
            return Err(McpServerError::new(
                "invalid_config",
                "The name cannot contain a NUL character.",
            ));
        }
        let now = unix_time_ms();
        let expires_at = expires_at
            .map(|at| {
                iso8601_to_unix_ms(at)
                    .filter(|at| *at > now)
                    .map(iso8601_utc_from_unix_ms)
                    .ok_or_else(|| {
                        McpServerError::new("invalid_config", "The expiry must be a future date.")
                    })
            })
            .transpose()?;
        let issued = self.0.store.lock().unwrap().issue(
            Issue {
                label,
                kind: McpServerAuthKind::Token,
                permissions,
                expires_at,
                redirect_host: None,
            },
            now,
        );
        let issued = issued.map_err(|error| match error {
            IssueError::Limit => McpServerError::new("limit_reached", error.to_string()),
            IssueError::Database(_) => error.to_string().into(),
        })?;
        self.0.access_changes.send_replace(());
        Ok(issued)
    }

    fn revoke(&self, id: &str) -> Result<bool, McpServerError> {
        let revoked = self.0.store.lock().unwrap().revoke(id);
        let revoked = revoked.map_err(|error| McpServerError::from(error.to_string()))?;
        if revoked {
            self.0.access_changes.send_replace(());
        }
        Ok(revoked)
    }

    /// Settles an app's waiting sign-in. `None` denies it.
    fn decide(
        &self,
        id: &str,
        permissions: Option<Vec<DaemonPermission>>,
        grantor: &[DaemonPermission],
    ) -> Result<(), McpServerError> {
        assert_subset(permissions.as_deref().unwrap_or_default(), grantor)?;
        let outcome = permissions.map_or(Outcome::Denied, Outcome::Approved);
        let mut approvals = self.0.approvals.lock().unwrap();
        if !approvals.decide(id, outcome, unix_time_ms()) {
            return Err(McpServerError::new(
                "approval_not_found",
                "This sign-in is no longer waiting. Ask the app to start again.",
            ));
        }
        drop(approvals);
        self.0.access_changes.send_replace(());
        Ok(())
    }

    /// A one-time code that approves one sign-in, and when it expires.
    async fn create_approval_code(
        &self,
        permissions: Vec<DaemonPermission>,
        grantor: &[DaemonPermission],
    ) -> Result<(String, String), McpServerError> {
        assert_subset(&permissions, grantor)?;
        if !Auth::of(&self.0.tools.config().mcp_server().await).oauth {
            return Err(McpServerError::new(
                "unavailable",
                "Turn on OAuth before creating an approval code.",
            ));
        }
        self.oauth_server()
            .map_err(|reason| McpServerError::new("unavailable", reason))?;
        let mut approvals = self.0.approvals.lock().unwrap();
        match approvals.create_code(permissions, unix_time_ms()) {
            Ok((code, expires_at)) => Ok((code, iso8601_utc_from_unix_ms(expires_at))),
            Err(OpenError::Limit) => Err(McpServerError::new(
                "limit_reached",
                approvals::code_limit(),
            )),
            Err(OpenError::Io(error)) => Err(error.to_string().into()),
        }
    }

    /// The sign-in server. It cannot run while the stored signing key is damaged.
    fn oauth_server(&self) -> Result<Arc<OAuthServer>, String> {
        let mut server = self.0.oauth.lock().unwrap();
        if let Some(server) = &*server {
            return Ok(Arc::clone(server));
        }
        let key = self.0.store.lock().unwrap().signing_key(unix_time_ms())?;
        Ok(Arc::clone(server.insert(Arc::new(OAuthServer::new(key)))))
    }

    /// Brings the runtime state and the tunnel in line with the config.
    async fn apply(&self) {
        let _turn = self.0.applying.lock().await;
        if self.0.live.lock().unwrap().stopped {
            return;
        }
        let config = self.0.tools.config().mcp_server().await;
        let enabled = config.enabled == Some(true);
        let auth = Auth::of(&config);
        let provider = tunnel_provider(&config);
        if !enabled {
            self.0.live.lock().unwrap().active = false;
        }
        // Sign-ins in progress cannot finish once sign-in is off.
        if (!enabled || !auth.oauth) && self.0.approvals.lock().unwrap().clear() {
            self.0.access_changes.send_replace(());
        }

        let exposure = self.0.tunnels.get(EXPOSURE_ID);
        // A tunnel that reports an error may not recover, so saving it again reopens it.
        let keep = enabled && !auth.is_open() && {
            let live = self.0.live.lock().unwrap();
            exposure.as_ref().is_some_and(|exposure| {
                Some(exposure.provider_id.as_str()) == provider
                    && exposure.state != TunnelState::Error
                    && live
                        .listener
                        .as_ref()
                        .is_some_and(|listener| listener.port == exposure.target.port)
            })
        };
        if !keep {
            if exposure.is_some() {
                self.0.tunnels.close(EXPOSURE_ID).await;
            }
            self.close_listener().await;
        }
        // Any removed tunnel is closed by now and a new one is not open yet, so a tunnel never
        // serves requests under looser settings meant for local use.
        let open = auth.is_open();
        {
            let mut live = self.0.live.lock().unwrap();
            live.auth = auth;
            live.active = enabled && !live.stopped;
        }
        if !keep {
            let tunnel = match provider {
                None => None,
                Some(provider) if open => Some(failed_tunnel(provider, TUNNEL_REQUIRES_AUTH)),
                Some(provider) if !enabled => Some(closed_tunnel(provider)),
                Some(provider) => Some(match self.open_tunnel(provider).await {
                    Ok(exposure) => running_tunnel(&exposure),
                    Err(message) => {
                        self.close_listener().await;
                        tracing::warn!(provider, %message, "MCP Server could not open its tunnel");
                        failed_tunnel(provider, message)
                    }
                }),
            };
            self.0.live.lock().unwrap().tunnel = tunnel;
        }
        if let (Some(saved), None) = (&config.public_url, public_url(&config)) {
            tracing::warn!(
                public_url = %saved,
                "MCP Server ignores the saved public URL: it must use https, or http for localhost"
            );
        }
        self.0.status_changes.send_replace(());
    }

    async fn open_tunnel(&self, provider: &str) -> Result<TunnelExposure, String> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| error.to_string())?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let task = tokio::spawn(http::serve_tunnel(listener, Arc::downgrade(&self.0)));
        self.0.live.lock().unwrap().listener = Some(TunnelListener { port, task });
        let exposure = self
            .0
            .tunnels
            .expose(TunnelExposureOpenRequestPayload {
                request_id: String::new(),
                provider_id: provider.to_owned(),
                host: "127.0.0.1".into(),
                port,
                id: Some(EXPOSURE_ID.into()),
                label: Some("MCP Server".into()),
                slug: Some("paseo-mcp".into()),
            })
            .map_err(|error| error.message)?;
        // The provider may already have reported ready.
        Ok(self.0.tunnels.get(EXPOSURE_ID).unwrap_or(exposure))
    }

    async fn close_listener(&self) {
        let listener = self.0.live.lock().unwrap().listener.take();
        if let Some(listener) = listener {
            listener.task.abort();
            let _ = listener.task.await;
        }
    }

    /// `change` may be older than the tunnel that is open now, so it only names an ended one.
    async fn track_exposure(&self, change: TunnelExposure) {
        let _turn = self.0.applying.lock().await;
        let current = self.0.tunnels.get(EXPOSURE_ID);
        {
            let mut live = self.0.live.lock().unwrap();
            let port = live.listener.as_ref().map(|listener| listener.port);
            let exposure = current.as_ref().unwrap_or(&change);
            if port != Some(exposure.target.port) {
                return;
            }
            live.tunnel = Some(match &current {
                Some(exposure) => running_tunnel(exposure),
                None => McpServerTunnelStatus {
                    detail: change.detail.clone(),
                    ..failed_tunnel(
                        &change.provider_id,
                        change
                            .error
                            .as_option()
                            .map_or(UNREQUESTED_CLOSE, String::as_str),
                    )
                },
            });
        }
        if current.is_none() {
            self.close_listener().await;
        }
        self.0.status_changes.send_replace(());
    }

    /// Tells the owner when a sign-in runs out of time.
    fn expire_approvals_later(&self) {
        let weak = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let ttl = u64::try_from(approvals::APPROVAL_TTL_MS).unwrap_or_default();
            tokio::time::sleep(Duration::from_millis(ttl + 1)).await;
            let Some(inner) = Weak::upgrade(&weak) else {
                return;
            };
            if inner.approvals.lock().unwrap().expire(unix_time_ms()) {
                inner.access_changes.send_replace(());
            }
        });
    }
}

fn running_tunnel(exposure: &TunnelExposure) -> McpServerTunnelStatus {
    McpServerTunnelStatus {
        provider_id: exposure.provider_id.clone(),
        state: exposure.state,
        url: exposure.url.clone(),
        stability: exposure.stability.clone(),
        detail: exposure.detail.clone(),
        error: exposure.error.clone(),
    }
}

fn tunnel_origin(tunnel: &McpServerTunnelStatus) -> Option<String> {
    let url = Url::parse(tunnel.url.as_option()?).ok()?;
    Some(origins::origin(&url))
}
