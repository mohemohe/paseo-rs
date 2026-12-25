//! Live timeline and session-event subscriptions for the displayed remote agents.
//!
//! One routed connection to the peer host stays open for each agent that is shown. The timeline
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
type QueueAction = Box<dyn Fn(String, BridgeCommand) + Send>;

struct Watch {
    queue: tokio_mpsc::UnboundedSender<BridgeCommand>,
    task: tokio::task::JoinHandle<()>,
}

/// Keeps a live subscription task for each displayed remote agent, by its host and id.
pub(super) struct RemoteAgentLive {
    watches: BTreeMap<(String, String), Watch>,
    spawn: Spawn,
    queue_action: QueueAction,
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
        let action_connector = connector.clone();
        let action_emit = emit.clone();
        Self {
            watches: BTreeMap::new(),
            spawn: Box::new(move |server_id, agent_id, commands| {
                let connector = connector.clone();
                let emit = emit.clone();
                tokio::spawn(run_watched(connector, server_id, agent_id, commands, emit))
            }),
            queue_action: Box::new(move |server_id, command| {
                let connector = action_connector.clone();
                let emit = action_emit.clone();
                tokio::spawn(run_queue_action(connector, server_id, command, emit));
            }),
        }
    }

    #[cfg(test)]
    fn with_spawner(spawn: Spawn) -> Self {
        Self::with_spawners(spawn, Box::new(|_, _| {}))
    }

    #[cfg(test)]
    fn with_spawners(spawn: Spawn, queue_action: QueueAction) -> Self {
        Self {
            watches: BTreeMap::new(),
            spawn,
            queue_action,
        }
    }

    pub(super) fn watch(&mut self, server_id: String, agent_id: String) {
        let key = (server_id.clone(), agent_id.clone());
        if let Some(watch) = self.watches.get(&key)
            && !watch.task.is_finished()
        {
            return;
        }
        let (queue, commands) = tokio_mpsc::unbounded_channel();
        let task = (self.spawn)(server_id, agent_id, commands);
        self.watches.insert(key, Watch { queue, task });
    }

    /// Forwards a queue command for a watched remote agent. A syncing subscription uses the
    /// live connection; mutations run on a detached connection so their reply still restores an
    /// edited draft after the view switches away (#619).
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
            } => (server_id.clone(), agent_id.clone()),
            _ => return false,
        };
        let watch = self.watches.get(&(server_id.clone(), agent_id));
        let Some(watch) = watch.filter(|watch| !watch.task.is_finished()) else {
            return false;
        };
        match command {
            BridgeCommand::SyncQueue { .. } => watch.queue.send(command).is_ok(),
            command @ (BridgeCommand::WithdrawQueued { .. }
            | BridgeCommand::PromoteQueued { .. }) => {
                (self.queue_action)(server_id, command);
                true
            }
            _ => false,
        }
    }

    pub(super) fn unwatch(&mut self, server_id: String, agent_id: String) {
        if let Some(watch) = self.watches.remove(&(server_id, agent_id)) {
            watch.task.abort();
        }
    }
}

impl Drop for RemoteAgentLive {
    fn drop(&mut self) {
        for watch in self.watches.values() {
            watch.task.abort();
        }
    }
}

enum Outcome {
    /// The host does not take the subscription; periodic page reads are the fallback.
    Unsupported(String),
    /// The host says the agent cannot be read; retrying cannot succeed (#583).
    Terminal(String),
    /// The connection ended (or could not be opened); retry the same target after a delay.
    Disconnected(String),
}

fn page_failure(error: RemoteAgentPageError) -> Outcome {
    match error {
        RemoteAgentPageError::Terminal(message) => Outcome::Terminal(message),
        RemoteAgentPageError::Retry(message) => Outcome::Disconnected(message),
    }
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
        let outcome = serve_once(
            &connector,
            &server_id,
            &agent_id,
            &mut directory,
            &mut commands,
            &emit,
        )
        .await;
        if !handle_outcome(outcome, &server_id, &agent_id, &emit, RECONNECT_DELAY).await {
            return;
        }
    }
}

/// Reports the end of one attempt and says whether the watch loop retries after `delay`.
async fn handle_outcome(
    outcome: Outcome,
    server_id: &str,
    agent_id: &str,
    emit: &Emit,
    delay: Duration,
) -> bool {
    match outcome {
        Outcome::Unsupported(error) | Outcome::Terminal(error) => {
            emit_live_ended(server_id, agent_id, error, emit);
            false
        }
        Outcome::Disconnected(error) => {
            emit_live_ended(server_id, agent_id, error, emit);
            tokio::time::sleep(delay).await;
            true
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
    let mut client = match host_dedicated_client(connector, server_id).await {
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
            return page_failure(error);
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
    let accounts_request = setup::supports(&client, "daemonAccounts").then(new_request_id);
    if let Some(id) = &accounts_request
        && let Err(error) = client.send(host_devices::accounts_request(id)).await
    {
        let message = connected_host_error(lang, error);
        client.close().await;
        return Outcome::Disconnected(message);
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
            Step::Message(Ok(SessionOutboundMessage::AccessAccountsListResponse { payload })) => {
                emit(BridgeEvent::HostAccounts {
                    server_id: server_id.to_owned(),
                    accounts: payload.accounts,
                });
                continue;
            }
            Step::Message(Ok(SessionOutboundMessage::AccessAccountsChanged { payload })) => {
                emit(BridgeEvent::HostAccounts {
                    server_id: server_id.to_owned(),
                    accounts: payload.accounts,
                });
                continue;
            }
            Step::Message(Ok(message)) => message,
            // Without the list, prompts name the authors they recorded.
            Step::Message(Err(
                ClientError::Rpc { request_id, .. }
                | ClientError::InvalidResponse { request_id, .. },
            )) if accounts_request.as_ref() == Some(&request_id) => continue,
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
                return page_failure(error);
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

/// Marks a queue mutation that failed before its reply could be applied.
enum QueueFailure {
    Withdraw {
        agent_id: String,
        message_id: String,
    },
    Promote,
}

impl QueueFailure {
    fn of(command: &BridgeCommand) -> Self {
        match command {
            BridgeCommand::WithdrawQueued {
                agent_id,
                message_id,
                ..
            } => Self::Withdraw {
                agent_id: agent_id.clone(),
                message_id: message_id.clone(),
            },
            _ => Self::Promote,
        }
    }

    fn event(self, server_id: &str, lang: Lang, message: String) -> BridgeEvent {
        match self {
            Self::Withdraw {
                agent_id,
                message_id,
            } => BridgeEvent::QueueWithdrawalFailed {
                server_id: Some(server_id.to_owned()),
                agent_id,
                message_id,
                error: Some(message),
            },
            Self::Promote => BridgeEvent::Error {
                title: tr(lang, "メッセージキュー").into(),
                message,
            },
        }
    }
}

/// Sends one queue mutation on its own connection, so its reply still restores an edited draft
/// (or rolls back a withdrawal) after the displayed agent's live subscription is replaced (#619).
async fn run_queue_action(
    connector: ComposerConnector,
    server_id: String,
    command: BridgeCommand,
    emit: Emit,
) {
    let lang = connector.lang.get();
    let failure = QueueFailure::of(&command);
    let mut client = match host_client(&connector, &server_id).await {
        Ok(client) => client,
        Err(error) => {
            emit(failure.event(&server_id, lang, error));
            return;
        }
    };
    if client.server_info().server_id.as_str() != server_id {
        let error = tr(lang, "接続先のホストが変更されました").to_owned();
        emit(failure.event(&server_id, lang, error));
        return;
    }
    let mut queue = QueueRequests::for_host(connector.lang.clone(), server_id.clone());
    let (request_id, message) = queue.action_with_id(command);
    match client.request(message, &request_id).await {
        Ok(response) => {
            let mut releases = Vec::new();
            if let Some(event) = queue.reply(&response, &mut releases) {
                emit(event);
            }
        }
        Err(error) => {
            let message = connected_host_error(lang, error);
            emit(failure.event(&server_id, lang, message));
        }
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
) -> Result<Vec<RemoteAgentLiveEvent>, RemoteAgentPageError> {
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
                | AgentStreamEvent::SessionConfigChanged { .. }
                | AgentStreamEvent::SessionMetricsUpdated { .. }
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
    async fn each_target_has_one_task_until_it_is_unwatched() {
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
        // Unwatching stops its task alone, and a later watch starts a fresh one.
        live.unwatch("peer-b".into(), "agent-b".into());
        live.watch("peer-a".into(), "agent-a".into());
        assert_eq!(spawned.load(Ordering::SeqCst), 2);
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

    #[tokio::test]
    async fn terminal_page_errors_end_the_watch_without_reconnecting() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = events.clone();
        let emit: Emit = Arc::new(move |event| recorded.lock().unwrap().push(event));
        let terminal = page_failure(RemoteAgentPageError::Terminal(
            "Agent not found: gone".to_owned(),
        ));
        assert!(
            !handle_outcome(terminal, "peer", "gone", &emit, Duration::from_millis(1)).await,
            "a missing agent is not retried"
        );
        let retry = page_failure(RemoteAgentPageError::Retry("offline".to_owned()));
        assert!(
            handle_outcome(retry, "peer", "gone", &emit, Duration::from_millis(1)).await,
            "a transient failure is retried"
        );
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            BridgeEvent::RemoteAgentLiveEnded { server_id, agent_id, error }
                if server_id == "peer" && agent_id == "gone" && error == "Agent not found: gone"
        ));
        assert!(matches!(
            &events[1],
            BridgeEvent::RemoteAgentLiveEnded { error, .. } if error == "offline"
        ));
    }

    #[tokio::test]
    async fn queue_edits_wait_for_their_reply_outside_the_watch_task() {
        let watched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let watched_commands = watched.clone();
        let detached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let detached_completions = detached.clone();
        let mut live = RemoteAgentLive::with_spawners(
            Box::new(move |_, _, mut commands| {
                let watched = watched_commands.clone();
                tokio::spawn(async move {
                    while commands.recv().await.is_some() {
                        watched.fetch_add(1, Ordering::SeqCst);
                    }
                })
            }),
            Box::new(move |server_id, command| {
                assert_eq!(server_id, "peer");
                assert!(matches!(
                    command,
                    BridgeCommand::WithdrawQueued { edit: true, .. }
                ));
                let detached = detached_completions.clone();
                tokio::spawn(async move {
                    tokio::task::yield_now().await;
                    detached.fetch_add(1, Ordering::SeqCst);
                });
            }),
        );
        live.watch("peer".into(), "agent".into());
        assert!(live.queue_command(BridgeCommand::WithdrawQueued {
            server_id: Some("peer".into()),
            agent_id: "agent".into(),
            message_id: "msg-1".into(),
            edit: true,
        }));
        // Switching the view aborts the watch task, but the detached reply wait completes.
        live.unwatch("peer".into(), "agent".into());
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(watched.load(Ordering::SeqCst), 0);
        assert_eq!(detached.load(Ordering::SeqCst), 1);
    }
}
