//! Sources for daemon-wide non-agent events, including legacy sessions
//! that receive project updates or plugin statuses implicitly.
//! Subscriptions include checkout, project, provider snapshot and usage updates.
//!
//! Upstream emits a subscribed event once per event subscription that selects
//! it, tagged with that subscription's id for modern (owned-subscription)
//! sources (`SessionDelivery` `tagForSource`). A source only receives an
//! event its effective permissions allow (upstream
//! `requiredPermissionForOutbound`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use paseo_protocol::{
    DaemonPermission, OtherStatusPayload, SessionEventSubscription, SessionOutboundMessage,
};
use serde_json::Value;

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
            .map(|ctx| (ctx, selected(ctx, event)))
            .filter(|(_, tags)| !tags.is_empty())
            .map(|(ctx, tags)| (ctx.clone(), tags))
            .collect()
    }

    /// Deliver one status per matching subscription, preserving legacy untagged delivery.
    pub(super) async fn announce_status(
        &self,
        event: SessionEventSubscription,
        payload: OtherStatusPayload,
    ) {
        for (ctx, tags) in self.recipients(event) {
            for tag in tags {
                let mut payload = payload.clone();
                if let Some(tag) = tag {
                    payload
                        .fields
                        .insert("subscriptionId".to_owned(), Value::String(tag));
                }
                ctx.send_session(SessionOutboundMessage::OtherStatus {
                    payload: Box::new(payload),
                })
                .await;
            }
        }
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
        | SessionEventSubscription::ProjectUpdate
        | SessionEventSubscription::PluginNotification
        | SessionEventSubscription::TerminalAttentionRequired => &[DaemonPermission::WorkspaceRead],
        SessionEventSubscription::ProvidersSnapshotUpdate => DAEMON_READ_OR_HUB_EXECUTE,
        _ => &[DaemonPermission::DaemonRead],
    }
}

pub(super) fn event_allowed(ctx: &SessionContext, event: SessionEventSubscription) -> bool {
    (event != SessionEventSubscription::PluginNotification || ctx.plugin_id.is_none())
        && ctx.has_any_permission(required_permission(event))
}

/// The `subscriptionId` of each copy of `event` that one source gets.
pub(super) fn selected(
    ctx: &SessionContext,
    event: SessionEventSubscription,
) -> Vec<Option<String>> {
    if !event_allowed(ctx, event) {
        return Vec::new();
    }
    let subscriptions = ctx.event_subscriptions_for(event);
    if subscriptions.is_empty() {
        return implicit(ctx, event).then_some(None).into_iter().collect();
    }
    let tags = subscriptions.iter();
    tags.map(|response_id| ctx.owned_frame_tag(response_id))
        .collect()
}

fn implicit(ctx: &SessionContext, event: SessionEventSubscription) -> bool {
    match event {
        SessionEventSubscription::ProvidersSnapshotUpdate => {
            ctx.receives_implicit_provider_updates()
        }
        SessionEventSubscription::ProjectUpdate => ctx.receives_implicit_project_updates(),
        // Upstream legacyWantsEvent defaults to true for these statuses,
        // even when a legacy client advertises explicit_event_subscriptions.
        SessionEventSubscription::StatusServerInfo
        | SessionEventSubscription::StatusDaemonConfigChanged
        | SessionEventSubscription::StatusPluginCatalogChanged
        | SessionEventSubscription::StatusPluginSettingsChanged => !ctx.owned_subscriptions(),
        SessionEventSubscription::CheckoutStatusUpdate => ctx.receives_implicit_checkout_updates(),
        _ => false,
    }
}
