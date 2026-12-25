//! Agent attention is independent of timeline subscriptions and sequence numbers.
use super::*;
use crate::integrations::PushNotification;
use crate::router::{WORKSPACE_READ_OR_HUB_EXECUTE, unix_time_ms};
use crate::services::{
    push::{PushKind, PushService, redact},
    workspace::iso8601_to_unix_ms,
};
use paseo_protocol::{
    AgentAttentionRequiredPayload, AttentionNotification, AttentionNotificationData,
    AttentionReason, ClientHeartbeatPayload, PluginNotificationOpen, PluginNotificationPayload,
    SessionEventSubscription, TerminalAttentionReason, TerminalAttentionRequiredPayload,
};

pub(super) struct Delivery {
    server_id: String,
    push: Arc<PushService>,
    notified: std::sync::Mutex<HashMap<String, String>>,
}

impl AgentService {
    pub(crate) fn configure_attention(&self, server_id: String, push: Arc<PushService>) {
        self.inner.attention.get_or_init(|| Delivery {
            server_id,
            push,
            notified: Default::default(),
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Suppressed,
    Client(u64),
    Push,
}

/// What the user may already be looking at.
#[derive(Clone, Copy)]
enum Target<'a> {
    Agent(&'a str),
    Terminal(&'a str),
}

impl Target<'_> {
    fn focused(self, heartbeat: &ClientHeartbeatPayload) -> bool {
        match self {
            Self::Agent(id) => heartbeat.focused_agent_id.0.as_deref() == Some(id),
            Self::Terminal(id) => heartbeat
                .focused_terminal_id
                .as_value()
                .is_some_and(|focused| focused.trim() == id),
        }
    }
}

fn plan<'a>(
    now: i64,
    target: Option<Target<'_>>,
    candidates: impl Iterator<Item = (u64, &'a ClientHeartbeatPayload)>,
) -> Plan {
    let mut best = None;
    for (id, heartbeat) in candidates {
        let Some(last) = iso8601_to_unix_ms(&heartbeat.last_activity_at) else {
            continue;
        };
        let last = last.min(now);
        if now.saturating_sub(last) > 180_000 {
            continue;
        }
        if heartbeat.app_visible && target.is_some_and(|target| target.focused(heartbeat)) {
            return Plan::Suppressed;
        }
        if best.is_none_or(|(time, _)| last > time) {
            best = Some((last, id));
        }
    }
    best.map_or(Plan::Push, |(_, id)| Plan::Client(id))
}

fn once_per_finish(
    notified: &mut HashMap<String, String>,
    agent: &str,
    timestamp: &str,
    plan: Plan,
) -> Plan {
    if plan == Plan::Suppressed
        || notified
            .get(agent)
            .is_some_and(|previous| previous == timestamp)
    {
        return Plan::Suppressed;
    }
    notified.insert(agent.to_owned(), timestamp.to_owned());
    plan
}

struct Recipient {
    heartbeat: Option<ClientHeartbeatPayload>,
    stream: bool,
    frames: Vec<(OutboundSender, Option<String>, bool)>,
}

fn subscribed(source: &SessionContext, event: SessionEventSubscription) -> Option<Recipient> {
    let frames = source.attention_deliveries(event);
    if frames.is_empty() {
        return None;
    }
    let heartbeat = frames
        .iter()
        .any(|frame| frame.2)
        .then(|| source.heartbeat())
        .flatten();
    Some(Recipient {
        heartbeat,
        stream: false,
        frames,
    })
}

/// A connection that predates owned subscriptions always takes part in the notification.
fn legacy_recipient(source: &SessionContext) -> Recipient {
    Recipient {
        heartbeat: source.heartbeat(),
        stream: false,
        frames: vec![(source.outbound(), None, true)],
    }
}

impl AgentService {
    async fn event_recipients(&self, event: SessionEventSubscription) -> BTreeMap<u64, Recipient> {
        self.inner
            .state
            .lock()
            .await
            .delivery_connections
            .iter()
            .filter(|(_, source)| crate::services::events::event_allowed(source, event))
            // A legacy source hears of the terminals it lists instead.
            .filter(|(_, source)| {
                source.owned_subscriptions()
                    || event != SessionEventSubscription::TerminalAttentionRequired
            })
            .filter_map(|(&id, source)| Some((id, subscribed(source, event)?)))
            .collect()
    }

    /// Upstream `broadcastTerminalAttention`. `legacy` are the connections that list the terminal
    /// without owning their subscriptions.
    pub(in crate::services) async fn deliver_terminal_attention(
        &self,
        change: &crate::services::terminal::activity::ActivityChange,
        reason: TerminalAttentionReason,
        legacy: &HashMap<u64, SessionContext>,
    ) {
        let Some(delivery) = self.inner.attention.get() else {
            return;
        };
        let event = SessionEventSubscription::TerminalAttentionRequired;
        let mut recipients = self.event_recipients(event).await;
        recipients.extend(
            legacy
                .iter()
                .filter(|(_, source)| crate::services::events::event_allowed(source, event))
                .map(|(&id, source)| (id, legacy_recipient(source))),
        );
        let plan = plan(
            unix_time_ms(),
            Some(Target::Terminal(&change.terminal_id)),
            recipients
                .iter()
                .filter_map(|(&id, r)| Some((id, r.heartbeat.as_ref()?))),
        );
        let title = redact::terminal_title(reason);
        if plan == Plan::Push {
            delivery.push.send(
                PushKind::Terminal(reason),
                &PushNotification {
                    title: title.to_owned(),
                    body: change.name.clone(),
                    data: json!({
                        "serverId": delivery.server_id,
                        "terminalId": change.terminal_id,
                        "cwd": change.cwd,
                        "workspaceId": change.workspace_id,
                    }),
                },
            );
        }
        for (id, recipient) in recipients {
            let mut selected = plan == Plan::Client(id);
            for (sender, subscription_id, opted_in) in recipient.frames {
                sender
                    .send_text(encode_session_message(
                        SessionOutboundMessage::TerminalAttentionRequired {
                            payload: Box::new(TerminalAttentionRequiredPayload {
                                subscription_id,
                                server_id: Some(delivery.server_id.clone()),
                                terminal_id: change.terminal_id.clone(),
                                cwd: change.cwd.clone(),
                                workspace_id: Some(change.workspace_id.clone()),
                                reason,
                                title: title.to_owned(),
                                body: change.name.clone(),
                                should_notify: opted_in && std::mem::take(&mut selected),
                            }),
                        },
                    ))
                    .await;
            }
        }
    }

    /// Returns `false` if the user already looks at the agent it is about.
    pub(crate) async fn deliver_plugin_notification(
        &self,
        mut payload: PluginNotificationPayload,
    ) -> Result<bool, String> {
        let delivery = self
            .inner
            .attention
            .get()
            .ok_or("Plugin has no daemon connection")?;
        payload.server_id = Some(delivery.server_id.clone());
        let event = SessionEventSubscription::PluginNotification;
        let recipients = self.event_recipients(event).await;
        let target = match &payload.open {
            Some(PluginNotificationOpen::Agent { agent_id }) => Some(Target::Agent(agent_id)),
            _ => None,
        };
        let plan = plan(
            unix_time_ms(),
            target,
            recipients
                .iter()
                .filter_map(|(&id, r)| Some((id, r.heartbeat.as_ref()?))),
        );
        if plan == Plan::Push {
            let mut data = json!({
                "kind": "plugin",
                "serverId": delivery.server_id,
                "pluginId": payload.plugin_id,
                "notificationId": payload.notification_id,
            });
            if let Some(open) = &payload.open {
                data["open"] = json!(open);
            }
            if let Some(extra) = &payload.data {
                data["data"] = json!(extra);
            }
            delivery.push.send(
                PushKind::Plugin(&payload.plugin_id),
                &PushNotification {
                    title: payload.title.clone(),
                    body: payload.body.clone(),
                    data,
                },
            );
        }
        for (id, recipient) in recipients {
            let mut selected = plan == Plan::Client(id);
            for (sender, subscription_id, opted_in) in recipient.frames {
                payload.subscription_id = subscription_id;
                payload.should_notify = opted_in && std::mem::take(&mut selected);
                sender
                    .send_text(encode_session_message(
                        SessionOutboundMessage::PluginNotification {
                            payload: Box::new(payload.clone()),
                        },
                    ))
                    .await;
            }
        }
        Ok(plan != Plan::Suppressed)
    }
}

async fn recipients(
    inner: &Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
) -> BTreeMap<u64, Recipient> {
    // Connection ids follow accept order, so equal activity times have a stable winner.
    let mut recipients = BTreeMap::new();
    let hidden = hidden_from_older_clients(inner, &record.id).await;
    let legacy = {
        let state = inner.state.lock().await;
        for (&id, source) in &state.delivery_connections {
            if !source.owned_subscriptions()
                || !source.has_any_permission(WORKSPACE_READ_OR_HUB_EXECUTE)
                || (hidden && source.hides_projectless())
            {
                continue;
            }
            if let Some(recipient) =
                subscribed(source, SessionEventSubscription::AgentAttentionRequired)
            {
                recipients.insert(id, recipient);
            }
        }
        state
            .subscribers
            .values()
            .filter(|s| {
                !s.source.owned_subscriptions()
                    && s.source.has_any_permission(WORKSPACE_READ_OR_HUB_EXECUTE)
                    && !(hidden && s.source.hides_projectless())
            })
            .map(|s| (s.source.clone(), s.filter.clone()))
            .collect::<Vec<_>>()
    };
    if !legacy.is_empty() {
        let placement = placement_for_record(inner.clone(), record)
            .await
            .unwrap_or_default();
        let snapshot = snapshot_from_record_live(inner.clone(), record).await;
        for (source, filter) in legacy {
            if subscriber_accepts(
                &filter,
                &snapshot,
                placement.as_ref().map(|(placement, _)| placement),
            ) {
                recipients.insert(
                    source.connection_id(),
                    Recipient {
                        stream: source.receives_attention_stream_events(),
                        ..legacy_recipient(&source)
                    },
                );
            }
        }
    }
    recipients
}

pub(super) async fn broadcast(
    inner: &Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
    event: Option<&AgentStreamEvent>,
) {
    let Some(delivery) = inner.attention.get() else {
        return;
    };
    let Some(&reason) = record.attention_reason.as_option() else {
        return;
    };
    if record.workspace_id.is_none()
        || record.internal == Some(true)
        || record.background == Some(true)
        || record.archived_at.as_option().is_some()
        || record
            .labels
            .get("paseo.parent-agent-id")
            .is_some_and(|id| !id.trim().is_empty())
    {
        return;
    }
    let reason = wire_attention_reason(reason);
    {
        let state = inner.state.lock().await;
        // While the agent waits for others, only its reply to them is worth a notification
        // (upstream `broadcastAgentAttention`).
        if !state.live.contains_key(&record.id)
            || (reason == AttentionReason::Finished
                && subscriptions::awaited(&state, inner.storage.work()).contains_key(&record.id))
        {
            return;
        }
    }
    let recipients = recipients(inner, record).await;
    let notification = notification(inner, record, reason, event, &delivery.server_id).await;
    let mut plan = plan(
        unix_time_ms(),
        Some(Target::Agent(&record.id)),
        recipients
            .iter()
            .filter_map(|(&id, r)| Some((id, r.heartbeat.as_ref()?))),
    );
    if reason == AttentionReason::Finished
        && let Some(timestamp) = record.attention_timestamp.as_option()
    {
        plan = once_per_finish(
            &mut delivery
                .notified
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            &record.id,
            timestamp,
            plan,
        );
    }
    if plan == Plan::Push {
        delivery.push.send_agent(&notification);
    }
    for (id, recipient) in recipients {
        let mut selected = plan == Plan::Client(id);
        let timestamp = iso8601_utc_now();
        for (sender, subscription_id, opted_in) in recipient.frames {
            let should_notify = opted_in && std::mem::take(&mut selected);
            let notification = Some(notification.clone());
            let message = if recipient.stream {
                SessionOutboundMessage::AgentStream {
                    payload: Box::new(AgentStreamPayload {
                        subscription_id: None,
                        agent_id: record.id.clone(),
                        timestamp: timestamp.clone(),
                        seq: None,
                        epoch: None,
                        event: AgentStreamEvent::AttentionRequired {
                            provider: record.provider.clone(),
                            reason,
                            timestamp: timestamp.clone(),
                            should_notify,
                            notification,
                        },
                    }),
                }
            } else {
                SessionOutboundMessage::AgentAttentionRequired {
                    payload: Box::new(AgentAttentionRequiredPayload {
                        subscription_id,
                        agent_id: record.id.clone(),
                        reason,
                        timestamp: timestamp.clone(),
                        should_notify,
                        notification,
                    }),
                }
            };
            sender.send_text(encode_session_message(message)).await;
        }
    }
}

async fn notification(
    inner: &AgentServiceInner,
    record: &StoredAgentRecord,
    reason: AttentionReason,
    event: Option<&AgentStreamEvent>,
    server_id: &str,
) -> AttentionNotification {
    let title = redact::agent_title(reason);
    let fallback = match reason {
        AttentionReason::Finished => "Finished working.",
        AttentionReason::Permission => "Permission requested.",
        AttentionReason::Error => "Encountered an error.",
    };
    let text = match event {
        Some(
            AgentStreamEvent::TurnCompleted {
                turn_id: Some(turn),
                ..
            }
            | AgentStreamEvent::TurnCanceled {
                turn_id: Some(turn),
                ..
            },
        ) => {
            let scope = TimelineScope::root(record.id.clone());
            let turn = turn.clone();
            with_agent_database(inner.paseo_home.clone(), move |db| {
                create_sqlite_timeline_backend(db)
                    .last_assistant_message(&scope, Some(&turn))
                    .map_err(|e| e.to_string())
            })
            .await
            .ok()
            .flatten()
        }
        Some(AgentStreamEvent::PermissionRequested { request, .. }) => {
            Some(permission_details(request))
        }
        _ => None,
    };
    AttentionNotification {
        title: title.into(),
        body: text
            .as_deref()
            .and_then(preview)
            .unwrap_or_else(|| fallback.into()),
        data: AttentionNotificationData {
            server_id: server_id.into(),
            workspace_id: record.workspace_id.clone(),
            agent_id: record.id.clone(),
            reason,
        },
    }
}

fn permission_details(request: &paseo_protocol::AgentPermissionRequest) -> String {
    let title = request.title.as_deref().unwrap_or_default().trim();
    let description = request.description.as_deref().unwrap_or_default().trim();
    let input = || {
        request
            .input
            .as_ref()
            .and_then(|input| serde_json::to_string(input).ok())
    };
    let mut details = Vec::new();
    if !title.is_empty() {
        details.push(title.to_owned());
    } else if let Some(input) = input() {
        details.push(input);
    }
    if !description.is_empty() && description != title {
        details.push(description.to_owned());
    }
    if !details.is_empty() {
        return details.join(" - ");
    }
    if let Some(metadata) = &request.metadata {
        return json!(metadata).to_string();
    }
    if !request.name.trim().is_empty() {
        return request.name.trim().into();
    }
    json!(request.kind).as_str().unwrap_or_default().into()
}

fn preview(text: &str) -> Option<String> {
    use std::sync::LazyLock;
    static RULES: LazyLock<Vec<(regex::Regex, &str)>> = LazyLock::new(|| {
        [
            (r"(?m)^[ \t]*(?:```|~~~).*", ""),
            (r"(?m)^ {0,3}(?:#{1,6}\s+|>+\s?|(?:[*+-]|\d+\.)\s+)", ""),
            (r"(?m)^ {0,3}(?:[-*_][ \t]*){3,}$", ""),
            (r"`([^`]+)`", "$1"),
            (r"\*\*([^*]+)\*\*", "$1"),
            (r"__([^_]+)__", "$1"),
            (r"\*([^*\n]+)\*", "$1"),
            (r"\b_([^\n]+?)_\b", "$1"),
            (r"~~([^~]+)~~", "$1"),
            (r"!?\[([^\]]*)\]\((?:[^()\\]|\\.)*\)", "$1"),
            (r"<([^>\n]+)>", "$1"),
        ]
        .into_iter()
        .map(|(pattern, replacement)| (regex::Regex::new(pattern).unwrap(), replacement))
        .collect()
    });
    let mut text = text.replace("\r\n", "\n");
    for (rule, replacement) in RULES.iter() {
        if let std::borrow::Cow::Owned(stripped) = rule.replace_all(&text, *replacement) {
            text = stripped;
        }
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    if text.encode_utf16().count() <= 220 {
        return Some(text);
    }
    let mut remaining = 217;
    let prefix: String = text
        .chars()
        .take_while(|c| {
            if remaining < c.len_utf16() {
                return false;
            }
            remaining -= c.len_utf16();
            true
        })
        .collect();
    Some(format!("{}...", prefix.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::iso8601_utc_from_unix_ms;

    #[test]
    fn attention_presence_accepts_offset_timestamps() {
        let utc = iso8601_to_unix_ms("2026-12-15T00:00:00.123Z").unwrap();
        for timestamp in [
            "2026-12-15T09:00:00.123+09:00",
            "2026-12-14T20:30:00.123-03:30",
        ] {
            assert_eq!(iso8601_to_unix_ms(timestamp), Some(utc));
        }
        assert_eq!(iso8601_to_unix_ms("2026-12-15T00:00:00+09:60"), None);
    }

    #[test]
    fn attention_presence_policy() {
        let now = 1_800_000_000_000;
        let heartbeat = |offset: i64, visible: bool, focused: bool| ClientHeartbeatPayload {
            device_type: paseo_protocol::ClientDeviceType::Web,
            focused_agent_id: RequiredNullable::from(focused.then(|| "target".to_owned())),
            focused_terminal_id: OptionalNullable::Missing,
            app_visible: visible,
            app_visibility_changed_at: None,
            last_activity_at: iso8601_utc_from_unix_ms(now + offset),
        };
        let choose = |clients: &[ClientHeartbeatPayload]| {
            plan(
                now,
                Some(Target::Agent("target")),
                clients.iter().enumerate().map(|(i, h)| (i as u64, h)),
            )
        };
        assert_eq!(choose(&[]), Plan::Push);
        assert_eq!(choose(&[heartbeat(-180001, true, true)]), Plan::Push);
        assert_eq!(choose(&[heartbeat(-180000, false, true)]), Plan::Client(0));
        assert_eq!(
            choose(&[heartbeat(-1, true, false), heartbeat(0, false, false)]),
            Plan::Client(1)
        );
        assert_eq!(
            choose(&[heartbeat(0, false, true), heartbeat(5000, true, false)]),
            Plan::Client(0)
        );
        assert_eq!(
            choose(&[heartbeat(0, true, false), heartbeat(-180000, true, true)]),
            Plan::Suppressed
        );
    }

    #[test]
    fn attention_suppression_does_not_consume_unread_finish() {
        let mut notified = HashMap::new();
        let mut choose = |id, time, plan| once_per_finish(&mut notified, id, time, plan);
        assert_eq!(choose("a", "t", Plan::Suppressed), Plan::Suppressed);
        assert_eq!(choose("a", "t", Plan::Push), Plan::Push);
        assert_eq!(choose("a", "t", Plan::Client(1)), Plan::Suppressed);
        assert_eq!(choose("b", "t", Plan::Push), Plan::Push);
        assert_eq!(choose("a", "t2", Plan::Client(2)), Plan::Client(2));
    }

    #[test]
    fn attention_preview() {
        assert_eq!(
            preview("# **Hello**\n- [world](url) `test_case`").as_deref(),
            Some("Hello world test_case")
        );
        assert_eq!(preview("   "), None);
        assert_eq!(
            preview(&"a".repeat(221)),
            Some(format!("{}...", "a".repeat(217)))
        );
    }
}
