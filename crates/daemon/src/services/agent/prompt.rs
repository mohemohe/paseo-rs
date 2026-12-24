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
    AgentAttachment, AgentMessageEvent, AgentMessageSender, ImageAttachment, UploadedImage,
    UserMessageAuthor,
};

use crate::services::upload::{resolve_uploaded_images, write_uploaded_image};

/// One prompt: its text, the images to send (inline ones and uploaded ones read back) and the
/// attachments rendered as text.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct AgentPrompt {
    pub(super) text: String,
    queue_id: Option<String>,
    notification: Option<AgentMessageEvent>,
    change_request_url: Option<String>,
    bundled: bool,
    sender: Option<AgentMessageSender>,
    /// The person who wrote it.
    author: Option<UserMessageAuthor>,
    pub(super) images: Vec<ImageAttachment>,
    pub(super) attachments: Vec<AgentAttachment>,
    /// The client's optional id (`messageId` of a send, `clientMessageId` of a create).
    pub(super) client_message_id: Option<String>,
    /// The uploaded images (`uploaded_file` with `role: "image"`) the prompt was sent with, as
    /// its `user_message` row lists them (upstream `uploadedImages`).
    pub(super) uploaded_images: Vec<UploadedImage>,
    /// Moves the agent to another provider before the prompt goes out.
    pub(super) provider_switch: Option<Box<paseo_protocol::QueuedProviderSwitch>>,
    /// The conversation before a provider switch, which goes to the provider ahead of the
    /// prompt and is not part of what the user wrote.
    pub(super) handoff: Option<String>,
}

impl AgentPrompt {
    pub(super) fn is_from_user(&self) -> bool {
        self.sender.is_none() && self.change_request_url.is_none()
    }

    pub(super) fn set_caller(&mut self, id: NonEmptyString) {
        self.queue_id = Some(uuid::Uuid::new_v4().to_string());
        self.author = None;
        self.sender = Some(AgentMessageSender {
            id,
            server_id: None,
            title: None,
        });
    }

    /// The Claude user-message content (upstream `buildAgentPrompt` + `toSdkUserMessage`).
    pub(super) fn to_claude(&self) -> ClaudePromptInput {
        let input = self.content();
        let Some(handoff) = &self.handoff else {
            return input;
        };
        let mut blocks = vec![ClaudePromptBlock::Attachment(handoff.clone())];
        match input {
            ClaudePromptInput::Text(text) => blocks.push(ClaudePromptBlock::Text(text)),
            ClaudePromptInput::Blocks(rest) => blocks.extend(rest),
        }
        ClaudePromptInput::Blocks(blocks)
    }

    fn content(&self) -> ClaudePromptInput {
        let input = build_claude_prompt(&self.text, &self.images, &self.attachments);
        if !self.marked() {
            return input;
        }
        let id = self
            .queue_id
            .clone()
            .or_else(|| self.client_message_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let marked = envelope(
            &self.body(&input),
            &id,
            self.sender.as_ref(),
            self.notification,
            self.change_request_url.as_deref(),
        );
        match input {
            ClaudePromptInput::Text(_) => ClaudePromptInput::Text(marked),
            ClaudePromptInput::Blocks(mut blocks) => {
                blocks.retain(|block| matches!(block, ClaudePromptBlock::Image { .. }));
                blocks.insert(0, ClaudePromptBlock::Text(marked));
                ClaudePromptInput::Blocks(blocks)
            }
        }
    }

    fn marked(&self) -> bool {
        self.bundled || !self.is_from_user() || reserved(&self.text)
    }

    pub(super) fn has_chat_history(&self) -> bool {
        self.attachments.iter().any(|attachment| {
            matches!(
                attachment,
                AgentAttachment::Text {
                    context_kind: Some(_),
                    ..
                }
            )
        })
    }

    /// The text the provider stores for the prompt, when it is not just the user's.
    pub(super) fn provider_text(&self) -> Option<String> {
        if self.attachments.is_empty() && self.handoff.is_none() {
            return None;
        }
        let text = self.comparison_text();
        Some(match self.handoff.as_deref().map(str::trim) {
            Some(handoff) => format!("{handoff}\n\n{text}").trim_end().to_owned(),
            None => text,
        })
    }

    pub(super) fn comparison_text(&self) -> String {
        let input = build_claude_prompt(&self.text, &[], &self.attachments);
        if self.marked() {
            return self.body(&input);
        }
        // Unmarked blocks follow wire order (slash commands last) and replay trimming.
        input
            .to_content()
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| block["text"].as_str().map(str::trim))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn body(&self, input: &ClaudePromptInput) -> String {
        // Digests are already rendered, and trimStart preserves trailing whitespace.
        if self.change_request_url.is_some() {
            return self
                .text
                .trim_start_matches(is_javascript_whitespace)
                .to_owned();
        }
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
pub(super) fn combine(prompts: &mut [AgentPrompt]) -> ClaudePromptInput {
    let bundled = prompts.len() > 1;
    for prompt in &mut *prompts {
        prompt.bundled = bundled;
    }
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
    let author = caller::current_author();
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
            author,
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
    prompt.author = match (&item.source, &item.author) {
        (None, Some(sender)) => caller::author(sender.lossy_value()),
        _ => None,
    };
    prompt.provider_switch = provider_switch::of_row(item)?.map(Box::new);
    let source = item.source.as_ref().map(LosslessJson::lossy_value);
    if let Some(source) = source
        && source["kind"] == "change-request-update"
    {
        let url = source["url"]
            .as_str()
            .filter(|url| paseo_core::http_url::parse_http_url(url).is_ok())
            .ok_or("Invalid change request URL")?;
        prompt.change_request_url = Some(url.to_owned());
    } else if let Some(source) = source
        && matches!(
            source["kind"].as_str(),
            Some("agent-message" | "agent-notification")
        )
    {
        if source["kind"] == "agent-notification" {
            let event =
                serde_json::from_value(source["event"].clone()).map_err(|e| e.to_string())?;
            if event == AgentMessageEvent::Message {
                return Err("invalid notification event".into());
            }
            prompt.notification = Some(event);
        }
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
            if let (Some(url), Some(id)) = (&prompt.change_request_url, &prompt.queue_id) {
                paseo_agent::envelope::change_request_delivery(
                    id,
                    url.clone(),
                    prompt.comparison_text(),
                )
            } else if let (Some(sender), Some(id)) = (&prompt.sender, &prompt.queue_id) {
                paseo_agent::envelope::agent_delivery(
                    id,
                    sender.clone(),
                    prompt.notification.unwrap_or(AgentMessageEvent::Message),
                    prompt.comparison_text(),
                )
            } else {
                AgentTimelineItem::UserMessage {
                    text: prompt.timeline_text(),
                    message_id: Some(message_id.to_owned()),
                    client_message_id: prompt.client_message_id.clone(),
                    images: (!prompt.uploaded_images.is_empty())
                        .then(|| prompt.uploaded_images.clone()),
                    author: prompt.author.clone(),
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

fn envelope(
    body: &str,
    id: &str,
    sender: Option<&AgentMessageSender>,
    notification: Option<AgentMessageEvent>,
    change_request_url: Option<&str>,
) -> String {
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
        if change_request_url.is_some() {
            "change-request-update"
        } else if notification.is_some() {
            "agent-notification"
        } else if sender.is_some() {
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
    if let Some(event) = notification {
        attr(
            "event",
            serde_json::to_value(event).unwrap().as_str().unwrap(),
        );
    }
    if let Some(url) = change_request_url {
        attr("source-url", url);
    }
    attr("length", &body.encode_utf16().count().to_string());
    result.push_str("/>");
    result
}

pub(super) fn is_marked_echo(text: &str) -> bool {
    paseo_agent::envelope::decode(text, None).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_request_update_marks_body_and_suppresses_bundled_echo() {
        let prompt = AgentPrompt {
            text: "  🌏! ".into(),
            queue_id: Some("a&b".into()),
            change_request_url: Some("https://example.org/pull/1?a&b".into()),
            ..Default::default()
        };
        let ClaudePromptInput::Text(text) = prompt.to_claude() else {
            panic!()
        };
        assert_eq!(
            text,
            concat!(
                "🌏! \n\n",
                r#"<paseo-message kind="change-request-update" message-id="a&amp;b" source-url="https://example.org/pull/1?a&amp;b" length="4"/>"#
            )
        );
        assert!(is_marked_echo(&text));
        assert!(is_marked_echo(&format!("{text}\n\n{text}")));
        assert!(!is_marked_echo(&format!("extra{text}")));
    }

    #[test]
    fn bundled_notification_and_human_share_echo_decoder() {
        let mut prompts = [
            AgentPrompt {
                text: "done".into(),
                sender: Some(serde_json::from_value(json!({"id":"bot"})).unwrap()),
                notification: Some(AgentMessageEvent::Finished),
                queue_id: Some("n".into()),
                ..Default::default()
            },
            AgentPrompt {
                text: "ask".into(),
                queue_id: Some("q".into()),
                ..Default::default()
            },
        ];
        let ClaudePromptInput::Text(text) = combine(&mut prompts) else {
            panic!()
        };
        assert!(is_marked_echo(&text));
        assert!(
            matches!(&paseo_agent::envelope::decode(&text,None).unwrap()[..],[AgentTimelineItem::ToolCall{name,..},AgentTimelineItem::UserMessage{client_message_id:Some(id),..}] if name=="agent_finished" && id=="q")
        );
    }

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
    fn marked_comparison_uses_body_without_delivery_id() {
        let prompt = AgentPrompt {
            text: "quote <paseo-message".into(),
            attachments: serde_json::from_value(json!([
                {"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"  old"},
                {"type":"text","mimeType":"text/plain","text":"end "}
            ]))
            .unwrap(),
            ..Default::default()
        };
        let wire = prompt.to_claude().to_content();
        let items = paseo_agent::envelope::decode(wire[0]["text"].as_str().unwrap(), None).unwrap();
        assert_eq!(
            prompt.comparison_text(),
            "old\n\nquote <paseo-message\n\nend "
        );
        assert!(
            matches!(&items[..], [AgentTimelineItem::UserMessage{text,..}] if text == &prompt.comparison_text())
        );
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
            envelope("x", "id", Some(&sender), None, None),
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
