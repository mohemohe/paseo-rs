//! Files read, written and watched by the file panels of client plugins (`addFilePanel`).
//!
//! All of them share one connection to the displayed host, opened on first use. A watch survives
//! a lost connection: the watcher hears the current version again and compares it with its own.
use super::plugin_timelines::{RECONNECT_DELAY, next_message};
use super::*;
use paseo_client::ClientError;
use paseo_plugin_ui::{HostCompletion, PluginFileRequest, PluginFileTarget, RpcEventSink};
use paseo_protocol::{FileContentEncoding, FileVersion};
use serde_json::json;

pub(crate) enum PluginFileCommand {
    /// A failure is answered with `{error}`, whose message the panel shows.
    Request {
        request: PluginFileRequest,
        completion: HostCompletion<Result<RpcOutput, HostCallError>>,
    },
    Watch {
        operation_id: u64,
        target: PluginFileTarget,
        events: RpcEventSink,
    },
    Cancel {
        operation_id: u64,
    },
}

struct Watch {
    target: PluginFileTarget,
    events: RpcEventSink,
    ready: bool,
    /// This connection's subscription.
    subscription: Option<String>,
}

impl Watch {
    fn send(&self, version: &FileVersion) {
        let version = serde_json::to_value(version).ok();
        self.events
            .send(RpcSubscriptionEvent::Event(RpcOutput::Json(version)));
    }
}

struct Files {
    connector: ComposerConnector,
    client: Option<DaemonClient>,
    watches: BTreeMap<u64, Watch>,
}

pub(super) fn spawn(
    connector: ComposerConnector,
) -> tokio_mpsc::UnboundedSender<PluginFileCommand> {
    let (sender, commands) = tokio_mpsc::unbounded_channel();
    let files = Files {
        connector,
        client: None,
        watches: BTreeMap::new(),
    };
    tokio::spawn(files.run(commands));
    sender
}

impl Files {
    async fn run(mut self, mut commands: tokio_mpsc::UnboundedReceiver<PluginFileCommand>) {
        loop {
            let waiting = self.client.is_none() && !self.watches.is_empty();
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(command) => self.handle(command).await,
                    None => break,
                },
                message = next_message(&mut self.client) => match message {
                    Ok(message) => self.deliver(message),
                    // An answer to a request nobody waits for any more.
                    Err(ClientError::Rpc { .. } | ClientError::InvalidResponse { .. }) => {}
                    Err(_) => self.disconnect(),
                },
                _ = time::sleep(RECONNECT_DELAY), if waiting => {
                    if self.connect().await.is_ok() {
                        self.subscribe_missing().await;
                    }
                }
            }
        }
        if let Some(client) = self.client.take() {
            client.close().await;
        }
    }

    async fn handle(&mut self, command: PluginFileCommand) {
        match command {
            PluginFileCommand::Request {
                request,
                completion,
            } => {
                let output = self.request(request).await;
                completion.complete(Ok(
                    output.unwrap_or_else(|error| RpcOutput::Json(Some(json!({ "error": error }))))
                ));
            }
            PluginFileCommand::Watch {
                operation_id,
                target,
                events,
            } => {
                let watch = Watch {
                    target,
                    events,
                    ready: false,
                    subscription: None,
                };
                self.watches.insert(operation_id, watch);
                if self.client.is_some() || self.connect().await.is_ok() {
                    self.subscribe_missing().await;
                }
            }
            PluginFileCommand::Cancel { operation_id } => {
                let Some(watch) = self.watches.remove(&operation_id) else {
                    return;
                };
                if let (Some(client), Some(id)) = (&mut self.client, &watch.subscription)
                    && client.fs_file_unsubscribe(id).await.is_err()
                    && client.is_closed()
                {
                    self.disconnect();
                }
                watch.events.send(RpcSubscriptionEvent::Closed(None));
            }
        }
    }

    async fn connect(&mut self) -> Result<(), String> {
        let client = self.connector.connect_displayed().await;
        self.client = Some(client.map_err(|error| client_error_parts(Lang::En, error).1)?);
        Ok(())
    }

    fn disconnect(&mut self) {
        self.client = None;
        for watch in self.watches.values_mut() {
            watch.subscription = None;
        }
    }

    async fn subscribe_missing(&mut self) {
        let missing: Vec<u64> = self
            .watches
            .iter()
            .filter(|(_, watch)| watch.subscription.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in missing {
            let (Some(client), Some(watch)) = (&mut self.client, self.watches.get_mut(&id)) else {
                return;
            };
            let requested = (!client.owned_subscriptions()).then(new_request_id);
            let PluginFileTarget { cwd, path } = &watch.target;
            match client.fs_file_subscribe(cwd, path, requested).await {
                Ok(response) => {
                    watch.subscription = Some(response.subscription_id);
                    if !std::mem::replace(&mut watch.ready, true) {
                        watch.events.send(RpcSubscriptionEvent::Ready);
                    }
                    watch.send(&response.initial);
                }
                Err(ClientError::Rpc { message, .. }) => {
                    watch
                        .events
                        .send(RpcSubscriptionEvent::Closed(Some(message)));
                    self.watches.remove(&id);
                }
                Err(_) => return self.disconnect(),
            }
        }
    }

    async fn request(&mut self, request: PluginFileRequest) -> Result<RpcOutput, String> {
        if self.client.is_none() {
            self.connect().await?;
            self.subscribe_missing().await;
        }
        let client = self
            .client
            .as_mut()
            .ok_or("The daemon connection was lost")?;
        let result = match request {
            PluginFileRequest::Read { target } => client
                .read_file_bytes(&target.cwd, &target.path, None)
                .await
                .map(|file| RpcOutput::File {
                    stat: json!({
                        "size": file.size,
                        "modifiedAt": file.modified_at,
                        "revision": file.revision,
                    }),
                    bytes: file.bytes,
                }),
            PluginFileRequest::Write {
                target,
                content,
                base64,
                expected_modified_at,
                expected_revision,
            } => client
                .fs_file_write(
                    &target.cwd,
                    &target.path,
                    content,
                    base64.then_some(FileContentEncoding::Base64),
                    &expected_modified_at,
                    expected_revision,
                )
                .await
                .map(|response| RpcOutput::Json(serde_json::to_value(response.result).ok())),
        };
        if result.is_err() && client.is_closed() {
            self.disconnect();
        }
        result.map_err(|error| client_error_parts(Lang::En, error).1)
    }

    fn deliver(&self, message: SessionOutboundMessage) {
        let SessionOutboundMessage::FsFileUpdate { payload } = message else {
            return;
        };
        let mut watches = self.watches.values();
        if let Some(watch) =
            watches.find(|watch| watch.subscription.as_ref() == Some(&payload.subscription_id))
        {
            watch.send(&payload.version);
        }
    }
}
