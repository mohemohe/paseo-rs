//! Codex threads for import, read through a short-lived app-server.

use std::collections::HashSet;
use std::path::Path;

use paseo_protocol::ToolCallDetail;

use super::super::import::{
    ImportListOptions, ImportableSession, ImportedSession, in_directory, iso_from_ms, preview,
    scan_window, text, timestamp, user_message,
};
use super::super::manifest::ResolvedProviderConfig;
use super::*;
use crate::SessionHistoryEntry;

/// Most threads belong to other directories, so a filtered listing looks further.
const MIN_DIRECTORY_WINDOW: usize = 50;
const PAGE_SIZE: usize = 100;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);

struct Client {
    rpc: JsonRpcProcess,
    drain: tokio::task::JoinHandle<()>,
}

impl Client {
    async fn open(provider: &ResolvedProviderConfig, cwd: &Path) -> Result<Self, String> {
        let program = provider
            .program()
            .ok_or_else(|| format!("Provider '{}' has empty command", provider.id))?;
        let executable =
            super::super::manifest::locate_executable(Path::new(program), &provider.env)?;
        let (rpc, mut incoming) = spawn_and_initialize(
            &provider.id,
            &executable,
            provider.args(),
            cwd,
            &provider.env,
        )
        .await?;
        let drain = tokio::spawn(async move { while incoming.recv().await.is_some() {} });
        Ok(Self { rpc, drain })
    }

    async fn close(self) {
        self.rpc.close().await;
        self.drain.abort();
    }

    async fn threads(&self, options: &ImportListOptions) -> Result<Vec<Value>, String> {
        let window = scan_window(options, MIN_DIRECTORY_WINDOW);
        let (mut threads, mut seen) = (Vec::new(), HashSet::new());
        let mut cursor = Value::Null;
        while threads.len() < window {
            let mut params = json!({
                "limit": window - threads.len(),
                "sortKey": "updated_at",
            });
            if let Some(cwd) = &options.cwd {
                params["cwd"] = json!(cwd);
            }
            if !cursor.is_null() {
                params["cursor"] = cursor;
            }
            let page = self
                .rpc
                .request("thread/list", params, CONTROL_TIMEOUT)
                .await
                .map_err(|error| format!("Codex thread/list failed: {error}"))?;
            let before = threads.len();
            for thread in page["data"].as_array().into_iter().flatten() {
                if let Some(id) = thread["id"].as_str()
                    && seen.insert(id.to_owned())
                {
                    threads.push(thread.clone());
                }
            }
            cursor = page["nextCursor"].clone();
            if threads.len() == before || cursor.as_str().is_none_or(str::is_empty) {
                break;
            }
        }
        threads.truncate(window);
        Ok(threads)
    }

    async fn thread(&self, id: &str, turns: bool) -> Result<Value, String> {
        let params = json!({ "threadId": id, "includeTurns": turns });
        let mut response = self
            .rpc
            .request("thread/read", params, HISTORY_TIMEOUT)
            .await
            .map_err(|error| format!("Codex thread/read failed: {error}"))?;
        Ok(response["thread"].take())
    }

    /// The thread's items in order. Codex pages them only for a paginated thread.
    async fn history(&self, thread: &Value, id: &str) -> Result<Vec<SessionHistoryEntry>, String> {
        let mut rows = Vec::new();
        if thread["historyMode"] != "paginated" {
            let thread = self.thread(id, true).await?;
            for turn in thread["turns"].as_array().into_iter().flatten() {
                for item in turn["items"].as_array().into_iter().flatten() {
                    rows.extend(row(item, item, turn));
                }
            }
            return Ok(rows);
        }
        let (mut cursor, mut seen) = (Value::Null, HashSet::new());
        loop {
            let mut params = json!({
                "threadId": id, "limit": PAGE_SIZE, "sortDirection": "asc",
            });
            if !cursor.is_null() {
                params["cursor"] = cursor;
            }
            let page = self
                .rpc
                .request("thread/items/list", params, HISTORY_TIMEOUT)
                .await
                .map_err(|error| format!("Codex thread/items/list failed: {error}"))?;
            for entry in page["data"].as_array().into_iter().flatten() {
                rows.extend(row(&entry["item"], entry, &Value::Null));
            }
            cursor = page["nextCursor"].clone();
            match cursor.as_str().filter(|cursor| !cursor.is_empty()) {
                Some(next) if seen.insert(next.to_owned()) => {}
                _ => return Ok(rows),
            }
        }
    }
}

pub(crate) async fn list(
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    let client = Client::open(provider, &std::env::temp_dir()).await?;
    let threads = client.threads(options).await;
    client.close().await;
    Ok(threads?
        .iter()
        .filter_map(describe)
        .filter(|session| in_directory(options.cwd.as_deref(), &session.cwd))
        .take(options.limit)
        .collect())
}

fn describe(thread: &Value) -> Option<ImportableSession> {
    let prompt = text(&thread["preview"]);
    let seconds = thread["updatedAt"]
        .as_i64()
        .or_else(|| thread["createdAt"].as_i64());
    Some(ImportableSession {
        handle: thread["id"].as_str()?.to_owned(),
        cwd: thread["cwd"].as_str()?.to_owned(),
        title: text(&thread["name"]).or_else(|| prompt.clone()),
        first_prompt_preview: prompt.as_deref().and_then(preview),
        last_prompt_preview: prompt.as_deref().and_then(preview),
        last_activity_at: seconds.map(|seconds| iso_from_ms(seconds.saturating_mul(1000))),
    })
}

pub(crate) async fn read(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
) -> Result<ImportedSession, String> {
    let client = Client::open(provider, cwd).await?;
    let result = async {
        let thread = client.thread(handle, false).await?;
        let history = client.history(&thread, handle).await?;
        // Only a resumed thread reports the settings it last ran with.
        let params = json!({ "threadId": handle, "excludeTurns": true });
        let settings = client
            .rpc
            .request("thread/resume", params, HISTORY_TIMEOUT)
            .await
            .map_err(|error| format!("Codex thread/resume failed: {error}"))?;
        Ok::<_, String>((thread, settings, history))
    }
    .await;
    client.close().await;
    let (thread, settings, history) = result?;
    let mut provider_options = serde_json::Map::new();
    if let Some(mode @ ("plan" | "default")) = settings["collaborationMode"]["mode"].as_str() {
        provider_options.insert("plan_mode".to_owned(), json!(mode == "plan"));
    }
    let session_id = text(&thread["id"]).unwrap_or_else(|| handle.to_owned());
    Ok(ImportedSession {
        native_handle: session_id.clone(),
        session_id,
        title: text(&thread["name"]),
        model: text(&settings["model"]).or_else(|| text(&thread["model"])),
        mode_id: None,
        thinking_option_id: text(&settings["reasoningEffort"])
            .or_else(|| text(&thread["reasoningEffort"]))
            .filter(|effort| effort != "default"),
        provider_options,
        history,
    })
}

fn row(item: &Value, times: &Value, turn: &Value) -> Option<SessionHistoryEntry> {
    let prompt = item["type"] == "userMessage";
    let mapped = match item["type"].as_str()? {
        "userMessage" => {
            let parts: Vec<&str> = item["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect();
            user_message(parts.join("\n"), text(&item["id"]))
        }
        "plan" => tool_call_item(
            text(&item["id"]).unwrap_or_else(new_id),
            "plan".to_owned(),
            ToolCallStatus::Completed,
            ToolCallDetail::Plan {
                text: text(&item["text"])?,
            },
            None,
        ),
        _ => map_codex_item(item, true)?,
    };
    let turn_time = if prompt { "startedAt" } else { "completedAt" };
    Some(SessionHistoryEntry {
        timestamp: ["startedAtMs", "completedAtMs"]
            .into_iter()
            .find_map(|key| timestamp(&times[key]))
            .or_else(|| timestamp(&turn[turn_time]))
            .or_else(|| timestamp(&turn["startedAt"])),
        item: mapped,
    })
}
