//! Follows what a connected session may do.
//!
//! Its account can change, another connection of the session can narrow it, and an administrator
//! or a plugin can change its scope. The connection stays, and what it may not have anymore ends.
use paseo_protocol::{DaemonPermission, SessionScope};
use tokio::sync::watch;

use crate::router::SessionContext;
use crate::services::DaemonServices;
use crate::services::plugin::Limits;

pub(super) struct Rights {
    account: watch::Receiver<Vec<DaemonPermission>>,
    limits: watch::Receiver<Limits>,
    /// Another daemon is at the other end, and serves the sessions of its own clients over this
    /// connection. They all have to start over.
    link: bool,
    permissions: Vec<DaemonPermission>,
    scope: Option<SessionScope>,
}

impl Rights {
    /// `None` before the session is admitted.
    pub(super) fn of(ctx: &SessionContext, link: bool) -> Option<Self> {
        let limits = ctx.session_limits()?.clone();
        let scope = limits.borrow().scope.clone();
        Some(Self {
            account: ctx.grant()?.subscribe(),
            limits,
            link,
            permissions: ctx.permissions(),
            scope,
        })
    }

    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.limits.borrow().deadline()
    }

    /// Returns whether it was the account.
    async fn changed(&mut self) -> bool {
        tokio::select! {
            Ok(()) = self.account.changed() => true,
            Ok(()) = self.limits.changed() => false,
            else => std::future::pending().await,
        }
    }

    /// Call after [`changed`] with what it returned. Returns whether the connection can stay.
    pub(super) async fn apply(
        &mut self,
        ctx: &SessionContext,
        services: &DaemonServices,
        account: bool,
    ) -> bool {
        let permissions = ctx.permissions();
        let scope = self.limits.borrow_and_update().scope.clone();
        let (allowed, moved) = (permissions != self.permissions, scope != self.scope);
        if allowed && self.link {
            return false;
        }
        let gained = |permission| {
            permissions.contains(&permission) && !self.permissions.contains(&permission)
        };
        let reads = gained(DaemonPermission::WorkspaceRead);
        if let Some(guard) = ctx.scope() {
            guard.changed(&permissions);
        }
        if allowed {
            services.clients.set_permissions(ctx, &permissions);
            services.agent.permissions_changed(ctx).await;
            ctx.hosts.fail_routes(ctx).await;
            if !permissions.contains(&DaemonPermission::WorkspaceWrite) {
                ctx.release_browser_hosts().await;
            }
            if reads && ctx.receives_implicit_checkout_updates() {
                services.workspace.kick_observer();
            }
        }
        if allowed || moved {
            ctx.release_disallowed().await;
        }
        self.permissions = permissions;
        self.scope = scope;
        if account || allowed {
            services.daemon_config.tell_server_info(ctx).await;
        }
        true
    }
}

pub(super) async fn changed(rights: &mut Option<Rights>) -> bool {
    match rights {
        Some(rights) => rights.changed().await,
        None => std::future::pending().await,
    }
}
