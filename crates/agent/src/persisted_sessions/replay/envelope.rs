//! Mirror daemon prompt::is_marked_echo and the live delivery projection.
use paseo_protocol::{
    AgentMessage, AgentMessageEvent, AgentMessageSender, AgentTimelineItem as Item, ToolCallDetail,
    ToolCallStatus, validated::NonEmptyString,
};

pub(super) fn project(item: Item) -> Vec<Item> {
    if let Item::UserMessage {
        text, message_id, ..
    } = &item
        && let Some(items) = decode(text, message_id.as_deref())
    {
        return items;
    }
    vec![item]
}

fn attr(rest: &mut &str, prefix: &str) -> Option<String> {
    let (value, tail) = rest.strip_prefix(prefix)?.split_once('"')?;
    if value.is_empty() || value.contains(['<', '>']) {
        return None;
    }
    *rest = tail;
    Some(
        value
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

// Decode the entire batch or leave it untouched. Lengths count JS UTF-16 units.
fn decode(mut text: &str, provider_id: Option<&str>) -> Option<Vec<Item>> {
    let mut items = Vec::new();
    loop {
        let (body, mut rest) = text.rsplit_once("\n\n<paseo-message ")?;
        let kind = attr(&mut rest, "kind=\"")?;
        let id = attr(&mut rest, " message-id=\"")?;
        let sender = match kind.as_str() {
            "agent-message" => Some(AgentMessageSender {
                id: NonEmptyString::new(attr(&mut rest, " source-agent-id=\"")?).ok()?,
                server_id: attr(&mut rest, " source-server-id=\""),
                title: attr(&mut rest, " source-agent-title=\""),
            }),
            "user-message" => None,
            _ => return None,
        };
        let mut remaining = attr(&mut rest, " length=\"")?.parse::<usize>().ok()?;
        if rest != "/>" {
            return None;
        }
        let mut chars = body.chars();
        while remaining > 0 {
            remaining = remaining.checked_sub(chars.next_back()?.len_utf16())?;
        }
        let prefix = chars.as_str();
        let body = body[prefix.len()..].to_owned();
        items.push(if let Some(sender) = sender {
            Item::ToolCall {
                call_id: format!("paseo-agent-message:{id}"),
                name: "agent_message".into(),
                status: ToolCallStatus::Completed,
                error: serde_json::Value::Null,
                metadata: None,
                detail: ToolCallDetail::PlainText {
                    label: None,
                    text: Some(body.clone()),
                    icon: Some("bot".into()),
                },
                agent_message: Some(Box::new(AgentMessage {
                    event: AgentMessageEvent::Message,
                    sender,
                    text: body,
                })),
            }
        } else {
            Item::UserMessage {
                text: body,
                message_id: provider_id.map(str::to_owned),
                client_message_id: Some(id),
                images: None,
            }
        });
        if prefix.is_empty() {
            items.reverse();
            return Some(items);
        }
        text = prefix.strip_suffix("\n\n")?;
    }
}
