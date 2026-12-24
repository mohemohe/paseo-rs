//! The MCP Server's requests from a Paseo client. A client grants at most what it holds itself.
use paseo_protocol::{
    DaemonPermission, McpServerAccessChangedPayload, McpServerAccessListResponsePayload,
    McpServerApprovalCodesCreateResponsePayload, McpServerApprovalsDecideResponsePayload,
    McpServerConfigureResponsePayload, McpServerCredentialsRevokeResponsePayload,
    McpServerDecision, McpServerGetStatusResponsePayload, McpServerObserveRequestPayload,
    McpServerStatusChangedPayload, McpServerTokensCreateResponsePayload, SessionInboundMessage,
    SessionOutboundMessage as Out,
};
use tokio::sync::oneshot;

use super::{McpServer, McpServerError};
use crate::router::{SessionContext, inbound_message_type};

/// What a client can follow.
#[derive(Clone, Copy)]
enum Topic {
    Status,
    Access,
}

impl Topic {
    fn family(self) -> &'static str {
        match self {
            Self::Status => "mcp_server.status",
            Self::Access => "mcp_server.access",
        }
    }

    fn readers(self) -> &'static [DaemonPermission] {
        match self {
            Self::Status => &[DaemonPermission::DaemonRead, DaemonPermission::TunnelManage],
            Self::Access => &[DaemonPermission::AccessManage],
        }
    }
}

impl McpServer {
    pub(crate) async fn handle(&self, ctx: &SessionContext, request: SessionInboundMessage) {
        let request_type = inbound_message_type(&request);
        let (_, grantor) = ctx.host_identity();
        let (request_id, result) = match request {
            SessionInboundMessage::McpServerGetStatus(payload) => {
                let id = payload.request_id.clone();
                (id, self.read(ctx, Topic::Status, *payload).await)
            }
            SessionInboundMessage::McpServerAccessList(payload) => {
                let id = payload.request_id.clone();
                (id, self.read(ctx, Topic::Access, *payload).await)
            }
            SessionInboundMessage::McpServerConfigure(payload) => {
                let payload = *payload;
                let request_id = payload.request_id;
                let result = self.configure(payload.patch, grantor).await;
                let answer = result.map(|status| Out::McpServerConfigureResponse {
                    payload: Box::new(McpServerConfigureResponsePayload {
                        request_id: request_id.clone(),
                        status,
                    }),
                });
                (request_id, answer.map(Some))
            }
            SessionInboundMessage::McpServerTokensCreate(payload) => {
                let payload = *payload;
                let request_id = payload.request_id;
                let result = self.create_token(
                    &payload.label,
                    &payload.permissions,
                    payload.expires_at.as_deref(),
                    &grantor,
                );
                let answer = result.map(|(credential, token)| Out::McpServerTokensCreateResponse {
                    payload: Box::new(McpServerTokensCreateResponsePayload {
                        request_id: request_id.clone(),
                        credential,
                        token,
                    }),
                });
                (request_id, answer.map(Some))
            }
            SessionInboundMessage::McpServerCredentialsRevoke(payload) => {
                let payload = *payload;
                let request_id = payload.request_id;
                let answer = self.revoke(&payload.credential_id).map(|revoked| {
                    Out::McpServerCredentialsRevokeResponse {
                        payload: Box::new(McpServerCredentialsRevokeResponsePayload {
                            request_id: request_id.clone(),
                            credential_id: payload.credential_id,
                            revoked,
                        }),
                    }
                });
                (request_id, answer.map(Some))
            }
            SessionInboundMessage::McpServerApprovalsDecide(payload) => {
                let payload = *payload;
                let request_id = payload.request_id;
                let permissions = match payload.decision {
                    McpServerDecision::Deny => Ok(None),
                    McpServerDecision::Approve => payload.permissions.map(Some).ok_or_else(|| {
                        McpServerError::new("invalid_config", "Choose what the app may do.")
                    }),
                };
                let answer = permissions
                    .and_then(|permissions| {
                        self.decide(&payload.approval_id, permissions, &grantor)
                    })
                    .map(|()| Out::McpServerApprovalsDecideResponse {
                        payload: Box::new(McpServerApprovalsDecideResponsePayload {
                            request_id: request_id.clone(),
                            approval_id: payload.approval_id,
                        }),
                    });
                (request_id, answer.map(Some))
            }
            SessionInboundMessage::McpServerApprovalCodesCreate(payload) => {
                let payload = *payload;
                let request_id = payload.request_id;
                let result = self
                    .create_approval_code(payload.permissions, &grantor)
                    .await;
                let answer =
                    result.map(
                        |(code, expires_at)| Out::McpServerApprovalCodesCreateResponse {
                            payload: Box::new(McpServerApprovalCodesCreateResponsePayload {
                                request_id: request_id.clone(),
                                code,
                                expires_at,
                            }),
                        },
                    );
                (request_id, answer.map(Some))
            }
            _ => return,
        };
        match result {
            Ok(Some(answer)) => {
                ctx.send_session(answer).await;
            }
            Ok(None) => {}
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some(request_type.into()),
                    error.message,
                    Some(error.code.into()),
                )
                .await;
            }
        }
    }

    /// Answers with the current value and, with `observe`, follows its changes.
    async fn read(
        &self,
        ctx: &SessionContext,
        topic: Topic,
        request: McpServerObserveRequestPayload,
    ) -> Result<Option<Out>, McpServerError> {
        let request_id = request.request_id;
        if request.observe != Some(true) {
            return self.response(topic, request_id, None).await.map(Some);
        }
        let ids = ctx
            .begin_subscription(&request_id, None)
            .map_err(|message| McpServerError::from(message.to_owned()))?;
        let mut changes = match topic {
            Topic::Status => self.0.status_changes.subscribe(),
            Topic::Access => self.0.access_changes.subscribe(),
        };
        let subscription_id = ids.response_id.clone();
        let outbound = ctx.subscription_outbound(&ids.id);
        let mut disconnect = ctx.disconnect_watch();
        let (start, ready) = oneshot::channel::<()>();
        let (server, session, id) = (self.clone(), ctx.clone(), subscription_id.clone());
        let task = tokio::spawn(async move {
            // Changes wait until the first answer is on its way.
            if ready.await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    _ = disconnect.wait_for(|gone| *gone) => return,
                    changed = changes.changed() => if changed.is_err() { return },
                }
                if !session.has_any_permission(topic.readers()) {
                    continue;
                }
                let Ok(change) = server.change(topic, id.clone()).await else {
                    continue;
                };
                if !outbound.send_session(change).await {
                    return;
                }
            }
        });
        let displaced = ctx.register_subscription_with_publish(
            topic.family(),
            ids,
            Box::new(move || Box::pin(async move { task.abort() })),
            || {},
        );
        for release in displaced {
            release().await;
        }
        let answer = self
            .response(topic, request_id, Some(subscription_id))
            .await?;
        if ctx.send_session(answer).await {
            let _ = start.send(());
        }
        Ok(None)
    }

    async fn response(
        &self,
        topic: Topic,
        request_id: String,
        subscription_id: Option<String>,
    ) -> Result<Out, McpServerError> {
        Ok(match topic {
            Topic::Status => Out::McpServerGetStatusResponse {
                payload: Box::new(McpServerGetStatusResponsePayload {
                    request_id,
                    status: self.status().await,
                    subscription_id,
                }),
            },
            Topic::Access => Out::McpServerAccessListResponse {
                payload: Box::new(McpServerAccessListResponsePayload {
                    request_id,
                    access: self.access()?,
                    subscription_id,
                }),
            },
        })
    }

    async fn change(&self, topic: Topic, subscription_id: String) -> Result<Out, McpServerError> {
        Ok(match topic {
            Topic::Status => Out::McpServerStatusChanged {
                payload: Box::new(McpServerStatusChangedPayload {
                    subscription_id,
                    status: self.status().await,
                }),
            },
            Topic::Access => Out::McpServerAccessChanged {
                payload: Box::new(McpServerAccessChangedPayload {
                    subscription_id,
                    access: self.access()?,
                }),
            },
        })
    }
}
