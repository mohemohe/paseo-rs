//! Shared Claude delivery decoding and timeline projection.
use paseo_protocol::{
    AgentMessage, AgentMessageEvent, AgentMessageSender, AgentTimelineItem as Item, ToolCallDetail,
    ToolCallStatus, validated::NonEmptyString,
};
use std::collections::HashMap;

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

fn unescape(value: &str) -> Option<String> {
    if value.contains(['<', '>'])
        || value.split('&').skip(1).any(|v| {
            !["amp;", "lt;", "gt;", "quot;", "apos;"]
                .iter()
                .any(|entity| v.starts_with(entity))
        })
    {
        return None;
    }
    Some(
        value
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

fn attributes(mut raw: &str) -> Option<HashMap<&str, String>> {
    let mut attrs = HashMap::new();
    while !raw.is_empty() {
        let (key, rest) = raw
            .strip_prefix(char::is_whitespace)?
            .trim_start()
            .split_once("=\"")?;
        let (value, tail) = rest.split_once('"')?;
        if key.is_empty()
            || !key.bytes().all(|c| c.is_ascii_lowercase() || c == b'-')
            || attrs.insert(key, unescape(value)?).is_some()
        {
            return None;
        }
        raw = tail;
    }
    Some(attrs)
}

pub fn agent_delivery(
    id: &str,
    sender: AgentMessageSender,
    event: AgentMessageEvent,
    text: String,
) -> Item {
    let name = match event {
        AgentMessageEvent::Message => "agent_message",
        AgentMessageEvent::Finished => "agent_finished",
        AgentMessageEvent::Errored => "agent_errored",
        AgentMessageEvent::PermissionRequired => "agent_needs_permission",
        AgentMessageEvent::Closed => "agent_closed",
    };
    let peer = event == AgentMessageEvent::Message;
    Item::ToolCall {
        call_id: format!("paseo-agent-message:{id}"),
        name: name.into(),
        mcp: None,
        status: ToolCallStatus::Completed,
        error: serde_json::Value::Null,
        metadata: None,
        detail: ToolCallDetail::PlainText {
            label: (!peer).then(|| {
                sender
                    .title
                    .clone()
                    .unwrap_or_else(|| sender.id.as_str().to_owned())
            }),
            text: Some(text.clone()),
            icon: Some("bot".into()),
        },
        agent_message: peer.then(|| {
            Box::new(AgentMessage {
                event,
                sender,
                text,
            })
        }),
    }
}

pub fn change_request_delivery(id: &str, url: String, text: String) -> Item {
    Item::ToolCall {
        call_id: format!("paseo-change-request:{id}"),
        name: "change_request_update".into(),
        mcp: None,
        status: ToolCallStatus::Completed,
        error: serde_json::Value::Null,
        metadata: None,
        detail: ToolCallDetail::PlainText {
            label: Some(url),
            text: Some(text),
            icon: None,
        },
        agent_message: None,
    }
}

fn entry(
    mut attrs: HashMap<&str, String>,
    text: String,
    provider_id: Option<&str>,
    legacy: bool,
) -> Option<Item> {
    let id = attrs.remove("message-id").filter(|s| !s.is_empty())?;
    let event = match attrs.remove("kind")?.as_str() {
        "user-message"
            if !attrs.contains_key("source-agent-id") && !attrs.contains_key("event") =>
        {
            return Some(Item::UserMessage {
                text,
                message_id: provider_id.map(str::to_owned),
                client_message_id: Some(id),
                images: None,
                author: None,
            });
        }
        "change-request-update" if !legacy => {
            let url = attrs
                .remove("source-url")
                .filter(|url| !url.trim().is_empty())?;
            return Some(change_request_delivery(&id, url, text));
        }
        "agent-message" if !attrs.contains_key("event") => AgentMessageEvent::Message,
        "agent-notification" => {
            let event =
                serde_json::from_value(serde_json::Value::String(attrs.remove("event")?)).ok()?;
            if !legacy && event == AgentMessageEvent::Message {
                return None;
            }
            event
        }
        _ => return None,
    };
    let sender = AgentMessageSender {
        id: NonEmptyString::new(attrs.remove("source-agent-id")?).ok()?,
        server_id: attrs.remove("source-server-id"),
        title: attrs.remove("source-agent-title"),
    };
    if sender.server_id.as_deref() == Some("") || sender.title.as_deref() == Some("") {
        return None;
    }
    Some(agent_delivery(&id, sender, event, text))
}

/// Decode the entire batch or leave it untouched. Lengths count JS UTF-16 units.
pub fn decode(text: &str, provider_id: Option<&str>) -> Option<Vec<Item>> {
    marked(text, provider_id).or_else(|| legacy(text, provider_id))
}

fn marked(text: &str, provider_id: Option<&str>) -> Option<Vec<Item>> {
    let mut text = text.trim_end_matches('\n');
    let mut items = Vec::new();
    loop {
        let (body, marker) = text.rsplit_once("\n\n<paseo-message")?;
        let mut attrs = attributes(marker.strip_suffix("/>")?)?;
        let length = attrs.remove("length")?;
        if !length.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut remaining = length.parse::<usize>().ok()?;
        let mut chars = body.chars();
        while remaining > 0 {
            remaining = remaining.checked_sub(chars.next_back()?.len_utf16())?;
        }
        let prefix = chars.as_str();
        items.push(entry(
            attrs,
            body[prefix.len()..].to_owned(),
            provider_id,
            false,
        )?);
        text = prefix.trim_end_matches('\n');
        if text.is_empty() {
            items.reverse();
            return Some(items);
        }
        if text == prefix {
            return None;
        }
    }
}

fn legacy(mut text: &str, provider_id: Option<&str>) -> Option<Vec<Item>> {
    let mut items = Vec::new();
    loop {
        let (raw, rest) = text.strip_prefix("<paseo-system")?.split_once(">\n")?;
        let mut attrs = attributes(raw)?;
        if attrs.remove("version")? != "1" {
            return None;
        }
        let (body, tail) = rest.split_once("\n</paseo-system>")?;
        items.push(entry(attrs, unescape(body)?, provider_id, true)?);
        if tail.is_empty() {
            return Some(items);
        }
        text = tail.strip_prefix('\n')?.trim_start_matches('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_change_request_update() {
        let text = "🌏!\n\n<paseo-message kind=\"change-request-update\" message-id=\"a&amp;b\" source-url=\"https://example.org/pull/1?a&amp;b\" length=\"3\"/>";
        let items = project(Item::UserMessage {
            text: text.into(),
            message_id: Some("provider".into()),
            client_message_id: None,
            images: None,
            author: None,
        });
        assert!(matches!(&items[..],
            [Item::ToolCall { call_id, name, status: ToolCallStatus::Completed,
                detail: ToolCallDetail::PlainText { label: Some(url), text: Some(body), .. }, .. }]
            if call_id == "paseo-change-request:a&b" && name == "change_request_update"
                && url == "https://example.org/pull/1?a&b" && body == "🌏!"));
    }

    #[test]
    fn legacy_notification_and_ambiguous_mixed_batch() {
        let note = "<paseo-system version=\"1\" kind=\"agent-notification\" source-agent-id=\"bot\" event=\"closed\" message-id=\"n\">\na &amp; b\n</paseo-system>";
        assert!(matches!(&decode(note, None).unwrap()[..],
            [Item::ToolCall { name, detail: ToolCallDetail::PlainText { label:Some(label), text:Some(text), .. }, .. }]
            if name == "agent_closed" && label == "bot" && text == "a & b"));
        let mixed = "human\n\nbot\n\n<paseo-message kind=\"agent-message\" message-id=\"m\" source-agent-id=\"bot\" length=\"3\"/>";
        assert!(decode(mixed, None).is_none());
    }

    #[test]
    fn notification_batch_is_atomic() {
        for (event, tool) in [
            ("finished", "agent_finished"),
            ("closed", "agent_closed"),
            ("permission-required", "agent_needs_permission"),
            ("errored", "agent_errored"),
        ] {
            let note = format!(
                "🌏\n\n<paseo-message event=\"{event}\" kind=\"agent-notification\" source-agent-id=\"bot\" message-id=\"n\" source-agent-title=\"A&amp;B\" length=\"2\"/>"
            );
            let batch = format!(
                "{note}\nask\n\n<paseo-message kind=\"user-message\" message-id=\"h\" length=\"3\"/>\n"
            );
            let items = decode(&batch, Some("p")).unwrap();
            assert!(
                matches!(&items[..],[Item::ToolCall{name,agent_message:None,detail:ToolCallDetail::PlainText{label:Some(label),..},..},Item::UserMessage{message_id:Some(p),client_message_id:Some(h),..}] if name==tool && label=="A&B" && p=="p" && h=="h")
            );
            for bad in ["+2", "1", "2\" length=\"2"] {
                assert!(
                    decode(
                        &batch.replace("length=\"2", &format!("length=\"{bad}")),
                        None
                    )
                    .is_none()
                );
            }
            assert!(decode(&batch.replace("&amp;", "&bad;"), None).is_none());
            assert!(decode(&batch.replace(event, "bogus"), None).is_none());
            let outer = format!(
                "{note}\n\n<paseo-message kind=\"user-message\" message-id=\"h\" length=\"{}\"/>",
                note.encode_utf16().count()
            );
            assert!(
                matches!(&decode(&outer,None).unwrap()[..],[Item::UserMessage{text,..}] if text==&note)
            );
        }
    }
}
