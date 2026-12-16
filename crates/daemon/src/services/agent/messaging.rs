//! Agent-scoped orchestration. The target's session actor observes settlement;
//! no waiter holds a service or session alive between dispatch and completion.
use super::*;
use paseo_protocol::AgentMessageEvent;

#[derive(Default)]
pub(super) struct FinishSubscriptions {
    // Queued sends are ineligible until the actor submits this exact row.
    pending: HashMap<String, (String, String)>,
    // One watch per target and caller, tracking permission IDs already reported.
    active: HashMap<String, HashMap<String, Watch>>,
}

#[derive(Default)]
struct Watch {
    // Creation reserves a watch before the first turn has an ID.
    turn: Option<String>,
    seen: HashSet<String>,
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
        watches.register("worker", caller, turn);
        assert!(watches.accept(&direct_message_receipt_key("worker", turn), turn));
    }
    let result = live.settle_prompts("B".into(), true);
    let reply = history::last_assistant_message(inner, "worker", Some(result.reply.clone())).await;
    assert_eq!(reply.as_deref(), Some("worker reply"));
    assert_eq!(watches.take_finished("worker", Some(&result)), ["first"]);
    assert!(watches.take_finished("worker", Some(&result)).is_empty());
    assert_eq!(live.queued_successor_turns, BTreeSet::from(["C".into()]));
    assert_eq!(live.pending_turn_ids, ["C"]);
    assert_eq!(live.steer_origins, HashMap::from([("C".into(), "A".into())]));
    let next = live.settle_prompts("C".into(), false);
    assert_eq!(watches.take_finished("worker", Some(&next)), ["next"]);
    assert!(live.queued_successor_turns.is_empty());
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

impl FinishSubscriptions {
    fn take_finished(&mut self, id: &str, settled: Option<&Settlement>) -> Vec<String> {
        let mut callers = Vec::new();
        if let Some(active) = self.active.get_mut(id) {
            // An interrupt can submit the replacement before cancellation arrives.
            active.retain(|caller, watch| {
                if !watch.matches(settled) {
                    return true;
                }
                callers.push(caller.clone());
                false
            });
            if active.is_empty() {
                self.active.remove(id);
            }
        }
        callers
    }

    fn register(&mut self, target: &str, caller: &str, message: &str) {
        self.pending.insert(
            direct_message_receipt_key(target, message),
            (target.into(), caller.into()),
        );
    }

    pub(super) fn reject(&mut self, key: &str) {
        self.pending.remove(key);
    }

    pub(super) fn accept(&mut self, key: &str, turn: &str) -> bool {
        if let Some((id, caller)) = self.pending.remove(key) {
            let watch = self
                .active
                .entry(id)
                .or_default()
                .entry(caller)
                .or_default();
            watch.turn = Some(turn.to_owned());
            return true;
        }
        false
    }

    pub(super) fn retire(&mut self, id: &str, archive: bool) {
        self.pending.retain(|_, (target, caller)| {
            if caller == id {
                return false;
            }
            if target != id {
                return true;
            }
            // Queued prompts will never dispatch after retirement. Include
            // their callers in the same closed notice as active watches.
            if archive {
                self.active
                    .entry(id.into())
                    .or_default()
                    .entry(caller.clone())
                    .or_default();
            }
            false
        });
        if !archive {
            self.active.remove(id);
        }
        self.active.retain(|_, callers| {
            callers.remove(id);
            !callers.is_empty()
        });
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
    ) -> Result<AgentSnapshot, String> {
        let caller = request
            .fields
            .caller_agent_id
            .as_deref()
            .ok_or("Missing caller")?;
        let parent = load_agent_record(&self.inner, caller).await?;
        let config = &mut request.fields.config;
        if config.mode_id.is_none() {
            config.mode_id = self
                .tool_snapshot(&parent)
                .await
                .current_mode_id
                .into_option();
        }
        self.check_tool_features(config).await?;
        let mut options = config::stored_provider_options(&parent);
        if let Some(features) = config.provider_options.take() {
            options.extend(features);
        }
        config.provider_options = (!options.is_empty()).then_some(options);

        // Reserve the child id before launch: its first turn can finish before
        // the workspace creation receipt is published.
        let id = uuid::Uuid::new_v4().to_string();
        request.agent_id = Some(paseo_protocol::UuidString::new(&id)?);
        if notify {
            self.inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .active
                .entry(id.clone())
                .or_default()
                .insert(caller.into(), Watch::default());
        }
        let result = self.create_standalone(request).await.and_then(|snapshot| {
            if let Some(error) = snapshot.error.into_option() {
                return Err(error);
            }
            snapshot
                .agent
                .map(|a| *a)
                .ok_or_else(|| "Missing created agent".to_owned())
        });
        if notify && result.is_err() {
            self.inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .active
                .remove(&id);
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
        check_visible_agent(target, Some(&record), None)?;
        if record.provider != "claude" {
            return Err(format!("Unsupported provider '{}'", record.provider));
        }
        let caller = request.source_agent_id.as_ref().ok_or("Missing caller")?;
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
            self.inner.state.lock().await.finish_subscriptions.register(
                target,
                caller.as_str(),
                id,
            );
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
                immediate_when_idle: true,
            },
        )
        .await;
        let error = match result {
            Ok((EnqueueStoreResult::Inserted { .. }, claim)) => {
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
            self.inner
                .state
                .lock()
                .await
                .finish_subscriptions
                .reject(&direct_message_receipt_key(target, id));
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

pub(super) async fn settle_turn(
    inner: &Arc<AgentServiceInner>,
    id: &str,
    event: &AgentStreamEvent,
    in_turn: bool,
) {
    // Claude omits the ID on cancellation. Resolve it before dispatch,
    // just as update_live_agent_state does when publishing the event.
    let (turn, outcome): (_, fn(Option<Settlement>) -> Notice) = match event {
        AgentStreamEvent::TurnCompleted { turn_id, .. } => (turn_id, Notice::Completed),
        AgentStreamEvent::TurnFailed { turn_id, .. } => (turn_id, Notice::Failed),
        AgentStreamEvent::TurnCanceled { turn_id, .. } => (turn_id, Notice::Canceled),
        _ => return,
    };
    let turn = match turn {
        Some(id) => Some(id.clone()),
        None => steering_turn(inner, id).await,
    };
    let turn = if let Some(primary) = turn {
        let mut state = inner.state.lock().await;
        Some(
            state
                .live
                .entry(id.to_owned())
                .or_default()
                .settle_prompts(primary, in_turn),
        )
    } else {
        None
    };
    notify(inner, id, outcome(turn)).await;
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
    let Some(ctx) = inner.paseo_mcp.get() else {
        return;
    };
    let Ok(record) = load_agent_record(inner, id).await else {
        return;
    };
    let agent = snapshot_from_record_live(inner.clone(), &record).await;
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
    let reports = {
        let mut state = inner.state.lock().await;
        let active = &mut state.finish_subscriptions.active;
        let mut reports = Vec::new();
        if event == AgentMessageEvent::PermissionRequired {
            let Some(callers) = active.get_mut(id) else {
                return;
            };
            for request in &agent.pending_permissions {
                for (caller, watch) in callers.iter_mut() {
                    if watch.seen.insert(request.id.clone()) {
                        reports.push((caller.clone(), Some(request)));
                    }
                }
            }
        } else {
            for caller in state
                .finish_subscriptions
                .take_finished(id, settled.as_ref())
            {
                reports.push((caller, None));
            }
        }
        reports
    };
    for (caller, request) in reports {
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
        if let Err(error) = enqueue_report(inner, &caller, &body, source.clone()).await {
            tracing::warn!(%error, agent_id = id, caller_id = caller, "Failed to queue finish report");
        }
    }
}

async fn enqueue_report(
    inner: &Arc<AgentServiceInner>,
    caller: &str,
    body: &str,
    source: LosslessJson,
) -> Result<(), String> {
    let record = lookup_agent_record(inner, caller).await?;
    check_visible_agent(caller, record.as_ref(), None)?;
    let input = EnqueueStoreInput {
        id: Utf16Text::from(uuid::Uuid::new_v4().to_string()),
        recipient_id: caller.to_owned(),
        enqueued_at: iso8601_utc_now(),
        text: Utf16Text::from(body),
        source: Some(source),
        attachments: Vec::new(),
        session_mode: None,
        provider_switch: None,
        unarchive: false,
        clear_pending_permissions: false,
        urgency: Some(paseo_core::agent_message_queue::QueuedMessageUrgency::Steer),
        held: false,
        fingerprint: None,
        insert_before_id: None,
    };
    let (result, claim) = enqueue_row(inner.clone(), caller, input, false).await?;
    if !matches!(result, EnqueueStoreResult::Inserted { .. }) {
        return Err("Agent notification queue admission failed".into());
    }
    // Never wait for another actor from inside this actor. The daemon owns
    // and drains the queue hand-off at shutdown.
    resume_owned_queue(claim, None);
    Ok(())
}
