//! The authentication requests of a session.
use paseo_protocol::{
    AuthenticationAttemptResponsePayload, AuthenticationAttemptUpdatePayload,
    AuthenticationCancelResponsePayload, AuthenticationDoneResponsePayload,
    AuthenticationListSourcesResponsePayload, AuthenticationObserveAttemptResponsePayload,
    AuthenticationSourcesUpdatePayload, DaemonPermission, SessionInboundMessage as Request,
    SessionOutboundMessage as Response,
};
use tokio::sync::{mpsc, oneshot};

use super::{AuthenticationService, Result};
use crate::router::{SessionContext, inbound_message_type, inbound_request_id};
use crate::services::access::grant::Needs;

/// Sends updates to a subscriber from [`Self::start`] on, which is once it has its answer.
struct Subscription {
    id: String,
    started: oneshot::Sender<()>,
}

impl Subscription {
    async fn open<T: Send + 'static>(
        ctx: &SessionContext,
        request_id: &str,
        family: &str,
        permission: DaemonPermission,
        mut updates: mpsc::UnboundedReceiver<T>,
        message: impl Fn(String, T) -> Response + Send + 'static,
    ) -> Result<Self> {
        let ids = ctx.begin_subscription(request_id, None)?;
        let (key, id) = (ids.id.clone(), ids.response_id.clone());
        let outbound = ctx.subscription_outbound(&key);
        let mut disconnect = ctx.disconnect_watch();
        let (started, start) = oneshot::channel();
        let subscription_id = id.clone();
        let task = tokio::spawn(async move {
            if start.await.is_err() {
                return;
            }
            loop {
                let update = tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => return,
                    update = updates.recv() => update,
                };
                let Some(update) = update else { return };
                let message = message(subscription_id.clone(), update);
                if !outbound.send_session(message).await {
                    return;
                }
            }
        });
        let release = Box::new(move || -> crate::router::SubscriptionReleaseFuture {
            task.abort();
            Box::pin(async {})
        });
        for release in ctx.register_subscription(family, ids, release) {
            release().await;
        }
        let needs = Needs {
            permissions: vec![permission],
            place: None,
        };
        ctx.hold_subscription_to(&key, needs);
        Ok(Self { id, started })
    }

    fn start(self) {
        let _ = self.started.send(());
    }
}

/// Who may go on with an attempt: the same person on the same client, over any connection.
fn owner(ctx: &SessionContext) -> String {
    serde_json::json!([
        ctx.principal().account_id,
        ctx.known_client_id().unwrap_or_default()
    ])
    .to_string()
}

impl AuthenticationService {
    pub(crate) async fn handle(&self, ctx: &SessionContext, request: Request) {
        let kind = inbound_message_type(&request);
        let request_id = inbound_request_id(&request).unwrap_or_default().to_owned();
        if let Err(error) = self.execute(ctx, request).await {
            ctx.send_handler_error(request_id, kind, &error).await;
        }
    }

    async fn execute(&self, ctx: &SessionContext, request: Request) -> Result<()> {
        let owner = owner(ctx);
        let response = match request {
            Request::AuthenticationListSources(request) => {
                let mut subscription = None;
                if request.subscribe == Some(true) {
                    let service = self.clone();
                    let opened = Subscription::open(
                        ctx,
                        &request.request_id,
                        "authentication.sources",
                        DaemonPermission::DaemonRead,
                        self.changes(),
                        move |subscription_id, _| Response::AuthenticationSourcesUpdate {
                            payload: Box::new(AuthenticationSourcesUpdatePayload {
                                subscription_id,
                                sources: service.list(),
                            }),
                        },
                    );
                    subscription = Some(opened.await?);
                }
                ctx.send_session(Response::AuthenticationListSourcesResponse {
                    payload: Box::new(AuthenticationListSourcesResponsePayload {
                        request_id: request.request_id,
                        sources: self.list(),
                        subscription_id: subscription.as_ref().map(|own| own.id.clone()),
                    }),
                })
                .await;
                if let Some(subscription) = subscription {
                    subscription.start();
                }
                return Ok(());
            }
            Request::AuthenticationObserveAttempt(request) => {
                let (attempt, updates) = self.observe(&owner, &request.attempt_id)?;
                let subscription = Subscription::open(
                    ctx,
                    &request.request_id,
                    "authentication.attempt",
                    DaemonPermission::DaemonManage,
                    updates,
                    |subscription_id, attempt| Response::AuthenticationAttemptUpdate {
                        payload: Box::new(AuthenticationAttemptUpdatePayload {
                            subscription_id,
                            attempt,
                        }),
                    },
                )
                .await?;
                ctx.send_session(Response::AuthenticationObserveAttemptResponse {
                    payload: Box::new(AuthenticationObserveAttemptResponsePayload {
                        request_id: request.request_id,
                        attempt,
                        subscription_id: subscription.id.clone(),
                    }),
                })
                .await;
                subscription.start();
                return Ok(());
            }
            Request::AuthenticationStart(request) => {
                let local = ctx.local_client && request.is_local_client != Some(false);
                let attempt = self.start(&owner, &request.source_id, &request.method_id, local)?;
                Response::AuthenticationStartResponse {
                    payload: Box::new(AuthenticationAttemptResponsePayload {
                        request_id: request.request_id,
                        attempt,
                    }),
                }
            }
            Request::AuthenticationInput(request) => {
                let attempt = self.input(
                    &owner,
                    &request.attempt_id,
                    &request.prompt_id,
                    request.value,
                )?;
                Response::AuthenticationInputResponse {
                    payload: Box::new(AuthenticationAttemptResponsePayload {
                        request_id: request.request_id,
                        attempt,
                    }),
                }
            }
            Request::AuthenticationCancel(request) => {
                let (outcome, attempt) = self.cancel(&owner, &request.attempt_id)?;
                Response::AuthenticationCancelResponse {
                    payload: Box::new(AuthenticationCancelResponsePayload {
                        request_id: request.request_id,
                        attempt,
                        outcome,
                    }),
                }
            }
            Request::AuthenticationDisconnect(request) => {
                self.disconnect(&owner, &request.source_id, false).await?;
                Response::AuthenticationDisconnectResponse {
                    payload: Box::new(AuthenticationDoneResponsePayload {
                        request_id: request.request_id,
                    }),
                }
            }
            Request::AuthenticationRevoke(request) => {
                self.disconnect(&owner, &request.source_id, true).await?;
                Response::AuthenticationRevokeResponse {
                    payload: Box::new(AuthenticationDoneResponsePayload {
                        request_id: request.request_id,
                    }),
                }
            }
            _ => return Err("Authentication unavailable".into()),
        };
        ctx.send_session(response).await;
        Ok(())
    }
}
