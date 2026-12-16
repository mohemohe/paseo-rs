//! Validate the RPC argument object before asking the host to do anything.
//! Errors here are protocol messages, not desktop UI strings.

use paseo_core::http_url::parse_http_url;
use paseo_protocol::browser::BrowserAutomationCommandName;
use serde_json::{Map, Value, json};

type Args = Map<String, Value>;

fn string<'a>(args: &'a Args, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} must be a string"))
}

fn nonempty(args: &Args, field: &str) -> Result<(), String> {
    if string(args, field)?.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    Ok(())
}

fn reference(args: &Args, field: &str) -> Result<(), String> {
    if !string(args, field)?
        .strip_prefix("@e")
        .is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return Err(format!("{field} must be an element reference such as @e1"));
    }
    Ok(())
}

fn limit(args: &mut Args, field: &str, default: u32, max: u32) -> Result<(), String> {
    let value = args.entry(field).or_insert(json!(default));
    match value.as_f64() {
        Some(n) if n.fract() == 0.0 && (1.0..=f64::from(max)).contains(&n) => {
            *value = json!(n as u32);
            Ok(())
        }
        _ => Err(format!("{field} must be an integer from 1 to {max}")),
    }
}

fn click(args: &mut Args) -> Result<(), String> {
    reference(args, "ref")?;
    if !matches!(
        args.entry("button").or_insert(json!("left")).as_str(),
        Some("left" | "right" | "middle")
    ) {
        return Err("button must be left, right or middle".into());
    }
    if !args
        .entry("doubleClick")
        .or_insert(json!(false))
        .is_boolean()
    {
        return Err("doubleClick must be a boolean".into());
    }
    if !args
        .entry("modifiers")
        .or_insert(json!([]))
        .as_array()
        .is_some_and(|values| {
            values
                .iter()
                .all(|value| matches!(value.as_str(), Some("Alt" | "Control" | "Meta" | "Shift")))
        })
    {
        return Err("modifiers must be an array of Alt, Control, Meta or Shift".into());
    }
    Ok(())
}

pub(super) fn validate(
    command: BrowserAutomationCommandName,
    args: &mut Value,
) -> Result<(), String> {
    use BrowserAutomationCommandName::*;

    let args = args.as_object_mut().ok_or("args must be an object")?;
    let targeted = !matches!(command, ListTabs | NewTab);
    if targeted {
        // The host's tab list determines valid ids, including restored desktop ids.
        nonempty(args, "browserId")?;
    }
    let fields: &[&str] = match command {
        ListTabs | Snapshot | Back | Forward | Reload | CloseTab => &[],
        NewTab | Navigate => &["url"],
        Click => &["ref", "button", "doubleClick", "modifiers"],
        Fill | Select => &["ref", "value"],
        Wait => &["text", "url", "timeoutMs"],
        Type => &["ref", "text"],
        Keypress => &["ref", "key"],
        Evaluate => &["ref", "function"],
        Scroll => &["ref", "deltaX", "deltaY"],
        Hover => &["ref"],
        Drag => &["sourceRef", "targetRef"],
        Logs => &["maxEntries"],
        Screenshot | Resize | Upload => return Err("Unsupported command".into()),
    };
    for key in args.keys() {
        if !(fields.contains(&key.as_str()) || targeted && key == "browserId") {
            return Err(format!("Unexpected argument {key}"));
        }
    }
    if matches!(command, Type | Keypress | Evaluate | Scroll) && args.contains_key("ref") {
        reference(args, "ref")?;
    }
    match command {
        NewTab | Navigate if command == Navigate || args.contains_key("url") => {
            parse_http_url(string(args, "url")?).map_err(|_| "URL must use http or https")?;
        }
        Click => click(args)?,
        Fill | Select => {
            reference(args, "ref")?;
            string(args, "value")?;
        }
        Wait => {
            let field = match (args.contains_key("text"), args.contains_key("url")) {
                (true, false) => "text",
                (false, true) => "url",
                _ => return Err("browser_wait requires exactly one of text or url".into()),
            };
            nonempty(args, field)?;
            limit(args, "timeoutMs", 5000, 30000)?;
        }
        Type => {
            string(args, "text")?;
        }
        Keypress => nonempty(args, "key")?,
        Evaluate => nonempty(args, "function")?,
        Hover => reference(args, "ref")?,
        Drag => {
            reference(args, "sourceRef")?;
            reference(args, "targetRef")?;
        }
        Logs => limit(args, "maxEntries", 50, 200)?,
        Scroll => {
            for field in ["deltaX", "deltaY"] {
                if !args.get(field).is_some_and(Value::is_number) {
                    return Err(format!("{field} must be a number"));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BrowserAutomationCommandName::*, *};

    #[test]
    fn targeted_commands_require_browser_id() {
        for &command in super::super::SUPPORTED_COMMANDS {
            if !matches!(command, ListTabs | NewTab) {
                assert!(
                    validate(command, &mut json!({}))
                        .unwrap_err()
                        .contains("browserId")
                );
            }
        }
    }

    #[test]
    fn reject_invalid_args_before_dispatch() {
        for (command, mut args) in [
            (ListTabs, json!({"browserId":"1"})),
            (NewTab, json!({"url":"file:///tmp/page"})),
            (NewTab, json!({"url":"example.org"})),
            (Navigate, json!({"url":"about:blank"})),
            (Click, json!({"ref":"@e1","modifiers":["Ctrl"]})),
            (Click, json!({"ref":"@e1","button":"other"})),
            (Click, json!({"ref":"@e1","doubleClick":1})),
            (Fill, json!({"ref":"@e1"})),
            (Select, json!({"ref":"@e1","value":false})),
            (Wait, json!({})),
            (Wait, json!({"text":"a","url":"b"})),
            (Wait, json!({"text":""})),
            (Wait, json!({"url":"a","timeoutMs":0})),
            (Wait, json!({"url":"a","timeoutMs":30001})),
            (Wait, json!({"url":"a","timeoutMs":1.5})),
            (Type, json!({"text":"a","ref":"@e"})),
            (Keypress, json!({"key":""})),
            (Hover, json!({"ref":"@e1a"})),
            (Drag, json!({"sourceRef":"@e1","targetRef":"e2"})),
            (Logs, json!({"maxEntries":201})),
            (Evaluate, json!({"function":""})),
            (Scroll, json!({"deltaX":"1","deltaY":3})),
            (Snapshot, json!({"unexpected":true})),
        ] {
            if !matches!(command, ListTabs | NewTab) {
                args["browserId"] = json!("1");
            }
            assert!(validate(command, &mut args).is_err(), "{command:?} {args}");
        }
    }

    #[test]
    fn defaults_and_upper_bounds() {
        let mut click = json!({"browserId":"1","ref":"@e1"});
        validate(Click, &mut click).unwrap();
        assert_eq!(
            click,
            json!({"browserId":"1","ref":"@e1","button":"left","modifiers":[],"doubleClick":false})
        );
        for (command, mut args, field, default, max) in [
            (
                Wait,
                json!({"browserId":"1","text":"done"}),
                "timeoutMs",
                5000,
                30000,
            ),
            (Logs, json!({"browserId":"1"}), "maxEntries", 50, 200),
        ] {
            validate(command, &mut args).unwrap();
            assert_eq!(args[field], default);
            args[field] = json!(max);
            validate(command, &mut args).unwrap();
            assert_eq!(args[field], max);
        }
    }
}
