//! ACP sessions for import, read through a probe process.

use std::path::Path;
use std::sync::LazyLock;

use tokio::time::Instant;

use super::super::import::{
    ImportListOptions, ImportableSession, ImportedSession, acp_flavor, in_directory, preview, text,
    timestamp, user_message,
};
use super::super::manifest::ResolvedProviderConfig;
use super::*;
use crate::SessionHistoryEntry;

const MAX_SCAN: usize = 500;
const HISTORY_BUDGET: Duration = Duration::from_secs(60);
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CACHED_PREVIEWS: usize = 2000;

#[derive(Clone, Default)]
struct Previews {
    first: Option<String>,
    last: Option<String>,
    conversation: bool,
}

/// Previews by provider and session, valid while the session's `updatedAt` stays the same.
static PREVIEWS: LazyLock<Mutex<PreviewCache>> = LazyLock::new(Mutex::default);
type PreviewCache = HashMap<(String, String), (String, Previews)>;

struct Probe {
    rpc: JsonRpcProcess,
    incoming: mpsc::UnboundedReceiver<JsonRpcIncoming>,
    capabilities: Value,
    flavor: AcpFlavor,
}

impl Probe {
    async fn open(provider: &ResolvedProviderConfig, cwd: &Path) -> Result<Self, String> {
        let program = provider
            .program()
            .ok_or_else(|| format!("Provider '{}' has empty command", provider.id))?;
        let executable =
            super::super::manifest::locate_executable(Path::new(program), &provider.env)?;
        let (rpc, incoming) = JsonRpcProcess::spawn(
            &provider.id,
            &executable,
            provider.args(),
            cwd,
            &provider.env,
        )?;
        let mut response = match rpc
            .request("initialize", initialize_params(), INIT_TIMEOUT)
            .await
        {
            Ok(response) => response,
            Err(error) => {
                rpc.close().await;
                return Err(format!(
                    "ACP initialize failed for {}: {error}",
                    provider.id
                ));
            }
        };
        Ok(Self {
            rpc,
            incoming,
            capabilities: response["agentCapabilities"].take(),
            flavor: acp_flavor(provider.kind),
        })
    }

    fn can_load(&self) -> bool {
        self.capabilities["loadSession"] == true
    }

    fn has_session_capability(&self, name: &str) -> bool {
        let capability = &self.capabilities["sessionCapabilities"][name];
        !matches!(capability, Value::Null | Value::Bool(false))
    }

    /// Loads a session, which replays its conversation before it answers.
    async fn load(
        &mut self,
        id: &str,
        cwd: &str,
        timeout: Duration,
    ) -> Result<(Value, Conversation), String> {
        while self.incoming.try_recv().is_ok() {}
        let params = json!({ "sessionId": id, "cwd": cwd, "mcpServers": [] });
        let response = self
            .rpc
            .request("session/load", params, timeout)
            .await
            .map_err(|error| format!("ACP session/load failed: {error}"))?;
        let mut conversation = Conversation {
            flavor: self.flavor,
            ..Conversation::default()
        };
        while let Ok(message) = self.incoming.try_recv() {
            if let JsonRpcIncoming::Notification { method, params } = message
                && method == "session/update"
                && params["sessionId"] == id
            {
                conversation.accept(&params["update"]);
            }
        }
        Ok((response, conversation))
    }

    async fn previews(&mut self, provider: &str, session: &Value, deadline: Instant) -> Previews {
        // A session whose conversation cannot be read stays listed.
        let unread = Previews {
            conversation: true,
            ..Previews::default()
        };
        let (Some(id), Some(cwd)) = (session["sessionId"].as_str(), session["cwd"].as_str()) else {
            return unread;
        };
        let updated = session["updatedAt"].as_str();
        let key = (provider.to_owned(), id.to_owned());
        let cached = PREVIEWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned();
        if let Some((time, previews)) = cached
            && updated == Some(time.as_str())
        {
            return previews;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return unread;
        }
        let loaded = self.load(id, cwd, remaining.min(LOAD_TIMEOUT)).await;
        if self.has_session_capability("close") {
            let params = json!({ "sessionId": id });
            let _ = self
                .rpc
                .request("session/close", params, CLOSE_TIMEOUT)
                .await;
        }
        let Ok((_, conversation)) = loaded else {
            return unread;
        };
        let previews = conversation.previews();
        if let Some(updated) = updated {
            let mut cache = PREVIEWS.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= MAX_CACHED_PREVIEWS {
                cache.clear();
            }
            cache.insert(key, (updated.to_owned(), previews.clone()));
        }
        previews
    }

    async fn list(
        &mut self,
        provider: &str,
        options: &ImportListOptions,
    ) -> Result<Vec<ImportableSession>, String> {
        let mut sessions = Vec::new();
        if !self.has_session_capability("list") {
            return Ok(sessions);
        }
        let deadline = Instant::now() + HISTORY_BUDGET;
        let scan = options.scan_limit.unwrap_or(MAX_SCAN).min(MAX_SCAN);
        let (mut scanned, mut cursor) = (0, None);
        loop {
            let mut params = json!({});
            if let Some(cwd) = &options.cwd {
                params["cwd"] = json!(cwd);
            }
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let page = self
                .rpc
                .request("session/list", params, CONTROL_TIMEOUT)
                .await
                .map_err(|error| format!("ACP session/list failed: {error}"))?;
            let rows = page["sessions"].as_array().map_or(&[][..], Vec::as_slice);
            for session in rows {
                if scanned >= scan || sessions.len() >= options.limit {
                    return Ok(sessions);
                }
                scanned += 1;
                let (Some(id), Some(cwd)) =
                    (session["sessionId"].as_str(), session["cwd"].as_str())
                else {
                    continue;
                };
                if !in_directory(options.cwd.as_deref(), cwd) {
                    continue;
                }
                let mut previews = Previews::default();
                if self.can_load() {
                    previews = self.previews(provider, session, deadline).await;
                    if !previews.conversation {
                        continue;
                    }
                }
                sessions.push(ImportableSession {
                    handle: id.to_owned(),
                    cwd: cwd.to_owned(),
                    title: text(&session["title"]),
                    first_prompt_preview: previews.first,
                    last_prompt_preview: previews.last,
                    last_activity_at: timestamp(&session["updatedAt"]),
                });
            }
            let next = text(&page["nextCursor"]);
            if next.is_none() || next == cursor || rows.is_empty() {
                return Ok(sessions);
            }
            cursor = next;
        }
    }
}

pub(crate) async fn list(
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    let mut probe = Probe::open(provider, &std::env::temp_dir()).await?;
    let sessions = probe.list(&provider.id, options).await;
    probe.rpc.close().await;
    sessions
}

pub(crate) async fn read(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
) -> Result<ImportedSession, String> {
    let mut probe = Probe::open(provider, cwd).await?;
    let loaded = if probe.can_load() {
        probe
            .load(handle, &cwd.to_string_lossy(), HISTORY_BUDGET)
            .await
    } else if probe.has_session_capability("resume") {
        // The agent keeps the conversation without replaying it.
        let params = json!({ "sessionId": handle, "cwd": cwd, "mcpServers": [] });
        probe
            .rpc
            .request("session/resume", params, LOAD_TIMEOUT)
            .await
            .map(|response| (response, Conversation::default()))
            .map_err(|error| format!("ACP session/resume failed: {error}"))
    } else {
        Err(format!("{} cannot load saved sessions", provider.label))
    };
    probe.rpc.close().await;
    let (response, conversation) = loaded?;
    let mode_id = conversation
        .mode
        .clone()
        .or_else(|| text(&response["modes"]["currentModeId"]))
        .or_else(|| {
            let options = response["configOptions"].as_array()?;
            let mode = options.iter().find(|option| option["category"] == "mode")?;
            text(&mode["currentValue"])
        });
    Ok(ImportedSession {
        session_id: handle.to_owned(),
        native_handle: handle.to_owned(),
        title: conversation.title.clone(),
        mode_id,
        history: conversation.finish(),
        ..ImportedSession::default()
    })
}

/// A replayed conversation. Chunks of one message become one row.
#[derive(Default)]
struct Conversation {
    flavor: AcpFlavor,
    rows: Vec<AgentTimelineItem>,
    /// The kind and message id of the chunks the last row is made of.
    open: Option<(String, Option<String>)>,
    tools: HashMap<String, (usize, Value)>,
    title: Option<String>,
    mode: Option<String>,
}

impl Conversation {
    fn accept(&mut self, update: &Value) {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
                self.chunk(kind, update);
            }
            "tool_call" | "tool_call_update" => self.tool(update),
            "plan" => {
                self.open = None;
                self.rows.push(plan_item(update));
            }
            "current_mode_update" => self.mode = text(&update["currentModeId"]),
            "session_info_update" => {
                if let Some(title) = text(&update["title"]) {
                    self.title = Some(title);
                }
            }
            _ => {}
        }
    }

    fn chunk(&mut self, kind: &str, update: &Value) {
        if kind == "user_message_chunk" && update["_meta"]["hideFromScrollback"] == true {
            self.open = None;
            return;
        }
        let chunk = content_text(&update["content"]);
        if chunk.is_empty() {
            return;
        }
        let id = text(&update["messageId"]);
        let continues = self
            .open
            .as_ref()
            .is_some_and(|(open, open_id)| open == kind && (open_id.is_none() || *open_id == id));
        if continues
            && let Some(
                AgentTimelineItem::UserMessage { text, .. }
                | AgentTimelineItem::AssistantMessage { text, .. }
                | AgentTimelineItem::Reasoning { text },
            ) = self.rows.last_mut()
        {
            text.push_str(&chunk);
            return;
        }
        self.rows.push(match kind {
            "user_message_chunk" => user_message(chunk, id.clone()),
            "agent_message_chunk" => assistant_message(chunk),
            _ => reasoning_item(chunk),
        });
        self.open = Some((kind.to_owned(), id));
    }

    /// Updates carry only the fields that changed.
    fn tool(&mut self, update: &Value) {
        self.open = None;
        let Some(id) = update["toolCallId"].as_str() else {
            return;
        };
        let (index, mut merged) = self
            .tools
            .remove(id)
            .unwrap_or_else(|| (self.rows.len(), json!({})));
        if let (Some(merged), Some(update)) = (merged.as_object_mut(), update.as_object()) {
            for (key, value) in update.iter().filter(|(_, value)| !value.is_null()) {
                merged.insert(key.clone(), value.clone());
            }
        }
        let Some(item) = tool_item(self.flavor, &merged) else {
            return;
        };
        match self.rows.get_mut(index) {
            Some(row) => *row = item,
            None => self.rows.push(item),
        }
        self.tools.insert(id.to_owned(), (index, merged));
    }

    fn previews(&self) -> Previews {
        let mut prompts = self.rows.iter().filter_map(|row| match row {
            AgentTimelineItem::UserMessage { text, .. } => preview(text),
            _ => None,
        });
        let first = prompts.next();
        Previews {
            last: prompts.next_back().or_else(|| first.clone()),
            first,
            conversation: !self.rows.is_empty(),
        }
    }

    fn finish(mut self) -> Vec<SessionHistoryEntry> {
        for row in &mut self.rows {
            // Nothing runs in a session that was only loaded.
            if let AgentTimelineItem::ToolCall { status, .. } = row
                && *status == ToolCallStatus::Running
            {
                *status = ToolCallStatus::Canceled;
            }
        }
        self.rows
            .into_iter()
            .map(|item| SessionHistoryEntry {
                timestamp: None,
                item,
            })
            .collect()
    }
}

fn content_text(content: &Value) -> String {
    let field = |value: &Value| value.as_str().map(str::to_owned);
    match content["type"].as_str() {
        Some("resource_link") => field(&content["title"]).or_else(|| field(&content["uri"])),
        Some("resource") => field(&content["resource"]["text"]),
        Some("image") => Some("[image]".to_owned()),
        Some("audio") => Some("[audio]".to_owned()),
        _ => field(&content["text"]),
    }
    .unwrap_or_default()
}
