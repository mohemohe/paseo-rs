//! Keep track reads and mutations on the subscribed socket so pushes and
//! responses reach the UI in wire order. Never call request() on that socket.
use super::*;
use paseo_protocol::{
    AgentBackgroundWorkItem, ProviderSubagentDescriptor, ProviderSubagentTimelineResponsePayload,
    ProviderSubagentUpdatePayload,
};

#[derive(Clone, Debug, PartialEq)]
pub enum TrackCommand {
    List(String),
    Background(String),
    Detach {
        parent: String,
        child: String,
    },
    Stop {
        parent: String,
        item: String,
        token: String,
    },
    Timeline {
        parent: String,
        child: String,
        before: Option<AgentTimelineCursor>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrackEvent {
    Features {
        provider: bool,
        background: bool,
        stop: bool,
        detach: bool,
        projected: bool,
        nesting: bool,
    },
    Providers {
        parent: String,
        rows: Vec<ProviderSubagentDescriptor>,
    },
    Upsert(ProviderSubagentDescriptor),
    Remove {
        parent: String,
        child: String,
    },
    Background {
        parent: String,
        items: Vec<AgentBackgroundWorkItem>,
    },
    Finished {
        command: TrackCommand,
        error: Option<String>,
    },
    Page {
        parent: String,
        child: String,
        before: Option<AgentTimelineCursor>,
        epoch: String,
        first: Option<AgentTimelineCursor>,
        last: Option<AgentTimelineCursor>,
        has_older: bool,
        reset: bool,
        entries: Vec<TimelineEntry>,
    },
    Live {
        parent: String,
        child: String,
        epoch: String,
        seq: u64,
        entry: Box<TimelineEntry>,
    },
}

fn supports(client: &DaemonClient, name: &str) -> bool {
    client
        .server_info()
        .features
        .as_ref()
        .and_then(|f| f.get(name))
        .and_then(Value::as_bool)
        == Some(true)
}

pub(super) fn supports_detach(client: &DaemonClient) -> bool {
    supports(client, "agentDetach")
}

pub(super) fn features(client: &DaemonClient) -> TrackEvent {
    TrackEvent::Features {
        detach: supports_detach(client),
        provider: supports(client, "providerSubagents"),
        background: supports(client, "agentBackgroundWork"),
        stop: supports(client, "agentBackgroundWorkStop"),
        projected: supports(client, "projectedSubagentTimeline"),
        nesting: supports(client, "providerSubagentNesting"),
    }
}

pub(super) fn extend_subscriptions(
    client: &DaemonClient,
    events: &mut Vec<SessionEventSubscription>,
) {
    if supports(client, "providerSubagents") {
        events.push(SessionEventSubscription::AgentProviderSubagentsUpdate);
    }
    if supports(client, "agentBackgroundWork") {
        events.push(SessionEventSubscription::AgentBackgroundWorkUpdate);
    }
}

#[derive(Default)]
pub(super) struct Requests {
    lang: LangHandle,
    pending: HashMap<String, (TrackCommand, time::Instant)>,
}

impl Requests {
    pub(super) fn new(lang: LangHandle) -> Self {
        Self {
            lang,
            ..Self::default()
        }
    }

    pub(super) fn start(&mut self, command: TrackCommand) -> SessionInboundMessage {
        let id = new_request_id();
        let message = match &command {
            TrackCommand::List(parent) => {
                paseo_client::list_provider_subagents_request(&id, parent)
            }
            TrackCommand::Background(parent) => {
                paseo_client::list_background_work_request(&id, parent)
            }
            TrackCommand::Detach { child, .. } => paseo_client::detach_agent_request(&id, child),
            TrackCommand::Stop {
                parent,
                item,
                token,
            } => paseo_client::stop_background_work_request(&id, parent, item, token),
            TrackCommand::Timeline {
                parent,
                child,
                before,
            } => {
                let direction = if before.is_some() {
                    AgentTimelineDirection::Before
                } else {
                    AgentTimelineDirection::Tail
                };
                paseo_client::fetch_provider_subagent_timeline_request(
                    &id,
                    parent,
                    child,
                    Some(direction),
                    before.clone(),
                    Some(TIMELINE_HISTORY_LIMIT),
                )
            }
        };
        self.pending.insert(
            id,
            (
                command,
                time::Instant::now() + paseo_client::DEFAULT_REQUEST_TIMEOUT,
            ),
        );
        message
    }

    pub(super) fn expire(&mut self, now: time::Instant) -> impl Iterator<Item = TrackEvent> + '_ {
        let lang = self.lang.get();
        self.pending
            .extract_if(move |_, (_, deadline)| *deadline <= now)
            .map(move |(_, (command, _))| TrackEvent::Finished {
                command,
                error: Some(tr(lang, "リクエストがタイムアウトしました").into()),
            })
    }

    pub(super) fn rejection(
        &mut self,
        error: paseo_client::ClientError,
    ) -> Result<BridgeEvent, paseo_client::ClientError> {
        use paseo_client::ClientError;
        let (id, reason) = match &error {
            ClientError::Rpc {
                request_id,
                code,
                message,
                ..
            } => (
                request_id,
                daemon_error_message(code.clone(), message.clone()),
            ),
            ClientError::InvalidResponse {
                request_id,
                message,
                ..
            } => (
                request_id,
                trf(
                    self.lang.get(),
                    "デーモンのプロトコルエラー: {0}",
                    &[message],
                ),
            ),
            _ => return Err(error),
        };
        let (command, _) = self.pending.remove(id).ok_or(error)?;
        Ok(BridgeEvent::Track(TrackEvent::Finished {
            command,
            error: Some(reason),
        }))
    }

    pub(super) fn reply(
        &mut self,
        message: &SessionOutboundMessage,
        directory: &mut DirectoryState,
    ) -> Option<TrackEvent> {
        use SessionOutboundMessage as M;
        let (id, error) = match message {
            M::ProviderSubagentListResponse { payload } => (&payload.request_id, &payload.error),
            M::ProviderSubagentTimelineResponse { payload } => {
                (&payload.request_id, &payload.error)
            }
            M::AgentBackgroundWorkListResponse { payload } => (&payload.request_id, &payload.error),
            M::AgentBackgroundWorkStopResponse { payload } => (&payload.request_id, &payload.error),
            M::AgentDetachResponse { payload } => (&payload.request_id, &payload.error),
            _ => return None,
        };
        let (command, _) = self.pending.remove(id)?;
        if let Some(reason) = error.as_option() {
            return Some(TrackEvent::Finished {
                command,
                error: Some(reason.clone()),
            });
        }
        Some(match (&command, message) {
            (TrackCommand::List(parent), M::ProviderSubagentListResponse { payload })
                if parent == &payload.parent_agent_id =>
            {
                TrackEvent::Providers {
                    parent: parent.clone(),
                    rows: payload.subagents.clone(),
                }
            }
            (TrackCommand::Background(parent), M::AgentBackgroundWorkListResponse { payload })
                if parent == &payload.agent_id =>
            {
                TrackEvent::Background {
                    parent: parent.clone(),
                    items: payload.items.clone(),
                }
            }
            (
                TrackCommand::Timeline {
                    parent,
                    child,
                    before,
                },
                M::ProviderSubagentTimelineResponse { payload },
            ) if parent == &payload.parent_agent_id && child == &payload.subagent_id => {
                page(directory, payload, before.clone())
            }
            (
                TrackCommand::Stop { parent, item, .. },
                M::AgentBackgroundWorkStopResponse { payload },
            ) if parent == &payload.agent_id && item == &payload.item_id => TrackEvent::Finished {
                command,
                error: None,
            },
            (TrackCommand::Detach { child, .. }, M::AgentDetachResponse { payload })
                if child == &payload.agent_id =>
            {
                TrackEvent::Finished {
                    command,
                    error: (!payload.accepted)
                        .then(|| tr(self.lang.get(), "切り離しが拒否されました").into()),
                }
            }
            _ => TrackEvent::Finished {
                command,
                error: Some(tr(self.lang.get(), "デーモンから予期しない応答がありました").into()),
            },
        })
    }
}

fn page(
    directory: &mut DirectoryState,
    payload: &ProviderSubagentTimelineResponsePayload,
    before: Option<AgentTimelineCursor>,
) -> TrackEvent {
    let provider = payload
        .provider
        .as_option()
        .map(String::as_str)
        .unwrap_or("agent");
    // Convert without inserting child positions in the parent's deduplication cache.
    let entries = payload
        .rows
        .iter()
        .map(|row| {
            let start = row.seq_start.unwrap_or(row.seq);
            let end = row.seq_end.unwrap_or(row.seq);
            let mut entry = timeline_entry(
                directory,
                &payload.subagent_id,
                provider,
                &row.item,
                RowPlace {
                    timestamp: &row.timestamp,
                    epoch: Some(&payload.epoch),
                    seq: Some(start),
                    turn_id: None,
                },
            );
            if let Some(position) = entry.position.as_mut() {
                position.seq_end = end;
                position.covers = row
                    .source_seq_ranges
                    .as_ref()
                    .filter(|ranges| !ranges.is_empty())
                    .map(|ranges| {
                        ranges
                            .iter()
                            .map(|range| (range.start_seq, range.end_seq))
                            .collect()
                    })
                    .unwrap_or_else(|| vec![(start, end)]);
            }
            entry
        })
        .collect();
    let cursor = |seq| AgentTimelineCursor {
        epoch: payload.epoch.clone(),
        seq,
    };
    TrackEvent::Page {
        parent: payload.parent_agent_id.clone(),
        child: payload.subagent_id.clone(),
        epoch: payload.epoch.clone(),
        before,
        entries,
        has_older: payload.has_older,
        reset: payload.reset || payload.stale_cursor || payload.gap,
        first: payload.start_cursor.as_value().cloned().or_else(|| {
            payload
                .rows
                .first()
                .map(|r| cursor(r.seq_start.unwrap_or(r.seq)))
        }),
        last: payload.end_cursor.as_value().cloned().or_else(|| {
            payload
                .rows
                .last()
                .map(|r| cursor(r.seq_end.unwrap_or(r.seq)))
        }),
    }
}

pub(super) fn provider_update(
    update: ProviderSubagentUpdatePayload,
    directory: &mut DirectoryState,
    live: &LiveSubscriptions,
) -> Option<TrackEvent> {
    use ProviderSubagentUpdatePayload as Update;
    let id = match &update {
        Update::Upsert {
            subscription_id, ..
        }
        | Update::Remove {
            subscription_id, ..
        }
        | Update::Timeline {
            subscription_id, ..
        } => subscription_id,
    };
    if !live.routes_event(id.as_ref()) {
        return None;
    }
    Some(match update {
        Update::Upsert { subagent, .. } => TrackEvent::Upsert(subagent),
        Update::Remove {
            parent_agent_id,
            subagent_id,
            ..
        } => TrackEvent::Remove {
            parent: parent_agent_id,
            child: subagent_id,
        },
        Update::Timeline {
            parent_agent_id,
            subagent_id,
            provider,
            item,
            timestamp,
            seq,
            epoch,
            ..
        } => {
            let entry = timeline_entry(
                directory,
                &subagent_id,
                &provider,
                &item,
                RowPlace {
                    timestamp: &timestamp,
                    epoch: Some(&epoch),
                    seq: Some(seq),
                    turn_id: None,
                },
            );
            TrackEvent::Live {
                parent: parent_agent_id,
                child: subagent_id,
                epoch,
                seq,
                entry: Box::new(entry),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_actions_target_the_child_or_exact_background_task() {
        let mut requests = Requests::default();
        let detach = requests.start(TrackCommand::Detach {
            parent: "parent".into(),
            child: "child".into(),
        });
        assert!(
            matches!(detach, SessionInboundMessage::DetachAgent { agent_id, .. } if agent_id == "child")
        );
        let stop = requests.start(TrackCommand::Stop {
            parent: "parent".into(),
            item: "task".into(),
            token: "token".into(),
        });
        assert!(
            matches!(stop, SessionInboundMessage::StopBackgroundWork { agent_id, item_id, stop_token, .. }
            if agent_id == "parent" && item_id == "task" && stop_token == "token")
        );
    }

    #[test]
    fn child_page_requests_use_a_bounded_tail_then_before_the_first_cursor() {
        let mut requests = Requests::default();
        for before in [
            None,
            Some(AgentTimelineCursor {
                epoch: "e".into(),
                seq: 25,
            }),
        ] {
            let request = requests.start(TrackCommand::Timeline {
                parent: "parent".into(),
                child: "child".into(),
                before: before.clone(),
            });
            let expected = if before.is_some() {
                AgentTimelineDirection::Before
            } else {
                AgentTimelineDirection::Tail
            };
            assert!(
                matches!(request, SessionInboundMessage::FetchProviderSubagentTimeline {
                parent_agent_id, subagent_id, direction: Some(direction), limit: Some(200), cursor, ..
            } if parent_agent_id == "parent" && subagent_id == "child" && direction == expected && cursor == before)
            );
        }
    }
}
