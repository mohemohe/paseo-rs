//! Muse sessions for import (upstream `plugins/muse-provider/server/sessions.ts`).

use std::path::Path;

use super::super::import::{
    ImportListOptions, ImportableSession, ImportedSession, in_directory, text, timestamp,
    user_message,
};
use super::super::manifest::ResolvedProviderConfig;
use super::children::Children;
use super::*;
use crate::{ChildHistoryEntry, SessionHistoryEntry};

const PAGE_LIMIT: usize = 200;

pub(crate) async fn list(
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    let host = Host::open(
        &provider.id,
        &provider.command,
        &provider.env,
        &std::env::temp_dir(),
    )
    .await?;
    let sessions = list_pages(&host.rpc, options).await;
    host.close().await;
    sessions
}

async fn list_pages(
    rpc: &JsonRpcProcess,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    let mut sessions = Vec::new();
    let mut cursor = None;
    loop {
        let mut params = json!({ "limit": options.limit.clamp(1, PAGE_LIMIT), "cursor": cursor });
        if let Some(cwd) = &options.cwd {
            params["workspaceRoot"] = json!(cwd);
        }
        let page = rpc
            .request("session/list", params, CONTROL_TIMEOUT)
            .await
            .map_err(|error| format!("Muse session/list failed: {error}"))?;
        for session in page["sessions"].as_array().into_iter().flatten() {
            if sessions.len() >= options.limit {
                return Ok(sessions);
            }
            let (Some(id), Some(cwd)) = (
                session["sessionId"].as_str(),
                session["workspaceRoot"].as_str(),
            ) else {
                continue;
            };
            if !in_directory(options.cwd.as_deref(), cwd) {
                continue;
            }
            sessions.push(ImportableSession {
                handle: id.to_owned(),
                cwd: cwd.to_owned(),
                title: text(&session["title"]),
                last_activity_at: timestamp(&session["updatedAt"]),
                ..ImportableSession::default()
            });
        }
        let next = text(&page["nextCursor"]);
        if next.is_none() || next == cursor {
            return Ok(sessions);
        }
        cursor = next;
    }
}

pub(crate) async fn read(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
) -> Result<ImportedSession, String> {
    let host = Host::open(&provider.id, &provider.command, &provider.env, cwd).await?;
    let params = json!({
        "commandId": command_id(),
        "sessionId": handle,
        "config": { "mcpServers": {} },
    });
    let resumed = host
        .rpc
        .request("session/resume", params, INIT_TIMEOUT)
        .await;
    let mut children = Children::new(provider.id.clone());
    let history = match &resumed {
        Ok(response) => {
            let items = &response["history"]["items"];
            history(&host.rpc, handle, items, &mut children).await
        }
        Err(_) => Vec::new(),
    };
    host.close().await;
    let response = resumed.map_err(|error| format!("Muse session/resume failed: {error}"))?;
    let session = &response["session"];
    Ok(ImportedSession {
        session_id: handle.to_owned(),
        native_handle: handle.to_owned(),
        title: text(&session["title"]),
        model: text(&session["modelId"]),
        mode_id: text(&session["approvalMode"]["mode"]),
        history,
        children: children
            .take_events()
            .into_iter()
            .map(|(timestamp, event)| ChildHistoryEntry { timestamp, event })
            .collect(),
        ..ImportedSession::default()
    })
}

async fn history(
    rpc: &JsonRpcProcess,
    session_id: &str,
    items: &Value,
    children: &mut Children,
) -> Vec<SessionHistoryEntry> {
    let mut history = Vec::new();
    for item in items.as_array().into_iter().flatten() {
        let mut row = if item["kind"] == "userMessage" {
            let shown = item["displayText"].as_str().or(item["text"].as_str());
            user_message(shown.unwrap_or_default().to_owned(), text(&item["itemId"]))
        } else {
            let patch = timeline::read_patch(rpc, session_id, item).await;
            let Some(row) = timeline::map_item(item, patch) else {
                continue;
            };
            row
        };
        children.update(rpc, item).await;
        match &mut row {
            AgentTimelineItem::ToolCall { status, .. } if *status == ToolCallStatus::Running => {
                *status = ToolCallStatus::Canceled;
            }
            AgentTimelineItem::UserMessage { text, .. }
            | AgentTimelineItem::AssistantMessage { text, .. }
            | AgentTimelineItem::Reasoning { text }
                if text.trim().is_empty() =>
            {
                continue;
            }
            _ => {}
        }
        history.push(SessionHistoryEntry::new(
            timestamp(&item["recordedAt"]),
            row,
        ));
    }
    // Nothing runs in a session that was only read.
    children.cancel();
    history
}
