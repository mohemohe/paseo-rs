//! A host's MCP Server: its status, the tokens and sign-ins that reach it, and the sign-ins that
//! wait for the owner. The connection to the shown host follows its server. Every other host gets
//! a connection of its own, so that a sign-in there is noticed too.
use super::*;
use crate::state::{McpServerAnswer, McpServerAsk, McpServerPart};
use paseo_client::ClientError;
use paseo_protocol::{
    DaemonPermission, McpServerAccess, McpServerApprovalCodesCreateRequestPayload,
    McpServerApprovalsDecideRequestPayload, McpServerConfigureRequestPayload,
    McpServerCredentialsRevokeRequestPayload, McpServerDecision, McpServerObserveRequestPayload,
    McpServerTokensCreateRequestPayload, SessionInboundMessage as Request,
    SessionOutboundMessage as Response, TunnelProvidersListRequestPayload,
};

/// How long a host that hung up rests before it is tried again.
const RETRY: Duration = Duration::from_secs(5);

/// Follows the MCP Server of the host one connection leads to.
pub(super) struct Follow {
    server_id: String,
    status: String,
    access: Option<String>,
}

fn event(server_id: &str, part: McpServerPart) -> BridgeEvent {
    BridgeEvent::McpServer {
        server_id: server_id.to_owned(),
        part,
    }
}

impl Follow {
    /// What the host can do, and what follows it when it runs an MCP Server at all.
    pub(super) fn new(client: &DaemonClient) -> (BridgeEvent, Option<Self>) {
        let info = client.server_info();
        let server_id = info.server_id.as_str().to_owned();
        if !setup::supports(client, "mcpServer") {
            return (event(&server_id, McpServerPart::Missing), None);
        }
        // Only those who manage access may read who reaches the server.
        let manages = info
            .permissions
            .as_ref()
            .is_none_or(|held| held.contains(&DaemonPermission::AccessManage));
        let part = McpServerPart::Found {
            signs_in: setup::supports(client, "mcpServerOAuth"),
            manages,
        };
        let found = event(&server_id, part);
        let follow = Self {
            server_id,
            status: new_request_id(),
            access: manages.then(new_request_id),
        };
        (found, Some(follow))
    }

    pub(super) fn requests(&self) -> [Option<Request>; 2] {
        let observe = |request_id: &String| {
            Box::new(McpServerObserveRequestPayload {
                request_id: request_id.clone(),
                observe: Some(true),
            })
        };
        [
            Some(Request::McpServerGetStatus(observe(&self.status))),
            self.access
                .as_ref()
                .map(|id| Request::McpServerAccessList(observe(id))),
        ]
    }

    /// What a message says about the server, if it is about that.
    pub(super) fn read(&self, message: &Result<Response, ClientError>) -> Option<BridgeEvent> {
        let access = |access: &McpServerAccess| McpServerPart::Access(Ok(access.clone()));
        let part = match message {
            Ok(Response::McpServerGetStatusResponse { payload })
                if payload.request_id == self.status =>
            {
                McpServerPart::Status(Ok(payload.status.clone()))
            }
            Ok(Response::McpServerStatusChanged { payload }) => {
                McpServerPart::Status(Ok(payload.status.clone()))
            }
            Ok(Response::McpServerAccessListResponse { payload })
                if self.access.as_ref() == Some(&payload.request_id) =>
            {
                access(&payload.access)
            }
            Ok(Response::McpServerAccessChanged { payload }) => access(&payload.access),
            Err(
                error @ (ClientError::Rpc { request_id, .. }
                | ClientError::InvalidResponse { request_id, .. }),
            ) => {
                if *request_id == self.status {
                    McpServerPart::Status(Err(error.to_string()))
                } else if self.access.as_ref() == Some(request_id) {
                    McpServerPart::Access(Err(error.to_string()))
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        Some(event(&self.server_id, part))
    }
}

/// The hosts with a connection of their own.
#[derive(Default)]
pub(super) struct Watches(HashMap<String, tokio::task::AbortHandle>);

impl Watches {
    /// Follows exactly `hosts` from now on.
    pub(super) fn set(
        &mut self,
        hosts: Vec<String>,
        tasks: &mut JoinSet<()>,
        connector: &ComposerConnector,
        events: &Sender<BridgeEvent>,
        waker: &BridgeWaker,
    ) {
        self.0.retain(|host, task| {
            let wanted = hosts.contains(host);
            if !wanted {
                task.abort();
            }
            wanted && !task.is_finished()
        });
        for host in hosts {
            let watch = |host: &String| {
                let (connector, events) = (connector.clone(), events.clone());
                let (waker, host) = (waker.clone(), host.clone());
                tasks.spawn(async move { watch(&connector, &events, &waker, &host).await })
            };
            self.0.entry(host).or_insert_with_key(watch);
        }
    }
}

async fn watch(
    connector: &ComposerConnector,
    events: &Sender<BridgeEvent>,
    waker: &BridgeWaker,
    server_id: &str,
) {
    loop {
        if let Ok(mut client) = host_dedicated_client(connector, server_id).await {
            let (found, follow) = Follow::new(&client);
            emit(events, waker, found);
            let Some(follow) = follow else {
                client.close().await;
                return;
            };
            let mut open = true;
            for request in follow.requests().into_iter().flatten() {
                open = open && client.send(request).await.is_ok();
            }
            while open {
                let message = client.next_session_message().await;
                if let Some(event) = follow.read(&message)
                    && !emit(events, waker, event)
                {
                    return;
                }
                open = !matches!(
                    message,
                    Err(ref error) if !matches!(
                        error,
                        ClientError::Rpc { .. } | ClientError::InvalidResponse { .. }
                    )
                );
            }
        }
        time::sleep(RETRY).await;
    }
}

pub(super) fn answer(
    server_id: String,
    request_id: String,
    result: Result<McpServerAnswer, String>,
) -> BridgeEvent {
    BridgeEvent::McpServerAnswer {
        server_id,
        request_id,
        result,
    }
}

pub(super) async fn ask(
    connector: &ComposerConnector,
    server_id: String,
    request_id: String,
    ask: McpServerAsk,
) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let reply = client
            .request(request(&request_id, ask), &request_id)
            .await
            .map_err(|error| connected_host_error(connector.lang.get(), error));
        client.completed();
        Ok(match reply? {
            Response::McpServerConfigureResponse { payload } => {
                McpServerAnswer::Status(Box::new(payload.status))
            }
            Response::TunnelProvidersListResponse { payload } => {
                McpServerAnswer::Providers(payload.providers)
            }
            Response::McpServerTokensCreateResponse { payload } => {
                McpServerAnswer::Secret(payload.token)
            }
            Response::McpServerApprovalCodesCreateResponse { payload } => {
                McpServerAnswer::Secret(payload.code)
            }
            Response::McpServerCredentialsRevokeResponse { .. }
            | Response::McpServerApprovalsDecideResponse { .. } => McpServerAnswer::Done,
            _ => return Err("unexpected response from daemon".to_owned()),
        })
    }
    .await;
    answer(server_id, request_id, result)
}

fn request(request_id: &str, ask: McpServerAsk) -> Request {
    let request_id = request_id.to_owned();
    let decide = |approval_id, permissions: Option<Vec<DaemonPermission>>| {
        Request::McpServerApprovalsDecide(Box::new(McpServerApprovalsDecideRequestPayload {
            request_id: request_id.clone(),
            approval_id,
            decision: if permissions.is_some() {
                McpServerDecision::Approve
            } else {
                McpServerDecision::Deny
            },
            permissions,
        }))
    };
    match ask {
        McpServerAsk::Approve(id, preset) => decide(id, Some(preset.permissions().to_vec())),
        McpServerAsk::Deny(id) => decide(id, None),
        McpServerAsk::Configure(patch) => {
            Request::McpServerConfigure(Box::new(McpServerConfigureRequestPayload {
                request_id,
                patch: *patch,
            }))
        }
        McpServerAsk::Providers => {
            Request::TunnelProvidersList(Box::new(TunnelProvidersListRequestPayload { request_id }))
        }
        McpServerAsk::CreateToken(label, preset) => {
            Request::McpServerTokensCreate(Box::new(McpServerTokensCreateRequestPayload {
                request_id,
                label,
                permissions: preset.permissions().to_vec(),
                expires_at: None,
            }))
        }
        McpServerAsk::CreateCode(preset) => Request::McpServerApprovalCodesCreate(Box::new(
            McpServerApprovalCodesCreateRequestPayload {
                request_id,
                permissions: preset.permissions().to_vec(),
            },
        )),
        McpServerAsk::Revoke(credential_id) => Request::McpServerCredentialsRevoke(Box::new(
            McpServerCredentialsRevokeRequestPayload {
                request_id,
                credential_id,
            },
        )),
    }
}
