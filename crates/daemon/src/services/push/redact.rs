//! Upstream `push/redact.ts`: what a device that hides previews receives. Only listed fields of
//! the data are kept, so new ones cannot leak.
use serde_json::{Map, Value, json};

use paseo_protocol::TerminalAttentionReason;
use paseo_protocol::agent::AttentionReason;

use super::PushKind;
use crate::integrations::PushNotification;

const BODY: &str = "Open Paseo to view.";

fn pick(source: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|&key| {
            let value = source.get(key)?.as_str()?.trim();
            (!value.is_empty()).then(|| (key.to_owned(), json!(value)))
        })
        .collect()
}

fn open_target(open: &Value) -> Option<Value> {
    let kind = open.get("type")?.as_str()?;
    let id = match kind {
        "agent" => "agentId",
        "workspace" => "workspaceId",
        "screen" => "screenId",
        _ => return None,
    };
    let mut target = pick(open, &[id]);
    if target.is_empty() {
        return None;
    }
    target.insert("type".into(), json!(kind));
    Some(Value::Object(target))
}

pub(super) fn redact(kind: PushKind<'_>, data: &Value) -> PushNotification {
    let (title, data) = match kind {
        PushKind::Agent(reason) => (agent_title(reason), pick(data, &["serverId", "agentId"])),
        PushKind::Terminal(reason) => (
            terminal_title(reason),
            pick(data, &["serverId", "workspaceId", "terminalId"]),
        ),
        PushKind::Plugin(_) => {
            let mut kept = pick(data, &["serverId", "pluginId", "notificationId"]);
            kept.insert("kind".into(), json!("plugin"));
            if let Some(open) = data.get("open").and_then(open_target) {
                kept.insert("open".into(), open);
            }
            ("Plugin notification", kept)
        }
    };
    PushNotification {
        title: title.to_owned(),
        body: BODY.to_owned(),
        data: Value::Object(data),
    }
}

pub(crate) fn agent_title(reason: AttentionReason) -> &'static str {
    match reason {
        AttentionReason::Finished => "Agent finished",
        AttentionReason::Permission => "Agent needs permission",
        AttentionReason::Error => "Agent needs attention",
    }
}

pub(crate) fn terminal_title(reason: TerminalAttentionReason) -> &'static str {
    match reason {
        TerminalAttentionReason::NeedsInput => "Terminal needs input",
        TerminalAttentionReason::Finished => "Terminal finished",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_keeps_only_what_opening_the_notification_needs() {
        let data = json!({
            "serverId":"srv","agentId":"a","workspaceId":"w","terminalId":"t","cwd":"/secret",
            "reason":"finished","pluginId":"p","notificationId":"n","data":{"secret":1},
            "open":{"type":"screen","screenId":"s","params":{"secret":"x"}},
        });
        let redacted = |kind| {
            let PushNotification { title, body, data } = redact(kind, &data);
            assert_eq!(body, BODY);
            (title, data)
        };
        assert_eq!(
            redacted(PushKind::Agent(AttentionReason::Finished)),
            (
                "Agent finished".into(),
                json!({"serverId":"srv","agentId":"a"})
            )
        );
        assert_eq!(
            redacted(PushKind::Terminal(TerminalAttentionReason::NeedsInput)),
            (
                "Terminal needs input".into(),
                json!({"serverId":"srv","workspaceId":"w","terminalId":"t"})
            )
        );
        assert_eq!(
            redacted(PushKind::Plugin("p")),
            (
                "Plugin notification".into(),
                json!({
                    "kind":"plugin","serverId":"srv","pluginId":"p","notificationId":"n",
                    "open":{"type":"screen","screenId":"s"},
                })
            )
        );
    }
}
