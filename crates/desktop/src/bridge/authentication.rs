//! The connection behind a provider's account section: it follows the sources and one sign-in of
//! a host, and sends what the person does. A sign-in belongs to the host, so closing the section
//! does not end it.
use super::*;
use crate::state::{AuthAsk, AuthCommand, AuthEvent, AuthFailure, AuthReply};
use paseo_client::ClientError;
use paseo_protocol::{
    AuthenticationAttemptRequestPayload, AuthenticationInputRequestPayload,
    AuthenticationListSourcesRequestPayload, AuthenticationSourceRequestPayload,
    AuthenticationStartRequestPayload, SessionInboundMessage as Request,
    SessionOutboundMessage as Response,
};

/// How long a host that hung up rests before it is tried again.
const RETRY: Duration = Duration::from_secs(5);
/// How long a closed section waits for the host to name the sign-in it started.
const LINGER: Duration = Duration::from_secs(30);

type Asks = tokio_mpsc::UnboundedReceiver<AuthAsk>;

/// The section that is open. Opening another one closes it.
#[derive(Default)]
pub(super) struct Account(Option<tokio_mpsc::UnboundedSender<AuthAsk>>);

impl Account {
    pub(super) fn close(&mut self) {
        self.0 = None;
    }

    pub(super) fn handle(
        &mut self,
        command: AuthCommand,
        tasks: &mut JoinSet<()>,
        connector: &ComposerConnector,
        events: &Sender<BridgeEvent>,
        waker: &BridgeWaker,
    ) {
        match command {
            AuthCommand::Close => self.close(),
            AuthCommand::Ask(ask) => {
                if let Some(asks) = &self.0 {
                    let _ = asks.send(ask);
                }
            }
            AuthCommand::Open {
                view,
                server_id,
                attempt,
            } => {
                let (sender, asks) = tokio_mpsc::unbounded_channel();
                self.0 = Some(sender);
                let session = Session {
                    connector: connector.clone(),
                    events: events.clone(),
                    waker: waker.clone(),
                    view,
                    server_id,
                    observed: attempt,
                };
                tasks.spawn(session.run(asks));
            }
        }
    }
}

struct Session {
    connector: ComposerConnector,
    events: Sender<BridgeEvent>,
    waker: BridgeWaker,
    view: u64,
    server_id: String,
    /// The sign-in the section shows.
    observed: Option<String>,
}

/// The requests a connection has not answered yet.
#[derive(Default)]
struct Waiting {
    sources: String,
    attempt: Option<(String, String)>,
    asks: HashMap<String, AuthAsk>,
}

fn failed(ask: &AuthAsk, failure: AuthFailure) -> Option<AuthReply> {
    Some(match ask {
        AuthAsk::Observe(_) => return None,
        AuthAsk::Start { .. } => AuthReply::Started(Err(failure)),
        AuthAsk::Input { prompt_id, .. } => AuthReply::Answered(prompt_id.clone(), Err(failure)),
        AuthAsk::Cancel(_) => AuthReply::Cancelled(Err(failure)),
        AuthAsk::Disconnect(_) => AuthReply::Disconnected(Err(failure)),
        AuthAsk::Revoke(_) => AuthReply::Revoked(Err(failure)),
    })
}

/// Only what the host itself says is told apart. The messages of plugins can hold secrets.
fn failure(error: &ClientError) -> AuthFailure {
    let ClientError::Rpc { message, .. } = error else {
        return AuthFailure::Unknown;
    };
    if message.contains("Authentication is finishing") {
        AuthFailure::Finishing
    } else if message.contains("Authentication was revoked, but the local login") {
        AuthFailure::LoginLeft
    } else {
        AuthFailure::Unknown
    }
}

impl Session {
    fn emit(&self, event: AuthEvent) -> bool {
        let event = BridgeEvent::Authentication {
            view: self.view,
            server_id: self.server_id.clone(),
            event,
        };
        emit(&self.events, &self.waker, event)
    }

    fn refuse(&self, ask: &AuthAsk, failure: AuthFailure) {
        if let Some(reply) = failed(ask, failure) {
            self.emit(AuthEvent::Reply(reply));
        }
    }

    async fn run(mut self, mut asks: Asks) {
        loop {
            let connector = self.connector.clone();
            let server_id = self.server_id.clone();
            let connecting = host_dedicated_client(&connector, &server_id);
            let Some(client) = self.unless_closed(&mut asks, connecting).await else {
                return;
            };
            if let Ok(client) = client {
                if !self.follow(client, &mut asks).await {
                    return;
                }
                self.emit(AuthEvent::Online(false));
            }
            let rest = time::sleep(RETRY);
            if self.unless_closed(&mut asks, rest).await.is_none() {
                return;
            }
        }
    }

    /// Waits without a connection. `None` when the section closed.
    async fn unless_closed<T>(
        &mut self,
        asks: &mut Asks,
        work: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                done = &mut work => return Some(done),
                ask = asks.recv() => match ask? {
                    AuthAsk::Observe(attempt) => self.observed = Some(attempt),
                    ask => self.refuse(&ask, AuthFailure::Unknown),
                },
            }
        }
    }

    fn request(&mut self, request_id: &str, ask: &AuthAsk) -> Request {
        let request_id = request_id.to_owned();
        let attempt = |attempt_id: &String| {
            Box::new(AuthenticationAttemptRequestPayload {
                request_id: request_id.clone(),
                attempt_id: attempt_id.clone(),
            })
        };
        let source = |source_id: &String| {
            Box::new(AuthenticationSourceRequestPayload {
                request_id: request_id.clone(),
                source_id: source_id.clone(),
            })
        };
        match ask {
            AuthAsk::Observe(id) => Request::AuthenticationObserveAttempt(attempt(id)),
            AuthAsk::Cancel(id) => Request::AuthenticationCancel(attempt(id)),
            AuthAsk::Disconnect(id) => Request::AuthenticationDisconnect(source(id)),
            AuthAsk::Revoke(id) => Request::AuthenticationRevoke(source(id)),
            AuthAsk::Start {
                source_id,
                method_id,
            } => Request::AuthenticationStart(Box::new(AuthenticationStartRequestPayload {
                request_id,
                source_id: source_id.clone(),
                method_id: method_id.clone(),
                // A host elsewhere cannot open a page for the person.
                is_local_client: (!self.connector.reaches_locally(&self.server_id))
                    .then_some(false),
            })),
            AuthAsk::Input {
                attempt_id,
                prompt_id,
                value,
            } => Request::AuthenticationInput(Box::new(AuthenticationInputRequestPayload {
                request_id,
                attempt_id: attempt_id.clone(),
                prompt_id: prompt_id.clone(),
                value: value.clone(),
            })),
        }
    }

    async fn send(
        &mut self,
        client: &mut DaemonClient,
        waiting: &mut Waiting,
        ask: AuthAsk,
    ) -> bool {
        let request_id = new_request_id();
        let request = self.request(&request_id, &ask);
        if let AuthAsk::Observe(attempt) = ask {
            self.observed = Some(attempt.clone());
            waiting.attempt = Some((request_id, attempt));
        } else {
            waiting.asks.insert(request_id, ask);
        }
        client.send(request).await.is_ok()
    }

    /// Returns whether to connect again.
    async fn follow(&mut self, mut client: DaemonClient, asks: &mut Asks) -> bool {
        let mut waiting = Waiting {
            sources: new_request_id(),
            ..Waiting::default()
        };
        let sources =
            Request::AuthenticationListSources(Box::new(AuthenticationListSourcesRequestPayload {
                request_id: waiting.sources.clone(),
                subscribe: Some(true),
            }));
        let mut open = client.send(sources).await.is_ok();
        if let Some(attempt) = self.observed.clone() {
            let ask = AuthAsk::Observe(attempt);
            open = open && self.send(&mut client, &mut waiting, ask).await;
        }
        if open && !self.emit(AuthEvent::Online(true)) {
            return false;
        }
        let mut closed = false;
        let mut deadline = std::pin::pin!(time::sleep(LINGER));
        while open {
            tokio::select! {
                ask = asks.recv(), if !closed => match ask {
                    Some(ask) => open = self.send(&mut client, &mut waiting, ask).await,
                    None => {
                        closed = true;
                        deadline.as_mut().reset(time::Instant::now() + LINGER);
                    }
                },
                () = &mut deadline, if closed => break,
                message = client.next_session_message() => {
                    open = !matches!(
                        message,
                        Err(ref error) if !matches!(
                            error,
                            ClientError::Rpc { .. } | ClientError::InvalidResponse { .. }
                        )
                    );
                    if let Some(event) = self.read(&mut waiting, message)
                        && !self.emit(event)
                    {
                        return false;
                    }
                }
            }
            let starting = |ask: &AuthAsk| matches!(ask, AuthAsk::Start { .. });
            if closed && !waiting.asks.values().any(starting) {
                break;
            }
        }
        for ask in waiting.asks.values() {
            self.refuse(ask, AuthFailure::Unknown);
        }
        !closed
    }

    /// What a message says about the account, if it is about that.
    fn read(
        &self,
        waiting: &mut Waiting,
        message: Result<Response, ClientError>,
    ) -> Option<AuthEvent> {
        let observed = |id: &str| self.observed.as_deref() == Some(id);
        let reply = match message {
            Ok(Response::AuthenticationListSourcesResponse { payload }) => {
                return Some(AuthEvent::Sources(Some(payload.sources)));
            }
            Ok(Response::AuthenticationSourcesUpdate { payload }) => {
                return Some(AuthEvent::Sources(Some(payload.sources)));
            }
            Ok(Response::AuthenticationObserveAttemptResponse { payload }) => {
                return observed(&payload.attempt.id)
                    .then(|| AuthEvent::Attempt(Box::new(payload.attempt)));
            }
            Ok(Response::AuthenticationAttemptUpdate { payload }) => {
                return observed(&payload.attempt.id)
                    .then(|| AuthEvent::Attempt(Box::new(payload.attempt)));
            }
            Ok(Response::AuthenticationStartResponse { payload }) => {
                waiting.asks.remove(&payload.request_id)?;
                AuthReply::Started(Ok(Box::new(payload.attempt)))
            }
            Ok(Response::AuthenticationInputResponse { payload }) => {
                let Some(AuthAsk::Input { prompt_id, .. }) =
                    waiting.asks.remove(&payload.request_id)
                else {
                    return None;
                };
                AuthReply::Answered(prompt_id, Ok(Box::new(payload.attempt)))
            }
            Ok(Response::AuthenticationCancelResponse { payload }) => {
                waiting.asks.remove(&payload.request_id)?;
                AuthReply::Cancelled(Ok((payload.outcome, Box::new(payload.attempt))))
            }
            Ok(Response::AuthenticationDisconnectResponse { payload }) => {
                waiting.asks.remove(&payload.request_id)?;
                AuthReply::Disconnected(Ok(()))
            }
            Ok(Response::AuthenticationRevokeResponse { payload }) => {
                waiting.asks.remove(&payload.request_id)?;
                AuthReply::Revoked(Ok(()))
            }
            Err(
                ref error @ (ClientError::Rpc { ref request_id, .. }
                | ClientError::InvalidResponse { ref request_id, .. }),
            ) => {
                if *request_id == waiting.sources {
                    return Some(AuthEvent::Sources(None));
                }
                let lost = waiting.attempt.take_if(|(id, _)| id == request_id);
                if let Some((_, attempt)) = lost {
                    return Some(AuthEvent::AttemptLost(attempt));
                }
                failed(&waiting.asks.remove(request_id)?, failure(error))?
            }
            _ => return None,
        };
        Some(AuthEvent::Reply(reply))
    }
}
