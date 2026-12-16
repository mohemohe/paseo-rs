use serde_json::Value;
use std::fmt::Write;

fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn title(v: &Value) -> &str {
    v["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled")
}

pub(super) fn append_hosts(text: &mut String, hosts: &Value) {
    for host in items(hosts) {
        let suffix = if host["canOpenTabs"] == true {
            ""
        } else {
            " (cannot open tabs)"
        };
        let _ = write!(
            text,
            "\n- {} ({}){suffix}",
            string(&host["label"]),
            string(&host["browserHostId"])
        );
    }
}

pub(super) fn response(payload: &Value) -> String {
    let mut text = if payload["ok"] == true {
        let result = &payload["result"];
        if result["command"] == "list_tabs" && items(&result["tabs"]).is_empty() {
            return "No Paseo browser tabs are open. Call browser_new_tab to create one.".into();
        }
        success(result)
    } else {
        let error = &payload["error"];
        match string(&error["code"]) {
            "browser_disabled" => "Browser tools are disabled. Enable browser tools on the host, then try again.".into(),
            "browser_stale_ref" => "That browser element reference is stale. Take a new browser snapshot and try again.".into(),
            _ => {
                let mut message = string(&error["message"]).to_owned();
                append_hosts(&mut message, &error["browserHosts"]);
                message
            }
        }
    };
    let dialogs = items(&payload["dialogs"]);
    if !dialogs.is_empty() {
        let notes = dialogs
            .iter()
            .map(|d| {
                format!(
                    "{} {} {}",
                    string(&d["action"]),
                    string(&d["type"]),
                    d["message"]
                )
            })
            .collect::<Vec<_>>();
        let _ = write!(
            text,
            "\nHandled browser dialog{}: {}.",
            plural(dialogs.len()),
            notes.join("; ")
        );
    }
    text
}

fn success(result: &Value) -> String {
    let field = |key: &str| string(&result[key]);
    let element = field("ref");
    let key = field("key");
    let width = &result["width"];
    let height = &result["height"];
    match field("command") {
        "list_tabs" => {
            let tabs = items(&result["tabs"]);
            let mut text = format!(
                "Found {} Paseo browser tab{}. Use these browserId values for tab-scoped browser tools.",
                tabs.len(),
                plural(tabs.len())
            );
            for tab in tabs {
                let active = if tab["isActive"] == true {
                    " active"
                } else {
                    ""
                };
                let _ = write!(
                    text,
                    "\n- browserId={}{} title={} url={} host={}",
                    string(&tab["browserId"]),
                    active,
                    Value::from(title(tab)),
                    string(&tab["url"]),
                    tab["browserHost"]["label"]
                );
            }
            text
        }
        "new_tab" => format!(
            "Created browser tab browserId={} url={} on {}. Use this browserId for tab-scoped browser tools.",
            field("browserId"),
            field("url"),
            string(&result["browserHost"]["label"])
        ),
        "snapshot" => {
            let stats = &result["stats"];
            let nodes = stats["nodeCount"].as_u64().unwrap_or_default() as usize;
            let refs = stats["refCount"].as_u64().unwrap_or_default() as usize;
            format!(
                "Snapshot captured {nodes} node{} with {refs} ref{}.\nTitle: {}\nURL: {}\n\n{}",
                plural(nodes),
                plural(refs),
                title(result),
                field("url"),
                field("snapshot")
            )
        }
        "click" => format!("Clicked browser element {element}."),
        "fill" => format!("Filled browser element {element}."),
        "wait" => format!("Browser wait matched {}.", field("matched")),
        "type" if element.is_empty() => "Typed into the focused browser element.".into(),
        "type" => format!("Typed into browser element {element}."),
        "keypress" if element.is_empty() => format!("Pressed {key} in the browser."),
        "keypress" => format!("Pressed {key} on browser element {element}."),
        "navigate" => format!("Navigated browser to {}.", field("url")),
        "screenshot" => format!("Captured browser screenshot ({width}x{height})."),
        "upload" => {
            let count = items(&result["filePaths"]).len();
            format!(
                "Uploaded {count} file{} to browser element {element}.",
                plural(count)
            )
        }
        "hover" => format!("Hovered browser element {element}."),
        "select" => format!("Selected {} in browser element {element}.", field("value")),
        "drag" => format!(
            "Dragged browser element {} to {}.",
            field("sourceRef"),
            field("targetRef")
        ),
        "logs" => {
            let console = items(&result["console"]).len();
            let network = items(&result["network"]).len();
            let suffix = if network == 1 { "y" } else { "ies" };
            format!(
                "Read {console} console log{} and {network} network entr{suffix}.",
                plural(console)
            )
        }
        "evaluate" => {
            let suffix = if result["truncated"] == true {
                "\nResult was truncated."
            } else {
                ""
            };
            format!(
                "Browser evaluate returned:\n{}{suffix}",
                field("resultJson")
            )
        }
        "scroll" => {
            let target = if element.is_empty() {
                String::new()
            } else {
                format!(" element {element}")
            };
            format!(
                "Scrolled browser{target} by {}, {}.",
                result["deltaX"], result["deltaY"]
            )
        }
        "resize" => format!("Resized browser viewport to {width}x{height}."),
        "close_tab" => format!("Closed browser tab {}.", field("browserId")),
        command => format!("Browser {command} complete."),
    }
}
