use super::*;
use paseo_protocol::{
    AgentBackgroundWorkItem, AgentBackgroundWorkListResponsePayload,
    AgentBackgroundWorkStopResponsePayload, AgentBackgroundWorkSummary,
    AgentBackgroundWorkUpdatePayload, ProviderBackgroundTask,
};

pub(super) const UNAVAILABLE: &str = "Background work inventory is unavailable";
pub(super) const STALE: &str = "Background work is no longer available to stop";

/// None until the provider sends its first inventory, which may itself be empty.
#[derive(Clone, Default)]
pub(super) struct Inventory(Option<Vec<AgentBackgroundWorkItem>>);

impl Inventory {
    pub(super) fn replace(
        &mut self,
        agent_id: &str,
        tasks: Vec<ProviderBackgroundTask>,
    ) -> SessionOutboundMessage {
        let previous: HashMap<_, _> = self
            .0
            .iter()
            .flatten()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let now = iso8601_utc_now();
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        for task in tasks {
            let id = if ["daemon:", "provider:", "heartbeat:"]
                .iter()
                .any(|&prefix| task.task_id.starts_with(prefix))
            {
                format!("provider:{}", task.task_id)
            } else {
                task.task_id
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            let old = previous.get(id.as_str());
            items.push(AgentBackgroundWorkItem {
                id,
                kind: task.kind,
                description: task.description,
                command: task.command.filter(|command| !command.is_empty()),
                started_at: old.map_or_else(|| now.clone(), |item| item.started_at.clone()),
                can_stop: task.can_stop.then_some(true),
                stop_token: task.can_stop.then(|| {
                    old.and_then(|item| item.stop_token.clone())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
                }),
            });
        }
        self.0 = Some(items.clone());
        SessionOutboundMessage::AgentBackgroundWorkUpdate {
            payload: Box::new(AgentBackgroundWorkUpdatePayload {
                subscription_id: None,
                agent_id: agent_id.to_owned(),
                items,
            }),
        }
    }

    pub(super) fn summary(&self) -> Option<AgentBackgroundWorkSummary> {
        self.0.as_ref().map(|items| AgentBackgroundWorkSummary {
            count: items.len() as u64,
            running_count: None,
            heartbeat_count: None,
        })
    }

    pub(super) fn list(&self) -> Result<&[AgentBackgroundWorkItem], &'static str> {
        self.0.as_deref().ok_or(UNAVAILABLE)
    }

    fn authorize_stop<'a>(&self, item_id: &'a str, token: &str) -> Result<&'a str, &'static str> {
        self.0
            .iter()
            .flatten()
            .find(|item| item.id == item_id && item.stop_token.as_deref() == Some(token))
            .ok_or(STALE)?;
        Ok(item_id.strip_prefix("provider:").unwrap_or(item_id))
    }
}

impl AgentService {
    async fn background_inventory<T>(
        &self,
        agent_id: &str,
        read: impl FnOnce(&[AgentBackgroundWorkItem]) -> T,
    ) -> Result<T, String> {
        let record = lookup_agent_record(&self.inner, agent_id).await?;
        let state = self.inner.state.lock().await;
        let live = state.live.get(agent_id);
        check_visible_agent(agent_id, record.as_ref(), live)?;
        let inventory = &live.ok_or(UNAVAILABLE)?.background;
        Ok(read(inventory.list()?))
    }

    pub(crate) async fn handle_list_background_work(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
    ) {
        let result = self.background_inventory(&agent_id, <[_]>::to_vec).await;
        let daemon = work::items(&self.inner.storage.work().get(&agent_id));
        let (items, error) = match result {
            Ok(mut items) => {
                items.extend(daemon);
                (items, None)
            }
            // The daemon's own items outlive the provider session.
            Err(error) if error == UNAVAILABLE && !daemon.is_empty() => (daemon, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentBackgroundWorkListResponse {
            payload: Box::new(AgentBackgroundWorkListResponsePayload {
                request_id,
                agent_id,
                items,
                error: error.into(),
            }),
        })
        .await;
    }

    pub(crate) async fn handle_stop_background_work(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
        item_id: String,
        stop_token: String,
    ) {
        let result = if work::is_daemon_item(&item_id) {
            if ctx.has_any_permission(&[paseo_protocol::DaemonPermission::AutomationManage]) {
                self.stop_daemon_work(&agent_id, &item_id, &stop_token)
                    .await
            } else {
                Err("Managing automation is required to stop daemon background work".into())
            }
        } else {
            self.request_stop(&agent_id, item_id.clone(), stop_token)
                .await
        };
        ctx.send_session(SessionOutboundMessage::AgentBackgroundWorkStopResponse {
            payload: Box::new(AgentBackgroundWorkStopResponsePayload {
                request_id,
                agent_id,
                item_id,
                error: result.err().into(),
            }),
        })
        .await;
    }

    async fn request_stop(
        &self,
        agent_id: &str,
        item_id: String,
        stop_token: String,
    ) -> Result<(), String> {
        self.background_inventory(agent_id, |_| ()).await?;
        let commands = session_command_sender(self.inner.clone(), agent_id)
            .await
            .ok_or(STALE)?;
        let (respond, response) = oneshot::channel();
        commands
            .send(SessionCommand::StopTask {
                item_id,
                stop_token,
                respond,
            })
            .await
            .map_err(|_| STALE)?;
        response.await.map_err(|_| STALE)?
    }
}

/// Validate inside the session actor so updates processed while the command
/// waited in the queue can invalidate its token.
pub(super) async fn stop_task(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &mut ProviderSession,
    item_id: &str,
    stop_token: &str,
    respond: oneshot::Sender<Result<(), String>>,
) {
    let authorized = inner
        .state
        .lock()
        .await
        .live
        .get(agent_id)
        .ok_or(STALE)
        .and_then(|live| live.background.authorize_stop(item_id, stop_token));
    match authorized {
        Ok(task_id) => {
            if let Some(control) = session.control() {
                let stop = control.stop_task(task_id);
                tokio::spawn(async move {
                    let _ = respond.send(stop.await);
                });
            } else {
                let _ = respond.send(Err(format!(
                    "Provider '{}' does not support stopping background tasks",
                    session.provider_id()
                )));
            }
        }
        Err(error) => {
            let _ = respond.send(Err(error.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, can_stop: bool) -> ProviderBackgroundTask {
        ProviderBackgroundTask {
            task_id: id.to_owned(),
            kind: "shell".into(),
            description: None,
            command: Some("pwd".into()),
            can_stop,
        }
    }

    #[test]
    fn inventory_distinguishes_unknown_and_empty_and_rejects_stale_tokens() {
        let mut inventory = Inventory::default();
        assert_eq!(inventory.list().unwrap_err(), UNAVAILABLE);
        assert!(inventory.summary().is_none());
        let tasks = vec![
            task("heartbeat:a", true),
            task("heartbeat:a", false),
            task("provider:b", true),
            task("daemon:c", false),
            task("regular", true),
        ];
        let SessionOutboundMessage::AgentBackgroundWorkUpdate { payload } =
            inventory.replace("agent", tasks.clone())
        else {
            panic!("expected inventory update")
        };
        assert_eq!(inventory.list().unwrap(), payload.items);
        assert_eq!(inventory.summary().unwrap().count, 4);
        assert_eq!(
            payload
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            [
                "provider:heartbeat:a",
                "provider:provider:b",
                "provider:daemon:c",
                "regular"
            ]
        );
        let id = &payload.items[0].id;
        let token = payload.items[0].stop_token.as_deref().unwrap();
        assert_eq!(uuid::Uuid::parse_str(token).unwrap().get_version_num(), 4);
        inventory.replace("agent", tasks);
        assert_eq!(inventory.list().unwrap(), payload.items);
        assert_eq!(inventory.authorize_stop(id, token), Ok("heartbeat:a"));
        assert_eq!(
            inventory.authorize_stop("provider:provider:b", token),
            Err(STALE)
        );
        assert_eq!(
            inventory.authorize_stop("provider:daemon:c", ""),
            Err(STALE)
        );
        inventory.replace("agent", vec![task("heartbeat:a", false)]);
        assert_eq!(inventory.authorize_stop(id, token), Err(STALE));
        inventory.replace("agent", vec![task("heartbeat:a", true)]);
        assert_eq!(inventory.authorize_stop(id, token), Err(STALE));
        let restored = inventory.list().unwrap()[0].stop_token.clone().unwrap();
        inventory.replace("agent", vec![]);
        assert!(inventory.list().unwrap().is_empty());
        assert_eq!(inventory.summary().unwrap().count, 0);
        assert_eq!(inventory.authorize_stop(id, &restored), Err(STALE));
        inventory.replace("agent", vec![task("heartbeat:a", true)]);
        assert_eq!(inventory.authorize_stop(id, &restored), Err(STALE));
    }
}
