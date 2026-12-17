//! Queue RPCs share the events socket. Use the client request builders and route
//! replies here, since a blocking request() would consume unrelated live frames.
use super::{BridgeCommand, BridgeEvent, LIVE_SUBSCRIPTION_TIMEOUT, new_request_id, time};
use crate::i18n::{LangHandle, tr};
use paseo_protocol::{SessionInboundMessage, SessionOutboundMessage, SyncCursor};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct QueueRequests {
    lang: LangHandle,
    /// The peer host whose queue this connection serves; `None` for the displayed session.
    server_id: Option<String>,
    pending: Option<(String, String, time::Instant)>,
    current: Option<(String, String)>,
    // Keep edits correlated even if the user switches tabs before the reply.
    edits: HashSet<String>,
    dismissals: HashMap<String, (String, String)>,
}

impl QueueRequests {
    pub(super) fn new(lang: LangHandle) -> Self {
        Self {
            lang,
            ..Self::default()
        }
    }

    /// Queue requests on the dedicated connection to a displayed remote agent's host.
    pub(super) fn for_host(lang: LangHandle, server_id: String) -> Self {
        Self {
            lang,
            server_id: Some(server_id),
            ..Self::default()
        }
    }

    pub(super) async fn select(
        &mut self,
        client: &mut super::DaemonClient,
        live: &mut super::LiveSubscriptions,
        agent: Option<&str>,
    ) -> Result<(), paseo_client::ClientError> {
        if let Some(id) = self.release() {
            client.send(live.release_request(&id)).await?;
        }
        if let Some(agent) = agent {
            client.send(self.subscribe(agent)).await?;
        }
        Ok(())
    }

    pub(super) fn expired(&self, now: time::Instant) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(_, _, deadline)| now >= *deadline)
    }

    pub(super) fn release(&mut self) -> Option<String> {
        self.pending = None;
        self.current.take().map(|(_, id)| id)
    }

    pub(super) fn selected(&self) -> Option<&str> {
        self.pending
            .as_ref()
            .map(|(agent, ..)| agent.as_str())
            .or_else(|| self.current.as_ref().map(|(agent, _)| agent.as_str()))
    }

    pub(super) fn subscribe(&mut self, agent_id: &str) -> SessionInboundMessage {
        let id = new_request_id();
        let message = paseo_client::agent_queue_sync_request(&id, agent_id, true, None);
        self.pending = Some((
            agent_id.to_owned(),
            id,
            time::Instant::now() + LIVE_SUBSCRIPTION_TIMEOUT,
        ));
        message
    }

    pub(super) fn action(&mut self, command: BridgeCommand) -> SessionInboundMessage {
        let id = new_request_id();
        self.action_message(id, command)
    }

    /// Builds a queue action and returns its request id, so a detached connection can await the
    /// correlated reply (#619).
    pub(super) fn action_with_id(
        &mut self,
        command: BridgeCommand,
    ) -> (String, SessionInboundMessage) {
        let id = new_request_id();
        let message = self.action_message(id.clone(), command);
        (id, message)
    }

    fn action_message(&mut self, id: String, command: BridgeCommand) -> SessionInboundMessage {
        match command {
            BridgeCommand::WithdrawQueued {
                agent_id,
                message_id,
                edit,
                ..
            } => {
                let message =
                    paseo_client::agent_queue_withdraw_request(&id, &agent_id, &message_id);
                if edit {
                    self.edits.insert(id);
                } else {
                    self.dismissals.insert(id, (agent_id, message_id));
                }
                message
            }
            BridgeCommand::PromoteQueued {
                agent_id,
                message_id,
                behavior,
                ..
            } => paseo_client::agent_queue_promote_request(&id, &agent_id, &message_id, behavior),
            _ => unreachable!("only queue actions"),
        }
    }

    pub(super) fn reject(&mut self, id: &str) -> Option<(String, String)> {
        self.edits.remove(id);
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, request, _)| request == id)
        {
            self.pending = None;
        }
        self.dismissals.remove(id)
    }

    pub(super) fn reply(
        &mut self,
        message: &SessionOutboundMessage,
        releases: &mut Vec<String>,
    ) -> Option<BridgeEvent> {
        let lang = self.lang.get();
        let queue_error = |message: &str| BridgeEvent::Error {
            title: tr(lang, "メッセージキュー").into(),
            message: message.into(),
        };
        match message {
            SessionOutboundMessage::AgentQueueSyncResponse { payload } => {
                let Some((agent_id, _, _)) =
                    self.pending.take_if(|(_, id, _)| id == &payload.request_id)
                else {
                    // A superseded selection may have acquired an owner after deselection.
                    if let Some(id) = &payload.subscription_id
                        && self
                            .current
                            .as_ref()
                            .is_none_or(|(_, current)| current != id)
                    {
                        releases.push(id.clone());
                    }
                    return None;
                };
                if let Some(error) = &payload.error.0 {
                    return Some(queue_error(error));
                }
                let (Some(id), Some(sync), Some(snapshot)) = (
                    payload.subscription_id.as_ref().filter(|id| !id.is_empty()),
                    &payload.sync,
                    &payload.snapshot,
                ) else {
                    releases.extend(payload.subscription_id.clone());
                    return Some(queue_error(tr(
                        lang,
                        "メッセージキューの購読応答が不完全です",
                    )));
                };
                self.current = Some((agent_id.clone(), id.clone()));
                Some(BridgeEvent::QueueSnapshot {
                    server_id: self.server_id.clone(),
                    agent_id,
                    snapshot: snapshot.clone(),
                    cursor: SyncCursor {
                        epoch: sync.epoch.clone(),
                        after_seq: sync.head_seq,
                    },
                })
            }
            SessionOutboundMessage::AgentQueueUpdate { payload } => {
                let (agent_id, id) = self.current.as_ref()?;
                (payload.subscription_id.as_ref() == Some(id)).then(|| BridgeEvent::QueueUpdate {
                    server_id: self.server_id.clone(),
                    agent_id: agent_id.clone(),
                    update: (**payload).clone(),
                })
            }
            SessionOutboundMessage::AgentQueueWithdrawResponse { payload } => {
                let edit = self.edits.remove(&payload.request_id);
                self.dismissals.remove(&payload.request_id);
                if payload.error.0.is_some() || !payload.withdrawn {
                    return Some(BridgeEvent::QueueWithdrawalFailed {
                        server_id: self.server_id.clone(),
                        agent_id: payload.agent_id.clone(),
                        message_id: payload.message_id.clone(),
                        error: payload.error.0.clone(),
                    });
                }
                if edit {
                    return Some(BridgeEvent::QueueEdit {
                        server_id: self.server_id.clone(),
                        agent_id: payload.agent_id.clone(),
                        item: Box::new(payload.item.as_value()?.clone()),
                    });
                }
                None
            }
            SessionOutboundMessage::AgentQueuePromoteResponse { payload } => {
                payload.error.0.as_deref().map(queue_error)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn late_queue_subscription_is_released_and_cannot_route_updates_to_another_agent() {
        let mut queue = QueueRequests::default();
        let mut releases = vec![];
        let subscribed = |request: SessionInboundMessage, id: &str| {
            let SessionInboundMessage::AgentQueueSync(request) = request else {
                panic!()
            };
            assert!(request.subscribe.is_some() && request.sync.is_none());
            SessionOutboundMessage::AgentQueueSyncResponse {
                payload: serde_json::from_value(json!({
                    "requestId": request.request_id, "subscriptionId": id,
                    "sync": {"mode":"snapshot", "epoch":"epoch", "headSeq":0},
                    "snapshot": {"items":[], "meta":{"held":false}}, "error":null
                }))
                .unwrap(),
            }
        };
        let update = |id: &str| SessionOutboundMessage::AgentQueueUpdate {
            payload: serde_json::from_value(json!({
                "subscriptionId": id, "epoch":"epoch", "prevSeq":0, "seq":1,
                "event":{"upserts":[], "removals":[]}
            }))
            .unwrap(),
        };
        let stale = subscribed(queue.subscribe("first"), "old");
        assert_eq!(queue.release(), None);
        let current = subscribed(queue.subscribe("second"), "new");
        assert!(queue.reply(&stale, &mut releases).is_none());
        assert_eq!(releases, ["old"]);
        assert!(matches!(queue.reply(&current, &mut releases),
            Some(BridgeEvent::QueueSnapshot {agent_id, ..}) if agent_id == "second"));
        assert!(queue.reply(&update("old"), &mut releases).is_none());
        assert!(matches!(queue.reply(&update("new"), &mut releases),
            Some(BridgeEvent::QueueUpdate {agent_id, ..}) if agent_id == "second"));
        assert_eq!(queue.release().as_deref(), Some("new"));
        assert!(queue.reply(&update("new"), &mut releases).is_none());
    }

    #[test]
    fn edit_action_reply_emits_queue_edit_for_the_edited_item() {
        let mut queue =
            QueueRequests::for_host(LangHandle::new(crate::i18n::Lang::En), "peer".into());
        let (request_id, message) = queue.action_with_id(BridgeCommand::WithdrawQueued {
            server_id: Some("peer".into()),
            agent_id: "agent".into(),
            message_id: "q1".into(),
            edit: true,
        });
        let SessionInboundMessage::AgentQueueWithdraw(request) = message else {
            panic!("expected a queue withdraw request");
        };
        assert_eq!(request.request_id, request_id);
        let response = SessionOutboundMessage::AgentQueueWithdrawResponse {
            payload: serde_json::from_value(json!({
                "requestId": request.request_id,
                "agentId": "agent",
                "messageId": "q1",
                "withdrawn": true,
                "item": {
                    "id": "q1", "seq": 1, "text": "edited text",
                    "enqueuedAt": "2026-12-15T00:00:00Z", "sender": {"kind": "user"},
                    "held": false, "state": "queued"
                },
                "reason": null,
                "error": null
            }))
            .unwrap(),
        };
        let mut releases = vec![];
        match queue.reply(&response, &mut releases) {
            Some(BridgeEvent::QueueEdit {
                server_id,
                agent_id,
                item,
            }) => {
                assert_eq!(server_id.as_deref(), Some("peer"));
                assert_eq!(agent_id, "agent");
                assert_eq!(item.text, "edited text");
            }
            other => panic!("expected QueueEdit, got {other:?}"),
        }
    }
}
