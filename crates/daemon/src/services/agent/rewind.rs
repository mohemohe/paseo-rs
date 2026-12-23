//! Rewind runs in the session actor, exclusively with prompts and queue flushes.
use super::*;
use paseo_agent::providers::StoredPrompt;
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
        let selected = prompts.iter().find(|p| p.row.item["messageId"] == id);
        let provider_id = match selected {
            Some(p) => p
                .row
                .provider_message_id
                .as_deref()
                .ok_or("Could not match this prompt to the provider's conversation")?,
            None => id,
        };
        // All prompts in a submission rewind from its first row.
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

    fn boundary(&self, cut: ClaudeRewindCut) -> i64 {
        let row = match cut {
            ClaudeRewindCut::AtTarget => return self.seq,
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
            .unwrap_or(self.seq)
    }
}

// Current submissions carry their UUID before the actor processes another command.
// Older timelines only have the public ID, which need not be a clientMessageId.
fn reconcile(
    inner: &AgentServiceInner,
    database: &DaemonDatabase,
    scope: &TimelineScope,
    prompts: &mut [ProjectedTimelineRow],
) -> Result<(), String> {
    let record = inner
        .storage
        .get(&scope.agent_id)
        .map_err(io_error_message)?
        .ok_or("Missing agent record for rewind")?;
    let session_id =
        stored_resume_session_id(&record).ok_or("Missing Claude session for rewind")?;
    let provider = read_claude_provider_for(&inner.paseo_home, &record.provider)?;
    let launch = resolve_claude_launch(inner, &provider, record.launch_env.as_ref())?;
    let history = paseo_agent::read_session_history(
        &claude_root(&launch.env)?,
        &session_id,
        Some(std::path::Path::new(&record.cwd)),
    )
    .map_err(|e| format!("Could not read Claude transcript for rewind: {e}"))?;
    let users = history.into_iter().filter_map(|event| match event.item {
        AgentTimelineItem::UserMessage {
            message_id, text, ..
        } => Some((message_id, text)),
        _ => None,
    });
    let matches = match_prompts(prompts, users)?;
    attach(database, scope, prompts, matches)
}

/// Records the provider's own ids of the prompts at these indexes.
fn attach(
    database: &DaemonDatabase,
    scope: &TimelineScope,
    prompts: &mut [ProjectedTimelineRow],
    matches: Vec<(usize, String)>,
) -> Result<(), String> {
    const ATTACH: &str = "UPDATE timeline_rows SET row = json_set(row, '$.providerMessageId', ?)
        WHERE scope_id = (SELECT id FROM timeline_scopes WHERE agent_id = ? AND subagent_id IS NULL)
        AND seq_start = ? AND retired_by IS NULL";
    database
        .write(|connection| {
            for (index, id) in matches {
                let prompt = &mut prompts[index];
                connection.execute(ATTACH, (&id, &scope.agent_id, prompt.seq_start))?;
                prompt.row.provider_message_id = Some(id);
            }
            Ok(())
        })
        .map_err(|e| e.to_string())
}

/// Finds the ids of prompts that were recorded before their provider named them. Both lists are
/// in order. A prompt matches the next one with its text, and what is left between two matches
/// goes together when there is as much of it on both sides: a provider can store the text of a
/// skill or a template in place of its name.
fn match_stored(prompts: &[ProjectedTimelineRow], stored: &[StoredPrompt]) -> Vec<(usize, String)> {
    // The prompts of one submission are one message for the provider.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    for (index, prompt) in prompts.iter().enumerate() {
        let id = &prompt.row.provider_message_id;
        match groups.last_mut() {
            Some(group) if id.is_some() && prompts[group.start].row.provider_message_id == *id => {
                group.end = index + 1;
            }
            _ => groups.push(index..index + 1),
        }
    }
    let text = |group: &std::ops::Range<usize>| {
        let texts = prompts[group.clone()].iter().map(|prompt| {
            let row = &prompt.row;
            let shown = || row.item["text"].as_str();
            row.provider_prompt_text.as_deref().or_else(shown)
        });
        texts
            .map(Option::unwrap_or_default)
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    let mut found: Vec<Option<usize>> = groups
        .iter()
        .map(|group| {
            let id = prompts[group.start].row.provider_message_id.as_deref()?;
            stored.iter().position(|prompt| prompt.is(id))
        })
        .collect();
    let named = found.clone();
    for by_text in [true, false] {
        let mut start = 0;
        while start < groups.len() {
            if found[start].is_some() {
                start += 1;
                continue;
            }
            let length = found[start..].iter().take_while(|at| at.is_none()).count();
            let end = start + length;
            let from = start.checked_sub(1).and_then(|at| found[at]);
            let mut from = from.map_or(0, |at| at + 1);
            let to = found.get(end).copied().flatten().unwrap_or(stored.len());
            let as_many = to.checked_sub(from) == Some(length);
            for index in start..end {
                if by_text {
                    let text = text(&groups[index]);
                    // Images alone all look the same.
                    if text.trim().is_empty() {
                        continue;
                    }
                    let mut left = stored.iter().enumerate().take(to).skip(from);
                    found[index] = left
                        .find(|(_, prompt)| prompt.text.trim() == text.trim())
                        .map(|(at, _)| at);
                    from = found[index].map_or(from, |at| at + 1);
                } else if as_many {
                    found[index] = Some(from);
                    from += 1;
                }
            }
            start = end;
        }
    }
    let new = groups.into_iter().zip(found).zip(named);
    new.filter(|(_, named)| named.is_none())
        .filter_map(|((group, at), _)| Some((group, &stored[at?].id)))
        .flat_map(|(group, id)| group.map(move |index| (index, id.clone())))
        .collect()
}

fn match_prompts(
    prompts: &[ProjectedTimelineRow],
    mut users: impl Iterator<Item = (Option<String>, String)>,
) -> Result<Vec<(usize, String)>, String> {
    let mut matches = Vec::new();
    let mut previous = None;
    let error = "Could not match this prompt to the Claude transcript in order";
    for (index, prompt) in prompts.iter().enumerate() {
        let row = &prompt.row;
        if let Some(anchor) = row.provider_message_id.as_deref() {
            // A queued batch occupies one position in the transcript.
            if previous != Some(anchor) {
                users
                    .find(|(id, _)| id.as_deref() == Some(anchor))
                    .ok_or(error)?;
            }
            previous = Some(anchor);
        } else {
            previous = None;
            let text = row.item["text"].as_str().ok_or(error)?;
            // Peer messages appear only in the transcript's user stream.
            let (id, _) = users
                .find(|(_, candidate)| candidate.trim() == text.trim())
                .ok_or(error)?;
            matches.push((index, id.ok_or(error)?));
        }
    }
    Ok(matches)
}

/// Replaces the ids sent prompts were recorded with by the provider's own, which it still knows
/// after its session was opened again.
pub(super) async fn record_message_ids(
    inner: &AgentServiceInner,
    agent_id: &str,
    session: &mut ProviderSession,
) {
    let ids = session.take_message_ids();
    if ids.is_empty() {
        return;
    }
    const REPLACE: &str = "UPDATE timeline_rows SET row = json_set(row, '$.providerMessageId', ?)
        WHERE scope_id = (SELECT id FROM timeline_scopes WHERE agent_id = ? AND subagent_id IS NULL)
        AND item_type = 'user_message' AND json_extract(row, '$.providerMessageId') = ?
        AND retired_by IS NULL";
    let agent = agent_id.to_owned();
    let result = with_agent_database(inner.paseo_home.clone(), move |database| {
        database
            .write(|connection| {
                for (recorded, id) in ids {
                    connection.execute(REPLACE, (&id, &agent, &recorded))?;
                }
                Ok(())
            })
            .map_err(|error| error.to_string())
    })
    .await;
    if let Err(error) = result {
        eprintln!("Failed to record the message ids of agent {agent_id}: {error}");
    }
}

pub(super) async fn apply(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    message_id: String,
    mode: AgentRewindMode,
) -> Result<(), String> {
    let claude = session.is_claude();
    let capabilities = session.capabilities();
    let supported = match mode {
        AgentRewindMode::Conversation => capabilities.supports_rewind_conversation,
        AgentRewindMode::Files => capabilities.supports_rewind_files,
        AgentRewindMode::Both => capabilities.supports_rewind_both,
    };
    if !supported {
        return Err(format!(
            "Provider '{}' does not support this rewind",
            session.provider_id()
        ));
    }
    let stored = if claude || matches!(session, ProviderSession::Plugin(_)) {
        None
    } else {
        // What a running turn adds would be missing.
        stop_turn(&inner, agent_id, session).await?;
        session.stored_prompts().await.transpose()?
    };
    record_message_ids(&inner, agent_id, session).await;
    let conversation = mode != AgentRewindMode::Files;
    let scope = TimelineScope::root(agent_id);
    let service = inner.clone();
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
        if claude
            && let Some(index) = prompts
                .iter()
                .position(|p| p.row.item["messageId"] == message_id)
            && prompts[index].row.provider_message_id.is_none()
        {
            reconcile(&service, database, &scope, &mut prompts[..=index])?;
        }
        if !claude {
            // A message the provider added itself is recorded with the provider's own id.
            for prompt in &mut prompts {
                if prompt.row.provider_message_id.is_none() {
                    prompt.row.provider_message_id =
                        prompt.row.item["messageId"].as_str().map(str::to_owned);
                }
            }
        }
        if let Some(stored) = stored {
            let matches = match_stored(&prompts, &stored);
            attach(database, &scope, &mut prompts, matches)?;
        }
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

async fn stop_turn(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
) -> Result<(), String> {
    if matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
        hold_agent_queue(inner.clone(), agent_id).await;
        let _ = interrupt_active_turn(inner, agent_id, session).await?;
        let deadline = tokio::time::Instant::now() + INTERRUPT_SETTLEMENT_TIMEOUT;
        while matches!(session.process_state(), ClaudeProcessState::InTurn { .. }) {
            let event = tokio::time::timeout_at(deadline, session.next_event())
                .await
                .map_err(|_| "Timed out waiting for the agent to stop")?
                .ok_or_else(agent_session_stopped_message)?;
            handle_session_event(inner.clone(), agent_id, event, false).await;
        }
    }
    while let Some(event) = session.try_next_event() {
        handle_session_event(inner.clone(), agent_id, event, false).await;
    }
    Ok(())
}

async fn execute(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    session: &mut ProviderSession,
    target: Target,
    mode: AgentRewindMode,
) -> Result<(), String> {
    stop_turn(&inner, agent_id, session).await?;
    let (cut, session_id) = match session.rewind(&target.provider_id, mode).await {
        ClaudeRewindOutcome::Applied {
            cut,
            new_session_id,
        } => (cut, new_session_id),
        ClaudeRewindOutcome::NotApplied(error) | ClaudeRewindOutcome::Unknown(error) => {
            return Err(error);
        }
    };
    let handle_provider = if session.is_claude() {
        "claude"
    } else {
        session.provider_id()
    };
    let saved = !session_id.is_empty();
    let mut handle = StoredHandle::new(handle_provider, session_id);
    if let Some(native) = session.native_handle() {
        handle.native_handle = StoredOptionalNullable::Value(native);
    }
    // No transcript exists until the first turn. ThreadStarted replaces this
    // handle with a normal resumable handle once Claude launches.
    if session.is_claude()
        && matches!(
            cut,
            ClaudeRewindCut::After {
                retained_message_id: None
            }
        )
    {
        handle
            .metadata
            .get_or_insert_with(Default::default)
            .insert(FRESH_SESSION.to_owned(), Value::Bool(true));
    }
    let (record, notify) = update_agent_status(
        inner.clone(),
        agent_id,
        Some(paseo_core::agent_storage::AgentStatus::Idle),
        saved.then_some(handle),
        None,
    )
    .await
    .ok_or("Could not persist rewound session")?;
    if notify {
        attention::broadcast(&inner, &record, None).await;
    }
    broadcast_agent_status(inner.clone(), agent_id, record).await;
    if mode != AgentRewindMode::Files {
        let from = target.boundary(cut);
        let scope = TimelineScope::root(agent_id);
        let result = with_agent_database(inner.paseo_home.clone(), move |database| {
            create_sqlite_timeline_backend(database)
                .retire(&scope, from, spawned_children)
                .map_err(|e| e.to_string())
        })
        .await?;
        provider_work::retire_children(&inner, agent_id, &result.retired_rows).await;
        history::publish_rewind(&inner, agent_id, &result).await;
    }
    Ok(())
}

pub(super) fn spawned_children(
    rows: &[ProjectedTimelineRow],
    children: &[TimelineChild],
) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_matches_repeated_legacy_prompts_after_peer_message() {
        let mut prompts: Vec<ProjectedTimelineRow> = (1..=2)
            .map(|seq| {
                serde_json::from_value(serde_json::json!({
                    "seq": seq, "seqStart": seq, "seqEnd": seq, "timestamp": "",
                    "item": {"type":"user_message","messageId":seq.to_string(),"text":"same"}
                }))
                .unwrap()
            })
            .collect();
        let users = [("peer", "other"), ("first", "same"), ("second", "same")]
            .into_iter()
            .map(|(id, text)| (Some(id.to_owned()), text.to_owned()));
        assert_eq!(
            match_prompts(&prompts, users.clone()).unwrap(),
            vec![(0, "first".to_owned()), (1, "second".to_owned())]
        );
        prompts[0].row.provider_message_id = Some("first".into());
        assert_eq!(
            match_prompts(&prompts, users.clone()).unwrap(),
            vec![(1, "second".to_owned())]
        );
        prompts[0].row.provider_message_id = Some("second".into());
        assert!(match_prompts(&prompts, users).is_err());
    }

    #[test]
    fn prompts_take_the_ids_of_the_messages_a_provider_stored() {
        let prompt = |(seq, (id, text)): (usize, (&str, &str))| -> ProjectedTimelineRow {
            serde_json::from_value(serde_json::json!({
                "seq": seq, "seqStart": seq, "seqEnd": seq, "timestamp": "",
                "providerMessageId": id, "item": {"type":"user_message","text":text}
            }))
            .unwrap()
        };
        let prompts = [
            ("a", "one"),
            ("turn-1", "/skill"),
            ("turn-2", "two"),
            ("turn-2", "three"),
            ("turn-3", "/local"),
            ("turn-4", "one"),
        ];
        let prompts: Vec<_> = prompts.into_iter().enumerate().map(prompt).collect();
        let stored = [
            ("a", "one"),
            ("b", "The skill's text"),
            ("c", "two\n\nthree"),
            ("d", "from another agent"),
            ("e", "a second one"),
            ("f", "one"),
        ]
        .map(|(id, text)| StoredPrompt {
            id: id.to_owned(),
            turn_id: None,
            text: text.to_owned(),
        });
        let expected = [(1, "b"), (2, "c"), (3, "c"), (5, "f")];
        assert_eq!(
            match_stored(&prompts, &stored),
            expected.map(|(index, id)| (index, id.to_owned()))
        );
    }

    #[test]
    fn images_alone_are_told_apart_by_their_position() {
        let prompts = |ids: &[&str]| -> Vec<ProjectedTimelineRow> {
            let rows = ids.iter().enumerate().map(|(seq, id)| {
                serde_json::from_value(serde_json::json!({
                    "seq": seq, "seqStart": seq, "seqEnd": seq, "timestamp": "",
                    "providerMessageId": id, "item": {"type":"user_message","text":""}
                }))
                .unwrap()
            });
            rows.collect()
        };
        let stored = ["a", "b"].map(|id| StoredPrompt {
            id: id.to_owned(),
            turn_id: None,
            text: String::new(),
        });
        // An imported history can lack the first one.
        assert!(match_stored(&prompts(&["sent"]), &stored).is_empty());
        // The provider can have dropped the last one.
        assert!(match_stored(&prompts(&["sent", "gone"]), &stored[..1]).is_empty());
        assert_eq!(
            match_stored(&prompts(&["a", "sent"]), &stored),
            [(1, "b".to_owned())]
        );
    }

    #[test]
    fn rewind_unknown_retained_id_falls_back_to_target() {
        let prompts = [(1, "first"), (4, "second")]
            .into_iter()
            .map(|(seq, id)| {
                serde_json::from_value(serde_json::json!({
                    "seq": seq, "seqStart": seq, "seqEnd": seq, "timestamp": "",
                    "providerMessageId": id, "item": {"type":"user_message","messageId":id}
                }))
                .unwrap()
            })
            .collect();
        let target = Target::resolve(prompts, "second").unwrap();
        assert_eq!(
            target.boundary(ClaudeRewindCut::After {
                retained_message_id: Some("unknown".into()),
            }),
            4
        );
    }
}
