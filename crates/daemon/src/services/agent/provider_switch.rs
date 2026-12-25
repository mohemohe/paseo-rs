//! Moving an agent to another provider under the same id (upstream `switchAgentProvider`).
//!
//! The new provider's session opens first, so a provider that cannot start leaves the agent
//! where it was. A stored intent then covers the move itself: `reconcile` finishes or drops
//! what a stopped daemon left half done.
mod handoff;

use super::history::fetch_page;
use super::workspace_actions::next_updated_at;
use super::*;
use paseo_agent::claude_option_controls;
use paseo_core::timeline::{TimelineCursor, TimelineFetchDirection, TimelineFetchOptions};
use paseo_protocol::{
    AgentProviderSwitchRequestPayload, AgentProviderSwitchResponsePayload, ProviderSwitchContext,
    QueuedProviderSwitch,
};

/// Upstream `TimelineProviderSwitchIntent`, stored with the agent's timeline.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Intent {
    id: String,
    message_id: String,
    from_provider: String,
    from_persistence: Option<StoredHandle>,
    from_model: Option<String>,
    to_provider: String,
    to_config: Option<SerializableAgentConfig>,
    target_persistence: Option<StoredHandle>,
    context: ProviderSwitchContext,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Preparing,
    MarkerCommitted,
}

/// The new provider's session, open and not used yet.
struct Target {
    /// The agent as it is stored after the move.
    record: StoredAgentRecord,
    session: ProviderSession,
    options: paseo_protocol::ProviderOptions,
}

#[derive(Debug, PartialEq)]
pub(super) enum Applied {
    /// The agent is on the provider, and has not had a prompt there yet.
    Switched,
    /// The agent was on the provider already, with prompts of its own.
    AlreadyOn,
}

pub(super) fn already_on(agent_id: &str, provider: &str) -> String {
    format!("Agent {agent_id} is already using provider '{provider}'")
}

impl AgentService {
    pub(super) async fn handle_provider_switch(
        &self,
        ctx: &SessionContext,
        request: AgentProviderSwitchRequestPayload,
    ) {
        let AgentProviderSwitchRequestPayload {
            request_id,
            agent_id: identifier,
            target,
            text,
            message_id,
            images,
            attachments,
            active_turn_behavior,
        } = request;
        let message_id = message_id.as_str().to_owned();
        let queue = active_turn_behavior.is_some();
        let reply = |agent_id: String, agent, queued: bool, error: Option<String>| {
            SessionOutboundMessage::AgentProviderSwitchResponse {
                payload: Box::new(AgentProviderSwitchResponsePayload {
                    request_id: request_id.clone(),
                    agent_id,
                    accepted: error.is_none(),
                    agent,
                    error: RequiredNullable::from(error),
                    delivery_status: queued.then_some(QueuedDeliveryStatus::Queued),
                    message_id: queued.then(|| message_id.clone()),
                }),
            }
        };
        let inner = self.inner.clone();
        let resolved = load_agent_records(inner.clone()).await.and_then(|records| {
            let resolution = resolve_agent_identifier(&records, &identifier);
            resolution.resolved.ok_or(resolution.error)
        });
        let agent_id = match resolved {
            Ok(agent_id) => agent_id,
            Err(error) => {
                ctx.send_session(reply(identifier, None, false, Some(error)))
                    .await;
                return;
            }
        };
        register_agent_observer(inner.clone(), ctx, agent_id.clone()).await;
        let before = load_agent_record(&inner, &agent_id).await.ok();
        let request = SendAgentMessageRequestPayload {
            request_id: request_id.clone(),
            agent_id: agent_id.clone(),
            text,
            source_agent_id: None,
            source_agent_server_id: None,
            session_mode: None,
            message_id: Some(message_id.clone()),
            active_turn_behavior: None,
            images,
            attachments,
        };
        let provider = target.provider.clone();
        let behind = match behind_queue(&inner, &agent_id, &message_id).await {
            Ok(behind) if !queue && behind.is_some() => {
                // An unusable prompt must not start what a Stop holds.
                match send_request_prompt(&inner, &request, false).await {
                    Ok(_) => clear_agent_queue_held(inner.clone(), &agent_id)
                        .await
                        .map(|()| behind)
                        .map_err(SendAgentError::Rejected),
                    Err(error) => Err(error),
                }
            }
            Ok(_) => Ok(None),
            Err(error) => Err(SendAgentError::Rejected(error)),
        };
        let queue = queue || matches!(behind, Ok(Some(_)));
        let result = if let Err(error) = behind {
            Err(error)
        } else if queue {
            let behavior = match behind {
                Ok(Some(_)) => AgentActiveTurnBehavior::Interrupt,
                _ => AgentActiveTurnBehavior::Queue,
            };
            send_queued_message(
                inner.clone(),
                &agent_id,
                &request,
                QueuedDelivery {
                    behavior,
                    requested: behavior,
                    insert_before: behind.ok().flatten().flatten(),
                    title: None,
                    requester: Some(ctx.clone()),
                    immediate_when_idle: false,
                    provider_switch: Some(target),
                },
            )
            .await
        } else {
            send_direct_message(
                inner.clone(),
                &agent_id,
                &request,
                AgentActiveTurnBehavior::Interrupt,
                ctx,
                Some(&target),
            )
            .await
        };
        if *ctx.disconnect_watch().borrow() {
            return;
        }
        let record = load_agent_record(&inner, &agent_id).await.ok();
        // A first turn that failed to start leaves the agent on the new provider.
        let moved = before.is_none_or(|before| before.provider != provider)
            && record.as_ref().is_some_and(|now| now.provider == provider);
        let agent = match record {
            Some(record) if result.is_ok() || moved => Some(Box::new(
                snapshot_from_record_live(inner.clone(), &record).await,
            )),
            _ => None,
        };
        let (queued, error) = match result {
            Ok(receipt) => (queue || receipt.is_some(), None),
            Err(SendAgentError::Rejected(error)) => (false, Some(error)),
            Err(SendAgentError::Resume(error)) => {
                error.log(&agent_id);
                (false, Some(error.message))
            }
        };
        ctx.send_session(reply(agent_id, agent, queued, error))
            .await;
    }
}

/// Whether messages for the provider the agent is on are still queued, which a direct switch
/// must follow. Holds the switch already behind them, if any, that the new one goes before.
async fn behind_queue(
    inner: &AgentServiceInner,
    agent_id: &str,
    message_id: &str,
) -> Result<Option<Option<Utf16Text>>, String> {
    let rows = persisted_agent_queue(inner, agent_id).await?;
    if rows.iter().any(|row| row.id.lossy() == message_id) {
        return Ok(None);
    }
    let switch = rows.iter().position(|row| row.provider_switch.is_some());
    let ahead = &rows[..switch.unwrap_or(rows.len())];
    Ok(ahead
        .iter()
        .any(|row| row.state == QueuedMessageState::Queued)
        .then(|| switch.map(|index| rows[index].id.clone())))
}

/// What a retry of the switch must match (upstream fingerprints this request).
pub(super) fn fingerprint(
    switch: &QueuedProviderSwitch,
    request: &SendAgentMessageRequestPayload,
) -> String {
    digest_json(&json!({
        "kind": "provider_switch",
        "provider": switch.provider,
        "model": switch.model.as_value(),
        "modeId": switch.mode_id.as_value(),
        "thinkingOptionId": switch.thinking_option_id.as_value(),
        "providerOptions": switch.provider_options,
        "prompt": prompt::fingerprint_prompt(request),
    }))
}

pub(super) fn of_row(row: &PersistedQueuedMessage) -> Result<Option<QueuedProviderSwitch>, String> {
    row.provider_switch
        .as_ref()
        .map(|switch| serde_json::from_value(switch.lossy_value().clone()))
        .transpose()
        .map_err(|error| format!("invalid provider switch: {error}"))
}

/// The switch the agent's queue delivers next, with its message id.
pub(super) async fn next_in_queue(
    inner: &AgentServiceInner,
    agent_id: &str,
) -> Option<(QueuedProviderSwitch, String)> {
    let rows = persisted_agent_queue(inner, agent_id).await.ok()?;
    let next = rows
        .into_iter()
        .find(|row| row.state == QueuedMessageState::Queued && !row.held)?;
    Some((of_row(&next).ok()??, next.id.lossy().to_owned()))
}

/// The agent's session for `switch`. A sleeping agent wakes up on the new provider, so the one
/// it leaves need not work any more.
pub(super) async fn session_for(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    switch: QueuedProviderSwitch,
    message_id: String,
) -> AgentLoadOutcome {
    if !matches!(live_session(&inner, agent_id).await, LiveSession::Absent) {
        return ensure_agent_session(inner, agent_id).await;
    }
    if resume::is_archived(&inner, agent_id).await {
        // The message switches the provider once the agent is back.
        return resume::session_for_message(inner, agent_id).await;
    }
    let intent = LoadIntent::Switch(Box::new((switch, message_id)));
    wait_for_agent_load(join_agent_load(inner, agent_id, intent).await).await
}

/// Opens a sleeping agent on the new provider. `None` when the agent is on it already.
pub(super) async fn open_stored(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    switch: &QueuedProviderSwitch,
    message_id: &str,
) -> Option<AgentLoadOutcome> {
    let failed = |error| AgentResumeError::new(AgentResumeFailureReason::ClaudeLaunchFailed, error);
    let source = match load_agent_record(inner, agent_id).await {
        Ok(source) => source,
        Err(error) => return Some(Err(failed(error))),
    };
    if source.archived_at.as_option().is_some() {
        return Some(Err(AgentResumeError::new(
            AgentResumeFailureReason::AgentNotFound,
            format!("Agent is archived: {agent_id}"),
        )));
    }
    if source.provider == switch.provider {
        return None;
    }
    // An agent stored before it had a timeline still has its history with the old provider.
    if resume::timeline_size(inner, agent_id).await == Ok(0)
        && let Err(error) = resume::hydrate_timeline(inner, &source).await
    {
        eprintln!("history before a provider switch not read: agent_id={agent_id} error={error}");
    }
    let opened = async {
        let target = open_target(inner, &source, switch).await?;
        commit(inner, &source, target, message_id, None).await
    };
    Some(match Box::pin(opened).await {
        Ok(moved) => {
            let commands = spawn_session_monitor(
                inner.clone(),
                agent_id.to_owned(),
                moved.session,
                &moved.record,
                moved.options,
            )
            .await;
            publish(inner, agent_id, moved.marker).await;
            Ok(commands)
        }
        Err(error) => Err(failed(error)),
    })
}

/// Moves the live agent whose actor this runs on. With `replace_run` a turn that did not end
/// goes away with the old session.
pub(super) async fn apply(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    switch: &QueuedProviderSwitch,
    message_id: &str,
    replace_run: bool,
) -> Result<Applied, String> {
    if !replace_run {
        if matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
            return Err(format!(
                "Cannot switch provider while agent {agent_id} is running"
            ));
        }
        let state = inner.state.lock().await;
        if state
            .live
            .get(agent_id)
            .is_some_and(|live| !live.pending_permissions.is_empty())
        {
            return Err(format!(
                "Cannot switch provider while agent {agent_id} has pending permission requests"
            ));
        }
    }
    let source = load_agent_record(inner, agent_id).await?;
    if source.provider == switch.provider {
        return Ok(if unprompted(inner, agent_id).await? {
            Applied::Switched
        } else {
            Applied::AlreadyOn
        });
    }
    let target = match open_target(inner, &source, switch).await {
        Ok(target) => target,
        Err(error) => {
            restore_tools(inner, &source).await;
            return Err(error);
        }
    };
    let moved = commit(inner, &source, target, message_id, Some(session)).await?;
    note_session(inner, agent_id, session).await;
    publish(inner, agent_id, moved.marker).await;
    broadcast_agent_status(inner.clone(), agent_id, moved.record).await;
    Ok(Applied::Switched)
}

/// Interrupts the running turn for a switch that must not wait for it.
pub(super) async fn stop_run(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    switch: &QueuedProviderSwitch,
) -> Result<(), String> {
    usable_provider(inner, &switch.provider).await?;
    let withdrawn = withdraw_unstarted_prompts(inner, agent_id, session).await;
    note_interrupting_send(inner, agent_id, withdrawn).await;
    interrupt_active_turn(inner, agent_id, session).await?;
    settle_interrupted_turn(inner, agent_id, session).await;
    Ok(())
}

/// A queued switch to the provider the agent moved to meanwhile only brings its settings.
pub(super) async fn use_settings(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    switch: &QueuedProviderSwitch,
) -> Result<(), String> {
    let chosen = |value: &OptionalNullable<String>| {
        value.as_value().filter(|value| !value.is_empty()).cloned()
    };
    let (model, mode, thinking) = (
        chosen(&switch.model),
        chosen(&switch.mode_id),
        chosen(&switch.thinking_option_id),
    );
    let options = switch
        .provider_options
        .clone()
        .filter(|options| !options.is_empty());
    if model.is_none() && mode.is_none() && thinking.is_none() && options.is_none() {
        return Ok(());
    }
    update_activity(inner, agent_id, move |record| {
        let mut config = record.config.as_option().cloned().unwrap_or_default();
        if let Some(model) = model {
            if config.model.as_option() != Some(&model) {
                record.controls = None;
            }
            config.model = StoredOptionalNullable::Value(model);
        }
        if let Some(mode) = mode {
            config.mode_id = StoredOptionalNullable::Value(mode.clone());
            record.last_mode_id = StoredOptionalNullable::Value(mode);
        }
        if let Some(thinking) = thinking {
            config.thinking_option_id = StoredOptionalNullable::Value(thinking);
        }
        if let Some(options) = options {
            let mut merged = config.provider_options.as_option().cloned();
            merged.get_or_insert_default().extend(options);
            config.provider_options = optional_to_stored(merged);
        }
        record.config = StoredOptionalNullable::Value(config);
        record.updated_at = next_updated_at(record);
    })
    .await
    .ok_or("Failed to store the agent's settings")?;
    // The relaunch before the prompt starts the provider with them.
    if let Some(live) = inner.state.lock().await.live.get_mut(agent_id) {
        live.restart_needed = true;
    }
    Ok(())
}

/// Finishes a switch whose marker was stored, or drops one that never got there (upstream
/// `reconcilePendingProviderSwitch`). Runs before a stored agent loads.
pub(super) async fn reconcile(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
) -> Result<(), String> {
    let pending = with_timeline(inner, agent_id, |backend, scope| {
        let head = backend.head(scope).map_err(|error| error.to_string())?;
        Ok(head.and_then(|head| head.provider_switch))
    })
    .await?;
    let Some(pending) = pending else {
        return Ok(());
    };
    let intent = serde_json::from_value::<Intent>(pending)
        .map_err(|error| format!("invalid provider switch intent: {error}"))?;
    if intent.phase == Phase::MarkerCommitted {
        update_activity(inner, agent_id, move |record| {
            // Only the last step was missing when the record moved already.
            if record.provider != intent.to_provider {
                move_record(record, &intent);
                record.last_status = paseo_core::agent_storage::AgentStatus::Closed;
            }
        })
        .await;
    }
    set_intent(inner, agent_id, None).await
}

/// Whether the agent has had no prompt since it moved to its provider.
pub(super) async fn unprompted(inner: &AgentServiceInner, agent_id: &str) -> Result<bool, String> {
    with_timeline(inner, agent_id, segment_is_unprompted).await
}

/// Gives the first prompt after a switch the conversation before it (upstream
/// `maybeAttachEmptySegmentHandoff`). A failed read only costs the new provider the history.
pub(super) async fn attach_handoff(
    inner: &AgentServiceInner,
    agent_id: &str,
    prompt: &mut prompt::AgentPrompt,
) {
    if prompt.has_chat_history() {
        return;
    }
    let storage = inner.storage.clone();
    let id = agent_id.to_owned();
    let scope = TimelineScope::root(agent_id);
    let text = with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        if !segment_is_unprompted(&backend, &scope)? {
            return Ok(None);
        }
        let Some(head) = backend.head(&scope).map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        let Some(record) = storage.get(&id).map_err(io_error_message)? else {
            return Ok(None);
        };
        let before = |seq, limit| {
            let page = fetch_page(
                database,
                &scope,
                &TimelineFetchOptions {
                    direction: Some(TimelineFetchDirection::Before),
                    cursor: Some(TimelineCursor {
                        epoch: head.epoch.clone(),
                        seq,
                        retirement_count: None,
                    }),
                    limit: Some(limit),
                    whole_turns: limit > 1,
                },
            )?;
            Ok::<_, String>(page.map_or((Vec::new(), false), |page| (page.rows, page.has_older)))
        };
        let start = head.active_segment_start_seq;
        let (marker, _) = before(start + 1, 1)?;
        let from = marker
            .iter()
            .find(|row| row.seq_start == start)
            .and_then(|row| row.row.item["fromProvider"].as_str())
            .unwrap_or(&record.provider);
        let (rows, has_older) = before(start, handoff::TAIL_LIMIT as i64)?;
        let source = handoff::Source {
            from,
            to: &record.provider,
            title: record.title.as_option().map(String::as_str),
            cwd: &record.cwd,
        };
        Ok(handoff::build(&rows, has_older, &source).0)
    })
    .await;
    match text {
        Ok(text) => prompt.handoff = text,
        Err(error) => {
            eprintln!("provider switch handoff failed: agent_id={agent_id} error={error}");
        }
    }
}

type Backend<'a> = paseo_core::timeline::SqliteTimelineBackend<'a>;

async fn with_timeline<T: Send + 'static>(
    inner: &AgentServiceInner,
    agent_id: &str,
    run: impl FnOnce(&Backend<'_>, &TimelineScope) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let scope = TimelineScope::root(agent_id);
    with_agent_database(inner.paseo_home.clone(), move |database| {
        run(&create_sqlite_timeline_backend(database), &scope)
    })
    .await
}

fn segment_is_unprompted(backend: &Backend<'_>, scope: &TimelineScope) -> Result<bool, String> {
    let head = backend.head(scope).map_err(|error| error.to_string())?;
    let Some(start) = head
        .map(|head| head.active_segment_start_seq)
        .filter(|start| *start > 0)
    else {
        return Ok(false);
    };
    let prompts = backend
        .prompt_rows(scope)
        .map_err(|error| error.to_string())?;
    Ok(!prompts.iter().any(|prompt| {
        prompt.seq_start > start
            && (!prompt.row.rejected || prompt.row.provider_message_id.is_some())
    }))
}

async fn set_intent(
    inner: &AgentServiceInner,
    agent_id: &str,
    intent: Option<Value>,
) -> Result<(), String> {
    with_timeline(inner, agent_id, move |backend, scope| {
        backend
            .set_provider_switch(scope, intent.as_ref())
            .map(|_| ())
            .map_err(|error| error.to_string())
    })
    .await
}

fn optional_to_stored<T>(value: Option<T>) -> StoredOptionalNullable<T> {
    value.map_or(
        StoredOptionalNullable::Missing,
        StoredOptionalNullable::Value,
    )
}

async fn usable_provider(
    inner: &AgentServiceInner,
    id: &str,
) -> Result<ResolvedProviderConfig, String> {
    let provider = resolve_provider(inner, id)
        .await?
        .ok_or_else(|| format!("Unknown provider '{id}'"))?;
    if !provider.enabled {
        return Err(format!("Provider '{id}' is disabled"));
    }
    Ok(provider)
}

/// Starts a new session on the provider, with the chosen settings and what the agent keeps
/// whatever runs it: its tool policy, system prompt and MCP servers.
async fn open_target(
    inner: &Arc<AgentServiceInner>,
    source: &StoredAgentRecord,
    switch: &QueuedProviderSwitch,
) -> Result<Target, String> {
    let provider = usable_provider(inner, &switch.provider).await?;
    if !Path::new(&source.cwd).is_dir() {
        return Err(format!(
            "Working directory does not exist or is not a directory: {}",
            source.cwd
        ));
    }
    let chosen = |value: &OptionalNullable<String>| {
        value
            .as_value()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let model = chosen(&switch.model).filter(|model| model != "default");
    let mode = chosen(&switch.mode_id);
    let kept = source.config.as_option().cloned().unwrap_or_default();
    let mut config = SerializableAgentConfig {
        mode_id: optional_to_stored(mode.clone()),
        model: optional_to_stored(model.clone()),
        thinking_option_id: optional_to_stored(chosen(&switch.thinking_option_id)),
        provider_options: optional_to_stored(
            switch
                .provider_options
                .clone()
                .map(|options| options.into_iter().collect()),
        ),
        ..kept
    };
    let mut record = source.clone();
    record.provider.clone_from(&provider.id);
    record.persistence = StoredOptionalNullable::Null;
    record.controls = None;

    if provider.kind != ProviderKind::Claude {
        let mode = mode.or_else(|| provider.default_mode_id.clone());
        config.mode_id = optional_to_stored(mode.clone());
        record.last_mode_id = optional_string_to_stored(mode);
        record.config = StoredOptionalNullable::Value(config);
        if provider.kind == ProviderKind::Codex {
            config::upgrade_codex_record(&mut record);
        }
        let session = start_non_claude_for_record(inner, &record, None, None, "create").await?;
        if let Some(session_id) = session.session_id() {
            let handle = session_handle(&provider.id, &session, session_id);
            record.persistence = StoredOptionalNullable::Value(handle);
        }
        config::store_session_controls(&mut record, &session);
        let own = config::stored_provider_options(&record);
        let options = config::merged_options(provider.options.clone(), Some(&own));
        return Ok(Target {
            record,
            session,
            options,
        });
    }

    let claude = claude_provider_for(inner, &provider.id).await?;
    let launch = resolve_claude_launch(inner, &claude, record.launch_env.as_ref())?;
    let (executable, version) = config::session_cli(inner, &launch)
        .await
        .map_err(|error| format!("Failed to locate Claude Code CLI: {error}"))?;
    let model = match model {
        Some(model) => Some(model),
        None => {
            catalog::claude_default_model_id(inner, &executable, &claude, version.as_deref()).await
        }
    };
    let independent_ultracode = supports_independent_claude_ultracode(version.as_deref());
    config.provider_options = optional_to_stored(
        config::normalize_create_options(
            model.as_deref(),
            config.thinking_option_id.as_option().map(String::as_str),
            switch.provider_options.clone(),
            independent_ultracode,
        )
        .map(|options| options.into_iter().collect()),
    );
    record.controls = config::stored_controls(&claude_option_controls(
        model.as_deref(),
        independent_ultracode,
    ));
    config.model = optional_to_stored(model);
    record.last_mode_id = optional_string_to_stored(mode);
    record.config = StoredOptionalNullable::Value(config);
    let (spec, settings, version) =
        config::claude_launch_for_record(inner.clone(), &record, ClaudeSessionSelection::New)
            .await
            .map_err(|(_, error)| error)?;
    let started = paseo_mcp::start(inner, spec, &record, "create", version.as_deref())
        .await
        .map_err(|error| format!("Failed to start Claude session: {error}"))?;
    let mut session = ProviderSession::wrap_claude(record.provider.clone(), started);
    if let Err(error) =
        config::apply_post_launch_settings(&inner.paseo_home, &mut session, &settings).await
    {
        let _ = session.close().await;
        return Err(error);
    }
    let options = launched_options(&record, &claude);
    Ok(Target {
        record,
        session,
        options,
    })
}

/// A target that did not start took the agent's plugin tools with it. The session the agent
/// keeps gets them back.
async fn restore_tools(inner: &AgentServiceInner, source: &StoredAgentRecord) {
    let Ok(Some(provider)) = resolve_provider(inner, &source.provider).await else {
        return;
    };
    let own = config::stored_provider_options(source);
    let options = config::merged_options(provider.options, Some(&own));
    if let Err(error) = paseo_mcp::open(inner, source, "refresh", provider.kind, &options).await {
        eprintln!(
            "restoring plugin tools after a provider switch failed: agent_id={} error={error}",
            source.id
        );
    }
}

/// The marker as the timeline stored it.
struct Marker {
    payload: AgentStreamPayload,
    retirement_count: i64,
}

struct Moved {
    record: StoredAgentRecord,
    /// The old session, once a live agent took the new one.
    session: ProviderSession,
    options: paseo_protocol::ProviderOptions,
    marker: Marker,
}

/// Stores the move. `current` is the live session it replaces.
async fn commit(
    inner: &Arc<AgentServiceInner>,
    source: &StoredAgentRecord,
    mut target: Target,
    message_id: &str,
    mut current: Option<&mut ProviderSession>,
) -> Result<Moved, String> {
    let agent_id = source.id.as_str();
    let intent = match begin(inner, source, &target.record, message_id).await {
        Ok(intent) => intent,
        Err(error) => {
            let _ = target.session.close().await;
            if current.is_some() {
                restore_tools(inner, source).await;
            }
            return Err(error);
        }
    };
    if let Some(session) = current.as_deref_mut() {
        config::retire_provider(inner.clone(), agent_id, session).await;
    }
    let marker = match mark(inner, agent_id, &intent).await {
        Ok(marker) => marker,
        Err(error) => {
            let _ = target.session.close().await;
            let _ = set_intent(inner, agent_id, None).await;
            return Err(error);
        }
    };
    let mut session = target.session;
    if let Some(current) = current {
        std::mem::swap(current, &mut session);
        adopt(inner, agent_id, current, target.options.clone()).await;
    }
    let controls = target.record.controls.take();
    let stored = update_activity(inner, agent_id, move |record| {
        move_record(record, &intent);
        record.controls = controls;
        record.last_status = paseo_core::agent_storage::AgentStatus::Idle;
    })
    .await;
    // Without the record the intent stays, and the next load finishes the move.
    let (record, ()) = stored.ok_or("Failed to store the agent on its new provider")?;
    if let Err(error) = set_intent(inner, agent_id, None).await {
        eprintln!("provider switch intent not cleared: agent_id={agent_id} error={error}");
    }
    eprintln!(
        "switched agent provider: agent_id={agent_id} from={} to={}",
        source.provider, record.provider
    );
    Ok(Moved {
        record,
        session,
        options: target.options,
        marker,
    })
}

async fn begin(
    inner: &AgentServiceInner,
    source: &StoredAgentRecord,
    target: &StoredAgentRecord,
    message_id: &str,
) -> Result<Intent, String> {
    let runtime = source.runtime_info.as_ref();
    let from_model = runtime
        .and_then(|runtime| runtime.model.as_option())
        .or_else(|| source.config.as_option()?.model.as_option())
        .cloned();
    let mut intent = Intent {
        id: uuid::Uuid::new_v4().to_string(),
        message_id: message_id.to_owned(),
        from_provider: source.provider.clone(),
        from_persistence: source.persistence.as_option().cloned(),
        from_model,
        to_provider: target.provider.clone(),
        to_config: target.config.as_option().cloned(),
        target_persistence: target.persistence.as_option().cloned(),
        context: handoff::build(
            &[],
            false,
            &handoff::Source {
                from: "",
                to: "",
                title: None,
                cwd: "",
            },
        )
        .1,
        phase: Phase::Preparing,
    };
    let (title, cwd) = (source.title.as_option().cloned(), source.cwd.clone());
    let scope = TimelineScope::root(source.id.clone());
    with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        backend
            .import_if_absent(&scope, Vec::new())
            .map_err(|error| error.to_string())?;
        let head = backend.head(&scope).map_err(|error| error.to_string())?;
        if head.is_some_and(|head| head.rewind.is_some()) {
            return Err("A rewind is pending".to_owned());
        }
        let page = fetch_page(
            database,
            &scope,
            &TimelineFetchOptions {
                direction: Some(TimelineFetchDirection::Tail),
                cursor: None,
                limit: Some(handoff::TAIL_LIMIT as i64),
                whole_turns: true,
            },
        )?;
        if let Some(page) = page {
            let source = handoff::Source {
                from: &intent.from_provider,
                to: &intent.to_provider,
                title: title.as_deref(),
                cwd: &cwd,
            };
            intent.context = handoff::build(&page.rows, page.has_older, &source).1;
        }
        let stored = serde_json::to_value(&intent).map_err(|error| error.to_string())?;
        backend
            .set_provider_switch(&scope, Some(&stored))
            .map_err(|error| error.to_string())?;
        Ok(intent)
    })
    .await
}

async fn mark(
    inner: &AgentServiceInner,
    agent_id: &str,
    intent: &Intent,
) -> Result<Marker, String> {
    let session_id = |handle: &Option<StoredHandle>| {
        RequiredNullable::from(handle.as_ref().map(|handle| handle.session_id.clone()))
    };
    let nullable = |value: RequiredNullable<String>| {
        value
            .into_option()
            .map_or(OptionalNullable::Null, OptionalNullable::Value)
    };
    let to_model = intent
        .to_config
        .as_ref()
        .and_then(|config| config.model.as_option())
        .cloned();
    let item = AgentTimelineItem::ProviderSwitch {
        from_provider: intent.from_provider.clone(),
        to_provider: intent.to_provider.clone(),
        from_model: nullable(RequiredNullable::from(intent.from_model.clone())),
        to_model: nullable(RequiredNullable::from(to_model)),
        from_session_id: nullable(session_id(&intent.from_persistence)),
        to_session_id: nullable(session_id(&intent.target_persistence)),
        context: intent.context.clone(),
    };
    let timestamp = iso8601_utc_now();
    let mut entry =
        TimelineEntry::new(serde_json::to_value(&item).map_err(|error| error.to_string())?);
    entry.provider = Some(intent.to_provider.clone());
    entry.timestamp = Some(timestamp.clone());
    let committed = Intent {
        phase: Phase::MarkerCommitted,
        ..intent.clone()
    };
    let committed = serde_json::to_value(committed).map_err(|error| error.to_string())?;
    let result = with_timeline(inner, agent_id, move |backend, scope| {
        backend
            .commit_provider_switch(scope, &entry, Some(&committed))
            .map_err(|error| error.to_string())
    })
    .await?;
    Ok(Marker {
        payload: AgentStreamPayload {
            subscription_id: None,
            agent_id: agent_id.to_owned(),
            event: AgentStreamEvent::Timeline {
                provider: intent.to_provider.clone(),
                item: Box::new(item),
                turn_id: None,
                turn_metrics: None,
            },
            timestamp,
            seq: u64::try_from(result.row.seq).ok(),
            epoch: Some(result.head.epoch),
        },
        retirement_count: result.head.retirement_count,
    })
}

async fn publish(inner: &Arc<AgentServiceInner>, agent_id: &str, marker: Marker) {
    deliver_agent_stream(
        inner.clone(),
        agent_id,
        marker.payload,
        marker.retirement_count,
    )
    .await;
}

/// Points the stored agent at its new provider. What only the old session knew goes away, and
/// that session stays known as one of the agent's.
fn move_record(record: &mut StoredAgentRecord, intent: &Intent) {
    record.provider.clone_from(&intent.to_provider);
    record.last_mode_id = optional_string_to_stored(
        intent
            .to_config
            .as_ref()
            .and_then(|config| config.mode_id.as_option())
            .cloned(),
    );
    record.config = intent
        .to_config
        .clone()
        .map_or(StoredOptionalNullable::Null, StoredOptionalNullable::Value);
    record.persistence = intent
        .target_persistence
        .clone()
        .map_or(StoredOptionalNullable::Null, StoredOptionalNullable::Value);
    if let Some(handle) = &intent.from_persistence {
        let previous = record.previous_sessions.get_or_insert_default();
        if !previous.iter().any(|known| {
            known.provider == handle.provider
                && known.session_id == handle.session_id
                && known.native_handle == handle.native_handle
        }) {
            previous.push(handle.clone());
        }
    }
    record.controls = None;
    record.runtime_info = None;
    record.session_metrics = None;
    record.last_capabilities = None;
    record.last_available_modes = None;
    record.last_commands = None;
    record.last_error = StoredOptionalNullable::Null;
    record.updated_at = next_updated_at(record);
}

/// Starts the live state over for the session that took the place of the old one.
async fn adopt(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &ProviderSession,
    options: paseo_protocol::ProviderOptions,
) {
    {
        let mut state = inner.state.lock().await;
        state.last_usage.remove(agent_id);
        if let Some(live) = state.live.get_mut(agent_id) {
            let old = std::mem::take(live);
            *live = LiveAgentState {
                effective_options: options,
                queue_publication: old.queue_publication,
                run_start_waiters: old.run_start_waiters,
                first_turn_canceled: old.first_turn_canceled,
                reply_turns: old.reply_turns,
                internal: old.internal,
                reopen_queue_on_turn_started: old.reopen_queue_on_turn_started,
                session_generation: old.session_generation,
                slash_commands: session.list_commands(),
                capabilities: Some(session.capabilities()),
                cannot_steer: !session.can_steer(),
                runtime_opened_at: crate::router::unix_time_ms(),
                ..LiveAgentState::default()
            };
        }
    }
    if let Some(handle) = inner.sessions.lock().await.get_mut(agent_id) {
        handle.uses_daemon_login = session.uses_daemon_login();
    }
}
