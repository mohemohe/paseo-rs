use super::{TunnelError, TunnelService};
use crate::router::SessionContext;
use paseo_protocol::{
    SessionOutboundMessage as Out, TunnelExposureChangedPayload, TunnelExposureCloseRequestPayload,
    TunnelExposureCloseResponsePayload, TunnelExposureOpenRequestPayload,
    TunnelExposureOpenResponsePayload, TunnelExposuresListRequestPayload,
    TunnelExposuresListResponsePayload, TunnelProvidersListResponsePayload,
};
use tokio::sync::mpsc;

impl TunnelService {
    pub(crate) async fn providers_list(&self, ctx: &SessionContext, request_id: String) {
        ctx.send_session(Out::TunnelProvidersListResponse {
            payload: Box::new(TunnelProvidersListResponsePayload {
                request_id,
                providers: self.providers().await,
            }),
        })
        .await;
    }

    pub(crate) async fn exposures_list(
        &self,
        ctx: &SessionContext,
        p: TunnelExposuresListRequestPayload,
    ) {
        let mut exposures = None;
        let mut subscription_id = None;
        let mut start_observer = None;
        if p.observe == Some(true) {
            let ids = match ctx.begin_subscription(&p.request_id, None) {
                Ok(ids) => ids,
                Err(message) => {
                    ctx.send_rpc_error(
                        p.request_id,
                        Some("tunnel.exposures.list.request".into()),
                        message,
                        Some("tunnel_error".into()),
                    )
                    .await;
                    return;
                }
            };
            let outbound = ctx.subscription_outbound(&ids.id);
            let id = ids.response_id.clone();
            subscription_id = Some(id.clone());
            let key = ids.id.clone();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut disconnect = ctx.disconnect_watch();
            // Buffer updates until the initial snapshot is in the session queue.
            let (start, ready) = tokio::sync::oneshot::channel();
            start_observer = Some(start);
            let observers = self.0.clone();
            let observer_id = key.clone();
            let task = tokio::spawn(async move {
                if ready.await.is_ok() {
                    loop {
                        let exposure = tokio::select! {
                            _ = disconnect.wait_for(|v| *v) => break,
                            item = rx.recv() => match item {
                                Some(item) => item,
                                None => break,
                            }
                        };
                        if !outbound
                            .send_session(Out::TunnelExposureChanged {
                                payload: Box::new(TunnelExposureChangedPayload {
                                    subscription_id: id.clone(),
                                    exposure,
                                }),
                            })
                            .await
                        {
                            break;
                        }
                    }
                }
                observers.lock().unwrap().observers.remove(&observer_id);
            });
            let state = self.0.clone();
            let release_id = key.clone();
            let displaced = ctx.register_subscription_with_publish(
                "tunnel.exposures",
                ids,
                Box::new(move || {
                    Box::pin(async move {
                        task.abort();
                        state.lock().unwrap().observers.remove(&release_id);
                    })
                }),
                || {
                    let mut state = self.0.lock().unwrap();
                    state.observers.insert(key, tx);
                    exposures = Some(state.list());
                },
            );
            for release in displaced {
                release().await;
            }
        }
        let sent = ctx
            .send_session(Out::TunnelExposuresListResponse {
                payload: Box::new(TunnelExposuresListResponsePayload {
                    request_id: p.request_id,
                    exposures: exposures.unwrap_or_else(|| self.list()),
                    subscription_id,
                }),
            })
            .await;
        if let (true, Some(start)) = (sent, start_observer) {
            let _ = start.send(());
        }
    }

    pub(crate) async fn exposure_open(
        &self,
        ctx: &SessionContext,
        p: TunnelExposureOpenRequestPayload,
    ) {
        let request_id = p.request_id.clone();
        let (_, permissions) = ctx.host_identity();
        let mut disconnect = ctx.disconnect_watch();
        let result = tokio::select! {
            _ = disconnect.wait_for(|v| *v) => Err(TunnelError::aborted()),
            result = self.open_for(p, &permissions) => result,
        };
        match result {
            Ok(exposure) => {
                ctx.send_session(Out::TunnelExposureOpenResponse {
                    payload: Box::new(TunnelExposureOpenResponsePayload {
                        request_id,
                        exposure,
                    }),
                })
                .await
            }
            Err(e) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("tunnel.exposure.open.request".into()),
                    e.message,
                    Some(e.code.into()),
                )
                .await
            }
        };
    }

    pub(crate) async fn exposure_close(
        &self,
        ctx: &SessionContext,
        p: TunnelExposureCloseRequestPayload,
    ) {
        let closed = self.close(&p.exposure_id).await;
        ctx.send_session(Out::TunnelExposureCloseResponse {
            payload: Box::new(TunnelExposureCloseResponsePayload {
                request_id: p.request_id,
                exposure_id: p.exposure_id,
                closed,
            }),
        })
        .await;
    }
}
