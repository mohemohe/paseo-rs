//! The sessions OpenCode 2 stored (upstream `opencode/v2/history.ts`).

use std::path::Path;

use serde_json::Value;

use super::super::super::import::{ImportedSession, text, timestamp, user_message};
use super::super::super::turn_metrics::opencode_turns;
use super::super::{Server, url_encode};
use super::Api;
use super::timeline::Timeline;
use crate::{ProviderImageStore, SessionHistoryEntry};

const PAGE: usize = 100;

/// The newest sessions, without subagents and archived ones.
pub(in super::super) async fn sessions(
    server: &Server,
    directory: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let api = Api::new(server.target.clone(), Path::new(""));
    let mut first = format!("/session?limit={PAGE}&order=desc");
    if let Some(directory) = directory {
        first.push_str(&format!("&directory={}", url_encode(directory)));
    }
    let mut sessions = Vec::new();
    let mut page = api.get(&first).await?;
    loop {
        if let Value::Array(rows) = page["data"].take() {
            sessions.extend(rows.into_iter().filter(|session| {
                session["parentID"].is_null() && session["time"]["archived"].is_null()
            }));
        }
        let next = page["cursor"]["next"].as_str();
        let Some(next) = next.filter(|_| sessions.len() < limit) else {
            return Ok(sessions);
        };
        let path = format!("/session?limit={PAGE}&cursor={}", url_encode(next));
        page = api.get(&path).await?;
    }
}

/// All messages of a session in order.
pub(super) async fn messages(api: &Api, session: &str) -> Result<Vec<Value>, String> {
    let path = format!("/session/{}/message", url_encode(session));
    let mut messages = Vec::new();
    let mut query = "order=asc".to_owned();
    loop {
        let mut page = api.get(&format!("{path}?limit={PAGE}&{query}")).await?;
        if let Value::Array(rows) = page["data"].take() {
            messages.extend(rows);
        }
        match page["cursor"]["next"].as_str() {
            Some(next) => query = format!("cursor={}", url_encode(next)),
            None => return Ok(messages),
        }
    }
}

pub(in super::super) async fn read(
    server: &Server,
    session: &str,
    cwd: &Path,
    images: Option<&ProviderImageStore>,
) -> Result<ImportedSession, String> {
    let api = Api::new(server.target.clone(), cwd);
    let info = api
        .data(&format!("/session/{}", url_encode(session)))
        .await?;
    let messages = messages(&api, session).await?;
    let model = &info["model"];
    Ok(ImportedSession {
        session_id: session.to_owned(),
        native_handle: session.to_owned(),
        title: text(&info["title"]),
        model: text(&model["providerID"])
            .zip(text(&model["id"]))
            .map(|(provider, model)| format!("{provider}/{model}")),
        mode_id: text(&info["agent"]),
        thinking_option_id: text(&model["variant"]),
        provider_options: serde_json::Map::new(),
        history: rows(&messages, images),
    })
}

fn rows(messages: &[Value], images: Option<&ProviderImageStore>) -> Vec<SessionHistoryEntry> {
    let mut metrics = opencode_turns(messages, true);
    let mut timeline = Timeline::default();
    let mut rows: Vec<SessionHistoryEntry> = Vec::new();
    for message in messages {
        let sent = timestamp(&message["time"]["created"]);
        if message["type"] == "user" {
            // A prompt of images alone has no text, but still starts a turn.
            let prompt = message["text"].as_str().unwrap_or_default();
            let item = user_message(prompt.to_owned(), text(&message["id"]));
            rows.push(SessionHistoryEntry::new(sent, item));
            continue;
        }
        let items = timeline.message(message, images);
        rows.extend(
            items
                .into_iter()
                .map(|item| SessionHistoryEntry::new(sent.clone(), item)),
        );
        let ended = message["id"].as_str().and_then(|id| metrics.remove(id));
        if let Some((metrics, row)) = ended.zip(rows.last_mut()) {
            row.turn_metrics = metrics;
        }
    }
    rows
}
