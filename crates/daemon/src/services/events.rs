//! Sessions that own `session.events.set_subscription` subscriptions, for the
//! daemon-wide session events that are not agent events
//! (`checkout_status_update`, `project.update`, `providers_snapshot_update`,
//! `status.usage_report_changed`).
//!
//! Upstream emits a subscribed event once per event subscription that selects
//! it, tagged with that subscription's id for modern (owned-subscription)
//! sources (`SessionDelivery` `tagForSource`). A source only receives an
//! event its effective permissions allow (upstream
//! `requiredPermissionForOutbound`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use paseo_protocol::{DaemonPermission, SessionEventSubscription};

use crate::router::{DAEMON_READ_OR_HUB_EXECUTE, SessionContext};

#[derive(Default)]
pub(crate) struct EventSources {
    sources: Mutex<HashMap<u64, SessionContext>>,
}

impl EventSources {
    /// Remembers an implicit or explicitly subscribed source until it
    /// disconnects.
    pub(crate) fn register(self: &Arc<Self>, ctx: &SessionContext) {
        let connection_id = ctx.connection_id();
        let inserted = self
            .sources
            .lock()
            .expect("event sources mutex poisoned")
            .insert(connection_id, ctx.clone())
            .is_none();
        if !inserted {
            return;
        }
        let sources = Arc::downgrade(self);
        let mut disconnect = ctx.disconnect_watch();
        tokio::spawn(async move {
            let _ = disconnect.wait_for(|disconnected| *disconnected).await;
            if let Some(sources) = sources.upgrade() {
                sources
                    .sources
                    .lock()
                    .expect("event sources mutex poisoned")
                    .remove(&connection_id);
            }
        });
    }

    /// Every source implicitly or explicitly selecting `event`, with the
    /// `subscriptionId` each copy carries (`None` for legacy sources).
    pub(crate) fn recipients(
        &self,
        event: SessionEventSubscription,
    ) -> Vec<(SessionContext, Vec<Option<String>>)> {
        let sources = self.sources.lock().expect("event sources mutex poisoned");
        sources
            .values()
            .filter(|ctx| event_allowed(ctx, event))
            .filter_map(|ctx| {
                let subscriptions = ctx.event_subscriptions_for(event);
                if subscriptions.is_empty() {
                    return implicit(ctx, event).then(|| (ctx.clone(), vec![None]));
                }
                let tags = subscriptions
                    .iter()
                    .map(|response_id| ctx.owned_frame_tag(response_id))
                    .collect();
                Some((ctx.clone(), tags))
            })
            .collect()
    }

    /// Whether any source currently selects `event`.
    pub(crate) fn any_selects(&self, event: SessionEventSubscription) -> bool {
        self.sources
            .lock()
            .expect("event sources mutex poisoned")
            .values()
            .any(|ctx| {
                event_allowed(ctx, event)
                    && (implicit(ctx, event) || !ctx.event_subscriptions_for(event).is_empty())
            })
    }
}

/// Upstream `OUTBOUND_PERMISSION` for the events routed here:
/// `checkout_status_update` and `project.update` need `workspace.read`; the
/// `status` envelope (`status.usage_report_changed`) needs `daemon.read`.
fn required_permission(event: SessionEventSubscription) -> &'static [DaemonPermission] {
    match event {
        SessionEventSubscription::CheckoutStatusUpdate
        | SessionEventSubscription::ProjectUpdate => &[DaemonPermission::WorkspaceRead],
        SessionEventSubscription::ProvidersSnapshotUpdate => DAEMON_READ_OR_HUB_EXECUTE,
        _ => &[DaemonPermission::DaemonRead],
    }
}

fn event_allowed(ctx: &SessionContext, event: SessionEventSubscription) -> bool {
    ctx.has_any_permission(required_permission(event))
}

fn implicit(ctx: &SessionContext, event: SessionEventSubscription) -> bool {
    match event {
        SessionEventSubscription::ProvidersSnapshotUpdate => {
            ctx.receives_implicit_provider_updates()
        }
        SessionEventSubscription::ProjectUpdate => ctx.receives_implicit_project_updates(),
        SessionEventSubscription::CheckoutStatusUpdate => ctx.receives_implicit_checkout_updates(),
        _ => false,
    }
}
