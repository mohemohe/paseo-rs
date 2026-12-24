//! OpenCode sessions for import, read through its HTTP server.

use std::path::Path;

use super::super::common::{assistant_message, compaction_item};
use super::super::import::{
    ImportListOptions, ImportableSession, ImportedSession, in_directory, scan_window, text,
    timeline_item, timestamp, user_message,
};
use super::super::manifest::ResolvedProviderConfig;
use super::*;
use crate::SessionHistoryEntry;
use crate::provider_image::Image;

const MIN_DIRECTORY_WINDOW: usize = 50;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);

async fn open(provider: &ResolvedProviderConfig, cwd: &Path) -> Result<Server, String> {
    Server::open(&provider.id, &provider.command, &provider.env, cwd, &[]).await
}

async fn get(server: &Server, path: &str) -> Result<Value, String> {
    let target = &server.target;
    target
        .request_json("GET", path, None, HISTORY_TIMEOUT)
        .await
}

pub(crate) async fn list(
    provider: &ResolvedProviderConfig,
    options: &ImportListOptions,
) -> Result<Vec<ImportableSession>, String> {
    let cwd = options.cwd.as_deref().map(Path::new);
    let directory = cwd
        .filter(|path| path.is_dir())
        .map_or_else(std::env::temp_dir, Path::to_path_buf);
    let window = scan_window(options, MIN_DIRECTORY_WINDOW);
    let server = open(provider, &directory).await?;
    let sessions = if server.is_v2() {
        v2::history::sessions(&server, options.cwd.as_deref(), window).await
    } else {
        let mut path = format!("/experimental/session?archived=true&roots=true&limit={window}");
        if let Some(cwd) = &options.cwd {
            path.push_str(&format!("&directory={}", url_encode(cwd)));
        }
        get(&server, &path).await.map(|sessions| match sessions {
            Value::Array(sessions) => sessions,
            _ => Vec::new(),
        })
    };
    server.close().await;
    let mut sessions =
        sessions.map_err(|error| format!("Failed to list OpenCode sessions: {error}"))?;
    let time = |session: &Value| {
        session["time"]["updated"]
            .as_i64()
            .or_else(|| session["time"]["created"].as_i64())
            .unwrap_or(0)
    };
    sessions.sort_by_key(|session| std::cmp::Reverse(time(session)));
    Ok(sessions
        .iter()
        .filter_map(|session| {
            let directory = session["directory"]
                .as_str()
                .or_else(|| session["location"]["directory"].as_str())?;
            Some(ImportableSession {
                handle: session["id"].as_str()?.to_owned(),
                cwd: directory.to_owned(),
                title: text(&session["title"]),
                first_prompt_preview: None,
                last_prompt_preview: None,
                last_activity_at: timestamp(&json!(time(session))),
            })
        })
        .filter(|session| in_directory(options.cwd.as_deref(), &session.cwd))
        .take(options.limit)
        .collect())
}

pub(crate) async fn read(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
    images: Option<&ProviderImageStore>,
) -> Result<ImportedSession, String> {
    let server = open(provider, cwd).await?;
    if server.is_v2() {
        let imported = v2::history::read(&provider.id, &server, handle, cwd, images).await;
        server.close().await;
        return imported
            .map_err(|error| format!("Failed to load OpenCode session {handle}: {error}"));
    }
    let path = format!("/session/{}", url_encode(handle));
    let query = format!("?directory={}", url_encode(&cwd.to_string_lossy()));
    let result = async {
        let session = get(&server, &format!("{path}{query}")).await?;
        let messages = get(&server, &format!("{path}/message{query}")).await?;
        let shown = active_messages(&session, &messages);
        let cwd = cwd.to_string_lossy();
        let target = &server.target;
        let children = subagents::read(target, &provider.id, handle, &cwd, &shown, images).await;
        let children = children.unwrap_or_else(|error| {
            eprintln!("OpenCode did not list the subagents: {error}");
            Vec::new()
        });
        Ok::<_, String>((session, messages, children))
    }
    .await;
    server.close().await;
    let (session, messages, children) =
        result.map_err(|error| format!("Failed to load OpenCode session {handle}: {error}"))?;
    let messages = active_messages(&session, &messages);
    let join =
        |provider: &Value, model: &Value| Some(format!("{}/{}", text(provider)?, text(model)?));
    let model = join(&session["model"]["providerID"], &session["model"]["id"]).or_else(|| {
        messages.iter().find_map(|row| {
            let info = &row["info"];
            let model = if info["role"] == "user" {
                &info["model"]
            } else {
                info
            };
            join(&model["providerID"], &model["modelID"])
        })
    });
    let mode_id = text(&session["agent"])
        .or_else(|| messages.iter().find_map(|row| text(&row["info"]["agent"])))
        .filter(|mode| mode != "default");
    Ok(ImportedSession {
        session_id: handle.to_owned(),
        native_handle: handle.to_owned(),
        title: text(&session["title"]),
        model,
        mode_id,
        thinking_option_id: None,
        provider_options: serde_json::Map::new(),
        history: history(&provider.id, &messages, images),
        children: subagents::entries(&provider.id, children),
    })
}

pub(super) fn active_messages<'a>(session: &Value, messages: &'a Value) -> Vec<&'a Value> {
    let mut messages: Vec<&Value> = messages.as_array().into_iter().flatten().collect();
    // A reverted turn stays stored until the next prompt drops it.
    if session["revert"]["partID"].is_null()
        && let Some(id) = session["revert"]["messageID"].as_str()
        && let Some(index) = messages.iter().position(|row| row["info"]["id"] == id)
    {
        messages.truncate(index);
    }
    messages
}

/// What the user wrote in a message.
pub(super) fn prompt_text(message: &Value) -> String {
    let parts = message["parts"].as_array().into_iter().flatten();
    parts
        .filter(|part| part["type"] == "text" && part["synthetic"] != true)
        .filter_map(|part| part["text"].as_str())
        .collect()
}

/// Whether the user sent the message. A prompt can be an image alone, and OpenCode adds messages
/// of its own.
pub(super) fn is_prompt(message: &Value, text: &str) -> bool {
    let mut parts = message["parts"].as_array().into_iter().flatten();
    !text.is_empty() || parts.any(|part| part["type"] == "file")
}

/// Moves the session in or out of OpenCode's own archive (upstream `setNativeSessionArchived`).
pub(crate) async fn archive(
    provider: &ResolvedProviderConfig,
    handle: &str,
    cwd: &Path,
    archived: bool,
) -> Result<(), String> {
    let server = open(provider, cwd).await?;
    // OpenCode 2 has no archive of its own.
    if server.is_v2() {
        server.close().await;
        return Ok(());
    }
    // Zero marks a session that is not archived.
    let at = if archived {
        super::super::live_turn::now_ms() as u64
    } else {
        0
    };
    let directory = url_encode(&cwd.to_string_lossy());
    let path = format!("/session/{}?directory={directory}", url_encode(handle));
    let body = json!({ "time": { "archived": at } });
    let result = server
        .target
        .request_json("PATCH", &path, Some(&body), HTTP_TIMEOUT)
        .await;
    server.close().await;
    result.map(|_| ())
}

pub(super) fn history(
    provider: &str,
    messages: &[&Value],
    images: Option<&ProviderImageStore>,
) -> Vec<SessionHistoryEntry> {
    let mut rows = Vec::new();
    let mut hide_reply = false;
    for message in messages {
        let info = &message["info"];
        let parts = message["parts"].as_array().map_or(&[][..], Vec::as_slice);
        let sent = timestamp(&info["time"]["created"]);
        if info["role"] == "user" {
            let prompt = prompt_text(message);
            if is_prompt(message, &prompt) {
                let item = user_message(prompt, text(&info["id"]));
                rows.push(SessionHistoryEntry::new(sent.clone(), item));
            }
            // The reply to a compaction is its summary, not part of the conversation.
            hide_reply = parts.iter().any(|part| part["type"] == "compaction");
            if hide_reply {
                rows.push(SessionHistoryEntry::new(sent, compaction_item(false, None)));
            }
            continue;
        }
        if std::mem::take(&mut hide_reply) || is_summary(info) {
            continue;
        }
        let mut answered = false;
        for part in parts {
            let time = if part["time"].is_object() {
                &part["time"]
            } else {
                &part["state"]["time"]
            };
            let started = timestamp(&time["start"]).or_else(|| sent.clone());
            if let Some(item) = part_event(provider, part).and_then(timeline_item) {
                answered |= matches!(item, AgentTimelineItem::AssistantMessage { .. });
                rows.push(SessionHistoryEntry::new(started.clone(), item));
                rows.extend(
                    attached_images(part, images)
                        .map(|item| SessionHistoryEntry::new(started.clone(), item)),
                );
            }
        }
        if !answered && let Some(text) = structured_answer(info) {
            let item = assistant_chunk(text, self::text(&info["id"]));
            rows.push(SessionHistoryEntry::new(sent, item));
        }
    }
    rows
}

/// Whether an answer is the summary of a compaction.
pub(super) fn is_summary(info: &Value) -> bool {
    info["summary"] == true || info["agent"] == "compaction" || info["mode"] == "compaction"
}

pub(super) fn attached_images<'a>(
    part: &'a Value,
    images: Option<&'a ProviderImageStore>,
) -> impl Iterator<Item = AgentTimelineItem> + 'a {
    let state = &part["state"];
    let files = state["attachments"]
        .as_array()
        .filter(|_| state["status"] == "completed");
    files.into_iter().flatten().filter_map(move |file| {
        let url = file["url"]
            .as_str()
            .filter(|url| url.starts_with("data:image/"))?;
        Image::new(url, file["mime"].as_str())
            .markdown(images)
            .map(assistant_message)
    })
}
