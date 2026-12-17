//! Live timeline and session-event subscription for the displayed remote agent.
//!
//! One routed connection to the peer host stays open while an agent is shown. The timeline
//! subscription is accepted before the first tail read, so rows streamed during that read are
//! queued by the client and delivered afterwards without a gap (#546). When the connection
//! drops, the UI is told so it can fall back to periodic page reads, and the same target is
//! retried after a short delay; the reconnect reads a fresh tail to fill the missed rows.
use super::queue::QueueRequests;
use super::*;
use paseo_client::ClientError;
use paseo_protocol::{
    AgentStreamPayload, AttentionReason, SessionEventSubscription, SessionOutboundMessage,
};
use std::sync::Arc;

/// Session events the dedicated connection subscribes to for the watched agent.
const REMOTE_AGENT_EVENTS: [SessionEventSubscription; 3] = [
    SessionEventSubscription::AgentPermissionRequest,
    SessionEventSubscription::AgentPermissionResolved,
    SessionEventSubscription::AgentAttentionRequired,
];

const RECONNECT_DELAY: Duration = Duration::from_secs(3);

type Spawn = Box<
    dyn Fn(
            String,
            String,
            tokio_mpsc::UnboundedReceiver<BridgeCommand>,
        ) -> tokio::task::JoinHandle<()>
        + Send,
>;
type Emit = Arc<dyn Fn(BridgeEvent) + Send + Sync>;

struct Watch {
    server_id: String,
    agent_id: String,
    queue: tokio_mpsc::UnboundedSender<BridgeCommand>,
    task: tokio::task::JoinHandle<()>,
}

/// Keeps at most one live subscription task for the displayed remote agent.
pub(super) struct RemoteAgentLive {
    watch: Option<Watch>,
    spawn: Spawn,
}

impl RemoteAgentLive {
    pub(super) fn new(
        connector: ComposerConnector,
        events: Sender<BridgeEvent>,
        waker: BridgeWaker,
    ) -> Self {
        let emit: Emit = Arc::new(move |event| {
            let _ = emit(&events, &waker, event);
        });
        Self::with_spawner(Box::new(move |server_id, agent_id, commands| {
            let connector = connector.clone();
            let emit = emit.clone();
            tokio::spawn(run_watched(connector, server_id, agent_id, commands, emit))
        }))
    }

    fn with_spawner(spawn: Spawn) -> Self {
        Self { watch: None, spawn }
    }

    pub(super) fn watch(&mut self, server_id: String, agent_id: String) {
        if let Some(watch) = &self.watch
            && watch.server_id == server_id
            && watch.agent_id == agent_id
            && !watch.task.is_finished()
        {
            return;
        }
        self.unwatch();
        let (queue, commands) = tokio_mpsc::unbounded_channel();
        let task = (self.spawn)(server_id.clone(), agent_id.clone(), commands);
        self.watch = Some(Watch {
            server_id,
            agent_id,
            queue,
            task,
        });
    }

    /// Forwards a queue command for the watched remote agent to its live connection.
    pub(super) fn queue_command(&mut self, command: BridgeCommand) -> bool {
        let (server_id, agent_id) = match &command {
            BridgeCommand::SyncQueue {
                server_id: Some(server_id),
                agent_id,
            }
            | BridgeCommand::WithdrawQueued {
                server_id: Some(server_id),
                agent_id,
                ..
            }
            | BridgeCommand::PromoteQueued {
                server_id: Some(server_id),
                agent_id,
                ..
            } => (server_id, agent_id),
            _ => return false,
        };
        let Some(watch) = &self.watch else {
            return false;
        };
        if watch.task.is_finished() || watch.server_id != *server_id || watch.agent_id != *agent_id
        {
            return false;
        }
        watch.queue.send(command).is_ok()
    }

    pub(super) fn unwatch(&mut self) {
        if let Some(watch) = self.watch.take() {
            watch.task.abort();
        }
    }
}

impl Drop for RemoteAgentLive {
    fn drop(&mut self) {
        self.unwatch();
    }
}

enum Outcome {
    /// The host does not take the subscription; periodic page reads are the fallback.
    Unsupported(String),
    /// The connection ended (or could not be opened); retry the same target after a delay.
    Disconnected(String),
}

async fn run_watched(
    connector: ComposerConnector,
    server_id: String,
    agent_id: String,
    mut commands: tokio_mpsc::UnboundedReceiver<BridgeCommand>,
    emit: Emit,
) {
    let lang = connector.lang.get();
    let mut directory = remote_projection_directory(lang);
    loop {
        match serve_once(
            &connector,
            &server_id,
            &agent_id,
            &mut directory,
            &mut commands,
            &emit,
        )
        .await
        {
            Outcome::Unsupported(error) => {
                emit_live_ended(&server_id, &agent_id, error, &emit);
                return;
            }
            Outcome::Disconnected(error) => {
                emit_live_ended(&server_id, &agent_id, error, &emit);
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
        }
    }
}

fn emit_live_ended(server_id: &str, agent_id: &str, error: String, emit: &Emit) {
    emit(BridgeEvent::RemoteAgentLiveEnded {
        server_id: server_id.to_owned(),
        agent_id: agent_id.to_owned(),
        error,
    });
}

fn unsupported_message(lang: Lang) -> String {
    tr(
        lang,
        "このホストはリモートエージェントのライブ購読に対応していません",
    )
    .to_owned()
}

async fn serve_once(
    connector: &ComposerConnector,
    server_id: &str,
    agent_id: &str,
    directory: &mut DirectoryState,
    commands: &mut tokio_mpsc::UnboundedReceiver<BridgeCommand>,
    emit: &Emit,
) -> Outcome {
    let lang = connector.lang.get();
    let mut client = match host_client(connector, server_id).await {
        Ok(client) => client,
        Err(error) => return Outcome::Disconnected(error),
    };
    if client.server_info().server_id.as_str() != server_id {
        client.close().await;
        return Outcome::Disconnected(tr(lang, "接続先のホストが変更されました").into());
    }
    if !client.takes_timeline_subscriptions() {
        client.close().await;
        return Outcome::Unsupported(unsupported_message(lang));
    }
    let timeline_subscription = match client
        .observe_timeline_with_cursors(vec![agent_id.to_owned()], None)
        .await
    {
        Ok(Some(payload)) => payload.subscription_id,
        Ok(None) => {
            client.close().await;
            return Outcome::Unsupported(unsupported_message(lang));
        }
        Err(ClientError::Rpc { .. }) => {
            client.close().await;
            return Outcome::Unsupported(unsupported_message(lang));
        }
        Err(error) => {
            let message = connected_host_error(lang, error);
            client.close().await;
            return Outcome::Disconnected(message);
        }
    };
    let events_subscription = match client.observe_events(&REMOTE_AGENT_EVENTS, None).await {
        Ok(Some(observed)) => observed.subscription_id,
        Ok(None) => None,
        // A legacy host broadcasts session events implicitly.
        Err(ClientError::Rpc { .. }) => None,
        Err(error) => {
            let message = connected_host_error(lang, error);
            client.close().await;
            return Outcome::Disconnected(message);
        }
    };
    // The subscription is already active: any rows streamed while the tail is read are queued
    // on the client and handled after the page is emitted.
    let page = match remote_agent_page_on(&mut client, lang, agent_id, None, directory).await {
        Ok(page) => page,
        Err(error) => {
            client.close().await;
            return Outcome::Disconnected(error);
        }
    };
    emit(BridgeEvent::RemoteAgentLive {
        server_id: server_id.to_owned(),
        agent_id: agent_id.to_owned(),
        event: RemoteAgentLiveEvent::Page(page),
    });
    let queue_supported = client.supports_agent_message_queue();
    let mut queue = QueueRequests::for_host(connector.lang.clone(), server_id.to_owned());
    if queue_supported {
        let request = queue.subscribe(agent_id);
        if let Err(error) = client.send(request).await {
            let message = connected_host_error(lang, error);
            client.close().await;
            return Outcome::Disconnected(message);
        }
    }
    let mut commands_open = true;
    loop {
        enum Step {
            Command(Option<BridgeCommand>),
            Message(Result<SessionOutboundMessage, ClientError>),
        }
        let step = tokio::select! {
            biased;
            command = commands.recv(), if commands_open => Step::Command(command),
            message = client.next_session_message() => Step::Message(message),
        };
        let message = match step {
            Step::Command(Some(command)) => {
                if queue_supported
                    && let Err(error) = send_queue_command(&mut client, &mut queue, command).await
                {
                    let message = connected_host_error(lang, error);
                    client.close().await;
                    return Outcome::Disconnected(message);
                }
                continue;
            }
            Step::Command(None) => {
                commands_open = false;
                continue;
            }
            Step::Message(Ok(message)) => message,
            Step::Message(Err(error)) => {
                if let ClientError::Rpc { request_id, .. }
                | ClientError::InvalidResponse { request_id, .. } = &error
                    && let Some((agent_id, message_id)) = queue.reject(request_id)
                {
                    emit(BridgeEvent::QueueWithdrawalFailed {
                        server_id: Some(server_id.to_owned()),
                        agent_id,
                        message_id,
                        error: Some(error.to_string()),
                    });
                    continue;
                }
                let message = connected_host_error(lang, error);
                client.close().await;
                return Outcome::Disconnected(message);
            }
        };
        let mut releases = Vec::new();
        let queue_event = queue.reply(&message, &mut releases);
        let events = match handle_message(
            &mut client,
            lang,
            agent_id,
            directory,
            timeline_subscription.as_ref(),
            events_subscription.as_ref(),
            message,
        )
        .await
        {
            Ok(events) => events,
            Err(error) => {
                client.close().await;
                return Outcome::Disconnected(error);
            }
        };
        if let Some(event) = queue_event {
            emit(event);
        }
        for id in releases {
            let request_id = new_request_id();
            let release = paseo_client::subscription_release_request(&request_id, &id);
            if let Err(error) = client.send(release).await {
                let message = connected_host_error(lang, error);
                client.close().await;
                return Outcome::Disconnected(message);
            }
        }
        for event in events {
            emit(BridgeEvent::RemoteAgentLive {
                server_id: server_id.to_owned(),
                agent_id: agent_id.to_owned(),
                event,
            });
        }
    }
}

/// Sends one queue command on the live connection, resubscribing on a resync.
async fn send_queue_command(
    client: &mut DaemonClient,
    queue: &mut QueueRequests,
    command: BridgeCommand,
) -> Result<(), ClientError> {
    match command {
        BridgeCommand::SyncQueue { agent_id, .. } => {
            if let Some(id) = queue.release() {
                let request_id = new_request_id();
                let release = paseo_client::subscription_release_request(&request_id, &id);
                client.send(release).await?;
            }
            client.send(queue.subscribe(&agent_id)).await
        }
        command @ (BridgeCommand::WithdrawQueued { .. } | BridgeCommand::PromoteQueued { .. }) => {
            client.send(queue.action(command)).await
        }
        _ => Ok(()),
    }
}

fn routes(current: Option<&String>, received: Option<&String>) -> bool {
    match received {
        Some(id) => current == Some(id),
        None => true,
    }
}

fn attention_reason(reason: AttentionReason) -> String {
    match reason {
        AttentionReason::Finished => "finished",
        AttentionReason::Error => "error",
        AttentionReason::Permission => "permission",
    }
    .to_owned()
}

fn permission_workspace(directory: &DirectoryState, agent_id: &str) -> String {
    directory
        .agents
        .get(agent_id)
        .and_then(|record| record.snapshot.workspace_id.clone())
        .unwrap_or_default()
}

async fn handle_message(
    client: &mut DaemonClient,
    lang: Lang,
    agent_id: &str,
    directory: &mut DirectoryState,
    timeline_subscription: Option<&String>,
    events_subscription: Option<&String>,
    message: SessionOutboundMessage,
) -> Result<Vec<RemoteAgentLiveEvent>, String> {
    match message {
        SessionOutboundMessage::AgentStream { payload } => {
            let payload = *payload;
            if payload.agent_id != agent_id
                || !routes(timeline_subscription, payload.subscription_id.as_ref())
            {
                return Ok(Vec::new());
            }
            let AgentStreamPayload {
                event,
                timestamp,
                seq,
                epoch,
                ..
            } = payload;
            let mut events = Vec::new();
            match event {
                AgentStreamEvent::Timeline {
                    provider,
                    item,
                    turn_id,
                    turn_metrics,
                } => {
                    let mut entry = timeline_entry(
                        directory,
                        agent_id,
                        &provider,
                        item.as_ref(),
                        RowPlace {
                            timestamp: &timestamp,
                            epoch: epoch.as_deref(),
                            seq,
                            turn_id: turn_id.as_deref(),
                        },
                    );
                    entry.turn_metrics = turn_metrics.unwrap_or_default();
                    events.push(RemoteAgentLiveEvent::Entry(entry));
                }
                AgentStreamEvent::TurnStarted { .. } => {
                    events.push(RemoteAgentLiveEvent::Status {
                        status: AgentStatus::Streaming,
                        turn_open: Some(true),
                    });
                }
                AgentStreamEvent::TurnCompleted { .. }
                | AgentStreamEvent::TurnCanceled { .. }
                | AgentStreamEvent::TurnFailed { .. } => {
                    events.push(RemoteAgentLiveEvent::Status {
                        status: AgentStatus::Idle,
                        turn_open: Some(false),
                    });
                }
                AgentStreamEvent::AttentionRequired { reason, .. } => {
                    events.push(RemoteAgentLiveEvent::Attention {
                        requires_attention: true,
                        attention_reason: Some(attention_reason(reason)),
                    });
                }
                AgentStreamEvent::PermissionRequested { request, .. } => {
                    let workspace_id = permission_workspace(directory, agent_id);
                    events.push(RemoteAgentLiveEvent::PermissionRequested(
                        localized_permission(lang, agent_id, &workspace_id, request.as_ref()),
                    ));
                }
                AgentStreamEvent::PermissionResolved { request_id, .. } => {
                    events.push(RemoteAgentLiveEvent::PermissionResolved(request_id));
                }
                AgentStreamEvent::ThreadStarted { .. }
                | AgentStreamEvent::UsageUpdated { .. }
                | AgentStreamEvent::ModeChanged { .. }
                | AgentStreamEvent::ProviderSubagentUpserted { .. }
                | AgentStreamEvent::ProviderSubagentTimeline { .. }
                | AgentStreamEvent::BackgroundWorkChanged { .. } => {}
            }
            Ok(events)
        }
        SessionOutboundMessage::AgentPermissionRequest { payload } => {
            let payload = *payload;
            if payload.agent_id != agent_id
                || !routes(events_subscription, payload.subscription_id.as_ref())
            {
                return Ok(Vec::new());
            }
            let workspace_id = permission_workspace(directory, agent_id);
            Ok(vec![RemoteAgentLiveEvent::PermissionRequested(
                localized_permission(lang, agent_id, &workspace_id, &payload.request),
            )])
        }
        SessionOutboundMessage::AgentPermissionResolved { payload } => {
            let payload = *payload;
            if payload.agent_id != agent_id
                || !routes(events_subscription, payload.subscription_id.as_ref())
            {
                return Ok(Vec::new());
            }
            Ok(vec![RemoteAgentLiveEvent::PermissionResolved(
                payload.request_id,
            )])
        }
        SessionOutboundMessage::AgentAttentionRequired { payload } => {
            if payload.agent_id != agent_id
                || !routes(events_subscription, payload.subscription_id.as_ref())
            {
                return Ok(Vec::new());
            }
            Ok(vec![RemoteAgentLiveEvent::Attention {
                requires_attention: true,
                attention_reason: Some(attention_reason(payload.reason)),
            }])
        }
        SessionOutboundMessage::AgentTimelineRewind { payload } => {
            let payload = *payload;
            if payload.agent_id != agent_id
                || !routes(timeline_subscription, payload.subscription_id.as_ref())
            {
                return Ok(Vec::new());
            }
            Ok(vec![RemoteAgentLiveEvent::Rewind {
                epoch: payload.epoch,
                seq: payload.seq,
                retire_from_seq: payload.retire_from_seq,
            }])
        }
        SessionOutboundMessage::AgentTimelineReplacement { payload } => {
            let payload = *payload;
            if payload.agent_id != agent_id
                || !routes(timeline_subscription, payload.subscription_id.as_ref())
            {
                return Ok(Vec::new());
            }
            let mut page = remote_agent_page_on(client, lang, agent_id, None, directory).await?;
            page.reset = true;
            Ok(vec![RemoteAgentLiveEvent::Page(page)])
        }
        _ => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_watch_for_another_target_replaces_the_previous_task() {
        let spawned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let spawn_counter = spawned.clone();
        let mut live =
            RemoteAgentLive::with_spawner(Box::new(move |server_id, agent_id, _commands| {
                assert!(!server_id.is_empty() && !agent_id.is_empty());
                spawn_counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(std::future::pending::<()>())
            }));
        live.watch("peer-a".into(), "agent-a".into());
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        // The same target reuses the running task.
        live.watch("peer-a".into(), "agent-a".into());
        assert_eq!(spawned.load(Ordering::SeqCst), 1);
        // Another target starts a new task.
        live.watch("peer-b".into(), "agent-b".into());
        assert_eq!(spawned.load(Ordering::SeqCst), 2);
        // Unwatching stops the task, and a later watch starts a fresh one.
        live.unwatch();
        live.watch("peer-b".into(), "agent-b".into());
        assert_eq!(spawned.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn subscription_ids_route_tagged_frames_and_accept_untagged_legacy_frames() {
        let id = "sub-1".to_owned();
        assert!(routes(Some(&id), Some(&id)));
        assert!(!routes(Some(&id), Some(&"sub-2".to_owned())));
        assert!(!routes(None, Some(&id)));
        assert!(routes(None, None));
        assert!(routes(Some(&id), None));
    }

    #[test]
    fn attention_reasons_match_the_page_projection() {
        assert_eq!(attention_reason(AttentionReason::Finished), "finished");
        assert_eq!(attention_reason(AttentionReason::Error), "error");
        assert_eq!(attention_reason(AttentionReason::Permission), "permission");
    }
}
