//! Daemon-owned queue. Collection versions and delivery sequence numbers are independent.
use super::*;
use paseo_protocol::{
    ActiveTurnBehavior, AgentQueueSnapshot, AgentQueueUpdatePayload, QueuedItem, SyncCursor,
};

#[derive(Default)]
pub(crate) struct Queue {
    cursor: Option<SyncCursor>,
    items: Vec<QueuedItem>,
    held: bool,
}

impl State {
    pub fn supports_agent_message_queue(&self) -> bool {
        self.queue_supported
    }

    pub fn queued_items(&self, agent_id: &str) -> &[QueuedItem] {
        self.queues.get(agent_id).map_or(&[], |q| &q.items)
    }

    pub(crate) fn queue_held(&self, agent_id: &str) -> bool {
        self.queues.get(agent_id).is_some_and(|q| q.held)
    }

    pub(crate) fn mock_queue(&mut self, agent_id: String, mut items: Vec<QueuedItem>) {
        self.queue_supported = true;
        items.sort_by_key(|item| item.seq);
        self.queues.insert(
            agent_id,
            Queue {
                items,
                ..Queue::default()
            },
        );
    }

    pub(crate) fn queue_snapshot(
        &mut self,
        agent_id: String,
        snapshot: AgentQueueSnapshot,
        cursor: SyncCursor,
    ) {
        let mut items: Vec<_> = snapshot.items.into_iter().map(|v| v.value).collect();
        items.sort_by_key(|item| item.seq);
        self.queues.insert(
            agent_id,
            Queue {
                items,
                cursor: Some(cursor),
                held: snapshot.meta.held,
            },
        );
        forget_recorded_sends(self);
    }

    pub(crate) fn queue_update(&mut self, agent_id: String, update: AgentQueueUpdatePayload) {
        let queue = self.queues.entry(agent_id.clone()).or_default();
        // Ignore buffered events after requesting a replacement snapshot.
        let Some(cursor) = &mut queue.cursor else {
            return;
        };
        if cursor.epoch != update.epoch || cursor.after_seq != update.prev_seq {
            queue.cursor = None;
            self.queue_command(BridgeCommand::SyncQueue { agent_id });
            return;
        }
        cursor.after_seq = update.seq;
        let delta = update.event;
        if let Some(meta) = delta.meta {
            queue.held = meta.held;
        }
        let changed: HashSet<_> = delta
            .removals
            .iter()
            .map(|r| &r.id)
            .chain(delta.upserts.iter().map(|v| &v.value.id))
            .collect();
        queue.items.retain(|item| !changed.contains(&item.id));
        queue
            .items
            .extend(delta.upserts.into_iter().map(|v| v.value));
        queue.items.sort_by_key(|item| item.seq);
        forget_recorded_sends(self);
    }

    fn queue_command(&mut self, command: BridgeCommand) {
        if !self
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok())
        {
            self.visible_error = Some(VisibleError {
                title: tr(self.settings.lang(), FAILED_TO_SEND).into(),
                message: tr(self.settings.lang(), "デーモンブリッジを利用できません").into(),
            });
        }
    }

    pub fn withdraw_queued(&mut self, agent_id: &str, id: &str, edit: bool) {
        if !self.live_mode {
            if let Some(queue) = self.queues.get_mut(agent_id)
                && let Some(index) = queue.items.iter().position(|item| item.id == id)
            {
                let item = queue.items.remove(index);
                if edit {
                    self.restore_queued(agent_id, item);
                }
            }
            return;
        }
        self.queue_command(BridgeCommand::WithdrawQueued {
            agent_id: agent_id.into(),
            message_id: id.into(),
            edit,
        });
    }

    pub fn promote_queued(&mut self, agent_id: &str, id: &str) {
        if !self.live_mode {
            if let Some(queue) = self.queues.get_mut(agent_id)
                && let Some(index) = queue.items.iter().position(|item| item.id == id)
            {
                queue.items.drain(..=index);
            }
            return;
        }
        let behavior = match self.settings.send_behavior {
            crate::preferences::SendBehavior::Interrupt => ActiveTurnBehavior::Interrupt,
            _ => ActiveTurnBehavior::Steer,
        };
        self.queue_command(BridgeCommand::PromoteQueued {
            agent_id: agent_id.into(),
            message_id: id.into(),
            behavior,
        });
    }

    pub(crate) fn restore_queued(&mut self, agent_id: &str, item: QueuedItem) {
        // The user can switch tabs while the host is answering.
        let Some(workspace) = self
            .workspaces
            .iter()
            .find(|ws| ws.agents.iter().any(|agent| agent.id == agent_id))
        else {
            self.visible_error = Some(VisibleError {
                title: tr(self.settings.lang(), FAILED_TO_SEND).into(),
                message: item.text,
            });
            return;
        };
        let key = ComposerDraftKey::new(&workspace.id, agent_id);
        let attachments = item
            .attachments
            .unwrap_or_default()
            .into_iter()
            .map(|value| {
                let attachment =
                    ComposerAttachment::from_wire(self.compose.next_attachment_id(), value, None);
                if let Some(path) = attachment.restored_image_path()
                    && !path.is_empty()
                    && !self.compose.message_thumbnails.contains_key(path)
                {
                    request_message_image(self, path.to_owned());
                }
                attachment
            })
            .collect();
        put_back(self, &key, item.text, attachments, true);
    }
}
