//! Rewind runs in the session actor, exclusively with prompts and queue flushes.
use super::*;
use paseo_agent::{ClaudeRewindCut, ClaudeRewindOutcome};
use paseo_core::timeline::{ProjectedTimelineRow, TimelineChild};
use paseo_protocol::{AgentRewindMode, AgentRewindResponsePayload};

pub(super) const FRESH_SESSION: &str = "freshRewindSession";

impl AgentService {
    pub(super) async fn handle_rewind(
        &self,
        ctx: &SessionContext,
        request_id: String,
        agent_id: String,
        message_id: String,
        mode: AgentRewindMode,
    ) {
        let result = self.rewind_agent(&agent_id, message_id, mode).await;
        ctx.send_session(SessionOutboundMessage::AgentRewindResponse {
            payload: Box::new(AgentRewindResponsePayload {
                request_id,
                agent_id,
                ok: result.is_ok(),
                error: RequiredNullable::from(result.err()),
            }),
        })
        .await;
    }

    async fn rewind_agent(
        &self,
        agent_id: &str,
        message_id: String,
        mode: AgentRewindMode,
    ) -> Result<(), String> {
        let commands = ensure_agent_session(self.inner.clone(), agent_id)
            .await
            .map_err(|error| error.message)?;
        let lifecycle = agent_lifecycle_lock(self.inner.clone(), agent_id).await;
        let guard = lifecycle.lock().await;
        let (respond, response) = oneshot::channel();
        let result = if commands
            .send(SessionCommand::Rewind {
                message_id,
                mode,
                respond,
            })
            .await
            .is_ok()
        {
            response
                .await
                .unwrap_or_else(|_| Err(agent_session_stopped_message()))
        } else {
            Err(agent_session_stopped_message())
        };
        drop(guard);
        release_agent_lifecycle_lock(self.inner.clone(), agent_id, &lifecycle).await;
        result
    }
}

struct Target {
    provider_id: String,
    seq: i64,
    prompts: Vec<ProjectedTimelineRow>,
}

impl Target {
    fn resolve(prompts: Vec<ProjectedTimelineRow>, id: &str) -> Result<Self, String> {
        let provider_id = match prompts.iter().find(|p| p.row.item["messageId"] == id) {
            Some(p) => p
                .row
                .provider_message_id
                .as_deref()
                .ok_or("Prompt is awaiting provider acknowledgement")?,
            None => id,
        };
        let seq = prompts
            .iter()
            .find(|p| p.row.provider_message_id.as_deref() == Some(provider_id))
            .ok_or("Prompt is not active in the current provider segment")?
            .seq_start;
        Ok(Self {
            provider_id: provider_id.to_owned(),
            seq,
            prompts,
        })
    }

    fn boundary(&self, cut: ClaudeRewindCut) -> Result<i64, String> {
        let row = match cut {
            ClaudeRewindCut::AtTarget => return Ok(self.seq),
            ClaudeRewindCut::After {
                retained_message_id: None,
            } => self.prompts.first(),
            ClaudeRewindCut::After {
                retained_message_id: Some(id),
            } => {
                let mut prompts = self.prompts.iter();
                prompts.find(|p| p.row.provider_message_id.as_ref() == Some(&id));
                prompts.find(|p| p.row.provider_message_id.as_ref() != Some(&id))
            }
        };
        row.map(|p| p.seq_start)
            .filter(|seq| *seq <= self.seq)
            .ok_or_else(|| "Invalid provider rewind boundary".into())
    }
}

pub(super) async fn apply(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ClaudeAgentSession,
    message_id: String,
    mode: AgentRewindMode,
) -> Result<(), String> {
    let conversation = mode != AgentRewindMode::Files;
    let scope = TimelineScope::root(agent_id);
    let target = with_agent_database(inner.paseo_home.clone(), move |database| {
        let timeline = create_sqlite_timeline_backend(database);
        let head = timeline
            .head(&scope)
            .map_err(|e| e.to_string())?
            .ok_or("No timeline for rewind")?;
        if head.rewind.is_some() || head.provider_switch.is_some() {
            return Err("A rewind or provider switch is pending".into());
        }
        let mut prompts = timeline.prompt_rows(&scope).map_err(|e| e.to_string())?;
        prompts.retain(|p| p.seq_start > head.active_segment_start_seq && !p.row.rejected);
        let target = Target::resolve(prompts, &message_id)?;
        if conversation {
            let intent = serde_json::json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "messageId": target.provider_id,
                "targetSeq": target.seq,
            });
            timeline
                .set_rewind(&scope, Some(&intent))
                .map_err(|e| e.to_string())?;
        }
        Ok(target)
    })
    .await?;
    let result = execute(inner.clone(), agent_id, session, target, mode).await;
    if conversation && result.is_err() {
        let scope = TimelineScope::root(agent_id);
        with_agent_database(inner.paseo_home.clone(), move |database| {
            create_sqlite_timeline_backend(database)
                .set_rewind(&scope, None)
                .map_err(|e| e.to_string())
        })
        .await?;
    }
    result
}

async fn execute(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ClaudeAgentSession,
    target: Target,
    mode: AgentRewindMode,
) -> Result<(), String> {
    if matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
        hold_agent_queue(inner.clone(), agent_id).await;
        interrupt_active_turn(session).await?;
        let deadline = tokio::time::Instant::now() + INTERRUPT_SETTLEMENT_TIMEOUT;
        while matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
            let event = tokio::time::timeout_at(deadline, session.next_event())
                .await
                .map_err(|_| "Timed out waiting for Claude to stop")?
                .ok_or_else(agent_session_stopped_message)?;
            handle_session_event(inner.clone(), agent_id, event, false).await;
        }
    }
    while let Some(event) = session.try_next_event() {
        handle_session_event(inner.clone(), agent_id, event, false).await;
    }
    let (cut, session_id) = match session.rewind(&target.provider_id, mode).await {
        ClaudeRewindOutcome::Applied {
            cut,
            new_session_id,
        } => (cut, new_session_id),
        ClaudeRewindOutcome::NotApplied(error) | ClaudeRewindOutcome::Unknown(error) => {
            return Err(error);
        }
    };
    let mut handle = StoredHandle::new("claude", session_id);
    // No transcript exists until the first turn. ThreadStarted replaces this
    // handle with a normal resumable handle once Claude launches.
    if matches!(
        cut,
        ClaudeRewindCut::After {
            retained_message_id: None
        }
    ) {
        handle
            .metadata
            .get_or_insert_with(Default::default)
            .insert(FRESH_SESSION.to_owned(), Value::Bool(true));
    }
    let (record, notify) = update_agent_status(
        inner.clone(),
        agent_id,
        Some(paseo_core::agent_storage::AgentStatus::Idle),
        Some(handle),
        None,
    )
    .await
    .ok_or("Could not persist rewound session")?;
    if notify {
        attention::broadcast(&inner, &record, None).await;
    }
    broadcast_agent_status(inner.clone(), agent_id, record).await;
    if mode != AgentRewindMode::Files {
        let from = target.boundary(cut)?;
        let scope = TimelineScope::root(agent_id);
        let result = with_agent_database(inner.paseo_home.clone(), move |database| {
            create_sqlite_timeline_backend(database)
                .retire(&scope, from, spawned_children)
                .map_err(|e| e.to_string())
        })
        .await?;
        history::publish_rewind(&inner, agent_id, &result).await;
    }
    Ok(())
}

fn spawned_children(rows: &[ProjectedTimelineRow], children: &[TimelineChild]) -> Vec<String> {
    let mut retired = std::collections::HashSet::new();
    loop {
        let before = retired.len();
        for child in children.iter().filter(|c| !c.retired) {
            let Some(d) = &child.descriptor else { continue };
            if d["parentSubagentId"]
                .as_str()
                .is_some_and(|id| retired.contains(id))
                || d["toolCallId"].as_str().is_some_and(|id| {
                    rows.iter().any(|r| {
                        r.row.item["type"] == "tool_call"
                            && r.row.item["callId"] == id
                            && r.row.provider.as_ref().is_none_or(|p| d["provider"] == *p)
                    })
                })
            {
                retired.insert(child.subagent_id.clone());
            }
        }
        if retired.len() == before {
            return retired.into_iter().collect();
        }
    }
}
