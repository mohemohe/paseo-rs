//! Daemon-owned queue. Collection versions and delivery sequence numbers are independent.
use super::*;
use crate::state::queue_key;
use paseo_protocol::{
    ActiveTurnBehavior, AgentQueueSnapshot, AgentQueueUpdatePayload, QueuedItem, SyncCursor,
};

#[derive(Default)]
pub(crate) struct Queue {
    cursor: Option<SyncCursor>,
    items: Vec<QueuedItem>,
    held: bool,
    // Keep daemon rows intact for rollback and admission checks.
    additions: Vec<QueuedItem>,
    hidden: HashSet<String>,
    visible: Option<Vec<QueuedItem>>,
}

impl Queue {
    pub(super) fn contains(&self, id: &str) -> bool {
        self.items.iter().any(|item| item.id == id)
    }

    fn refresh(&mut self) {
        self.additions
            .retain(|a| !self.items.iter().any(|i| i.id == a.id));
        self.hidden.retain(|id| {
            self.items
                .iter()
                .chain(&self.additions)
                .any(|i| &i.id == id)
        });
        self.visible = (!self.additions.is_empty() || !self.hidden.is_empty()).then(|| {
            let mut rows = self.items.clone();
            for addition in &self.additions {
                let mut row = addition.clone();
                row.seq = rows.last().map_or(1, |last| last.seq.saturating_add(1));
                rows.push(row);
            }
            rows.retain(|i| !self.hidden.contains(&i.id));
            rows
        });
    }

    pub(crate) fn enqueue(
        &mut self,
        id: &str,
        text: &str,
        images: &[ComposerImage],
        ready: &[AgentAttachment],
        switch: Option<&QueuedProviderSwitch>,
    ) {
        let mut attachments = ready.to_vec();
        attachments.extend(images.iter().enumerate().map(|(index, image)| {
            AgentAttachment::UploadedFile {
                id: format!("{id}-{index}"),
                file_name: match &image.source {
                    ImageSource::Path(path) => path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    ImageSource::File { name, .. } => name.clone(),
                    ImageSource::Bytes(_) => "image".into(),
                },
                mime_type: image.mime_type.clone(),
                size: 0,
                path: String::new(),
                role: Some(paseo_protocol::UploadedFileRole::Image),
            }
        }));
        self.additions.push(QueuedItem {
            id: id.into(),
            text: text.trim().into(),
            seq: 0,
            // Only the daemon timestamp is meaningful. The track orders by seq.
            enqueued_at: String::new(),
            attachments: (!attachments.is_empty()).then_some(attachments),
            sender: paseo_protocol::QueuedMessageSender::User,
            held: false,
            state: paseo_protocol::QueuedMessageState::Queued,
            provider_switch: switch.cloned(),
        });
        self.refresh();
    }

    pub(crate) fn rollback_enqueue(&mut self, id: &str) {
        self.additions.retain(|i| i.id != id);
        self.refresh();
    }

    pub(crate) fn rollback_withdraw(&mut self, id: &str) {
        self.hidden.remove(id);
        self.refresh();
    }
}

impl State {
    pub(crate) fn queue_item_busy(&self, agent_id: &str, id: &str) -> bool {
        self.queues.get(agent_id).is_some_and(|queue| {
            queue.additions.iter().any(|item| item.id == id)
                || queue.items.iter().any(|item| {
                    item.id == id && item.state == paseo_protocol::QueuedMessageState::Dispatching
                })
        })
    }

    // Accepted sends leave pending_sends. Without a subscription we can miss
    // both admission and removal, so only keep uploads still awaiting a reply.
    pub(crate) fn prune_unfocused_additions(&mut self) {
        let focused = self.focused_queue_key();
        let local_focused = self.focused_queue_agent().map(str::to_owned);
        for send in self.compose.pending_sends.values_mut() {
            if send.queued && local_focused.as_ref() != Some(&send.agent_id) {
                send.queue_subscription_interrupted = true;
            }
        }
        for (agent, queue) in &mut self.queues {
            if focused.as_deref() == Some(agent.as_str()) || queue.additions.is_empty() {
                continue;
            }
            queue.additions.retain(|item| {
                self.compose
                    .pending_sends
                    .values()
                    .any(|send| send.queued && &send.agent_id == agent && send.sent_id == item.id)
            });
            queue.refresh();
        }
    }

    /// The queue key of the composer the window shows: the remote agent's while one is in use.
    pub(crate) fn focused_queue_key(&self) -> Option<String> {
        if let Some(view) = self.active_remote() {
            return Some(queue_key(Some(&view.server_id), &view.agent_id));
        }
        self.focused_queue_agent().map(str::to_owned)
    }

    pub(super) fn reconcile_returned_enqueue(&mut self, agent_id: String, id: &str) {
        if self.focused_queue_agent() != Some(agent_id.as_str()) {
            return;
        }
        // The return snapshot may predate admission, or miss delivery entirely.
        // Remove only this overlay and let a fresh snapshot supply any real row.
        if let Some(queue) = self.queues.get_mut(&agent_id) {
            queue.rollback_enqueue(id);
            if !queue.contains(id) && !is_recorded(self, &agent_id, id) {
                self.queue_command(BridgeCommand::SyncQueue {
                    server_id: None,
                    agent_id,
                });
            }
        }
    }

    pub fn supports_agent_message_queue(&self) -> bool {
        self.queue_supported
    }

    /// Whether the host owning a composer advertises the message queue.
    pub(crate) fn supports_agent_message_queue_for(&self, server_id: Option<&str>) -> bool {
        match server_id {
            None => self.queue_supported,
            Some(id) if Some(id) == crate::state::displayed_host(self) => self.queue_supported,
            Some(id) => self
                .remote_host_features
                .get(id)
                .map_or(self.queue_supported, |features| {
                    features.contains(paseo_protocol::AGENT_MESSAGE_QUEUE_FEATURE)
                }),
        }
    }

    pub fn queued_items(&self, agent_id: &str) -> &[QueuedItem] {
        self.queues
            .get(agent_id)
            .map_or(&[], |q| q.visible.as_deref().unwrap_or(&q.items))
    }

    pub(crate) fn queued_items_for(&self, key: &ComposerDraftKey) -> &[QueuedItem] {
        self.queued_items(&key.queue_key())
    }

    pub(crate) fn queue_held(&self, agent_id: &str) -> bool {
        self.queues
            .get(agent_id)
            .is_some_and(|q| q.held && q.additions.is_empty())
    }

    pub(crate) fn queue_held_for(&self, key: &ComposerDraftKey) -> bool {
        self.queue_held(&key.queue_key())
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
        queue_key: String,
        snapshot: AgentQueueSnapshot,
        cursor: SyncCursor,
    ) {
        let mut items: Vec<_> = snapshot.items.into_iter().map(|v| v.value).collect();
        items.sort_by_key(|item| item.seq);
        let queue = self.queues.entry(queue_key).or_default();
        queue.items = items;
        queue.cursor = Some(cursor);
        queue.held = snapshot.meta.held;
        queue.refresh();
        forget_recorded_sends(self);
    }

    #[cfg(test)]
    pub(crate) fn queue_update(&mut self, agent_id: String, update: AgentQueueUpdatePayload) {
        self.queue_update_host(None, agent_id, update);
    }

    pub(crate) fn queue_update_host(
        &mut self,
        server_id: Option<String>,
        agent_id: String,
        update: AgentQueueUpdatePayload,
    ) {
        let key = queue_key(server_id.as_deref(), &agent_id);
        let queue = self.queues.entry(key).or_default();
        // Ignore buffered events after requesting a replacement snapshot.
        let Some(cursor) = &mut queue.cursor else {
            return;
        };
        if cursor.epoch != update.epoch || cursor.after_seq != update.prev_seq {
            queue.cursor = None;
            self.queue_command(BridgeCommand::SyncQueue {
                server_id,
                agent_id,
            });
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
        queue.additions.retain(|item| !changed.contains(&item.id));
        queue
            .items
            .extend(delta.upserts.into_iter().map(|v| v.value));
        queue.items.sort_by_key(|item| item.seq);
        queue.refresh();
        forget_recorded_sends(self);
    }

    fn queue_command(&mut self, command: BridgeCommand) -> bool {
        if !self
            .bridge_commands
            .as_ref()
            .is_some_and(|commands| commands.send(command).is_ok())
        {
            self.visible_error = Some(VisibleError {
                title: tr(self.settings.lang(), FAILED_TO_SEND).into(),
                message: tr(self.settings.lang(), "デーモンブリッジを利用できません").into(),
            });
            return false;
        }
        true
    }

    pub fn withdraw_queued(&mut self, agent_id: &str, id: &str, edit: bool) {
        self.withdraw_queued_host(None, agent_id, id, edit);
    }

    pub(crate) fn withdraw_queued_key(&mut self, key: &ComposerDraftKey, id: &str, edit: bool) {
        if edit {
            self.queue_edits.insert(id.to_owned(), key.clone());
        }
        self.withdraw_queued_host(key.server_id.clone(), &key.agent_id, id, edit);
    }

    fn withdraw_queued_host(
        &mut self,
        server_id: Option<String>,
        agent_id: &str,
        id: &str,
        edit: bool,
    ) {
        let owner = queue_key(server_id.as_deref(), agent_id);
        if self.queue_item_busy(&owner, id) {
            return;
        }
        if !self.live_mode {
            if let Some(queue) = self.queues.get_mut(&owner)
                && let Some(index) = queue.items.iter().position(|item| item.id == id)
            {
                let item = queue.items.remove(index);
                if edit {
                    self.restore_queued_host(server_id.as_deref(), agent_id, item);
                }
            }
            return;
        }
        if self.queue_command(BridgeCommand::WithdrawQueued {
            server_id,
            agent_id: agent_id.into(),
            message_id: id.into(),
            edit,
        }) && !edit
            && let Some(queue) = self.queues.get_mut(&owner)
        {
            queue.hidden.insert(id.into());
            queue.refresh();
        }
    }

    pub fn promote_queued(&mut self, agent_id: &str, id: &str) {
        self.promote_queued_host(None, agent_id, id);
    }

    pub(crate) fn promote_queued_key(&mut self, key: &ComposerDraftKey, id: &str) {
        self.promote_queued_host(key.server_id.clone(), &key.agent_id, id);
    }

    fn promote_queued_host(&mut self, server_id: Option<String>, agent_id: &str, id: &str) {
        let owner = queue_key(server_id.as_deref(), agent_id);
        if self.queue_item_busy(&owner, id) {
            return;
        }
        if !self.live_mode {
            if let Some(queue) = self.queues.get_mut(&owner)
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
            server_id,
            agent_id: agent_id.into(),
            message_id: id.into(),
            behavior,
        });
    }

    #[cfg(test)]
    pub(crate) fn restore_queued(&mut self, agent_id: &str, item: QueuedItem) {
        self.restore_queued_host(None, agent_id, item);
    }

    pub(crate) fn restore_queued_host(
        &mut self,
        server_id: Option<&str>,
        agent_id: &str,
        item: QueuedItem,
    ) {
        // The user can switch tabs while the host is answering.
        let from = self.queue_edits.remove(&item.id);
        let from = from.map(|key| self.shown_composer_key(key));
        let key = match server_id {
            _ if let Some(from) = from => from,
            Some(server_id) => self.remote_composer_key(server_id, agent_id),
            None => {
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
                // The plugin's chat it was taken from, or the agent's tab.
                self.chat_composer_key()
                    .filter(|key| !key.is_remote() && key.agent_id == agent_id)
                    .unwrap_or_else(|| ComposerDraftKey::new(&workspace.id, agent_id))
            }
        };
        let server_id = server_id
            .map(str::to_owned)
            .or_else(|| crate::state::displayed_host(self).map(str::to_owned));
        let now = Instant::now();
        let attachments = item
            .attachments
            .unwrap_or_default()
            .into_iter()
            .map(|value| {
                let attachment =
                    ComposerAttachment::from_wire(self.compose.next_attachment_id(), value, None);
                if let Some(path) = attachment.restored_image_path()
                    && !path.is_empty()
                    && message_thumbnail_needs_fetch(
                        &self.compose.message_thumbnails,
                        &message_image_key(server_id.as_deref(), path),
                        now,
                    )
                {
                    request_message_image(self, server_id.as_deref(), path.to_owned());
                }
                attachment
            })
            .collect();
        put_back(self, &key, item.text, attachments, true);
        if let Some(switch) = item.provider_switch {
            provider_switch::restage(self, &key, switch);
        }
    }
}
