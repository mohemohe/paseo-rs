use std::collections::BTreeMap;

use paseo_protocol::PluginNotificationOpen;
use serde_json::Value;

#[derive(Debug)]
pub(super) struct Input {
    pub(super) title: String,
    pub(super) body: String,
    pub(super) key: Option<String>,
    pub(super) open: Option<PluginNotificationOpen>,
    pub(super) data: Option<BTreeMap<String, Value>>,
}

// ECMAScript trim includes the BOM and excludes NEXT LINE.
fn whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

// Upstream String.length and slice count UTF-16 code units.
fn truncate(text: &str, limit: usize) -> String {
    if text.encode_utf16().count() <= limit {
        return text.to_owned();
    }
    let prefix = String::from_utf16_lossy(&text.encode_utf16().take(limit - 3).collect::<Vec<_>>());
    format!("{}...", prefix.trim_end_matches(whitespace))
}

fn open_target(raw: &Value) -> Result<PluginNotificationOpen, String> {
    let invalid = "Invalid plugin notification open target";
    let object = raw.as_object().ok_or(invalid)?;
    let kind = raw["type"].as_str().ok_or(invalid)?;
    let field = match kind {
        "agent" => "agentId",
        "workspace" => "workspaceId",
        "screen" => "screenId",
        _ => return Err(format!("{invalid} type: {kind}")),
    };
    let id = raw[field]
        .as_str()
        .filter(|_| {
            object
                .keys()
                .all(|key| key == "type" || key == field || (kind == "screen" && key == "params"))
        })
        .ok_or_else(|| format!("Plugin notification open.{field} must be a non-empty string"))?;
    let id = id.trim_matches(whitespace).to_owned();
    if id.is_empty() || id.encode_utf16().count() > 256 {
        return Err(format!(
            "Plugin notification open.{field} must be 1 to 256 characters"
        ));
    }

    let target = match kind {
        "agent" => PluginNotificationOpen::Agent { agent_id: id },
        "workspace" => PluginNotificationOpen::Workspace { workspace_id: id },
        _ => {
            let params = object
                .get("params")
                .map(|params| {
                    let error = "Plugin notification open.params must be an object of strings";
                    let params = params.as_object().ok_or(error)?;
                    params
                        .iter()
                        .map(|(key, value)| {
                            if key.trim_matches(whitespace).is_empty() {
                                return Err(error);
                            }
                            Ok((key.clone(), value.as_str().ok_or(error)?.to_owned()))
                        })
                        .collect::<Result<BTreeMap<_, _>, _>>()
                })
                .transpose()?;
            PluginNotificationOpen::Screen {
                screen_id: id,
                params,
            }
        }
    };
    if serde_json::to_vec(&target)
        .map_err(|e| e.to_string())?
        .len()
        > 1024
    {
        return Err("Plugin notification open must not exceed 1024 UTF-8 bytes".into());
    }
    Ok(target)
}

pub(super) fn validate(raw: Value) -> Result<Input, String> {
    let Value::Object(mut fields) = raw else {
        return Err("Plugin notification input must be an object".into());
    };
    for key in fields.keys() {
        if !matches!(key.as_str(), "title" | "body" | "key" | "open" | "data") {
            return Err(format!("Unknown plugin notification field: {key}"));
        }
    }

    let title = fields
        .get("title")
        .and_then(Value::as_str)
        .map(|s| s.trim_matches(whitespace))
        .filter(|s| !s.is_empty())
        .ok_or("Plugin notification title is required")?;
    let title = truncate(title, 160);
    let body = fields
        .get("body")
        .and_then(Value::as_str)
        .ok_or("Plugin notification body must be a string")?;
    let body = truncate(body.trim_matches(whitespace), 500);
    let key = fields
        .get("key")
        .map(|raw| {
            let key = raw
                .as_str()
                .ok_or("Plugin notification key must be a string")?
                .trim_matches(whitespace);
            if key.is_empty() || key.encode_utf16().count() > 128 {
                return Err("Plugin notification key must be 1 to 128 characters");
            }
            Ok(key.to_owned())
        })
        .transpose()?;
    let open = fields.get("open").map(open_target).transpose()?;
    let data = match fields.remove("data") {
        Some(Value::Object(data)) => {
            if serde_json::to_vec(&data).map_err(|e| e.to_string())?.len() > 1024 {
                return Err("Plugin notification data must not exceed 1024 UTF-8 bytes".into());
            }
            Some(data.into_iter().collect())
        }
        Some(_) => return Err("Plugin notification data must be a plain JSON object".into()),
        None => None,
    };
    Ok(Input {
        title,
        body,
        key,
        open,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_and_truncates_like_javascript() {
        let input = validate(json!({
            "title": format!("\u{feff}{}    more", "😀".repeat(78)),
            "body": "b".repeat(501),
            "key": " k ",
            "open": {"type":"agent", "agentId":" a "}
        }))
        .unwrap();
        assert_eq!(input.title, format!("{}...", "😀".repeat(78)));
        assert_eq!(input.body, format!("{}...", "b".repeat(497)));
        assert_eq!(input.key.as_deref(), Some("k"));
        assert_eq!(
            input.open,
            Some(PluginNotificationOpen::Agent {
                agent_id: "a".into()
            })
        );
    }

    #[test]
    fn checks_normalized_open_and_data_in_utf8_bytes() {
        let mut input = json!({
            "title":"t","body":"",
            "open":{"type":"screen","screenId":format!("s{}", " ".repeat(1024))},
            "data":{"x":"é".repeat(508)}
        });
        assert!(validate(input.clone()).is_ok());
        input["data"]["x"] = json!("é".repeat(509));
        assert_eq!(
            validate(input.clone()).unwrap_err(),
            "Plugin notification data must not exceed 1024 UTF-8 bytes"
        );
        input["open"]["params"] = json!({"x":"é".repeat(500)});
        assert_eq!(
            validate(input).unwrap_err(),
            "Plugin notification open must not exceed 1024 UTF-8 bytes"
        );
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_types() {
        for (field, value, error) in [
            (
                "pluginId",
                json!("other"),
                "Unknown plugin notification field: pluginId",
            ),
            (
                "key",
                json!("😀".repeat(65)),
                "Plugin notification key must be 1 to 128 characters",
            ),
            (
                "data",
                json!([]),
                "Plugin notification data must be a plain JSON object",
            ),
            (
                "open",
                json!({"type":"screen","screenId":"s","params":{" ":"x"}}),
                "Plugin notification open.params must be an object of strings",
            ),
            (
                "open",
                json!({"type":"workspace","workspaceId":"w","params":{}}),
                "Plugin notification open.workspaceId must be a non-empty string",
            ),
        ] {
            let mut input = json!({"title":"t","body":""});
            input[field] = value;
            assert_eq!(validate(input).unwrap_err(), error);
        }
    }
}
