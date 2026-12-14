//! Prompt content of agent messages: text, inline images and attachments.
//!
//! Upstream: `agent/prompt-attachments.ts` `buildAgentPrompt` / `resolveAgentPrompt` (uploaded
//! images are read back from `PASEO_HOME/uploads`, without upstream's image resizing, and
//! listed on the prompt's `user_message` row as upstream's `uploadedImages`) and
//! `session.ts` `queuedAttachments` (a queued message stores its inline images as uploaded
//! files and keeps every attachment with the row).

use super::*;
use paseo_agent::{ClaudePromptInput, build_claude_prompt};
use paseo_core::agent_message_queue::PersistedQueuedMessage;
use paseo_protocol::{AgentAttachment, ImageAttachment, UploadedImage};

use crate::services::upload::{resolve_uploaded_images, write_uploaded_image};

/// One prompt: its text, the images to send (inline ones and uploaded ones read back) and the
/// attachments rendered as text.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AgentPrompt {
    pub(super) text: String,
    pub(super) images: Vec<ImageAttachment>,
    pub(super) attachments: Vec<AgentAttachment>,
    /// The client's id for the message (`messageId` of a send, `clientMessageId` of a
    /// create); only a prompt with one is recorded in the timeline as a `user_message`.
    pub(super) client_message_id: Option<String>,
    /// The uploaded images (`uploaded_file` with `role: "image"`) the prompt was sent with, as
    /// its `user_message` row lists them (upstream `uploadedImages`).
    pub(super) uploaded_images: Vec<UploadedImage>,
}

impl AgentPrompt {
    /// The Claude user-message content (upstream `buildAgentPrompt` + `toSdkUserMessage`).
    pub(super) fn to_claude(&self) -> ClaudePromptInput {
        build_claude_prompt(&self.text, &self.images, &self.attachments)
    }

    /// Whether there is nothing to send: blank text and no images or attachments.
    pub(super) fn is_empty(&self) -> bool {
        trim_javascript_whitespace(&self.text).is_empty()
            && self.images.is_empty()
            && self.attachments.is_empty()
    }
}

/// Upstream `resolveAgentPrompt`: reads uploaded images (`uploaded_file` with `role: "image"`)
/// back from the uploads directory.
pub(super) async fn resolve_prompt(
    paseo_home: PathBuf,
    text: String,
    images: Vec<ImageAttachment>,
    attachments: Vec<AgentAttachment>,
) -> Result<AgentPrompt, String> {
    tokio::task::spawn_blocking(move || {
        let resolved = resolve_uploaded_images(&paseo_home, &images, &attachments)?;
        Ok(AgentPrompt {
            text,
            images: resolved.images,
            attachments: resolved.attachments,
            client_message_id: None,
            uploaded_images: resolved.uploaded,
        })
    })
    .await
    .map_err(|error| format!("prompt attachment task failed: {error}"))?
}

/// Upstream `queuedAttachments`: inline images become uploaded image files, followed by the
/// message's attachments, as the queue row's attachments.
pub(super) async fn queued_attachments(
    paseo_home: PathBuf,
    images: Vec<ImageAttachment>,
    attachments: Vec<AgentAttachment>,
) -> Result<Vec<LosslessJson>, String> {
    tokio::task::spawn_blocking(move || {
        let mut stored = Vec::with_capacity(images.len() + attachments.len());
        for image in &images {
            stored.push(write_uploaded_image(&paseo_home, image)?);
        }
        stored.extend(attachments);
        stored
            .into_iter()
            .map(|attachment| {
                serde_json::to_value(attachment)
                    .map(LosslessJson::from_value)
                    .map_err(|error| error.to_string())
            })
            .collect()
    })
    .await
    .map_err(|error| format!("prompt attachment task failed: {error}"))?
}

/// The prompt of a queued message: its text and stored attachments, with uploaded images read
/// back. Attachments this version cannot read are skipped, as upstream's attachment schema
/// drops unknown ones.
pub(super) async fn queued_prompt(
    paseo_home: PathBuf,
    item: &PersistedQueuedMessage,
) -> Result<AgentPrompt, String> {
    let attachments = item
        .attachments
        .iter()
        .filter_map(|attachment| {
            serde_json::from_value::<AgentAttachment>(attachment.lossy_value().clone()).ok()
        })
        .collect::<Vec<_>>();
    let mut prompt = resolve_prompt(
        paseo_home,
        item.text.lossy().to_owned(),
        Vec::new(),
        attachments,
    )
    .await?;
    // A row admitted with a client message id carries its fingerprint, and its id is that id.
    prompt.client_message_id = item
        .fingerprint
        .is_some()
        .then(|| item.id.lossy().to_owned());
    Ok(prompt)
}

/// Upstream `recordSubmittedPrompt` (`agent-manager.ts`): a prompt sent with a client message
/// id becomes a `user_message` row of the agent's timeline, persisted and delivered like the
/// provider's rows, so every client shows what was sent. Upstream's `submittedPromptText`
/// keeps the text blocks only, trimmed; the row lists the prompt's uploaded images.
pub(super) async fn record_submitted_prompt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    prompt: &AgentPrompt,
) {
    let Some(client_message_id) = prompt.client_message_id.clone() else {
        return;
    };
    let event = AgentStreamEvent::Timeline {
        provider: "claude".to_owned(),
        item: Box::new(AgentTimelineItem::UserMessage {
            text: trim_javascript_whitespace(&prompt.text).to_owned(),
            message_id: Some(client_message_id.clone()),
            client_message_id: Some(client_message_id),
            images: (!prompt.uploaded_images.is_empty()).then(|| prompt.uploaded_images.clone()),
        }),
        turn_id: None,
        turn_metrics: None,
    };
    let AgentStreamEvent::Timeline { provider, item, .. } = &event else {
        unreachable!("built as a timeline event");
    };
    let timestamp = iso8601_utc_now();
    let (seq, epoch) = persist_timeline_event(inner.clone(), agent_id, provider, item, None, None)
        .await
        .map_or((None, None), |(seq, epoch)| (Some(seq), Some(epoch)));
    deliver_agent_stream(
        inner,
        agent_id,
        AgentStreamPayload {
            subscription_id: None,
            agent_id: agent_id.to_owned(),
            event,
            timestamp,
            seq,
            epoch,
        },
    )
    .await;
}

/// The `prompt` a send's receipt fingerprint covers (upstream fingerprints the resolved prompt:
/// the trimmed text, or the content blocks when there are images or attachments).
pub(super) fn fingerprint_prompt(request: &SendAgentMessageRequestPayload) -> Value {
    let text = trim_javascript_whitespace(&request.text);
    let images = request.images.as_deref().unwrap_or_default();
    let attachments = request
        .attachments
        .as_ref()
        .map(|attachments| attachments.0.as_slice())
        .unwrap_or_default();
    if images.is_empty() && attachments.is_empty() {
        return Value::String(text.to_owned());
    }
    let is_chat_history = |attachment: &AgentAttachment| {
        serde_json::to_value(attachment).is_ok_and(|value| {
            value.get("type").and_then(Value::as_str) == Some("text")
                && value.get("contextKind").and_then(Value::as_str) == Some("chat_history")
        })
    };
    let mut blocks: Vec<Value> = attachments
        .iter()
        .filter(|attachment| is_chat_history(attachment))
        .filter_map(|attachment| serde_json::to_value(attachment).ok())
        .collect();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for image in images {
        blocks.push(json!({"type": "image", "data": image.data, "mimeType": image.mime_type}));
    }
    blocks.extend(
        attachments
            .iter()
            .filter(|attachment| !is_chat_history(attachment))
            .filter_map(|attachment| serde_json::to_value(attachment).ok()),
    );
    Value::Array(blocks)
}
