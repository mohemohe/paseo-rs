//! The queue's delivery sequence is durable. Collection versions are scoped to a
//! daemon epoch and describe edits, including state transitions and removals.
use super::*;
use paseo_core::agent_message_queue::{PromoteStoreResult, SqliteAgentMessageQueueStore};
use paseo_core::database::DatabaseResult;
use paseo_protocol::{
    ActiveTurnBehavior, AgentQueueDelta, AgentQueueMeta, AgentQueueMissReason,
    AgentQueuePromoteRequestPayload, AgentQueuePromoteResponsePayload, AgentQueueSnapshot,
    AgentQueueSyncRequestPayload, AgentQueueSyncResponsePayload, AgentQueueUpdatePayload,
    AgentQueueWithdrawRequestPayload, AgentQueueWithdrawResponsePayload, QueuedItem,
    QueuedMessageSender, SyncCursor, SyncMode, SyncReason, SyncResponseMeta, VersionedQueuedItem,
    VersionedRemoval,
};

const MAX_RETAINED: usize = 128;
const MAX_TOMBSTONES: usize = 5_000;

pub(super) fn project(row: &PersistedQueuedMessage) -> Result<QueuedItem, String> {
    let sender = match &row.source {
        None => QueuedMessageSender::User,
        Some(source) => {
            let mut value = source.lossy_value().clone();
            let kind = value["kind"]
                .as_str()
                .ok_or("Missing queued message source kind")?;
            value["kind"] = Value::String(kind.replace('-', "_"));
            for key in ["serverId", "title"] {
                if value[key].as_str().is_none_or(str::is_empty)
                    && let Some(object) = value.as_object_mut()
                {
                    object.remove(key);
                }
            }
            serde_json::from_value(value).map_err(|error| error.to_string())?
        }
    };
    let attachments = row
        .attachments
        .iter()
        .map(|attachment| serde_json::from_value(attachment.lossy_value().clone()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(QueuedItem {
        id: row.id.lossy().to_owned(),
        seq: row
            .seq
            .try_into()
            .map_err(|_| "Invalid queued message sequence")?,
        enqueued_at: row.enqueued_at.clone(),
        text: row.text.lossy().to_owned(),
        attachments: (!attachments.is_empty()).then_some(attachments),
        sender,
        held: row.held,
        state: match row.state {
            QueuedMessageState::Queued => paseo_protocol::QueuedMessageState::Queued,
            QueuedMessageState::Dispatching => paseo_protocol::QueuedMessageState::Dispatching,
        },
        provider_switch: row
            .provider_switch
            .as_ref()
            .map(|switch| serde_json::from_value(switch.lossy_value().clone()))
            .transpose()
            .map_err(|error| error.to_string())?,
    })
}

type Partition = Arc<Mutex<Collection>>;

#[derive(Default)]
pub(super) struct QueueCollections(std::sync::Mutex<VecDeque<(String, Partition)>>);

impl QueueCollections {
    // An in-flight operation or a registered subscription pins its partition.
    pub(super) fn partition(&self, id: &str) -> Partition {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries
            .iter()
            .position(|(key, _)| key == id)
            .and_then(|index| entries.remove(index))
            .unwrap_or_else(|| (id.to_owned(), Arc::new(Mutex::new(Collection::new()))));
        let partition = entry.1.clone();
        entries.push_front(entry);
        let mut idle = 0;
        entries.retain(|(_, part)| {
            if Arc::strong_count(part) == 1 {
                idle += 1;
                return idle <= MAX_RETAINED;
            }
            true
        });
        partition
    }
}

struct Subscriber {
    outbound: OutboundSender,
    tag: Option<String>,
}

pub(super) struct Collection {
    epoch: String,
    head: u64,
    meta_seq: u64,
    held: bool,
    items: Vec<VersionedQueuedItem>,
    removals: VecDeque<VersionedRemoval>,
    expired_through: u64,
    subscribers: Vec<Weak<Subscriber>>,
}

impl Collection {
    fn new() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().to_string(),
            head: 0,
            meta_seq: 0,
            held: false,
            items: Vec::new(),
            removals: VecDeque::new(),
            expired_through: 0,
            subscribers: Vec::new(),
        }
    }

    // Match upstream VersionedCollection.replaceAll: assign versions to changed
    // values in delivery order, then metadata, then removals. A reinsert replaces
    // its tombstone, so a catch-up contains just the latest state of each id.
    fn replace(&mut self, rows: Vec<QueuedItem>) {
        let held = !rows.is_empty() && rows.iter().all(|row| row.held);
        let mut previous = std::mem::take(&mut self.items);
        for value in rows {
            if let Some(index) = previous.iter().position(|old| old.value.id == value.id) {
                let old = previous.remove(index);
                if old.value == value {
                    self.items.push(old);
                    continue;
                }
            } else {
                self.removals.retain(|removed| removed.id != value.id);
            }
            self.head += 1;
            self.items.push(VersionedQueuedItem {
                seq: self.head,
                value,
            });
        }
        self.items.sort_by_key(|item| item.seq);
        if self.meta_seq == 0 || self.held != held {
            self.head += 1;
            self.meta_seq = self.head;
            self.held = held;
        }
        for removed in previous {
            self.head += 1;
            self.removals.push_back(VersionedRemoval {
                id: removed.value.id,
                seq: self.head,
            });
            if self.removals.len() > MAX_TOMBSTONES {
                self.expired_through = self.removals.pop_front().unwrap().seq;
            }
        }
    }

    fn delta(&self, after: u64) -> AgentQueueDelta {
        AgentQueueDelta {
            upserts: self
                .items
                .iter()
                .filter(|item| item.seq > after)
                .cloned()
                .collect(),
            removals: self
                .removals
                .iter()
                .filter(|item| item.seq > after)
                .cloned()
                .collect(),
            meta: (self.meta_seq > after).then_some(AgentQueueMeta { held: self.held }),
        }
    }

    fn response(
        &self,
        request_id: String,
        subscription_id: Option<String>,
        cursor: Option<&SyncCursor>,
    ) -> AgentQueueSyncResponsePayload {
        let reason = match cursor {
            None => Some(SyncReason::NoCursor),
            Some(c) if c.epoch != self.epoch => Some(SyncReason::EpochChanged),
            Some(c) if c.after_seq < self.expired_through || c.after_seq > self.head => {
                Some(SyncReason::CursorExpired)
            }
            _ => None,
        };
        let snapshot = reason.is_some().then(|| AgentQueueSnapshot {
            items: self.items.clone(),
            meta: AgentQueueMeta { held: self.held },
        });
        AgentQueueSyncResponsePayload {
            request_id,
            subscription_id,
            sync: Some(SyncResponseMeta {
                mode: if snapshot.is_some() {
                    SyncMode::Snapshot
                } else {
                    SyncMode::Changes
                },
                epoch: self.epoch.clone(),
                head_seq: self.head,
                start_seq: None,
                has_older: None,
                has_newer: None,
                reason,
            }),
            delta: cursor
                .filter(|_| snapshot.is_none())
                .map(|c| self.delta(c.after_seq)),
            snapshot,
            error: RequiredNullable::null(),
        }
    }

    async fn refresh(&mut self, inner: &Arc<AgentServiceInner>, id: &str) -> Result<(), String> {
        let rows = list_agent_queue(inner.clone(), id).await?;
        let before = self.head;
        self.replace(rows.iter().map(project).collect::<Result<_, _>>()?);
        if self.head != before && !self.subscribers.is_empty() {
            let event = self.delta(before);
            let sends = self
                .subscribers
                .iter()
                .filter_map(Weak::upgrade)
                .map(|subscriber| {
                    let payload = Box::new(AgentQueueUpdatePayload {
                        subscription_id: subscriber.tag.clone(),
                        epoch: self.epoch.clone(),
                        prev_seq: before,
                        seq: self.head,
                        event: event.clone(),
                    });
                    async move {
                        subscriber
                            .outbound
                            .send_session(SessionOutboundMessage::AgentQueueUpdate { payload })
                            .await
                    }
                });
            futures_util::future::join_all(sends).await;
        }
        Ok(())
    }

    pub(super) async fn changed(&mut self, inner: &Arc<AgentServiceInner>, id: &str) {
        self.subscribers.retain(|s| s.strong_count() > 0);
        // Idle partitions catch up from SQLite on the next sync. A failed
        // projection must never turn a committed send into a failed admission.
        if !self.subscribers.is_empty()
            && let Err(error) = self.refresh(inner, id).await
        {
            eprintln!("queue update failed: agent_id={id} error={error}");
        }
    }
}

// Serialize each write with its projection, so even a dispatch immediately
// followed by removal produces two distinct frames. No lock spans provider I/O.
pub(super) async fn mutate<T: Send + 'static>(
    inner: &Arc<AgentServiceInner>,
    id: &str,
    write: impl FnOnce(&SqliteAgentMessageQueueStore<'_>, &str) -> DatabaseResult<T> + Send + 'static,
) -> Result<T, String> {
    mutate_with(inner, id, write, |_, _| {}).await
}

// Update the timer under the same partition lock as the durable mutation.
// A concurrent turn end must not see a new row without its quiet window.
pub(super) async fn mutate_with<T: Send + 'static>(
    inner: &Arc<AgentServiceInner>,
    id: &str,
    write: impl FnOnce(&SqliteAgentMessageQueueStore<'_>, &str) -> DatabaseResult<T> + Send + 'static,
    committed: impl FnOnce(&mut peer_window::PeerWindows, &T),
) -> Result<T, String> {
    let partition = inner.queue_sync.partition(id);
    let mut collection = partition.lock().await;
    let recipient = id.to_owned();
    let result = with_agent_database(inner.paseo_home.clone(), move |db| {
        write(&create_sqlite_agent_message_queue_store(db), &recipient).map_err(|e| e.to_string())
    })
    .await?;
    committed(&mut inner.state.lock().await.peer_windows, &result);
    collection.changed(inner, id).await;
    Ok(result)
}

impl AgentService {
    async fn authorize_queue(&self, id: &str) -> Result<(), String> {
        let record = lookup_agent_record(&self.inner, id).await?;
        let state = self.inner.state.lock().await;
        check_visible_agent(id, record.as_ref(), state.live.get(id))
    }

    pub(super) async fn handle_queue_sync(
        &self,
        ctx: &SessionContext,
        request: AgentQueueSyncRequestPayload,
    ) {
        if let Err(error) = self.sync_queue(ctx, &request).await {
            ctx.send_session(SessionOutboundMessage::AgentQueueSyncResponse {
                payload: Box::new(AgentQueueSyncResponsePayload {
                    request_id: request.request_id,
                    subscription_id: None,
                    sync: None,
                    snapshot: None,
                    delta: None,
                    error: RequiredNullable::value(error),
                }),
            })
            .await;
        }
    }

    async fn sync_queue(
        &self,
        ctx: &SessionContext,
        request: &AgentQueueSyncRequestPayload,
    ) -> Result<(), String> {
        let id = &request.args.agent_id;
        self.authorize_queue(id).await?;
        let owner = request
            .subscribe
            .as_ref()
            .map(|subscribe| {
                ctx.begin_subscription(&request.request_id, subscribe.subscription_id.as_deref())
            })
            .transpose()?;
        let partition = self.inner.queue_sync.partition(id);
        // The response and the first live frame share a critical section with
        // writes. No change can fall between the read and attaching the owner.
        let mut collection = partition.lock().await;
        collection.refresh(&self.inner, id).await?;
        let response = collection.response(
            request.request_id.clone(),
            owner.as_ref().map(|ids| ids.response_id.clone()),
            request.sync.as_ref(),
        );
        let outbound = if let Some(ids) = owner {
            let outbound = ctx.subscription_outbound(&ids.id);
            let subscriber = Arc::new(Subscriber {
                outbound: outbound.clone(),
                tag: ctx.owned_frame_tag(&ids.response_id),
            });
            collection.subscribers.retain(|s| s.strong_count() > 0);
            collection.subscribers.push(Arc::downgrade(&subscriber));
            // The registry owns both until release or disconnect. The collection
            // holds only weak references, so a disconnected source cannot leak.
            let pin = partition.clone();
            let owner = ids.id.clone();
            let displaced = ctx.register_subscription(
                &format!("agent.queue:{id}"),
                ids,
                Box::new(move || {
                    drop((pin, subscriber));
                    Box::pin(async {})
                }),
            );
            for release in displaced {
                release().await;
            }
            let place = json!({"type": "fetch_agent_request", "agentId": id});
            ctx.hold_subscription_to(&owner, Needs::scope(place));
            outbound
        } else {
            ctx.outbound()
        };
        outbound
            .send_session(SessionOutboundMessage::AgentQueueSyncResponse {
                payload: Box::new(response),
            })
            .await;
        Ok(())
    }

    pub(super) async fn handle_queue_withdraw(
        &self,
        ctx: &SessionContext,
        request: AgentQueueWithdrawRequestPayload,
    ) {
        let AgentQueueWithdrawRequestPayload {
            request_id,
            agent_id,
            message_id,
        } = request;
        let result = async {
            self.authorize_queue(&agent_id).await?;
            let inner = self.inner.clone();
            let (id, target) = (agent_id.clone(), message_id.clone());
            caller::spawn(async move { withdraw_queued_message(inner, &id, &target).await })
                .await
                .map_err(|error| error.to_string())?
        }
        .await;
        let (item, reason, error) = match result {
            Ok(WithdrawStoreResult::Withdrawn { item }) => match project(&item) {
                Ok(value) => (OptionalNullable::Value(value), OptionalNullable::Null, None),
                Err(error) => (OptionalNullable::Null, OptionalNullable::Null, Some(error)),
            },
            Ok(WithdrawStoreResult::NotFound) => (
                OptionalNullable::Null,
                OptionalNullable::Value(AgentQueueMissReason::NotFound),
                None,
            ),
            Ok(WithdrawStoreResult::AlreadyDispatching) => (
                OptionalNullable::Null,
                OptionalNullable::Value(AgentQueueMissReason::AlreadyDispatching),
                None,
            ),
            Err(error) => (OptionalNullable::Null, OptionalNullable::Null, Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentQueueWithdrawResponse {
            payload: Box::new(AgentQueueWithdrawResponsePayload {
                request_id,
                agent_id,
                message_id,
                withdrawn: item.as_value().is_some(),
                item,
                reason,
                error: error.into(),
            }),
        })
        .await;
    }

    pub(super) async fn handle_queue_promote(
        &self,
        ctx: &SessionContext,
        request: AgentQueuePromoteRequestPayload,
    ) {
        let AgentQueuePromoteRequestPayload {
            request_id,
            agent_id,
            message_id,
            active_turn_behavior,
        } = request;
        let result = async {
            self.authorize_queue(&agent_id).await?;
            let inner = self.inner.clone();
            let (id, target) = (agent_id.clone(), message_id.clone());
            // Like admission, the committed promotion must reach the actor even
            // if the requesting connection goes away before its reply.
            caller::spawn(async move {
                let urgency = match active_turn_behavior {
                    ActiveTurnBehavior::Steer => QueuedMessageUrgency::Steer,
                    ActiveTurnBehavior::Interrupt => QueuedMessageUrgency::Interrupt,
                };
                let claim = claim_agent_queue(&inner, &id);
                let result = mutate_with(
                    &inner,
                    &id,
                    move |store, recipient| store.promote(recipient, target, urgency),
                    |windows, result| {
                        if let PromoteStoreResult::Promoted { promoted, items } = result {
                            windows.cancel(&id);
                            windows.send_now(&id, promoted, items);
                        }
                    },
                )
                .await?;
                Ok::<_, String>(match result {
                    PromoteStoreResult::Promoted { .. } => {
                        resume_owned_queue(claim, None);
                        OptionalNullable::Null
                    }
                    PromoteStoreResult::AlreadyDispatching => {
                        OptionalNullable::Value(AgentQueueMissReason::AlreadyDispatching)
                    }
                    PromoteStoreResult::NotFound => {
                        OptionalNullable::Value(AgentQueueMissReason::NotFound)
                    }
                })
            })
            .await
            .map_err(|error| error.to_string())?
        }
        .await;
        let (reason, error) = match result {
            Ok(reason) => (reason, None),
            Err(error) => (OptionalNullable::Null, Some(error)),
        };
        ctx.send_session(SessionOutboundMessage::AgentQueuePromoteResponse {
            payload: Box::new(AgentQueuePromoteResponsePayload {
                request_id,
                agent_id,
                message_id,
                promoted: error.is_none() && reason.is_null(),
                reason,
                error: error.into(),
                dispatched_ids: None,
            }),
        })
        .await;
    }
}
