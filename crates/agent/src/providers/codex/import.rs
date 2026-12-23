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
use crate::provider_image::{Image, file_markdown};

/// Most threads belong to other directories, so a filtered listing looks further.
const MIN_DIRECTORY_WINDOW: usize = 50;
const PAGE_SIZE: usize = 100;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);

struct Client {
    rpc: JsonRpcProcess,
    drain: tokio::task::JoinHandle<()>,
    custom: Option<CustomModelProvider>,
}

impl Client {
    async fn open(provider: &ResolvedProviderConfig, cwd: &Path) -> Result<Self, String> {
        let program = provider
            .program()
            .ok_or_else(|| format!("Provider '{}' has empty command", provider.id))?;
        let executable =
            super::super::manifest::locate_executable(Path::new(program), &provider.env)?;
        let (rpc, mut incoming, _) = spawn_and_initialize(
            &provider.id,
            &executable,
            provider.args(),
            &[],
            cwd,
            &provider.env,
        )
        .await?;
        let drain = tokio::spawn(async move { while incoming.recv().await.is_some() {} });
        Ok(Self {
            rpc,
            drain,
            custom: CustomModelProvider::new(&provider.id, &provider.label, &provider.env),
        })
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
            // Codex lists the threads of one model provider unless it is told which ones.
            if let Some(custom) = &self.custom {
                params["modelProviders"] = custom.providers.keys().cloned().collect();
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

    async fn thread(&self, id: &str) -> Result<Value, String> {
        read_thread(&self.rpc, id, false).await
    }

    async fn history(
        &self,
        thread: &Value,
        id: &str,
        provider: &str,
        images: Option<&ProviderImageStore>,
    ) -> Result<(Vec<SessionHistoryEntry>, Vec<ChildHistoryEntry>), String> {
        let items = read_items(&self.rpc, thread, id).await?;
        let mut history = subagents::project(&items, images);
        let children = subagents::read_children(&self.rpc, id, &mut history, images).await;
        let children = subagents::child_history(provider, children);
        Ok((history.rows, children))
    }
}

pub(super) async fn read_thread(
    rpc: &JsonRpcProcess,
    id: &str,
    turns: bool,
) -> Result<Value, String> {
    let params = json!({ "threadId": id, "includeTurns": turns });
    let mut response = rpc
        .request("thread/read", params, HISTORY_TIMEOUT)
        .await
        .map_err(|error| format!("Codex thread/read failed: {error}"))?;
    Ok(response["thread"].take())
}

pub(super) struct ThreadItem {
    pub(super) item: Value,
    /// The item's own times, where Codex keeps them beside it.
    times: Option<Value>,
    /// The turn of the item, without its items.
    pub(super) turn: Value,
}

/// How the last turn of a thread ended (upstream `readLatestTurnStatus`).
pub(super) async fn last_status(rpc: &JsonRpcProcess, thread: &Value, id: &str) -> Option<String> {
    let status = |turn: Option<&Value>| turn.and_then(|turn| text(&turn["status"]));
    if thread["historyMode"] != "paginated" {
        let thread = read_thread(rpc, id, true).await.ok()?;
        return status(thread["turns"].as_array()?.last());
    }
    let params = json!({
        "threadId": id, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded",
    });
    // Older versions of Codex do not have it.
    let page = rpc.request("thread/turns/list", params, HISTORY_TIMEOUT);
    status(page.await.ok()?["data"].as_array()?.first())
}

/// The thread's items in order. Codex pages them only for a paginated thread.
pub(super) async fn read_items(
    rpc: &JsonRpcProcess,
    thread: &Value,
    id: &str,
) -> Result<Vec<ThreadItem>, String> {
    let mut items = Vec::new();
    if thread["historyMode"] != "paginated" {
        let mut thread = read_thread(rpc, id, true).await?;
        for turn in thread["turns"].as_array_mut().into_iter().flatten() {
            let Value::Array(own) = turn["items"].take() else {
                continue;
            };
            items.extend(own.into_iter().map(|item| ThreadItem {
                item,
                times: None,
                turn: turn.clone(),
            }));
        }
        return Ok(items);
    }
    let (mut cursor, mut seen) = (Value::Null, HashSet::new());
    loop {
        let mut params = json!({
            "threadId": id, "limit": PAGE_SIZE, "sortDirection": "asc",
        });
        if !cursor.is_null() {
            params["cursor"] = cursor;
        }
        let mut page = rpc
            .request("thread/items/list", params, HISTORY_TIMEOUT)
            .await
            .map_err(|error| format!("Codex thread/items/list failed: {error}"))?;
        cursor = page["nextCursor"].take();
        for entry in page["data"].as_array_mut().into_iter().flatten() {
            items.push(ThreadItem {
                item: entry["item"].take(),
                turn: json!({ "id": entry["turnId"] }),
                times: Some(entry.take()),
            });
        }
        match cursor.as_str().filter(|cursor| !cursor.is_empty()) {
            Some(next) if seen.insert(next.to_owned()) => {}
            _ => return Ok(items),
        }
    }
}

/// Moves the thread in or out of Codex's own archive (upstream `updateNativeThreadArchiveState`).
pub(crate) async fn archive(
    provider: &ResolvedProviderConfig,
    handle: &str,
    archived: bool,
) -> Result<(), String> {
    let client = Client::open(provider, &std::env::temp_dir()).await?;
    let result = if archived {
        let params = json!({ "threadId": handle });
        let request = client
            .rpc
            .request("thread/archive", params, CONTROL_TIMEOUT);
        let result = request.await.map(|_| ());
        result.map_err(|error| format!("Codex thread/archive failed: {error}"))
    } else {
        unarchive(&client.rpc, handle).await
    };
    client.close().await;
    result
}

/// Also succeeds for a thread that is there without being archived.
pub(super) async fn unarchive(rpc: &JsonRpcProcess, id: &str) -> Result<(), String> {
    let params = json!({ "threadId": id });
    let result = rpc
        .request("thread/unarchive", params, CONTROL_TIMEOUT)
        .await;
    let Err(error) = result else {
        return Ok(());
    };
    if error.message.contains("no archived rollout found")
        && read_thread(rpc, id, false).await.is_ok()
    {
        return Ok(());
    }
    Err(format!("Codex thread/unarchive failed: {error}"))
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
    images: Option<&ProviderImageStore>,
) -> Result<ImportedSession, String> {
    let mut client = Client::open(provider, cwd).await?;
    let custom = client.custom.take();
    let result = async {
        let thread = client.thread(handle).await?;
        let history = client
            .history(&thread, handle, &provider.id, images)
            .await?;
        // Only a resumed thread reports the settings it last ran with.
        let mut params = json!({ "threadId": handle, "excludeTurns": true });
        if let Some(mut custom) = custom {
            custom.select(text(&thread["modelProvider"]));
            params["modelProvider"] = json!(custom.selected);
            custom.apply(&mut params);
        }
        let settings = client
            .rpc
            .request("thread/resume", params, HISTORY_TIMEOUT)
            .await
            .map_err(|error| format!("Codex thread/resume failed: {error}"))?;
        Ok::<_, String>((thread, settings, history))
    }
    .await;
    client.close().await;
    let (thread, settings, (history, children)) = result?;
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
        children,
    })
}

pub(super) fn row_time(row: &ThreadItem) -> Option<String> {
    let (item, turn) = (&row.item, &row.turn);
    let times = row.times.as_ref().unwrap_or(item);
    let turn_time = if item["type"] == "userMessage" {
        "startedAt"
    } else {
        "completedAt"
    };
    ["startedAtMs", "completedAtMs"]
        .into_iter()
        .find_map(|key| timestamp(&times[key]))
        .or_else(|| timestamp(&turn[turn_time]))
        .or_else(|| timestamp(&turn["startedAt"]))
}

pub(super) fn rows(
    row: &ThreadItem,
    images: Option<&ProviderImageStore>,
) -> Vec<SessionHistoryEntry> {
    let time = row_time(row);
    timeline_items(&row.item, images)
        .into_iter()
        .map(|item| SessionHistoryEntry::new(time.clone(), item))
        .collect()
}

pub(super) fn timeline_items(
    item: &Value,
    images: Option<&ProviderImageStore>,
) -> Vec<AgentTimelineItem> {
    let id = || text(&item["id"]).unwrap_or_else(new_id);
    let mapped = match item["type"].as_str() {
        Some("userMessage") => {
            let parts: Vec<&str> = item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect();
            Some(user_message(parts.join("\n"), text(&item["id"])))
        }
        Some("plan") => text(&item["text"]).map(|text| {
            let detail = ToolCallDetail::Plan { text };
            tool_call_item(id(), "plan".into(), ToolCallStatus::Completed, detail, None)
        }),
        Some("imageView") => text(&item["path"])
            .and_then(|path| file_image(&path))
            .map(assistant_message),
        Some("imageGeneration") if item["status"] == "failed" => {
            let detail = ToolCallDetail::Unknown {
                input: json!({ "prompt": item["revisedPrompt"] }),
                output: Value::Null,
            };
            let error = text(&item["failure"]["message"])
                .unwrap_or_else(|| "Image generation failed".to_owned());
            let status = ToolCallStatus::Failed;
            let name = "image_generation".to_owned();
            Some(tool_call_item(id(), name, status, detail, Some(error)))
        }
        Some("imageGeneration") => generated_image(item, images).map(assistant_message),
        Some("mcpToolCall") => return mcp_call(item, images),
        _ => map_codex_item(item, true),
    };
    mapped.into_iter().collect()
}

fn file_image(path: &str) -> Option<String> {
    let path = Path::new(path);
    path.is_absolute().then(|| file_markdown(path)).flatten()
}

/// The saved file, or the result: image data, a URL or a record of either.
fn generated_image(item: &Value, images: Option<&ProviderImageStore>) -> Option<String> {
    let result = &item["result"];
    let path = [&item["savedPath"], &result["path"], &result["savedPath"]];
    if let Some(markdown) = path.into_iter().find_map(text).and_then(|p| file_image(&p)) {
        return Some(markdown);
    }
    let from_data = |data: &str| Image::new(data, result["mimeType"].as_str()).markdown(images);
    if let Some(data) = text(&result["data"]) {
        return from_data(&data);
    }
    let result = text(result).or_else(|| text(&result["url"]))?;
    if result.starts_with("https://") || result.starts_with("http://") {
        return Some(format!("\n\n![Image]({result})\n\n"));
    }
    from_data(&result)
}

/// The images of a result follow its call, which only names where they were.
fn mcp_call(item: &Value, images: Option<&ProviderImageStore>) -> Vec<AgentTimelineItem> {
    let blocks = item["result"]["content"].as_array();
    let shown = blocks
        .into_iter()
        .flatten()
        .filter_map(|block| Image::from_block(block)?.markdown(images))
        .map(assistant_message);
    let mut call = item.clone();
    let blocks = call.pointer_mut("/result/content");
    for block in blocks.and_then(Value::as_array_mut).into_iter().flatten() {
        if block["type"] == "image" {
            *block = json!({ "type": "text", "text": "[image]" });
        }
    }
    map_codex_item(&call, true)
        .into_iter()
        .chain(shown)
        .collect()
}
