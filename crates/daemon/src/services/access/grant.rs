//! What a session may do, and what is left of its subscriptions when that changes (upstream
//! `Session.setPermissions` and `SessionDelivery.releaseDisallowed`).
use paseo_protocol::DaemonPermission;
use serde_json::Value;
use tokio::sync::watch;

use crate::router::{
    ACCOUNT_PERMISSIONS, DAEMON_READ_OR_HUB_EXECUTE, WORKSPACE_READ_OR_HUB_EXECUTE,
};

/// The permissions of a session before its limits.
#[derive(Debug)]
pub(crate) struct Grant {
    /// What the daemon offers and the client asked for.
    ceiling: Vec<DaemonPermission>,
    account: watch::Sender<Vec<DaemonPermission>>,
}

impl Grant {
    pub(crate) fn new(ceiling: Vec<DaemonPermission>, account: Vec<DaemonPermission>) -> Self {
        Self {
            ceiling,
            account: watch::Sender::new(account),
        }
    }

    pub(crate) fn holds(&self, permission: &DaemonPermission) -> bool {
        self.ceiling.contains(permission) && self.account.borrow().contains(permission)
    }

    pub(crate) fn permissions(&self) -> Vec<DaemonPermission> {
        let mut permissions = self.ceiling.clone();
        let account = self.account.borrow();
        permissions.retain(|permission| account.contains(permission));
        permissions
    }

    /// The account changed.
    pub(crate) fn set_account(&self, permissions: Vec<DaemonPermission>) {
        self.account.send_replace(permissions);
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Vec<DaemonPermission>> {
        self.account.subscribe()
    }
}

/// What a subscription needs for as long as it lasts.
#[derive(Clone, Debug)]
pub(crate) struct Needs {
    /// One of them, unless there are none.
    pub(crate) permissions: Vec<DaemonPermission>,
    /// A request for the place it watches, which has to be in scope.
    pub(crate) place: Option<Value>,
}

impl Needs {
    /// For watching a place whose events are held back while a permission is missing.
    pub(crate) fn scope(request: Value) -> Self {
        Self {
            permissions: Vec::new(),
            place: Some(request),
        }
    }

    /// For watching a place through binary frames, which nobody holds back.
    pub(crate) fn place(request: Value) -> Self {
        Self {
            permissions: vec![DaemonPermission::WorkspaceRead],
            place: Some(request),
        }
    }
}

/// One of these is needed to hear of an event (the events of upstream `OUTBOUND_PERMISSION`).
/// `None` for replies, which the request was allowed to get, and for events whose senders look
/// themselves.
pub(super) fn event_permissions(kind: &str) -> Option<&'static [DaemonPermission]> {
    use DaemonPermission::{
        AccessManage, DaemonManage, DaemonRead, HubExecute, TunnelManage, WorkspaceManage,
        WorkspaceRead, WorkspaceWrite,
    };
    Some(match kind {
        "access.accounts.changed" | "plugin.rpc.closed" | "plugin.rpc.event" => ACCOUNT_PERMISSIONS,
        "hosts.changed"
        | "authentication.sources.update"
        | "provider.installation.update.cleared"
        | "provider.installation.update.progress"
        | "usage.list_reports.update" => &[DaemonRead],
        "mcp_server.status.changed" | "tunnel.exposure.changed" => &[DaemonRead, TunnelManage],
        "daemon.clients.changed" | "mcp_server.access.changed" => &[AccessManage],
        "authentication.attempt.update" | "daemon.update.progress" => &[DaemonManage],
        "providers_snapshot_update" => DAEMON_READ_OR_HUB_EXECUTE,
        "agent.create.update" | "agent_permission_resolved" => &[WorkspaceWrite, HubExecute],
        "browser.automation.execute.request" => &[WorkspaceWrite],
        "workspace.create.update" => &[WorkspaceManage],
        "activity_log"
        | "agent.archive.update"
        | "agent.background_work.update"
        | "agent.provider_subagents.update"
        | "agent.queue.update"
        | "checkout_diff_update"
        | "checkout_status_update"
        | "fs.file.update"
        | "plugin.notification"
        | "project.update"
        | "script_status_update"
        | "terminal_attention_required"
        | "terminal_stream_exit"
        | "terminals_changed"
        | "workspace.label.update"
        | "workspace_setup_progress" => &[WorkspaceRead],
        "agent.timeline.replacement"
        | "agent.timeline.rewind"
        | "agent_archived"
        | "agent_attention_required"
        | "agent_deleted"
        | "agent_permission_request"
        | "agent_status"
        | "agent_stream"
        | "agent_update"
        | "workspace.archive.update"
        | "workspace_update" => WORKSPACE_READ_OR_HUB_EXECUTE,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ceiling_outlasts_the_account() {
        use DaemonPermission::{DaemonRead, WorkspaceRead, WorkspaceWrite};
        let grant = Grant::new(vec![DaemonRead, WorkspaceRead], vec![WorkspaceRead]);
        assert_eq!(grant.permissions(), [WorkspaceRead]);
        assert!(!grant.holds(&DaemonRead));
        grant.set_account(vec![DaemonRead, WorkspaceWrite]);
        assert_eq!(grant.permissions(), [DaemonRead]);
        assert!(!grant.holds(&WorkspaceWrite));
    }
}
