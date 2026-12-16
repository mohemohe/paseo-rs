//! Field types shared by the advertised input schemas and argument validation.
use super::BrowserToolDefinition;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const ID_PATTERN: &str = r"^(?:[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-4[0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|[0-9]{13,}-[0-9a-fA-F]+)$";
const REF_PATTERN: &str = r"^@e\d+$";
const BUTTONS: [&str; 3] = ["left", "right", "middle"];
const MODIFIERS: [&str; 4] = ["Alt", "Control", "Meta", "Shift"];

#[derive(Clone, Copy)]
enum Field {
    BrowserId,
    HostId,
    Ref,
    Text,
    NonEmpty,
    NewUrl,
    Button,
    Bool,
    FullPage,
    Modifiers,
    Paths,
    Number,
    Positive(u64),
}
use Field::*;

struct Tool {
    name: &'static str,
    description: &'static str,
    writes: bool,
    required: &'static [(&'static str, Field)],
    optional: &'static [(&'static str, Field)],
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "browser_list_hosts",
        description: "List connected Paseo browser hosts, including hosts with no tabs. Use a browserHostId from this list to choose where browser_new_tab opens.",
        writes: false,
        required: &[],
        optional: &[],
    },
    Tool {
        name: "browser_list_tabs",
        description: "List open Paseo browser tabs for this agent's workspace across connected browser automation hosts. Use returned browserId values with tab-scoped tools.",
        writes: false,
        required: &[],
        optional: &[],
    },
    Tool {
        name: "browser_new_tab",
        description: "Open a background browser tab in this agent's workspace. Choose a browserHostId when multiple browser hosts can open tabs. Use the returned browserId for tab commands.",
        writes: true,
        required: &[],
        optional: &[("url", NewUrl), ("browserHostId", HostId)],
    },
    Tool {
        name: "browser_snapshot",
        description: "Return a model-readable snapshot of a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: false,
        required: &[("browserId", BrowserId)],
        optional: &[],
    },
    Tool {
        name: "browser_click",
        description: "Click an element in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("ref", Ref)],
        optional: &[
            ("button", Button),
            ("doubleClick", Bool),
            ("modifiers", Modifiers),
        ],
    },
    Tool {
        name: "browser_fill",
        description: "Fill an input-like element in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("ref", Ref), ("value", Text)],
        optional: &[],
    },
    Tool {
        name: "browser_wait",
        description: "Wait until a Paseo browser tab contains text or reaches a URL fragment. Use browserId from browser_new_tab or browser_list_tabs; waits up to 5s by default on the browser host.",
        writes: false,
        required: &[("browserId", BrowserId)],
        optional: &[
            ("text", NonEmpty),
            ("url", NonEmpty),
            ("timeoutMs", Positive(30000)),
        ],
    },
    Tool {
        name: "browser_type",
        description: "Type text into an element, or into the focused element when ref is omitted. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("text", Text)],
        optional: &[("ref", Ref)],
    },
    Tool {
        name: "browser_keypress",
        description: "Dispatch a keypress to an element, or to the focused element when ref is omitted. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("key", NonEmpty)],
        optional: &[("ref", Ref)],
    },
    Tool {
        name: "browser_navigate",
        description: "Navigate a Paseo browser tab to a URL. Use browserId from browser_new_tab or browser_list_tabs; pass an http(s) URL or a scheme-less host URL, which is treated as http.",
        writes: true,
        required: &[("browserId", BrowserId), ("url", Text)],
        optional: &[],
    },
    Tool {
        name: "browser_back",
        description: "Go back in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs.",
        writes: true,
        required: &[("browserId", BrowserId)],
        optional: &[],
    },
    Tool {
        name: "browser_forward",
        description: "Go forward in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs.",
        writes: true,
        required: &[("browserId", BrowserId)],
        optional: &[],
    },
    Tool {
        name: "browser_reload",
        description: "Reload a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs.",
        writes: true,
        required: &[("browserId", BrowserId)],
        optional: &[],
    },
    Tool {
        name: "browser_screenshot",
        description: "Capture a PNG screenshot of a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs. Set fullPage to true to capture the full page.",
        writes: false,
        required: &[("browserId", BrowserId)],
        optional: &[("fullPage", FullPage)],
    },
    Tool {
        name: "browser_upload",
        description: "Set workspace files on a file input in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("ref", Ref), ("filePaths", Paths)],
        optional: &[],
    },
    Tool {
        name: "browser_hover",
        description: "Hover an element in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("ref", Ref)],
        optional: &[],
    },
    Tool {
        name: "browser_select",
        description: "Set a select element in a Paseo browser tab to a value. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[("browserId", BrowserId), ("ref", Ref), ("value", Text)],
        optional: &[],
    },
    Tool {
        name: "browser_drag",
        description: "Drag one element onto another in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; refs come from the latest browser_snapshot of the same tab and expire when the page changes.",
        writes: true,
        required: &[
            ("browserId", BrowserId),
            ("sourceRef", Ref),
            ("targetRef", Ref),
        ],
        optional: &[],
    },
    Tool {
        name: "browser_logs",
        description: "Read recent console messages and browser performance network entries for a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; maxEntries defaults to 50.",
        writes: false,
        required: &[("browserId", BrowserId)],
        optional: &[("maxEntries", Positive(200))],
    },
    Tool {
        name: "browser_evaluate",
        description: "Evaluate a JavaScript function in a Paseo browser tab. Use browserId from browser_new_tab or browser_list_tabs; when ref is provided, refs come from the latest browser_snapshot and the resolved element is passed as the first argument.",
        writes: true,
        required: &[("browserId", BrowserId), ("function", NonEmpty)],
        optional: &[("ref", Ref)],
    },
    Tool {
        name: "browser_scroll",
        description: "Scroll a Paseo browser tab by deltaX/deltaY CSS pixels. Use browserId from browser_new_tab or browser_list_tabs; optional ref comes from the latest browser_snapshot and centers the wheel input over that element.",
        writes: true,
        required: &[
            ("browserId", BrowserId),
            ("deltaX", Number),
            ("deltaY", Number),
        ],
        optional: &[("ref", Ref)],
    },
    Tool {
        name: "browser_resize",
        description: "Resize a Paseo browser tab's resident webview viewport. Use browserId from browser_new_tab or browser_list_tabs.",
        writes: true,
        required: &[
            ("browserId", BrowserId),
            ("width", Positive(MAX_SAFE_INTEGER)),
            ("height", Positive(MAX_SAFE_INTEGER)),
        ],
        optional: &[],
    },
    Tool {
        name: "browser_close_tab",
        description: "Close a Paseo browser tab, remove its resident webview, and unregister it from the browser automation host. Use browserId from browser_new_tab or browser_list_tabs.",
        writes: true,
        required: &[("browserId", BrowserId)],
        optional: &[],
    },
];

impl Field {
    fn schema(self) -> Value {
        match self {
            BrowserId => json!({"type":"string", "minLength":1, "pattern":ID_PATTERN}),
            HostId => json!({
                "type":"string", "minLength":1, "maxLength":128,
                "description":"Destination ID from browser_list_hosts."
            }),
            Ref => json!({"type":"string", "pattern":REF_PATTERN}),
            Text => json!({"type":"string"}),
            NonEmpty => json!({"type":"string", "minLength":1}),
            NewUrl => json!({
                "type":"string",
                "description":"An HTTP or HTTPS URL. A URL without a scheme uses HTTP."
            }),
            Button => json!({"type":"string", "enum":BUTTONS}),
            Bool => json!({"type":"boolean"}),
            FullPage => json!({"type":"boolean", "default":false}),
            Modifiers => json!({"type":"array", "items":{"type":"string","enum":MODIFIERS}}),
            Paths => json!({"type":"array", "minItems":1, "items":NonEmpty.schema()}),
            Number => json!({"type":"number"}),
            Positive(max) => json!({"type":"integer", "minimum":1, "maximum":max}),
        }
    }

    fn accepts(self, value: &Value) -> bool {
        static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(ID_PATTERN).unwrap());
        static REF: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(&format!("(?-u){REF_PATTERN}")).unwrap());
        match self {
            BrowserId => value.as_str().is_some_and(|s| ID.is_match(s)),
            HostId => value
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.encode_utf16().count() <= 128),
            Ref => value.as_str().is_some_and(|s| REF.is_match(s)),
            Text | NewUrl => value.is_string(),
            NonEmpty => value.as_str().is_some_and(|s| !s.is_empty()),
            Button => value.as_str().is_some_and(|s| BUTTONS.contains(&s)),
            Bool | FullPage => value.is_boolean(),
            Modifiers => value.as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|s| MODIFIERS.contains(&s)))
            }),
            Paths => value.as_array().is_some_and(|paths| {
                !paths.is_empty() && paths.iter().all(|path| NonEmpty.accepts(path))
            }),
            Number => value.is_number(),
            Positive(max) => value
                .as_f64()
                .is_some_and(|n| n.fract() == 0.0 && (1.0..=max as f64).contains(&n)),
        }
    }
}

pub fn definitions() -> Vec<BrowserToolDefinition> {
    TOOLS.iter().map(|tool| {
        let properties: serde_json::Map<_,_> = tool.required.iter().chain(tool.optional)
            .map(|&(key, field)| (key.to_owned(), field.schema())).collect();
        let required: Vec<_> = tool.required.iter().map(|&(key, _)| key).collect();
        let mut input_schema = json!({
            "type":"object", "properties":properties, "required":required, "additionalProperties":false
        });
        if tool.name == "browser_wait" {
            input_schema["oneOf"] = json!([{"required":["text"]},{"required":["url"]}]);
        }
        BrowserToolDefinition {
            name: tool.name, description: tool.description, writes: tool.writes, input_schema
        }
    }).collect()
}

pub(super) fn validate(name: &str, args: Value) -> Result<Value, String> {
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| format!("Unknown browser tool: {name}"))?;
    let Value::Object(mut input) = args else {
        return Err("Expected browser tool arguments to be an object".into());
    };
    // Like a Zod object, only forward declared properties to the host.
    let mut output = serde_json::Map::new();
    for &(key, field) in tool.required.iter().chain(tool.optional) {
        let value =
            match input.remove(key) {
                Some(value) if field.accepts(&value) => value,
                None if tool.optional.iter().any(|&(optional, _)| optional == key) => continue,
                _ if key == "browserId" => return Err(
                    "browserId must be a real id returned by browser_new_tab or browser_list_tabs"
                        .into(),
                ),
                _ => return Err(format!("Invalid or missing {key} for {name}")),
            };
        output.insert(key.to_owned(), value);
    }

    match name {
        "browser_wait" if output.contains_key("text") == output.contains_key("url") => {
            return Err("browser_wait requires exactly one of text or url".into());
        }
        "browser_click" => {
            output.entry("button").or_insert_with(|| json!("left"));
            output.entry("doubleClick").or_insert(json!(false));
            output.entry("modifiers").or_insert_with(|| json!([]));
        }
        "browser_screenshot" => {
            output.entry("fullPage").or_insert(json!(false));
        }
        "browser_logs" => {
            output.entry("maxEntries").or_insert(json!(50));
        }
        _ => {}
    }
    Ok(Value::Object(output))
}
