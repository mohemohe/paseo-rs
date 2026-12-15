//! Prompt content of agent messages: text, inline images and attachments.
//!
//! Upstream: `agent/prompt-attachments.ts` `buildAgentPrompt` / `resolveAgentPrompt` (uploaded
//! images are read back from `PASEO_HOME/uploads`, and
//! listed on the prompt's `user_message` row as upstream's `uploadedImages`) and
//! `session.ts` `queuedAttachments` (a queued message stores its inline images as uploaded
//! files and keeps every attachment with the row).

use super::*;
use paseo_agent::{ClaudePromptBlock, ClaudePromptInput, build_claude_prompt};
use paseo_core::agent_message_queue::PersistedQueuedMessage;
use paseo_protocol::{
    AgentAttachment, AgentMessage, AgentMessageEvent, AgentMessageSender, ImageAttachment,
    ToolCallDetail, ToolCallStatus, UploadedImage,
};

use crate::services::upload::{resolve_uploaded_images, write_uploaded_image};

/// One prompt: its text, the images to send (inline ones and uploaded ones read back) and the
/// attachments rendered as text.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AgentPrompt {
    pub(super) text: String,
    queue_id: Option<String>,
    sender: Option<AgentMessageSender>,
    pub(super) images: Vec<ImageAttachment>,
    pub(super) attachments: Vec<AgentAttachment>,
    /// The client's optional id (`messageId` of a send, `clientMessageId` of a create).
    pub(super) client_message_id: Option<String>,
    /// The uploaded images (`uploaded_file` with `role: "image"`) the prompt was sent with, as
    /// its `user_message` row lists them (upstream `uploadedImages`).
    pub(super) uploaded_images: Vec<UploadedImage>,
}

impl AgentPrompt {
    pub(super) fn is_from_user(&self) -> bool {
        self.sender.is_none()
    }

    pub(super) fn set_caller(&mut self, id: NonEmptyString) {
        self.queue_id = Some(uuid::Uuid::new_v4().to_string());
        self.sender = Some(AgentMessageSender {
            id,
            server_id: None,
            title: None,
        });
    }

    /// The Claude user-message content (upstream `buildAgentPrompt` + `toSdkUserMessage`).
    pub(super) fn to_claude(&self) -> ClaudePromptInput {
        let input = build_claude_prompt(&self.text, &self.images, &self.attachments);
        if self.sender.is_none() && !reserved(&self.text) {
            return input;
        }
        let id = self
            .queue_id
            .clone()
            .or_else(|| self.client_message_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let marked = envelope(&Self::body(&input), &id, self.sender.as_ref());
        match input {
            ClaudePromptInput::Text(_) => ClaudePromptInput::Text(marked),
            ClaudePromptInput::Blocks(mut blocks) => {
                blocks.retain(|block| matches!(block, ClaudePromptBlock::Image { .. }));
                blocks.insert(0, ClaudePromptBlock::Text(marked));
                ClaudePromptInput::Blocks(blocks)
            }
        }
    }

    fn body(input: &ClaudePromptInput) -> String {
        let text = match input {
            ClaudePromptInput::Text(text) => text.clone(),
            ClaudePromptInput::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    ClaudePromptBlock::Text(text) | ClaudePromptBlock::Attachment(text) => {
                        Some(text.as_str())
                    }
                    ClaudePromptBlock::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        text.trim_start_matches(is_javascript_whitespace).to_owned()
    }

    fn timeline_text(&self) -> String {
        let text = trim_javascript_whitespace(&self.text);
        if !text.is_empty() || !self.images.is_empty() {
            return text.to_owned();
        }
        self.attachments
            .iter()
            .filter_map(|a| match a {
                AgentAttachment::UploadedFile { file_name, .. } => Some(file_name.as_str()),
                AgentAttachment::Text { title, .. } => Some(
                    title
                        .as_value()
                        .map(String::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("Text"),
                ),
                AgentAttachment::ForgeIssue { title, .. }
                | AgentAttachment::ForgeChangeRequest { title, .. }
                | AgentAttachment::GitHubIssue { title, .. }
                | AgentAttachment::GitHubPr { title, .. } => Some(title.as_str()),
                AgentAttachment::Review { .. } => None,
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether there is nothing to send: blank text and no images or attachments.
    pub(super) fn is_empty(&self) -> bool {
        trim_javascript_whitespace(&self.text).is_empty()
            && self.images.is_empty()
            && self.attachments.is_empty()
    }
}

/// Upstream delivery.ts combine: join strings, otherwise preserve block order.
pub(super) fn combine(prompts: &[AgentPrompt]) -> ClaudePromptInput {
    let mut inputs = prompts
        .iter()
        .map(AgentPrompt::to_claude)
        .collect::<Vec<_>>();
    if inputs.len() == 1 {
        return inputs.pop().unwrap();
    }
    if inputs
        .iter()
        .all(|input| matches!(input, ClaudePromptInput::Text(_)))
    {
        return ClaudePromptInput::Text(
            inputs
                .into_iter()
                .map(|input| match input {
                    ClaudePromptInput::Text(text) => text,
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
    }
    ClaudePromptInput::Blocks(
        inputs
            .into_iter()
            .flat_map(|input| match input {
                ClaudePromptInput::Text(text) => vec![ClaudePromptBlock::Text(text)],
                ClaudePromptInput::Blocks(blocks) => blocks,
            })
            .collect(),
    )
}

/// Upstream `resolveAgentPrompt`: reads uploaded images (`uploaded_file` with `role: "image"`)
/// back from the uploads directory.
pub(super) async fn resolve_prompt(
    paseo_home: PathBuf,
    text: String,
    images: Vec<ImageAttachment>,
    attachments: Vec<AgentAttachment>,
    store_inline: bool,
) -> Result<AgentPrompt, String> {
    tokio::task::spawn_blocking(move || {
        let mut resolved = resolve_uploaded_images(&paseo_home, &images, &attachments)?;
        // Validate all attachments first. Queue admission stores originals in queued_attachments.
        if store_inline && !images.is_empty() {
            let mut originals = images
                .iter()
                .map(|image| crate::services::upload::store_inline_image(&paseo_home, image))
                .collect::<Result<Vec<_>, _>>()?;
            originals.append(&mut resolved.uploaded);
            resolved.uploaded = originals;
        }
        Ok(AgentPrompt {
            text,
            images: resolved.images,
            attachments: resolved.attachments,
            uploaded_images: resolved.uploaded,
            ..Default::default()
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
        false,
    )
    .await?;
    // A row admitted with a client message id carries its fingerprint, and its id is that id.
    prompt.client_message_id = item
        .fingerprint
        .is_some()
        .then(|| item.id.lossy().to_owned());
    prompt.queue_id = Some(item.id.lossy().to_owned());
    if let Some(source) = item.source.as_ref().map(LosslessJson::lossy_value)
        && source["kind"] == "agent-message"
    {
        prompt.sender = Some(AgentMessageSender {
            id: serde_json::from_value(source["agentId"].clone()).map_err(|e| e.to_string())?,
            server_id: source["serverId"].as_str().map(str::to_owned),
            title: source["title"].as_str().map(str::to_owned),
        });
    }
    Ok(prompt)
}

/// Upstream reconciles Claude's `emitSubmittedUserMessage` with `recordSubmittedPrompt`.
/// Without a client id the provider echo still contributes a user row to history and forks.
pub(super) async fn record_submitted_prompt(
    inner: Arc<AgentServiceInner>,
    agent_id: &str,
    prompt: &AgentPrompt,
    provider_message_id: &str,
    steered_turn: Option<&str>,
) {
    let message_id = prompt
        .client_message_id
        .as_deref()
        .unwrap_or(provider_message_id);
    let turn_id = steered_turn.or_else(|| {
        prompt
            .client_message_id
            .is_none()
            .then_some(provider_message_id)
    });
    let event = AgentStreamEvent::Timeline {
        provider: "claude".to_owned(),
        item: Box::new(
            if let (Some(sender), Some(id)) = (&prompt.sender, &prompt.queue_id) {
                let text =
                    AgentPrompt::body(&build_claude_prompt(&prompt.text, &[], &prompt.attachments));
                AgentTimelineItem::ToolCall {
                    call_id: format!("paseo-agent-message:{id}"),
                    name: "agent_message".into(),
                    status: ToolCallStatus::Completed,
                    error: Value::Null,
                    metadata: None,
                    detail: ToolCallDetail::PlainText {
                        label: None,
                        text: Some(text.clone()),
                        icon: Some("bot".into()),
                    },
                    agent_message: Some(Box::new(AgentMessage {
                        event: AgentMessageEvent::Message,
                        sender: sender.clone(),
                        text,
                    })),
                }
            } else {
                AgentTimelineItem::UserMessage {
                    text: prompt.timeline_text(),
                    message_id: Some(message_id.to_owned()),
                    client_message_id: prompt.client_message_id.clone(),
                    images: (!prompt.uploaded_images.is_empty())
                        .then(|| prompt.uploaded_images.clone()),
                }
            },
        ),
        turn_id: turn_id.map(str::to_owned),
        turn_metrics: None,
    };
    let AgentStreamEvent::Timeline { provider, item, .. } = &event else {
        unreachable!("built as a timeline event");
    };
    let timestamp = iso8601_utc_now();
    let (seq, epoch, retirement_count) = persist_timeline_event(
        inner.clone(),
        agent_id,
        provider,
        item,
        turn_id,
        None,
        Some(provider_message_id),
    )
    .await
    .map_or((None, None, 0), |(seq, epoch, count)| {
        (Some(seq), Some(epoch), count)
    });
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
        retirement_count,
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

fn reserved(text: &str) -> bool {
    ["<paseo-message", "<paseo-system"].iter().any(|prefix| {
        text.match_indices(prefix).any(|(i, _)| {
            !text[i + prefix.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

fn envelope(body: &str, id: &str, sender: Option<&AgentMessageSender>) -> String {
    let mut result = format!("{body}\n\n<paseo-message");
    let mut attr = |name: &str, value: &str| {
        let escaped = value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;");
        result.push_str(&format!(" {name}=\"{escaped}\""));
    };
    attr(
        "kind",
        if sender.is_some() {
            "agent-message"
        } else {
            "user-message"
        },
    );
    attr("message-id", id);
    if let Some(sender) = sender {
        attr("source-agent-id", sender.id.as_str());
        if let Some(server) = &sender.server_id {
            attr("source-server-id", server);
        }
        if let Some(title) = &sender.title {
            attr("source-agent-title", title);
        }
    }
    attr("length", &body.encode_utf16().count().to_string());
    result.push_str("/>");
    result
}

/// Recognize only the complete suffix produced by this daemon, including its
/// UTF-16 boundary. Literal marker examples inside a human prompt remain intact.
pub(super) fn is_marked_echo(mut text: &str) -> bool {
    loop {
        let Some((body, marker)) = text.rsplit_once("\n\n<paseo-message ") else {
            return false;
        };
        let mut rest = marker;
        fn take_attr<'a>(rest: &mut &'a str, prefix: &str) -> Option<&'a str> {
            let (value, tail) = rest.strip_prefix(prefix)?.split_once('"')?;
            if value.is_empty() || value.contains(['<', '>']) {
                return None;
            }
            *rest = tail;
            Some(value)
        }
        let kind = take_attr(&mut rest, "kind=\"");
        if take_attr(&mut rest, " message-id=\"").is_none() {
            return false;
        }
        match kind {
            Some("agent-message") => {
                if take_attr(&mut rest, " source-agent-id=\"").is_none() {
                    return false;
                }
                take_attr(&mut rest, " source-server-id=\"");
                take_attr(&mut rest, " source-agent-title=\"");
            }
            Some("user-message") => {}
            _ => return false,
        }
        let Some(mut remaining) =
            take_attr(&mut rest, " length=\"").and_then(|n| n.parse::<usize>().ok())
        else {
            return false;
        };
        if rest != "/>" {
            return false;
        }
        // A combined prompt has one length per envelope. Walk back over each body.
        let mut chars = body.chars();
        while remaining > 0 {
            let Some(next) = chars
                .next_back()
                .and_then(|c| remaining.checked_sub(c.len_utf16()))
            else {
                return false;
            };
            remaining = next;
        }
        if chars.as_str().is_empty() {
            return true;
        }
        let Some(previous) = chars.as_str().strip_suffix("\n\n") else {
            return false;
        };
        text = previous;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_names_only_affect_empty_timeline_text() {
        let mut prompt=AgentPrompt {
            attachments:serde_json::from_value(json!([
                {"type":"uploaded_file","id":"upload_a","fileName":"a.pdf","path":"/tmp/a.pdf","mimeType":"application/pdf","size":2},
                {"type":"text","mimeType":"text/plain","title":"b.txt","text":"contents"}
            ])).unwrap(),
            ..Default::default()
        };
        assert_eq!(prompt.timeline_text(), "a.pdf, b.txt");
        assert!(
            !prompt
                .to_claude()
                .to_content()
                .to_string()
                .contains("a.pdf, b.txt")
        );
        prompt.text = "  hello ".into();
        assert_eq!(prompt.timeline_text(), "hello");
    }

    #[test]
    fn marked_history_uses_normalized_typed_text() {
        let prompt = AgentPrompt {
            text: "  ask  ".into(),
            queue_id: Some("q".into()),
            sender: Some(serde_json::from_value(json!({"id":"bot"})).unwrap()),
            attachments: serde_json::from_value(json!([
                {"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"old"}
            ]))
            .unwrap(),
            ..Default::default()
        };
        assert_eq!(
            prompt.to_claude().to_content()[0]["text"],
            r#"old

ask

<paseo-message kind="agent-message" message-id="q" source-agent-id="bot" length="8"/>"#
        );
    }

    #[test]
    fn marked_attachments_are_inside_body_and_images_stay_separate() {
        let prompt = AgentPrompt {
            text: "ask".into(),
            queue_id: Some("q".into()),
            sender: Some(serde_json::from_value(json!({"id":"bot"})).unwrap()),
            images: vec![ImageAttachment {
                data: "R0lG".into(),
                mime_type: "image/gif".into(),
            }],
            attachments: serde_json::from_value(json!([
                {"type":"text","mimeType":"text/plain","text":"end"},
                {"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"  old"}
            ]))
            .unwrap(),
            ..Default::default()
        };
        assert_eq!(
            prompt.to_claude().to_content(),
            json!([
                {"type":"text", "text":"old\n\nask\n\nend\n\n<paseo-message kind=\"agent-message\" message-id=\"q\" source-agent-id=\"bot\" length=\"13\"/>"},
                {"type":"image","source":{"type":"base64","media_type":"image/gif","data":"R0lG"}}
            ])
        );
    }

    #[test]
    fn marked_peer_trims_trailing_space_and_escapes_attributes() {
        let prompt = AgentPrompt {
            text: "\u{feff} \t🌏& ".into(),
            queue_id: Some("a&b".into()),
            sender: Some(serde_json::from_value(json!({"id":"<bot>", "title":"\"'&"})).unwrap()),
            ..Default::default()
        };
        let ClaudePromptInput::Text(text) = prompt.to_claude() else {
            panic!()
        };
        assert_eq!(
            text,
            "🌏&\n\n<paseo-message kind=\"agent-message\" message-id=\"a&amp;b\" source-agent-id=\"&lt;bot&gt;\" source-agent-title=\"&quot;&apos;&amp;\" length=\"3\"/>"
        );
        assert!(is_marked_echo(&text));
        assert!(is_marked_echo(&format!("{text}\n\n{text}")));
        assert!(!is_marked_echo(&format!("extra{text}")));
        let sender = serde_json::from_value(json!({"id":"bot"})).unwrap();
        assert_eq!(
            envelope("x", "id", Some(&sender)),
            "x\n\n<paseo-message kind=\"agent-message\" message-id=\"id\" source-agent-id=\"bot\" length=\"1\"/>"
        );
    }

    #[test]
    fn human_marker_requires_reserved_word_boundary() {
        assert!(!reserved("<paseo-messages> <paseo-system_>"));
        assert!(reserved("example <paseo-message/>"));
        let prompt = AgentPrompt {
            text: " <paseo-system>".into(),
            client_message_id: Some("id".into()),
            ..Default::default()
        };
        let ClaudePromptInput::Text(text) = prompt.to_claude() else {
            panic!()
        };
        assert_eq!(
            text,
            "<paseo-system>\n\n<paseo-message kind=\"user-message\" message-id=\"id\" length=\"14\"/>"
        );
        assert!(is_marked_echo(&text));
        assert!(is_marked_echo(&format!("{text}\n\n{text}")));
    }
}
