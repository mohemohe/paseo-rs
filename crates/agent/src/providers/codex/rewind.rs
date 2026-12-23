//! Going back to an earlier prompt of a thread (upstream `codex/rewind.ts`). Codex forks the
//! thread, so the one before stays as it was.

use super::super::session::StoredPrompt;
use super::import::{read_items, read_thread, timeline_items};
use super::*;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};

/// Codex 0.156 removed `thread/rollback`.
const ROLLBACK_REMOVED: [u32; 3] = [0, 156, 0];

/// Whether the server that names itself `user_agent` can drop turns from the end of a thread. One
/// that names no version is taken for an older one.
pub(super) fn has_rollback(user_agent: &str) -> bool {
    let version = user_agent
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .find_map(|word| {
            let mut parts = word.split('.').map(|part| part.parse().ok());
            Some([parts.next()??, parts.next()??, parts.next()??])
        });
    version.is_none_or(|version: [u32; 3]| version < ROLLBACK_REMOVED)
}

/// What a fork needs again of the settings its thread was opened with.
pub(super) fn fork_params(params: &Value) -> Value {
    let keys = ["cwd", "config", "developerInstructions", "modelProvider"];
    let kept = keys
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), params.get(*key)?.clone())));
    let mut params = Value::Object(kept.collect());
    params["excludeTurns"] = json!(true);
    params["persistExtendedHistory"] = json!(true);
    params
}

/// The first message in the turn of `prompts[index]`.
fn turn_start(prompts: &[StoredPrompt], index: usize) -> usize {
    let turn = &prompts[index].turn_id;
    if turn.is_none() {
        return index;
    }
    let before = prompts[..index].iter().rev();
    index - before.take_while(|prompt| prompt.turn_id == *turn).count()
}

/// What stays when `first_removed` and everything after it goes. Codex removes whole turns, so a
/// steered message takes the earlier ones of its turn with it.
fn cut(prompts: &[StoredPrompt], target: usize, first_removed: usize) -> ClaudeRewindCut {
    if first_removed == target {
        return ClaudeRewindCut::AtTarget;
    }
    let retained = first_removed.checked_sub(1);
    ClaudeRewindCut::After {
        retained_message_id: retained.map(|index| prompts[index].id.clone()),
    }
}

impl CodexAgentSession {
    /// The prompts of the thread in order.
    pub async fn stored_prompts(&self) -> Result<Vec<StoredPrompt>, String> {
        let id = self.session_id().ok_or("Codex thread is not ready")?;
        self.prompts(&id, &read_thread(&self.rpc, &id, false).await?)
            .await
    }

    async fn prompts(&self, id: &str, thread: &Value) -> Result<Vec<StoredPrompt>, String> {
        let items = read_items(&self.rpc, thread, id).await?;
        let prompts = items.iter().filter_map(|row| {
            let id = row.item["id"].as_str()?.to_owned();
            match timeline_items(&row.item, None).pop()? {
                AgentTimelineItem::UserMessage { text, .. } => Some(StoredPrompt {
                    id,
                    turn_id: row.turn["id"].as_str().map(str::to_owned),
                    text,
                }),
                _ => None,
            }
        });
        Ok(prompts.collect())
    }

    /// Continues in a fork that ends before the prompt.
    pub async fn rewind(&mut self, message_id: &str) -> ClaudeRewindOutcome {
        let (thread_id, cut) = match self.fork_before(message_id).await {
            Ok(forked) => forked,
            Err(error) => return ClaudeRewindOutcome::NotApplied(error),
        };
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.thread_id = Some(thread_id.clone());
        st.active_turn_id = None;
        st.pending_permissions.clear();
        st.process_state = ClaudeProcessState::Ready {
            session_id: st.thread_id.clone(),
        };
        ClaudeRewindOutcome::Applied {
            cut,
            new_session_id: thread_id,
        }
    }

    async fn fork_before(&self, message_id: &str) -> Result<(String, ClaudeRewindCut), String> {
        let thread_id = self.session_id().ok_or("Codex thread is not ready")?;
        let thread = read_thread(&self.rpc, &thread_id, false).await?;
        let prompts = self.prompts(&thread_id, &thread).await?;
        let target = prompts
            .iter()
            .position(|prompt| prompt.is(message_id))
            .ok_or_else(|| {
                format!("Codex could not find user message {message_id} in the current thread")
            })?;
        let mut params = self.fork.clone();
        params["threadId"] = json!(thread_id);
        {
            let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            params["model"] = json!(st.model);
            params["serviceTier"] = json!(st.service_tier);
        }
        if !self.has_rollback || thread["historyMode"] == "paginated" {
            let turn = prompts[target].turn_id.as_deref().ok_or_else(|| {
                format!("Codex could not find the turn containing user message {message_id}")
            })?;
            params["beforeTurnId"] = json!(turn);
            let forked = self.thread_call("thread/fork", params).await?;
            return Ok((forked, cut(&prompts, target, turn_start(&prompts, target))));
        }
        let forked = self.thread_call("thread/fork", params).await?;
        let turns = prompts.len() - target;
        let params = json!({ "threadId": forked, "numTurns": turns });
        let rolled_back = self.thread_call("thread/rollback", params).await?;
        let mut start = prompts.len();
        for _ in 0..turns {
            if start > 0 {
                start = turn_start(&prompts, start - 1);
            }
        }
        Ok((rolled_back, cut(&prompts, target, start)))
    }

    /// The id of the thread that the call answers with.
    async fn thread_call(&self, method: &str, params: Value) -> Result<String, String> {
        let answer = self.rpc.request(method, params, INIT_TIMEOUT).await;
        let answer = answer.map_err(|error| format!("Codex {method} failed: {error}"))?;
        let id = answer["thread"]["id"].as_str().map(str::to_owned);
        id.ok_or_else(|| format!("Codex {method} response is missing thread.id"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steered_message_takes_its_whole_turn_with_it() {
        let prompts: Vec<_> = [("a", "1"), ("b", "2"), ("c", "2")]
            .map(|(id, turn)| StoredPrompt {
                id: id.to_owned(),
                turn_id: Some(turn.to_owned()),
                text: String::new(),
            })
            .into();
        assert_eq!(turn_start(&prompts, 2), 1);
        assert_eq!(cut(&prompts, 1, 1), ClaudeRewindCut::AtTarget);
        let retained_message_id = Some("a".to_owned());
        assert_eq!(
            cut(&prompts, 2, 1),
            ClaudeRewindCut::After {
                retained_message_id
            }
        );
    }

    #[test]
    fn the_user_agent_tells_whether_threads_roll_back() {
        assert!(has_rollback("paseo/0.155.9 (Mac OS 15.0.0; arm64)"));
        assert!(!has_rollback("paseo/0.156.0 (Mac OS 15.0.0; arm64)"));
        assert!(has_rollback("unknown"));
    }
}
