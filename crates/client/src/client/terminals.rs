//! Workspace terminals (upstream `packages/client/src/daemon-client-core.ts`, "Terminals", and
//! `terminal-stream-router.ts`).
//!
//! Terminal bytes arrive in binary frames tagged with the slot a `subscribe_terminal_response`
//! assigned. A client queues them only after [`DaemonClient::subscribe_terminal`]; the caller
//! drains them with [`DaemonClient::take_terminal_frames`] and maps slots to terminals with a
//! [`TerminalStreamRouter`].

use std::collections::{HashMap, VecDeque};

use paseo_protocol::binary_frames::{
    TerminalReplayMetadata, TerminalStreamOpcode, decode_terminal_replay_metadata,
    decode_terminal_stream_frame,
};
use paseo_protocol::{
    CreateTerminalRequestPayload, CreateTerminalResponsePayload, KillTerminalRequestPayload,
    KillTerminalResponsePayload, RenameTerminalRequestPayload, RenameTerminalResponsePayload,
    SessionInboundMessage, SessionOutboundMessage, SubscribeTerminalRequestPayload,
    SubscribeTerminalResponsePayload, SubscribeTerminalsRequestPayload, TerminalClientMessage,
    TerminalDefaultColors, TerminalInputPayload, TerminalRestoreOptions, TerminalsChangedPayload,
    UnsubscribeTerminalRequestPayload, UnsubscribeTerminalsRequestPayload,
};

use super::{ClientError, DaemonClient, new_request_id};

/// One terminal stream frame received on this connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalStreamChunk {
    pub opcode: TerminalStreamOpcode,
    pub slot: u8,
    pub payload: Vec<u8>,
}

/// Upstream `TerminalReplayEvent` and the `output` stream event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalStreamEvent {
    Output(Vec<u8>),
    /// Starts a replay. Chunked replays carry the size the bytes were captured at; a single
    /// `Restore` frame (older hosts) carries none.
    ReplayBegin(Option<TerminalReplayMetadata>),
    ReplayData(Vec<u8>),
    ReplayEnd,
}

/// Maps the slots of accepted terminal subscriptions to their terminals (upstream
/// `TerminalStreamRouter`). Frames on unknown slots, input and resize echoes, snapshots and
/// malformed replay metadata are dropped, as upstream's router drops them.
#[derive(Clone, Debug, Default)]
pub struct TerminalStreamRouter {
    slots: HashMap<u8, String>,
}

impl TerminalStreamRouter {
    pub fn attach(&mut self, slot: u8, terminal_id: impl Into<String>) {
        self.slots.insert(slot, terminal_id.into());
    }

    /// Detaches `terminal_id` from whichever slot carries it.
    pub fn detach(&mut self, terminal_id: &str) {
        self.slots.retain(|_, id| id != terminal_id);
    }

    pub fn clear(&mut self) {
        self.slots.clear();
    }

    pub fn terminal(&self, slot: u8) -> Option<&str> {
        self.slots.get(&slot).map(String::as_str)
    }

    pub fn route(&self, chunk: TerminalStreamChunk) -> Vec<(String, TerminalStreamEvent)> {
        let Some(terminal_id) = self.slots.get(&chunk.slot) else {
            return Vec::new();
        };
        let events = match chunk.opcode {
            TerminalStreamOpcode::Output => vec![TerminalStreamEvent::Output(chunk.payload)],
            // COMPAT(terminalSingleRestore): one frame stands for a whole replay.
            TerminalStreamOpcode::Restore => vec![
                TerminalStreamEvent::ReplayBegin(None),
                TerminalStreamEvent::ReplayData(chunk.payload),
                TerminalStreamEvent::ReplayEnd,
            ],
            TerminalStreamOpcode::ReplayBegin => {
                match decode_terminal_replay_metadata(&chunk.payload) {
                    Some(metadata) => vec![TerminalStreamEvent::ReplayBegin(Some(metadata))],
                    None => Vec::new(),
                }
            }
            TerminalStreamOpcode::ReplayData => {
                vec![TerminalStreamEvent::ReplayData(chunk.payload)]
            }
            TerminalStreamOpcode::ReplayEnd => vec![TerminalStreamEvent::ReplayEnd],
            TerminalStreamOpcode::Input
            | TerminalStreamOpcode::Resize
            | TerminalStreamOpcode::Snapshot => Vec::new(),
        };
        events
            .into_iter()
            .map(|event| (terminal_id.clone(), event))
            .collect()
    }
}

/// Where a terminal is created and what it runs (`create_terminal_request`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreateTerminalOptions {
    pub cwd: String,
    pub workspace_id: Option<String>,
    pub name: Option<String>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub default_colors: Option<TerminalDefaultColors>,
    pub size: Option<paseo_protocol::TerminalSize>,
}

/// An accepted `subscribe_terminals_request`: the initial list, and the id to release it with
/// on a host that owns subscriptions (`None` on a legacy host, whose updates are untagged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedTerminals {
    pub subscription_id: Option<String>,
    pub snapshot: TerminalsChangedPayload,
}

impl DaemonClient {
    /// Whether the host takes `subscribe_terminal_request.restore` (upstream
    /// `features["terminal-restore-modes"]`); older hosts replay their own way.
    pub fn supports_terminal_restore_modes(&self) -> bool {
        super::server_feature(&self.server_info, "terminal-restore-modes")
    }

    /// Queues terminal stream frames from now on, for [`Self::take_terminal_frames`].
    fn accept_terminal_frames(&mut self) {
        self.terminal_frames.get_or_insert_with(VecDeque::new);
    }

    /// Queues `bytes` when it is a terminal stream frame and terminal frames are accepted.
    pub(super) fn queue_terminal_frame(&mut self, bytes: &[u8]) -> bool {
        let Some(frames) = &mut self.terminal_frames else {
            return false;
        };
        let Some(frame) = decode_terminal_stream_frame(bytes) else {
            return false;
        };
        frames.push_back(TerminalStreamChunk {
            opcode: frame.opcode,
            slot: frame.slot,
            payload: frame.payload.to_vec(),
        });
        true
    }

    /// The terminal stream frames received since the last call, oldest first.
    pub fn take_terminal_frames(&mut self) -> Vec<TerminalStreamChunk> {
        self.terminal_frames
            .as_mut()
            .map(|frames| frames.drain(..).collect())
            .unwrap_or_default()
    }

    /// `create_terminal_request`. A failed spawn comes back as the payload's `error` with no
    /// terminal.
    pub async fn create_terminal(
        &mut self,
        options: CreateTerminalOptions,
    ) -> Result<CreateTerminalResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::CreateTerminal(Box::new(CreateTerminalRequestPayload {
                cwd: options.cwd,
                workspace_id: options.workspace_id,
                name: options.name,
                agent_id: None,
                command: options.command,
                args: options.args,
                default_colors: options.default_colors,
                size: options.size,
                request_id: request_id.clone(),
            }));
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::CreateTerminalResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected create_terminal_response")),
        }
    }

    /// Subscribes to a workspace's terminal list, or without a `cwd` to the whole host's (upstream
    /// `observeTerminals`). Later `terminals_changed` frames arrive through [`Self::next_frame`].
    pub async fn observe_terminals(
        &mut self,
        cwd: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<ObservedTerminals, ClientError> {
        if cwd.is_none() && !super::server_feature(&self.server_info, "terminalCollection") {
            return Err(ClientError::Rpc {
                request_id: String::new(),
                request_type: None,
                message: "Update the host to list terminals across workspaces.".into(),
                code: None,
            });
        }
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::SubscribeTerminals(Box::new(SubscribeTerminalsRequestPayload {
                request_id: Some(request_id.clone()),
                cwd: cwd.map(str::to_owned),
                workspace_id: workspace_id.map(str::to_owned),
            }));
        let SessionOutboundMessage::TerminalsChanged { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol("expected terminals_changed"));
        };
        let subscription_id = self.accept_subscription_id(payload.subscription_id.as_deref())?;
        Ok(ObservedTerminals {
            subscription_id,
            snapshot: *payload,
        })
    }

    /// Ends a [`Self::observe_terminals`] subscription.
    pub async fn unobserve_terminals(
        &mut self,
        subscription_id: Option<&str>,
        cwd: &str,
        workspace_id: Option<&str>,
    ) -> Result<(), ClientError> {
        if let Some(id) = subscription_id {
            return self.release_subscription(id).await;
        }
        self.send(SessionInboundMessage::UnsubscribeTerminals(Box::new(
            UnsubscribeTerminalsRequestPayload {
                cwd: Some(cwd.to_owned()),
                workspace_id: workspace_id.map(str::to_owned),
            },
        )))
        .await
    }

    /// `subscribe_terminal_request`. A successful response names the slot the terminal's
    /// frames use; frames are queued for [`Self::take_terminal_frames`] from then on.
    pub async fn subscribe_terminal(
        &mut self,
        terminal_id: &str,
        restore: Option<TerminalRestoreOptions>,
    ) -> Result<SubscribeTerminalResponsePayload, ClientError> {
        self.accept_terminal_frames();
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::SubscribeTerminal(Box::new(SubscribeTerminalRequestPayload {
                terminal_id: terminal_id.to_owned(),
                request_id: request_id.clone(),
                restore,
            }));
        let SessionOutboundMessage::SubscribeTerminalResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected subscribe_terminal_response",
            ));
        };
        if let SubscribeTerminalResponsePayload::Success(success) = payload.as_ref() {
            self.accept_subscription_id(success.subscription_id.as_deref())?;
        }
        Ok(*payload)
    }

    /// Ends a terminal stream: releases its owned subscription, or on a legacy host sends
    /// `unsubscribe_terminal_request`.
    pub async fn unsubscribe_terminal(
        &mut self,
        terminal_id: &str,
        subscription_id: Option<&str>,
    ) -> Result<(), ClientError> {
        if let Some(id) = subscription_id {
            return self.release_subscription(id).await;
        }
        self.send(SessionInboundMessage::UnsubscribeTerminal(Box::new(
            UnsubscribeTerminalRequestPayload {
                terminal_id: terminal_id.to_owned(),
            },
        )))
        .await
    }

    /// `terminal_input`: typed bytes, a resize or a palette; nothing answers it.
    pub async fn send_terminal_input(
        &mut self,
        terminal_id: &str,
        message: TerminalClientMessage,
    ) -> Result<(), ClientError> {
        self.send(SessionInboundMessage::TerminalInput(Box::new(
            TerminalInputPayload {
                terminal_id: terminal_id.to_owned(),
                message,
            },
        )))
        .await
    }

    /// `terminal.rename.request`.
    pub async fn rename_terminal(
        &mut self,
        terminal_id: &str,
        title: &str,
    ) -> Result<RenameTerminalResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message =
            SessionInboundMessage::RenameTerminal(Box::new(RenameTerminalRequestPayload {
                terminal_id: terminal_id.to_owned(),
                title: title.to_owned(),
                request_id: request_id.clone(),
            }));
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::RenameTerminalResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected terminal.rename.response")),
        }
    }

    /// `kill_terminal_request`.
    pub async fn kill_terminal(
        &mut self,
        terminal_id: &str,
    ) -> Result<KillTerminalResponsePayload, ClientError> {
        let request_id = new_request_id();
        let message = SessionInboundMessage::KillTerminal(Box::new(KillTerminalRequestPayload {
            terminal_id: terminal_id.to_owned(),
            request_id: request_id.clone(),
        }));
        match self.request(message, &request_id).await? {
            SessionOutboundMessage::KillTerminalResponse { payload } => Ok(*payload),
            _ => Err(ClientError::protocol("expected kill_terminal_response")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::binary_frames::encode_terminal_replay_metadata;

    fn chunk(opcode: TerminalStreamOpcode, slot: u8, payload: &[u8]) -> TerminalStreamChunk {
        TerminalStreamChunk {
            opcode,
            slot,
            payload: payload.to_vec(),
        }
    }

    /// Creates, sizes, streams, types into and kills a terminal on a running upstream daemon:
    /// `PASEO_RS_TERMINAL_INTEROP_LISTEN` (a disposable daemon, never port 6767) and
    /// `PASEO_RS_TERMINAL_INTEROP_CWD`.
    #[tokio::test]
    #[ignore = "needs a disposable upstream daemon"]
    async fn upstream_terminal_round_trip() {
        use std::time::Duration;
        let Ok(listen) = std::env::var("PASEO_RS_TERMINAL_INTEROP_LISTEN") else {
            return;
        };
        assert!(!listen.ends_with(":6767"), "refusing the default daemon");
        let cwd = std::env::var("PASEO_RS_TERMINAL_INTEROP_CWD").expect("terminal cwd");
        let home = tempfile::tempdir().unwrap();
        let identity = crate::ClientIdentity::new(
            paseo_protocol::ClientType::Browser,
            "desktop",
            "0.0.0",
            "terminal-interop-client-id",
        );
        let mut client =
            DaemonClient::connect(&listen, home.path(), Duration::from_secs(5), &identity)
                .await
                .unwrap();
        let observed = client.observe_terminals(Some(&cwd), None).await.unwrap();
        let created = client
            .create_terminal(CreateTerminalOptions {
                cwd: cwd.clone(),
                ..CreateTerminalOptions::default()
            })
            .await
            .unwrap();
        let terminal = created.terminal.into_option().expect("created terminal");
        client
            .send_terminal_input(
                &terminal.id,
                TerminalClientMessage::Resize {
                    rows: 20,
                    cols: 70,
                    intent: Some(paseo_protocol::TerminalSizeIntent::Claim),
                },
            )
            .await
            .unwrap();
        let restore = client
            .supports_terminal_restore_modes()
            .then_some(TerminalRestoreOptions {
                mode: paseo_protocol::TerminalRestoreMode::VisibleSnapshot,
                scrollback_lines: Some(10_000),
                size: None,
            });
        let SubscribeTerminalResponsePayload::Success(success) = client
            .subscribe_terminal(&terminal.id, restore)
            .await
            .unwrap()
        else {
            panic!("subscribe failed");
        };
        let mut router = TerminalStreamRouter::default();
        router.attach(success.slot, terminal.id.clone());
        client
            .send_terminal_input(
                &terminal.id,
                TerminalClientMessage::Input {
                    data: "echo paseo-$((40+2))\r".into(),
                },
            )
            .await
            .unwrap();
        let mut output = Vec::new();
        let mut replay_size = None;
        let mut listed = false;
        tokio::time::timeout(Duration::from_secs(15), async {
            while !(listed && String::from_utf8_lossy(&output).contains("paseo-42")) {
                if let Some(paseo_protocol::WSOutboundMessage::Session {
                    message: SessionOutboundMessage::TerminalsChanged { payload },
                }) = client.next_frame().await.unwrap()
                    && payload.subscription_id == observed.subscription_id
                {
                    listed |= payload.terminals.iter().any(|t| t.id == terminal.id);
                }
                for chunk in client.take_terminal_frames() {
                    for (_, event) in router.route(chunk) {
                        match event {
                            TerminalStreamEvent::ReplayBegin(Some(metadata)) => {
                                replay_size = Some((metadata.rows, metadata.cols));
                            }
                            TerminalStreamEvent::Output(bytes)
                            | TerminalStreamEvent::ReplayData(bytes) => output.extend(bytes),
                            _ => {}
                        }
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no echo: {:?}", String::from_utf8_lossy(&output)));
        eprintln!("replay size {replay_size:?}, slot {}", success.slot);
        if let Some(size) = replay_size {
            assert_eq!(size, (20, 70));
        }
        let killed = client.kill_terminal(&terminal.id).await.unwrap();
        assert!(killed.success);
        client
            .unobserve_terminals(observed.subscription_id.as_deref(), &cwd, None)
            .await
            .unwrap();
    }

    #[test]
    fn router_delivers_frames_by_slot_and_expands_single_restores() {
        let mut router = TerminalStreamRouter::default();
        router.attach(3, "term-a");
        router.attach(4, "term-b");
        let metadata = TerminalReplayMetadata {
            rows: 30,
            cols: 100,
            retained_history_lines: 2,
        };
        let begin = encode_terminal_replay_metadata(&metadata);
        assert_eq!(
            router.route(chunk(TerminalStreamOpcode::ReplayBegin, 3, &begin)),
            [(
                "term-a".to_owned(),
                TerminalStreamEvent::ReplayBegin(Some(metadata))
            )]
        );
        assert_eq!(
            router.route(chunk(TerminalStreamOpcode::Output, 4, b"hi")),
            [(
                "term-b".to_owned(),
                TerminalStreamEvent::Output(b"hi".to_vec())
            )]
        );
        assert_eq!(
            router.route(chunk(TerminalStreamOpcode::Restore, 4, b"screen")),
            [
                ("term-b".to_owned(), TerminalStreamEvent::ReplayBegin(None)),
                (
                    "term-b".to_owned(),
                    TerminalStreamEvent::ReplayData(b"screen".to_vec())
                ),
                ("term-b".to_owned(), TerminalStreamEvent::ReplayEnd),
            ]
        );
        assert_eq!(
            router.route(chunk(TerminalStreamOpcode::ReplayData, 3, b"x")),
            [(
                "term-a".to_owned(),
                TerminalStreamEvent::ReplayData(b"x".to_vec())
            )]
        );
        assert_eq!(
            router.route(chunk(TerminalStreamOpcode::ReplayEnd, 3, b"")),
            [("term-a".to_owned(), TerminalStreamEvent::ReplayEnd)]
        );
        // Unknown slots, echoes, snapshots and malformed metadata are dropped.
        for dropped in [
            chunk(TerminalStreamOpcode::Output, 9, b"lost"),
            chunk(TerminalStreamOpcode::Input, 3, b"a"),
            chunk(TerminalStreamOpcode::Resize, 3, br#"{"rows":1,"cols":1}"#),
            chunk(TerminalStreamOpcode::Snapshot, 3, b"{}"),
            chunk(TerminalStreamOpcode::ReplayBegin, 3, b"{}"),
        ] {
            assert!(router.route(dropped).is_empty());
        }
        router.detach("term-a");
        assert!(
            router
                .route(chunk(TerminalStreamOpcode::Output, 3, b"late"))
                .is_empty()
        );
        assert_eq!(router.terminal(4), Some("term-b"));
    }
}
