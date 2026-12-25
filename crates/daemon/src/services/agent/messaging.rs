//! Agent-scoped orchestration: what the tools create and send, and how turns settle.
use super::*;
use paseo_protocol::AgentMessageEvent;

impl LiveAgentState {
    /// The turns that end with the primary one.
    fn settle_prompts(&mut self, primary: String, in_turn: bool) -> HashSet<String> {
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
        self.pending_turn_ids.retain(|id| !ids.contains(id));
        self.queued_successor_turns.retain(|id| !ids.contains(id));
        self.steer_origins.retain(|id, _| !ids.contains(id));
        ids
    }
}

#[test]
fn a_merged_result_leaves_the_prompts_after_it() {
    let mut live = LiveAgentState::default();
    live.queued_successor_turns
        .extend(["A".into(), "B".into(), "C".into()]);
    live.pending_turn_ids.extend(["A".into(), "C".into()]);
    live.steer_origins.insert("B".into(), "A".into());
    live.steer_origins.insert("C".into(), "A".into());
    let settled = live.settle_prompts("B".into(), true);
    assert_eq!(settled, HashSet::from(["A".into(), "B".into()]));
    assert_eq!(live.queued_successor_turns, BTreeSet::from(["C".into()]));
    assert_eq!(live.pending_turn_ids, ["C"]);
    assert_eq!(
        live.steer_origins,
        HashMap::from([("C".into(), "A".into())])
    );
    live.settle_prompts("C".into(), false);
    assert!(live.queued_successor_turns.is_empty());
}

#[test]
fn drained_turn_clears_sibling_steers() {
    for primary in ["A", "B"] {
        let mut live = LiveAgentState::default();
        live.queued_successor_turns
            .extend(["A".into(), "B".into(), "D".into()]);
        live.steer_origins.insert("B".into(), "A".into());
        live.steer_origins.insert("D".into(), "A".into());
        live.settle_prompts(primary.into(), false);
        assert!(live.queued_successor_turns.is_empty());
        assert!(live.steer_origins.is_empty());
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
        subscribe: bool,
        runtime_cwd: Option<String>,
    ) -> Result<AgentSnapshot, String> {
        let caller = request.fields.caller_agent_id.clone();
        let detached = request.fields.detached;
        let config = &mut request.fields.config;
        let parent = match &caller {
            Some(id) => Some(load_agent_record(&self.inner, id).await?),
            None => None,
        };
        self.check_tool_features(config).await?;
        Box::pin(self.complete_config(config, parent.as_ref(), false)).await?;
        if let Some(parent) = parent.filter(|parent| parent.provider == config.provider) {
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
        if let Some(caller) = caller.filter(|_| subscribe) {
            subscriptions::created(&self.inner, &id, &caller, !detached).await?;
        }
        let created = Box::pin(self.create_standalone(request, runtime_cwd)).await;
        let result = created.and_then(|snapshot| {
            if let Some(error) = snapshot.error.into_option() {
                return Err(error);
            }
            snapshot
                .agent
                .map(|a| *a)
                .ok_or_else(|| "Missing created agent".to_owned())
        });
        if subscribe {
            subscriptions::creation_ended(&self.inner, &id, result.is_err()).await;
        }
        result
    }

    pub(crate) async fn send_for_tool(
        &self,
        mut request: SendAgentMessageRequestPayload,
        title: Option<String>,
    ) -> Result<(QueuedSendReceipt, AgentStatus), String> {
        let target = &request.agent_id;
        let record = load_agent_record(&self.inner, target).await?;
        // The message brings an archived agent back.
        if record.internal == Some(true) {
            return Err(format!("Unknown agent '{target}'"));
        }
        if request.source_agent_id.is_none()
            && request.active_turn_behavior != Some(AgentActiveTurnBehavior::Queue)
        {
            // A top-level prompt is a direct client turn unless it asks to wait.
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
        }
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
        let receipt =
            queued_send_receipt(self.inner.clone(), target, id.clone(), behavior, true).await;
        let status = if matches!(live_session(&self.inner, target).await, LiveSession::Absent) {
            AgentStatus::Idle
        } else {
            wire_status(record.last_status)
        };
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
                resume_owned_queue(claim, Some(id.clone()));
                return Ok((receipt, status));
            }
            Ok((EnqueueStoreResult::Full { limit }, _)) => {
                format!("Agent message queue is full (limit {limit})")
            }
            Ok(_) => "agent_request_key_conflict".to_owned(),
            Err(error) => error,
        };
        Err(error)
    }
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
    let turn = match event {
        AgentStreamEvent::TurnCompleted { turn_id, .. }
        | AgentStreamEvent::TurnFailed { turn_id, .. }
        | AgentStreamEvent::TurnCanceled { turn_id, .. } => turn_id,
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
    if let Some(primary) = turn.clone() {
        let mut state = inner.state.lock().await;
        let settled = state
            .live
            .entry(id.to_owned())
            .or_default()
            .settle_prompts(primary, in_turn);
        // A completed run that Claude named by a merged steer (or successor) also ran the
        // prompt it was steered into, even when the provider never sent TurnStarted.
        if completed && let Some(live) = state.live.get_mut(id) {
            for settled_turn in &settled {
                live.run_start_waiters
                    .completed(Some(settled_turn.as_str()));
                completed_waiters.push(settled_turn.clone());
            }
        }
    }
    SettledTerminal {
        turn,
        completed_waiters,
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
            author: None,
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
