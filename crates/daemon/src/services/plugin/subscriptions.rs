use std::sync::Arc;

use paseo_plugin_runtime::{PluginHostEvent, PluginOutput};
use paseo_protocol::binary_frames::encode_plugin_event_frame;
use paseo_protocol::{
    PluginRpcClosedPayload, PluginRpcEventPayload, PluginRpcSubscribeRequestPayload,
    PluginRpcSubscribeResponsePayload, SessionOutboundMessage,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use super::{OperationError, PluginService, protocol_output, rpc_input};
use crate::router::{OwnedSubscriptionIds, PLUGIN_RPC, SessionContext};
use crate::services::access::grant::Needs;

const MAX_QUEUED_BYTES: usize = 16 * 1024 * 1024;
const MAX_QUEUED_EVENTS: usize = 1024;

type QueuedEvent = (PluginHostEvent, Option<OwnedSemaphorePermit>);

/// One producer per subscription (the supervisor or fallback JS thread).
/// Keep a slot for the terminal event even when delivery is stalled.
pub(super) struct Events {
    tx: mpsc::Sender<QueuedEvent>,
    budget: Arc<Semaphore>,
    byte_limit: usize,
}

impl Events {
    pub(super) fn channel(bytes: usize) -> (Self, mpsc::Receiver<QueuedEvent>) {
        let (tx, rx) = mpsc::channel(MAX_QUEUED_EVENTS + 1);
        (
            Self {
                tx,
                budget: Arc::new(Semaphore::new(bytes)),
                byte_limit: bytes,
            },
            rx,
        )
    }

    /// An error tells the producer to immediately release the worker route.
    pub(super) fn send(&self, event: PluginHostEvent) -> Result<(), ()> {
        if self.budget.is_closed() {
            // The JS thread can still push until it processes the release.
            return Ok(());
        }
        let PluginHostEvent::SubscriptionEvent {
            subscription_id,
            event: ref output,
        } = event
        else {
            return self.tx.try_send((event, None)).map_err(|_| ());
        };
        let bytes = match output {
            PluginOutput::Binary(bytes) => bytes.len(),
            PluginOutput::Json(value) => serde_json::to_vec(value).map_or(usize::MAX, |v| v.len()),
        };
        // The byte limit bounds backlog. A single event can exceed it,
        // consuming the entire budget until dequeued.
        let capacity = self.tx.capacity();
        let bytes = if capacity == self.tx.max_capacity() {
            bytes.min(self.byte_limit)
        } else {
            bytes
        };
        if capacity > 1
            && let Ok(size) = u32::try_from(bytes)
            && let Ok(permit) = self.budget.clone().try_acquire_many_owned(size)
        {
            return self.tx.try_send((event, Some(permit))).map_err(|_| ());
        }

        self.budget.close();
        let closed = PluginHostEvent::SubscriptionClosed {
            subscription_id,
            error: Some("Plugin subscription event queue limit exceeded".into()),
        };
        let _ = self.tx.try_send((closed, None));
        Err(())
    }
}

/// Dropping a cancelled setup or a registered owner releases the worker once.
pub(super) struct SubscriptionRelease(Option<Box<dyn FnOnce() + Send>>);

impl SubscriptionRelease {
    pub(super) fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
}

impl Drop for SubscriptionRelease {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

impl PluginService {
    pub(super) async fn subscribe_plugin_rpc(
        &self,
        ctx: &SessionContext,
        request: PluginRpcSubscribeRequestPayload,
    ) -> Result<(), OperationError> {
        let ids = ctx
            .begin_subscription(&request.request_id, None)
            .map_err(OperationError::upstream)?;
        let (events, receiver) = Events::channel(MAX_QUEUED_BYTES);
        let release = self
            .runtime
            .subscribe(
                request.plugin_id.as_str(),
                request.method.as_str(),
                rpc_input(request.input),
                Some(ctx.clone()),
                events,
            )
            .await
            .map_err(OperationError::upstream)?;

        let displaced = ctx.register_subscription(
            PLUGIN_RPC,
            ids.clone(),
            Box::new(move || {
                drop(release);
                Box::pin(std::future::ready(()))
            }),
        );
        for previous in displaced {
            previous().await;
        }
        let (plugin_id, method) = (request.plugin_id.as_str(), request.method.as_str());
        if let Some(permissions) = self.runtime.call_permissions(plugin_id, method, true) {
            let place = None;
            ctx.hold_subscription_to(&ids.id, Needs { permissions, place });
        }
        let ctx = ctx.clone();
        tokio::spawn(async move {
            deliver_subscription(
                &ctx,
                &ids,
                request.request_id,
                request.plugin_id.as_str(),
                receiver,
            )
            .await;
            if let Some(release) = ctx.take_subscription_release(&ids.id) {
                release().await;
            }
        });
        Ok(())
    }
}

async fn deliver_subscription(
    ctx: &SessionContext,
    ids: &OwnedSubscriptionIds,
    request_id: String,
    plugin_id: &str,
    mut events: mpsc::Receiver<QueuedEvent>,
) {
    // A handler can push during setup. One task enqueues the response before
    // draining its FIFO, and the same ownership check gates text and binary.
    let outbound = ctx.subscription_outbound(&ids.id);
    let response = SessionOutboundMessage::PluginRpcSubscribeResponse {
        payload: Box::new(PluginRpcSubscribeResponsePayload {
            request_id,
            subscription_id: ids.response_id.clone(),
        }),
    };
    if !outbound.send_session(response).await {
        return;
    }

    let mut disconnect = ctx.disconnect_watch();
    let error = loop {
        let message = tokio::select! {
            _ = disconnect.wait_for(|closed| *closed) => return,
            event = events.recv() => event,
        };
        let event = match message.map(|(event, _permit)| event) {
            Some(PluginHostEvent::SubscriptionEvent { event, .. }) => event,
            Some(PluginHostEvent::SubscriptionClosed { error, .. }) => break error,
            // The supervisor drops all routes when a child exits. They must
            // never follow it into the next generation.
            _ => break Some(format!("Plugin process exited: {plugin_id}")),
        };
        let sent = match event {
            PluginOutput::Json(value) => {
                outbound
                    .send_session(SessionOutboundMessage::PluginRpcEvent {
                        payload: Box::new(PluginRpcEventPayload {
                            subscription_id: ids.response_id.clone(),
                            event: protocol_output(value),
                        }),
                    })
                    .await
            }
            PluginOutput::Binary(bytes) => {
                // v0.20.3 gates invoke results on plugin_binary_payloads.
                // Subscription events only require a binary transport.
                match encode_plugin_event_frame(&ids.response_id, &bytes) {
                    Ok(frame) => outbound.send_binary_and_wait(frame).await,
                    Err(error) => break Some(error.to_owned()),
                }
            }
        };
        if !sent {
            return;
        }
    };
    outbound
        .send_session(SessionOutboundMessage::PluginRpcClosed {
            payload: Box::new(PluginRpcClosedPayload {
                subscription_id: ids.response_id.clone(),
                error,
            }),
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_event_is_allowed_only_on_an_empty_queue() {
        let (sink, mut events) = Events::channel(2);
        let push = |bytes| {
            sink.send(PluginHostEvent::SubscriptionEvent {
                subscription_id: 1,
                event: PluginOutput::Binary(vec![0; bytes]),
            })
        };
        push(3).unwrap();
        assert!(matches!(
            events.try_recv().unwrap().0,
            PluginHostEvent::SubscriptionEvent { .. }
        ));
        push(3).unwrap();
        assert!(push(1).is_err());
        assert!(matches!(
            events.try_recv().unwrap().0,
            PluginHostEvent::SubscriptionEvent { .. }
        ));
        assert!(matches!(
            events.try_recv().unwrap().0,
            PluginHostEvent::SubscriptionClosed { .. }
        ));
    }
}
