//! Agent-scoped orchestration. The target's session actor observes settlement;
//! no waiter holds a service or session alive between dispatch and completion.
use super::*;
use finish_store::Subscription;
use paseo_protocol::{AgentMessageEvent, ToolCallStatus};

#[derive(Default)]
pub(super) struct FinishSubscriptions {
    // Queued sends are ineligible until the actor submits this exact row. The target can report
    // before that is recorded, so they already track its activity.
    pending: HashMap<String, Watch>,
    // One watch per target and caller, tracking permission IDs already reported.
    active: HashMap<String, HashMap<String, Watch>>,
}

struct Watch {
    record: Subscription,
    // Creation reserves a watch before the first turn has an ID.
    turn: Option<String>,
    seen: HashSet<String>,
    reported: bool,
    turn_ended: bool,
    running_tools: HashSet<String>,
}

pub(super) struct Settlement {
    ids: HashSet<String>,
    reply: String,
}

impl LiveAgentState {
    fn settle_prompts(&mut self, primary: String, in_turn: bool) -> Settlement {
        let origin = self.steer_origins.get(&primary).unwrap_or(&primary);
        let mut ids = HashSet::from([primary.clone(), origin.clone()]);
        // The stream exposes only the primary UUID. Ready before dispatch
        // means no other steer on this turn is still awaiting a result.
        if !in_turn {
            for (steer, parent) in &self.steer_origins {
                if parent == origin {
                    ids.insert(steer.clone());
                }
            }
        }
        let reply = self
            .reply_turns
            .iter()
            .rev()
            .find(|id| ids.contains(*id))
            .cloned()
            .unwrap_or(primary);
        self.reply_turns.retain(|id| !ids.contains(id));
        self.pending_turn_ids.retain(|id| !ids.contains(id));
        self.queued_successor_turns.retain(|id| !ids.contains(id));
        self.steer_origins.retain(|id, _| !ids.contains(id));
        Settlement { ids, reply }
    }
}

impl Watch {
    fn new(record: Subscription) -> Self {
        Self {
            record,
            turn: None,
            seen: HashSet::new(),
            reported: false,
            turn_ended: false,
            running_tools: HashSet::new(),
        }
    }

    fn observe(&mut self, event: &AgentStreamEvent) {
        match event {
            // A queued prompt outlives the turn before it, however that ends.
            AgentStreamEvent::TurnCompleted { .. }
            | AgentStreamEvent::TurnFailed { .. }
            | AgentStreamEvent::TurnCanceled { .. } => self.turn_ended = true,
            AgentStreamEvent::TurnStarted { .. } if self.turn_ended => {
                self.turn_ended = false;
                self.reported = false;
                self.running_tools.clear();
            }
            AgentStreamEvent::Timeline { item, .. } => {
                let AgentTimelineItem::ToolCall {
                    name,
                    call_id,
                    status,
                    agent_message: None,
                    ..
                } = item.as_ref()
                else {
                    return;
                };
                let name = name.trim().to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "send_agent_prompt" | "paseo_send_agent_prompt" | "mcp_paseo_send_agent_prompt"
                ) || name.ends_with("__send_agent_prompt")
                    || name.ends_with(".send_agent_prompt")
                {
                    return;
                }
                // A result from work already in flight before the report
                // isn't evidence that the child started more work.
                if *status == ToolCallStatus::Running {
                    self.running_tools.insert(call_id.clone());
                    self.reported = false;
                } else if !self.running_tools.remove(call_id) {
                    self.reported = false;
                }
            }
            _ => {}
        }
    }

    fn matches(&self, settled: Option<&Settlement>) -> bool {
        self.turn
            .as_ref()
            .zip(settled)
            .is_none_or(|(id, turn)| turn.ids.contains(id))
    }
}

#[tokio::test]
async fn merged_result_reports_original_reply_once_and_preserves_successor() {
    let home = tempfile::tempdir().unwrap();
    let inner = super::tests::test_inner(home.path(), default_agent_resumer());
    for event in [
        AgentStreamEvent::TurnStarted {
            provider: "claude".into(),
            turn_id: Some("A".into()),
        },
        AgentStreamEvent::Timeline {
            provider: "claude".into(),
            item: Box::new(AgentTimelineItem::AssistantMessage {
                text: "worker reply".into(),
                message_id: None,
            }),
            turn_id: None,
            turn_metrics: None,
        },
    ] {
        handle_session_event(inner.clone(), "worker", event, false).await;
    }
    let mut live = inner.state.lock().await.live.remove("worker").unwrap();
    live.queued_successor_turns
        .extend(["A".into(), "B".into(), "C".into()]);
    live.pending_turn_ids.extend(["A".into(), "C".into()]);
    live.steer_origins.insert("B".into(), "A".into());
    live.steer_origins.insert("C".into(), "A".into());
    let mut watches = FinishSubscriptions::default();
    for (caller, turn) in [("first", "A"), ("next", "C")] {
        watches.register(Subscription::new("worker", caller, Some(turn)));
        let (accepted, removed) = watches.accept(&direct_message_receipt_key("worker", turn), turn);
        assert!(accepted && removed.is_empty());
    }
    let result = live.settle_prompts("B".into(), true);
    let reply = history::last_assistant_message(inner, "worker", Some(result.reply.clone())).await;
    assert_eq!(reply.as_deref(), Some("worker reply"));
    let finished = watches.take_finished("worker", Some(&result));
    assert!(!watches.has_pending_for_caller("first"));
    assert!(watches.has_pending_for_caller("next"));
    assert!(!watches.has_pending_for_caller("worker"));
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].record.caller_agent_id, "first");
    assert!(watches.take_finished("worker", Some(&result)).is_empty());
    assert_eq!(live.queued_successor_turns, BTreeSet::from(["C".into()]));
    assert_eq!(live.pending_turn_ids, ["C"]);
    assert_eq!(
        live.steer_origins,
        HashMap::from([("C".into(), "A".into())])
    );
    let next = live.settle_prompts("C".into(), false);
    let finished = watches.take_finished("worker", Some(&next));
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].record.caller_agent_id, "next");
    assert!(live.queued_successor_turns.is_empty());
}

#[tokio::test]
async fn recovery_keeps_queued_subscription_pending_until_dispatch_or_withdrawal() {
    use super::tests::{LIFECYCLE_AGENT, enqueue_test_message, test_inner};
    let home = tempfile::tempdir().unwrap();
    let inner = test_inner(home.path(), default_agent_resumer());
    for id in [LIFECYCLE_AGENT, "caller"] {
        inner
            .storage
            .upsert(StoredAgentRecord::minimal(
                id,
                "claude",
                "/tmp",
                "2026-01-01T00:00:00.000Z",
            ))
            .unwrap();
    }
    let record = Subscription::new(LIFECYCLE_AGENT, "caller", Some("prompt"));
    inner.save_subscription(record.clone()).await.unwrap();
    inner
        .save_subscription(Subscription::new("missing", "caller", None))
        .await
        .unwrap();
    enqueue_test_message(&inner, "prompt").await;
    let service = AgentService {
        inner: inner.clone(),
    };
    let _recovery = service.prepare_queue_recovery().await.unwrap();
    let key = direct_message_receipt_key(LIFECYCLE_AGENT, "prompt");
    {
        let state = inner.state.lock().await;
        assert!(state.finish_subscriptions.active.is_empty());
        assert_eq!(
            state.finish_subscriptions.pending[&key].record.id,
            record.id
        );
    }
    assert_eq!(inner.load_subscriptions().await.unwrap().len(), 1);
    let result = withdraw_queued_message(inner.clone(), LIFECYCLE_AGENT, "prompt")
        .await
        .unwrap();
    assert!(matches!(result, WithdrawStoreResult::Withdrawn { .. }));
    assert!(
        inner
            .state
            .lock()
            .await
            .finish_subscriptions
            .pending
            .is_empty()
    );
    assert!(inner.load_subscriptions().await.unwrap().is_empty());
}

#[test]
fn drained_turn_uses_latest_reply_and_clears_sibling_steers() {
    for primary in ["A", "B"] {
        let mut live = LiveAgentState::default();
        live.queued_successor_turns
            .extend(["A".into(), "B".into(), "D".into()]);
        live.steer_origins.insert("B".into(), "A".into());
        live.steer_origins.insert("D".into(), "A".into());
        live.reply_turns.extend(["A".into(), "D".into()]);
        assert_eq!(live.settle_prompts(primary.into(), false).reply, "D");
        assert!(live.queued_successor_turns.is_empty());
        assert!(live.steer_origins.is_empty());
    }
}

#[test]
fn suspend_withdrawn_turns_only_suspends_handed_back_finish_subscriptions() {
    let mut watches = FinishSubscriptions::default();
    for (caller, message_id) in [("queued", "queued-msg"), ("steer", "steer-msg")] {
        watches.register(Subscription::new("worker", caller, Some(message_id)));
        let (accepted, removed) =
            watches.accept(&direct_message_receipt_key("worker", message_id), "turn-1");
        assert!(accepted && removed.is_empty());
    }
    let handed_back = HashSet::from(["queued-msg".to_owned()]);
    watches.suspend_withdrawn_turns("worker", &["turn-1".to_owned()], &handed_back);
    assert!(!watches.has_active_watch("worker", "queued"));
    assert!(watches.has_pending());
    assert!(
        watches
            .pending
            .contains_key(&direct_message_receipt_key("worker", "queued-msg"))
    );
    assert!(watches.has_active_watch("worker", "steer"));
    assert!(
        !watches
            .pending
            .contains_key(&direct_message_receipt_key("worker", "steer-msg"))
    );
}

#[test]
fn a_report_that_precedes_the_acceptance_of_its_prompt_counts() {
    let mut watches = FinishSubscriptions::default();
    let key = direct_message_receipt_key("worker", "prompt");
    watches.register(Subscription::new("worker", "caller", Some("prompt")));
    watches.mark_reported("worker", "caller");
    watches.accept(&key, "turn");
    assert!(watches.active["worker"]["caller"].reported);

    // One from the turn before the queued prompt does not.
    for end in [
        json!({"type":"turn_completed","provider":"claude"}),
        json!({"type":"turn_failed","provider":"claude","error":"x"}),
        json!({"type":"turn_canceled","provider":"claude","reason":"x"}),
    ] {
        watches.register(Subscription::new("worker", "caller", Some("prompt")));
        watches.mark_reported("worker", "caller");
        for event in [end, json!({"type":"turn_started","provider":"claude"})] {
            watches.observe("worker", &serde_json::from_value(event).unwrap());
        }
        watches.accept(&key, "next");
        assert!(!watches.active["worker"]["caller"].reported);
    }
}

#[test]
fn take_withdrawn_turns_only_returns_watches_bound_to_withdrawn_turns() {
    let mut watches = FinishSubscriptions::default();
    for (caller, message_id, turn) in [
        ("steer", "steer-msg", "turn-1"),
        ("queued", "queued-msg", "turn-1"),
        ("other", "other-msg", "turn-2"),
    ] {
        watches.register(Subscription::new("worker", caller, Some(message_id)));
        let (accepted, removed) =
            watches.accept(&direct_message_receipt_key("worker", message_id), turn);
        assert!(accepted && removed.is_empty());
    }
    let _ = watches.activate(Watch::new(Subscription::new("worker", "creation", None)));
    let handed_back = HashSet::from(["queued-msg".to_owned()]);
    watches.suspend_withdrawn_turns("worker", &["turn-1".to_owned()], &handed_back);
    let taken = watches.take_withdrawn_turns("worker", &["turn-1".to_owned()]);
    let callers: Vec<_> = taken
        .iter()
        .flat_map(|(_, group)| {
            group
                .iter()
                .map(|watch| watch.record.caller_agent_id.as_str())
        })
        .collect();
    assert_eq!(callers, ["steer"]);
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].0, "turn-1");
    assert!(!watches.has_active_watch("worker", "steer"));
    assert!(!watches.has_active_watch("worker", "queued"));
    assert!(watches.has_active_watch("worker", "other"));
    assert!(watches.has_active_watch("worker", "creation"));
    assert!(
        watches
            .pending
            .contains_key(&direct_message_receipt_key("worker", "queued-msg"))
    );
    assert!(
        watches
            .take_withdrawn_turns("worker", &["turn-1".to_owned()])
            .is_empty()
    );
}

impl FinishSubscriptions {
    /// How many agents each caller still waits to hear from.
    pub(super) fn awaited(&self) -> HashMap<String, u64> {
        let edges: HashSet<(&str, &str)> = self
            .pending
            .values()
            .chain(self.active.values().flat_map(HashMap::values))
            .map(|watch| {
                (
                    watch.record.caller_agent_id.as_str(),
                    watch.record.child_agent_id.as_str(),
                )
            })
            .collect();
        let mut counts = HashMap::new();
        for (caller, _) in edges {
            *counts.entry(caller.to_owned()).or_default() += 1;
        }
        counts
    }

    pub(super) fn has_pending_for_caller(&self, caller_agent_id: &str) -> bool {
        self.pending
            .values()
            .any(|watch| watch.record.caller_agent_id == caller_agent_id)
            || self
                .active
                .values()
                .any(|callers| callers.contains_key(caller_agent_id))
    }

    pub(super) fn observe(&mut self, id: &str, event: &AgentStreamEvent) {
        for watch in self.watches_of(id) {
            watch.observe(event);
        }
    }

    fn watches_of(&mut self, child_agent_id: &str) -> impl Iterator<Item = &mut Watch> {
        let pending = self
            .pending
            .values_mut()
            .filter(move |watch| watch.record.child_agent_id == child_agent_id);
        let active = self.active.get_mut(child_agent_id);
        pending.chain(active.into_iter().flat_map(HashMap::values_mut))
    }

    /// The child sent its caller a message of its own.
    fn mark_reported(&mut self, child_agent_id: &str, caller_agent_id: &str) {
        for watch in self.watches_of(child_agent_id) {
            if watch.record.caller_agent_id == caller_agent_id {
                watch.reported = true;
            }
        }
    }

    fn take_finished(&mut self, id: &str, settled: Option<&Settlement>) -> Vec<Watch> {
        let Some(active) = self.active.get_mut(id) else {
            return Vec::new();
        };
        // An interrupt can submit the replacement before cancellation arrives.
        let finished = active
            .extract_if(|_, watch| watch.matches(settled))
            .map(|(_, watch)| watch)
            .collect();
        if active.is_empty() {
            self.active.remove(id);
        }
        finished
    }

    pub(super) fn register(&mut self, record: Subscription) {
        let key = direct_message_receipt_key(
            &record.child_agent_id,
            record.message_id.as_deref().expect("queued subscription"),
        );
        self.pending.insert(key, Watch::new(record));
    }

    // Only a submitted prompt supersedes the preceding watch for this pair.
    fn activate(&mut self, watch: Watch) -> Option<String> {
        let callers = self
            .active
            .entry(watch.record.child_agent_id.clone())
            .or_default();
        callers
            .insert(watch.record.caller_agent_id.clone(), watch)
            .map(|old| old.record.id)
    }

    pub(super) fn reject(&mut self, key: &str) -> Vec<String> {
        self.pending
            .remove(key)
            .map(|watch| watch.record.id)
            .into_iter()
            .collect()
    }

    /// Returns queued watches for prompts the provider withdrew before starting to pending.
    /// Stop hands those rows back to the queue for a later dispatch (upstream keeps a queued
    /// message's registration pending until the provider admits the prompt), so the terminal
    /// cancellation of the withdrawn run must not finish them. Only messages in the handed-back
    /// in-flight batch qualify: a steer sent into the withdrawn turn is not re-dispatched, so its
    /// watch stays active and the cancellation reports it.
    pub(super) fn suspend_withdrawn_turns(
        &mut self,
        child_agent_id: &str,
        withdrawn: &[String],
        handed_back: &HashSet<String>,
    ) {
        let Some(callers) = self.active.get_mut(child_agent_id) else {
            return;
        };
        let mut queued = Vec::new();
        callers.retain(|_, watch| {
            let withdrawn_turn = watch
                .turn
                .as_deref()
                .is_some_and(|turn| withdrawn.iter().any(|id| id == turn));
            let handed_back = watch
                .record
                .message_id
                .as_deref()
                .is_some_and(|id| handed_back.contains(id));
            if withdrawn_turn && handed_back {
                queued.push(watch.record.clone());
                false
            } else {
                true
            }
        });
        if callers.is_empty() {
            self.active.remove(child_agent_id);
        }
        for record in queued {
            self.register(record);
        }
    }

    /// Removes active watches bound to a withdrawn turn and groups them by that turn so each
    /// can be reported canceled. Watches without a turn id or bound to another turn stay active.
    fn take_withdrawn_turns(
        &mut self,
        child_agent_id: &str,
        withdrawn: &[String],
    ) -> Vec<(String, Vec<Watch>)> {
        let Some(callers) = self.active.get_mut(child_agent_id) else {
            return Vec::new();
        };
        let taken: Vec<Watch> = callers
            .extract_if(|_, watch| {
                watch
                    .turn
                    .as_deref()
                    .is_some_and(|turn| withdrawn.iter().any(|id| id == turn))
            })
            .map(|(_, watch)| watch)
            .collect();
        if callers.is_empty() {
            self.active.remove(child_agent_id);
        }
        let mut grouped: Vec<(String, Vec<Watch>)> = Vec::new();
        for watch in taken {
            let turn = watch.turn.clone().expect("withdrawn watch has a turn");
            if let Some((_, group)) = grouped.iter_mut().find(|(id, _)| *id == turn) {
                group.push(watch);
            } else {
                grouped.push((turn, vec![watch]));
            }
        }
        grouped
    }

    /// Rejects a queued message whose watch was already activated before the run start
    /// was refused. Only the watch for this message is removed, so a later prompt from
    /// the same caller keeps its own watch.
    pub(super) fn reject_queued(
        &mut self,
        key: &str,
        child_agent_id: &str,
        message_id: &str,
    ) -> Vec<String> {
        let mut removed = self.reject(key);
        if let Some(callers) = self.active.get_mut(child_agent_id) {
            callers.retain(|_, watch| {
                let rejected = watch.record.message_id.as_deref() == Some(message_id);
                if rejected {
                    removed.push(watch.record.id.clone());
                }
                !rejected
            });
            if callers.is_empty() {
                self.active.remove(child_agent_id);
            }
        }
        removed
    }

    #[cfg(test)]
    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[cfg(test)]
    pub(super) fn has_active_watch(&self, child_agent_id: &str, caller_agent_id: &str) -> bool {
        self.active
            .get(child_agent_id)
            .is_some_and(|callers| callers.contains_key(caller_agent_id))
    }

    pub(super) fn accept(&mut self, key: &str, turn: &str) -> (bool, Vec<String>) {
        let Some(mut watch) = self.pending.remove(key) else {
            return (false, Vec::new());
        };
        watch.turn = Some(turn.to_owned());
        (true, self.activate(watch).into_iter().collect())
    }

    pub(super) fn retire(&mut self, id: &str, archive: bool) -> Vec<String> {
        let mut removed = Vec::new();
        let pending: Vec<_> = self
            .pending
            .extract_if(|_, watch| {
                watch.record.caller_agent_id == id || watch.record.child_agent_id == id
            })
            .map(|(_, watch)| watch)
            .collect();
        for watch in pending {
            // Queued prompts will never dispatch after archival. Include
            // their callers in the same closed notice as active watches.
            if archive && watch.record.child_agent_id == id {
                removed.extend(self.activate(watch));
            } else {
                removed.push(watch.record.id);
            }
        }
        if !archive {
            removed.extend(
                self.take_finished(id, None)
                    .into_iter()
                    .map(|watch| watch.record.id),
            );
        }
        self.active.retain(|_, callers| {
            if let Some(watch) = callers.remove(id) {
                removed.push(watch.record.id);
            }
            !callers.is_empty()
        });
        removed
    }
}

impl AgentService {
    // Normal creation can turn off inherited flags for a different model.
    // An explicit tool request should instead explain an unavailable flag.
    async fn check_tool_features(
        &self,
        config: &paseo_protocol::AgentSessionConfig,
    ) -> Result<(), String> {
        let Some(features) = &config.provider_options else {
            return Ok(());
        };
        let enabled = |key| features.get(key) == Some(&Value::Bool(true));
        if !enabled("fast_mode") && !enabled("ultracode") {
            return Ok(());
        }
        let provider = claude_provider(&self.inner).await?;
        let launch = resolve_claude_launch(&self.inner, &provider, None)?;
        let version = config::claude_cli_version(&self.inner, &launch).await;
        let default;
        let model = if config.model.as_deref() == Some("default") {
            default = catalog::claude_default_model_id(
                &self.inner,
                &launch.executable,
                &provider,
                version.as_deref(),
            )
            .await;
            default.as_deref()
        } else {
            config.model.as_deref()
        };
        let flags = config::model_settings(
            model,
            config.thinking_option_id.as_deref(),
            features,
            supports_independent_claude_ultracode(version.as_deref()),
        )
        .launch_flag_settings();
        for (name, flag) in [
            ("fast_mode", flags.fast_mode),
            ("ultracode", flags.ultracode),
        ] {
            if enabled(name) && flag != Some(true) {
                return Err(format!(
                    "Claude cannot enable settings.features.{name} with this model, thinking option and CLI version"
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn create_for_tool(
        &self,
        mut request: AgentCreateRequest,
        notify: bool,
        runtime_cwd: Option<String>,
    ) -> Result<AgentSnapshot, String> {
        let caller = request.fields.caller_agent_id.as_deref();
        let config = &mut request.fields.config;
        let parent = match caller {
            Some(id) => Some(load_agent_record(&self.inner, id).await?),
            None => None,
        };
        if config.mode_id.is_none()
            && let Some(parent) = &parent
        {
            config.mode_id = self
                .tool_snapshot(parent)
                .await
                .current_mode_id
                .into_option();
        }
        self.check_tool_features(config).await?;
        if let Some(parent) = parent {
            let mut options = config::stored_provider_options(&parent);
            if let Some(features) = config.provider_options.take() {
                options.extend(features);
            }
            config.provider_options = (!options.is_empty()).then_some(options);
        }

        // Reserve the child id before launch: its first turn can finish before
        // the workspace creation receipt is published.
        let id = uuid::Uuid::new_v4().to_string();
        request.agent_id = Some(paseo_protocol::UuidString::new(&id)?);
        if let Some(caller) = caller.filter(|_| notify) {
            let record = Subscription::new(&id, caller, None);
            self.inner.save_subscription(record.clone()).await?;
            self.inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .activate(Watch::new(record));
        }
        let created = self.create_standalone(request, runtime_cwd).await;
        let result = created.and_then(|snapshot| {
            if let Some(error) = snapshot.error.into_option() {
                return Err(error);
            }
            snapshot
                .agent
                .map(|a| *a)
                .ok_or_else(|| "Missing created agent".to_owned())
        });
        if notify && result.is_err() {
            let removed = self
                .inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .retire(&id, false);
            self.inner.forget_subscriptions(removed).await;
        }
        result
    }

    pub(crate) async fn send_for_tool(
        &self,
        mut request: SendAgentMessageRequestPayload,
        title: Option<String>,
        notify: bool,
    ) -> Result<(QueuedSendReceipt, AgentStatus), String> {
        let target = &request.agent_id;
        let record = load_agent_record(&self.inner, target).await?;
        // The message brings an archived agent back.
        if record.internal == Some(true) {
            return Err(format!("Unknown agent '{target}'"));
        }
        let Some(caller) = request.source_agent_id.as_ref() else {
            // A top-level prompt is a direct client turn, not an agent queue entry.
            let behavior = request
                .active_turn_behavior
                .unwrap_or(AgentActiveTurnBehavior::Interrupt);
            let prompt = send_request_prompt(&self.inner, &request, true)
                .await
                .map_err(|error| match error {
                    SendAgentError::Rejected(message) => message,
                    SendAgentError::Resume(error) => error.client_message(),
                })?;
            let commands = resume::session_for_message(self.inner.clone(), target)
                .await
                .map_err(|e| e.client_message())?;
            let previous = steering_turn(&self.inner, target).await;
            send_direct_prompt(
                &commands,
                target,
                prompt,
                DirectDelivery::Client(behavior),
                request.session_mode,
                current_queue_stop_generation(self.inner.clone(), target).await,
                None,
            )
            .await?;
            let active = steering_turn(&self.inner, target).await;
            let disposition = if behavior == AgentActiveTurnBehavior::Steer
                && previous.is_some()
                && previous == active
            {
                PromptDisposition::Steered
            } else {
                PromptDisposition::TurnStarted
            };
            let status = if active.is_some() {
                AgentStatus::Running
            } else {
                wire_status(load_agent_record(&self.inner, target).await?.last_status)
            };
            return Ok((QueuedSendReceipt {
                message_id: request.request_id,
                behavior,
                guidance: "Dispatch acknowledged. Observe completion using get_agent_status/get_agent_activity or SDK/RPC subscriptions and wait APIs.".into(),
                disposition: Some(disposition),
            }, status));
        };
        let id = &request.request_id;
        request.message_id = Some(id.clone());
        let behavior = request
            .active_turn_behavior
            .unwrap_or(AgentActiveTurnBehavior::Steer);
        send_request_prompt(&self.inner, &request, false)
            .await
            .map_err(|error| match error {
                SendAgentError::Rejected(message) => message,
                SendAgentError::Resume(error) => error.client_message(),
            })?;
        let receipt = queued_send_receipt(self.inner.clone(), target, id.clone(), behavior).await;
        let status = if matches!(live_session(&self.inner, target).await, LiveSession::Absent) {
            AgentStatus::Idle
        } else {
            wire_status(record.last_status)
        };
        if notify {
            let record = Subscription::new(target, caller.as_str(), Some(id));
            self.inner.save_subscription(record.clone()).await?;
            self.inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .register(record);
        }
        // Tool message IDs are fresh daemon-generated UUIDs. As with reports,
        // transfer the claim to the daemon as soon as the row is durable.
        let result = enqueue_agent_message(
            self.inner.clone(),
            target,
            &request,
            id,
            &QueuedDelivery {
                behavior,
                requested: behavior,
                title,
                requester: None,
                provider_switch: None,
                insert_before: None,
                immediate_when_idle: true,
            },
        )
        .await;
        let error = match result {
            Ok((EnqueueStoreResult::Inserted { .. }, claim)) => {
                // This send is an explicit report in the reverse direction.
                self.inner
                    .state
                    .lock()
                    .await
                    .finish_subscriptions
                    .mark_reported(caller.as_str(), target);
                resume_owned_queue(claim, Some(id.clone()));
                return Ok((receipt, status));
            }
            Ok((EnqueueStoreResult::Full { limit }, _)) => {
                format!("Agent message queue is full (limit {limit})")
            }
            Ok(_) => "agent_request_key_conflict".to_owned(),
            Err(error) => error,
        };
        if notify {
            let removed = self
                .inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .reject(&direct_message_receipt_key(target, id));
            self.inner.forget_subscriptions(removed).await;
        }
        Err(error)
    }
}

pub(super) enum Notice {
    Completed(Option<Settlement>),
    Failed(Option<Settlement>),
    Canceled(Option<Settlement>),
    Permission,
    Closed,
}

/// The turn a terminal event settled, and the run-start waiters its completion resolved.
#[derive(Default)]
pub(super) struct SettledTerminal {
    /// The terminal event's turn, resolved from the event id, else the active turn,
    /// else the first pending prompt. Both the settlement and the publication use it.
    pub(super) turn: Option<String>,
    /// Turns whose run-start waiters this completion settled as started.
    pub(super) completed_waiters: Vec<String>,
}

pub(super) async fn settle_turn(
    inner: &Arc<AgentServiceInner>,
    id: &str,
    event: &AgentStreamEvent,
    in_turn: bool,
) -> SettledTerminal {
    // Claude omits the ID on cancellation. Resolve it before dispatch,
    // just as update_live_agent_state does when publishing the event.
    let (turn, outcome): (_, fn(Option<Settlement>) -> Notice) = match event {
        AgentStreamEvent::TurnCompleted { turn_id, .. } => (turn_id, Notice::Completed),
        AgentStreamEvent::TurnFailed { turn_id, .. } => (turn_id, Notice::Failed),
        AgentStreamEvent::TurnCanceled { turn_id, .. } => (turn_id, Notice::Canceled),
        _ => return SettledTerminal::default(),
    };
    // Claude's explicit Stop reports an unidentified cancellation. The pending turn it
    // names is still waiting for its run start; settle that wait as canceled so the
    // queued rows leave Dispatching now instead of waiting for the start timeout.
    let unidentified_cancel = matches!(event, AgentStreamEvent::TurnCanceled { turn_id: None, .. });
    let turn = match turn {
        Some(id) => Some(id.clone()),
        None => steering_turn(inner, id).await,
    };
    if unidentified_cancel {
        let stop_generation = current_queue_stop_generation(inner.clone(), id).await;
        let mut state = inner.state.lock().await;
        if let Some(live) = state.live.get_mut(id) {
            live.run_start_waiters
                .canceled_by_stop(turn.as_deref(), stop_generation);
        }
    }
    let completed = matches!(event, AgentStreamEvent::TurnCompleted { .. });
    let mut completed_waiters = Vec::new();
    let settlement = if let Some(primary) = turn.clone() {
        let mut state = inner.state.lock().await;
        let settlement = state
            .live
            .entry(id.to_owned())
            .or_default()
            .settle_prompts(primary, in_turn);
        // A completed run that Claude named by a merged steer (or successor) also ran the
        // prompt it was steered into, even when the provider never sent TurnStarted.
        if completed && let Some(live) = state.live.get_mut(id) {
            for settled_turn in &settlement.ids {
                live.run_start_waiters
                    .completed(Some(settled_turn.as_str()));
                completed_waiters.push(settled_turn.clone());
            }
        }
        Some(settlement)
    } else {
        None
    };
    notify(inner, id, outcome(settlement)).await;
    SettledTerminal {
        turn,
        completed_waiters,
    }
}

pub(super) async fn notify(inner: &Arc<AgentServiceInner>, id: &str, notice: Notice) {
    if !inner
        .state
        .lock()
        .await
        .finish_subscriptions
        .active
        .contains_key(id)
    {
        return;
    }
    let Ok(record) = load_agent_record(inner, id).await else {
        return;
    };
    for report in reports(inner, &record, notice).await {
        match report.enqueue(inner).await {
            Ok(Some(claim)) => resume_owned_queue(claim, None),
            Ok(None) => {}
            Err(error) => report.retry(inner, error),
        }
    }
}

/// Tells other agents that their messages went with the queue of an agent that is gone (upstream
/// `onQueuedMessageDropped`). `actor` removed the agent itself, so it knows.
pub(super) async fn notify_undelivered(
    inner: &Arc<AgentServiceInner>,
    gone: &StoredAgentRecord,
    deleted: bool,
    actor: Option<&str>,
    messages: Vec<PersistedQueuedMessage>,
) {
    let Some(ctx) = inner.paseo_mcp.get() else {
        return;
    };
    let server = ctx.server_id();
    let id = gone.id.as_str();
    let title = gone.title.as_option().map(|title| title.trim());
    let title = title.filter(|title| !title.is_empty()).unwrap_or(id);
    let label = if title == id {
        id.to_owned()
    } else {
        format!("{id} ({title})")
    };
    let reason = if deleted {
        "was deleted"
    } else {
        "was archived"
    };
    for message in messages {
        let Some(source) = message.source.as_ref().map(LosslessJson::lossy_value) else {
            continue;
        };
        let elsewhere = source["serverId"]
            .as_str()
            .is_some_and(|host| !host.is_empty() && host != server);
        let Some(sender) = source["agentId"].as_str().filter(|sender| {
            source["kind"] == "agent-message"
                && !elsewhere
                && *sender != id
                && Some(*sender) != actor
        }) else {
            continue;
        };
        let record = lookup_agent_record(inner, sender).await.ok().flatten();
        if check_visible_agent(sender, record.as_ref(), None).is_err() {
            continue;
        }
        let undelivered = message.id.lossy();
        let input = EnqueueStoreInput {
            id: format!("undelivered:{id}:{undelivered}").into(),
            recipient_id: sender.to_owned(),
            enqueued_at: iso8601_utc_now(),
            text: format!(
                "Agent {label} {reason} before your queued message ({undelivered}) was delivered.\n\nServer: {server}"
            )
            .into(),
            source: Some(LosslessJson::from_value(json!({
                "kind": "agent-notification", "agentId": id, "serverId": server, "title": title,
                "event": AgentMessageEvent::Closed,
            }))),
            attachments: Vec::new(),
            session_mode: None,
            provider_switch: None,
            unarchive: false,
            clear_pending_permissions: false,
            urgency: Some(QueuedMessageUrgency::Steer),
            held: false,
            fingerprint: Some(digest_json(&json!(["undelivered", id, undelivered])).into()),
            insert_before_id: None,
        };
        match enqueue_row(inner.clone(), sender, input, false).await {
            Ok((EnqueueStoreResult::Inserted { .. }, claim)) => resume_owned_queue(claim, None),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, agent_id = sender, "Failed to report an undelivered message");
            }
        }
    }
}

/// Returns finish subscriptions bound to prompts the provider withdrew before starting.
/// The withdrawn turns emit no terminal event of their own, so their watches are finished
/// here with the same cancellation report and persistence path as a canceled settlement.
pub(super) async fn cancel_withdrawn_turns(
    inner: &Arc<AgentServiceInner>,
    id: &str,
    withdrawn: &[String],
) {
    let Ok(record) = load_agent_record(inner, id).await else {
        return;
    };
    let taken = inner
        .state
        .lock()
        .await
        .finish_subscriptions
        .take_withdrawn_turns(id, withdrawn);
    if taken.is_empty() {
        return;
    }
    let hook = inner
        .before_cancel_withdrawn_turns
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(hook) = hook {
        hook().await;
    }
    for (turn, watches) in taken {
        let settlement = Settlement {
            ids: HashSet::from([turn.clone()]),
            reply: turn,
        };
        let notice = Notice::Canceled(Some(settlement));
        for report in reports_with(inner, &record, notice, Some(watches)).await {
            match report.enqueue(inner).await {
                Ok(Some(claim)) => resume_owned_queue(claim, None),
                Ok(None) => {}
                Err(error) => report.retry(inner, error),
            }
        }
    }
}

async fn reports(
    inner: &Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
    notice: Notice,
) -> Vec<Report> {
    reports_with(inner, record, notice, None).await
}

async fn reports_with(
    inner: &Arc<AgentServiceInner>,
    record: &StoredAgentRecord,
    notice: Notice,
    taken: Option<Vec<Watch>>,
) -> Vec<Report> {
    let id = record.id.as_str();
    let Some(ctx) = inner.paseo_mcp.get() else {
        return Vec::new();
    };
    let agent = snapshot_from_record_live(inner.clone(), record).await;
    let (reason, event, settled) = match notice {
        Notice::Closed => ("was closed", AgentMessageEvent::Closed, None),
        Notice::Failed(turn) => ("errored", AgentMessageEvent::Errored, turn),
        Notice::Permission => (
            "needs permission",
            AgentMessageEvent::PermissionRequired,
            None,
        ),
        Notice::Canceled(turn) => ("was canceled", AgentMessageEvent::Errored, turn),
        Notice::Completed(turn) => ("finished", AgentMessageEvent::Finished, turn),
    };
    let last = history::last_assistant_message(
        inner.clone(),
        id,
        settled.as_ref().map(|turn| turn.reply.clone()),
    )
    .await;
    let title = agent.title.as_option().map_or(id, String::as_str);
    let server = ctx.server_id();
    let header = format!("Agent {id} ({title}) {reason}.\n\nServer: {server}");
    let mut suffix = String::new();
    if let Some(text) = last
        .as_deref()
        .map(trim_javascript_whitespace)
        .filter(|s| !s.is_empty())
    {
        let _ = write!(suffix, "\n\n<agent-response>\n{}", utf16_prefix(text, 4000));
        let length = text.encode_utf16().count();
        if length > 4000 {
            let _ = write!(
                suffix,
                "\n[truncated {} chars; use get_agent_activity for the full response]",
                length - 4000
            );
        }
        suffix.push_str("\n</agent-response>");
    }
    let source = LosslessJson::from_value(json!({
        "kind":"agent-notification","agentId":id,"serverId":server,"title":title,"event":event,
    }));
    let mut removed = Vec::new();
    let mut recipients = Vec::new();
    {
        let mut state = inner.state.lock().await;
        let subscriptions = &mut state.finish_subscriptions;
        // A detached creation watch ends even at a permission checkpoint.
        let detached = |watch: &Watch| {
            watch.record.require_parent_ownership
                && workspace_actions::parent_id(record)
                    != Some(watch.record.caller_agent_id.as_str())
        };
        if event == AgentMessageEvent::PermissionRequired {
            if let Some(callers) = subscriptions.active.get_mut(id) {
                callers.retain(|_, watch| {
                    if detached(watch) {
                        removed.push(watch.record.id.clone());
                        return false;
                    }
                    for request in &agent.pending_permissions {
                        if watch.seen.insert(request.id.clone()) {
                            recipients.push((watch.record.clone(), Some(request)));
                        }
                    }
                    true
                });
                if callers.is_empty() {
                    subscriptions.active.remove(id);
                }
            }
        } else {
            let finished = match taken {
                Some(watches) => watches,
                None => subscriptions.take_finished(id, settled.as_ref()),
            };
            for watch in finished {
                if detached(&watch) || (event == AgentMessageEvent::Finished && watch.reported) {
                    removed.push(watch.record.id);
                } else {
                    recipients.push((watch.record, None));
                }
            }
        }
    }
    inner.forget_subscriptions(removed).await;
    let mut reports = Vec::new();
    for (subscription, request) in recipients {
        let mut body = header.clone();
        if let Some(request) = request {
            let permission =
                json!({"agentId":id, "serverId":server,"requestId":request.id,"request":request});
            let _ = write!(
                body,
                "\n\nRespond with `respond_to_permission` using the `agentId` and `requestId` below.\n\n<permission-request>\n{permission:#}\n</permission-request>"
            );
        }
        body.push_str(&suffix);
        let message_id = match request {
            Some(request) => format!("{}:permission:{}", subscription.id, request.id),
            None => format!("{}:final", subscription.id),
        };
        // A restart can observe a different title or terminal status for the
        // same outcome. Its durable identity, not the observation time, wins.
        let fingerprint = digest_json(&json!(["agent-notification", id, message_id]));
        reports.push(Report {
            is_final: request.is_none(),
            input: EnqueueStoreInput {
                id: message_id.into(),
                recipient_id: subscription.caller_agent_id.clone(),
                enqueued_at: iso8601_utc_now(),
                text: body.into(),
                source: Some(source.clone()),
                attachments: Vec::new(),
                session_mode: None,
                provider_switch: None,
                unarchive: false,
                clear_pending_permissions: false,
                urgency: Some(QueuedMessageUrgency::Steer),
                held: false,
                fingerprint: Some(fingerprint.into()),
                insert_before_id: None,
            },
            subscription,
        });
    }
    reports
}

pub(super) struct Report {
    subscription: Subscription,
    is_final: bool,
    input: EnqueueStoreInput,
}

impl Report {
    // Retry this exact snapshot, even if the child starts another turn.
    async fn enqueue(&self, inner: &Arc<AgentServiceInner>) -> Result<Option<QueueClaim>, String> {
        let caller = &self.input.recipient_id;
        // A creation notice may have waited on a full queue across detach.
        if self.subscription.require_parent_ownership {
            let child = &self.subscription.child_agent_id;
            let record = lookup_agent_record(inner, child).await?;
            if record.as_ref().and_then(workspace_actions::parent_id) != Some(caller.as_str()) {
                // A permission checkpoint can still have a live watch. Preserve
                // any subsequent prompt subscription for the same caller.
                if !self.is_final {
                    let mut state = inner.state.lock().await;
                    let active = &mut state.finish_subscriptions.active;
                    if let Some(callers) = active.get_mut(child) {
                        callers.retain(|_, watch| watch.record.id != self.subscription.id);
                        if callers.is_empty() {
                            active.remove(child);
                        }
                    }
                }
                inner
                    .forget_subscriptions(vec![self.subscription.id.clone()])
                    .await;
                return Ok(None);
            }
        }
        let record = lookup_agent_record(inner, caller).await?;
        let claim = if check_visible_agent(caller, record.as_ref(), None).is_err() {
            None
        } else {
            let (result, claim) =
                enqueue_row(inner.clone(), caller, self.input.clone(), false).await?;
            match result {
                EnqueueStoreResult::Inserted { .. } => Some(claim),
                EnqueueStoreResult::Duplicate { .. } => None,
                EnqueueStoreResult::Full { .. } => {
                    return Err("Agent notification queue is full".into());
                }
                EnqueueStoreResult::Conflict => return Err("Agent notification ID conflict".into()),
            }
        };
        if self.is_final {
            inner
                .forget_subscriptions(vec![self.subscription.id.clone()])
                .await;
        }
        Ok(claim)
    }

    pub(super) fn retry(self, inner: &Arc<AgentServiceInner>, error: String) {
        let mut tasks = inner
            .creations
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if tasks.closed {
            return;
        }
        tracing::warn!(%error, caller_id = self.input.recipient_id, "Retrying finish report");
        let weak = Arc::downgrade(inner);
        while tasks.tasks.try_join_next().is_some() {}
        tasks.tasks.spawn(async move {
            let mut seconds = 1;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
                let Some(inner) = weak.upgrade() else { return };
                if let Ok(claim) = self.enqueue(&inner).await {
                    if let Some(claim) = claim {
                        resume_owned_queue(claim, None);
                    }
                    return;
                }
                seconds = (seconds * 2).min(5);
            }
        });
    }
}

// Recovery runs after interrupted queue rows have been reconciled. Reserve
// notification rows now, but defer all provider launches until daemon readiness.
pub(super) async fn restore(
    inner: &Arc<AgentServiceInner>,
    queued: &HashMap<String, HashSet<String>>,
    claims: &mut Vec<QueueClaim>,
) -> Result<Vec<(Report, String)>, String> {
    use paseo_core::agent_storage::AgentStatus as Status;
    let records = inner.load_subscriptions().await?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let agents: HashMap<_, _> = load_agent_records(inner.clone())
        .await?
        .into_iter()
        .filter(|record| check_visible_agent(&record.id, Some(record), None).is_ok())
        .map(|record| (record.id.clone(), record))
        .collect();
    let mut removed = Vec::new();
    let mut settled = BTreeSet::new();
    {
        let mut state = inner.state.lock().await;
        for record in records {
            let Some(child) = agents
                .get(&record.child_agent_id)
                .filter(|_| agents.contains_key(&record.caller_agent_id))
            else {
                removed.push(record.id);
                continue;
            };
            let prompts = queued.get(&child.id);
            if record
                .message_id
                .as_ref()
                .is_some_and(|id| prompts.is_some_and(|ids| ids.contains(id)))
            {
                state.finish_subscriptions.register(record);
                continue;
            }
            removed.extend(state.finish_subscriptions.activate(Watch::new(record)));
            if prompts.is_none()
                && !state.restarting.contains(&child.id)
                && child.last_status != Status::Running
            {
                settled.insert(child.id.clone());
            }
        }
    }
    inner.forget_subscriptions(removed).await;
    let mut retries = Vec::new();
    for id in settled {
        let child = &agents[&id];
        let notice = match child.last_status {
            Status::Closed => Notice::Closed,
            Status::Error => Notice::Failed(None),
            _ => Notice::Completed(None),
        };
        for report in reports(inner, child, notice).await {
            match report.enqueue(inner).await {
                Ok(Some(claim)) => claims.push(claim),
                Ok(None) => {}
                Err(error) => retries.push((report, error)),
            }
        }
    }
    Ok(retries)
}
