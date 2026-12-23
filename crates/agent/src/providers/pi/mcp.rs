//! MCP servers for a Pi session. Pi's built-in MCP takes them from an extension, and the
//! `pi-mcp-adapter` extension from `--mcp-config`.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::super::extension_file::ExtensionFile;

/// Upstream `toPiMcpConfig`.
fn pi_config(config: &Value) -> Map<String, Value> {
    let keys: &[&str] = if config["type"] == "stdio" {
        &["command", "args", "env"]
    } else {
        &["url", "headers"]
    };
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), config.get(key)?.clone())))
        .collect()
}

/// Upstream `toPiBuiltinMcpServers`.
pub(super) fn builtin_servers(servers: &BTreeMap<String, Value>) -> Result<Value, String> {
    let mut output = Map::new();
    for (name, config) in servers {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if name.is_empty() || !name.chars().all(plain) {
            return Err(format!(
                "Pi's built-in MCP cannot register server \"{name}\": names may only contain letters, digits, \"_\", and \"-\"."
            ));
        }
        if config["type"] == "sse" {
            return Err(format!(
                "Pi's built-in MCP cannot register SSE server \"{name}\": use streamable HTTP or load pi-mcp-adapter."
            ));
        }
        output.insert(name.clone(), Value::Object(pi_config(config)));
    }
    Ok(Value::Object(output))
}

/// The extension that hands `servers` to Pi's built-in MCP and `prompt` to each run, and has the
/// commands to rewind (upstream `createPiPaseoExtensionFile`).
pub(super) fn extension(servers: &Value, prompt: Option<&str>) -> Result<ExtensionFile, String> {
    let instructions = prompt.map(|prompt| {
        format!(
            r#"  // Returning `systemPrompt` makes Pi replace the whole prompt for the run and drop the
  // sections that later extensions write. Older releases only accept the whole prompt back.
  pi.on("before_agent_start", async (event) => {{
    const append = {};
    const sections = event.systemPromptOptions?.sections;
    if (sections) {{
      sections.paseo_system_prompt = append;
      return undefined;
    }}
    return {{ systemPrompt: event.systemPrompt + "\n\n" + append }};
  }});
"#,
            Value::from(prompt)
        )
    });
    ExtensionFile::create(
        "paseo-integration.mjs",
        &format!(
            r#"export default function paseoIntegration(pi) {{
  if (typeof pi.registerMcpServer === "function") {{
    for (const [name, config] of Object.entries({servers})) {{
      pi.registerMcpServer(name, config);
    }}
  }}
{}{}}}
"#,
            instructions.unwrap_or_default(),
            super::rewind::EXTENSION,
        ),
    )
}

/// Upstream `createPiMcpConfigFile`: the user's `mcp.json` with `servers` added, since the
/// adapter reads this file in its place.
pub(super) fn adapter_config(
    servers: &BTreeMap<String, Value>,
    agent_dir: Option<&Path>,
) -> Result<ExtensionFile, String> {
    let mut merged = agent_dir
        .map(|dir| dir.join("mcp.json"))
        .filter(|path| path.exists())
        .map(|path| {
            let shown = path.display();
            let text = std::fs::read(&path)
                .map_err(|error| format!("Failed to read Pi MCP config: {shown}: {error}"))?;
            match serde_json::from_slice(&text) {
                Ok(Value::Object(config)) => Ok(config),
                Ok(_) => Err(format!("Pi MCP config must contain a JSON object: {shown}")),
                Err(_) => Err(format!("Failed to parse Pi MCP config: {shown}")),
            }
        })
        .transpose()?
        .unwrap_or_default();
    let legacy = merged.remove("mcp-servers");
    let mut all = [merged.remove("mcpServers"), legacy]
        .into_iter()
        .flatten()
        .find_map(|value| match value {
            Value::Object(servers) => Some(servers),
            _ => None,
        })
        .unwrap_or_default();
    for (name, config) in servers {
        let mut server = pi_config(config);
        if config["type"] != "stdio" {
            server.insert("auth".to_owned(), json!(false));
            server.insert("oauth".to_owned(), json!(false));
        }
        all.insert(name.clone(), Value::Object(server));
    }
    merged.insert("mcpServers".to_owned(), Value::Object(all));
    ExtensionFile::create("mcp.json", &Value::Object(merged).to_string())
}

fn any_command(commands: &Value, matches: impl Fn(&str, &Value) -> bool) -> bool {
    commands["commands"]
        .as_array()
        .or_else(|| commands.as_array())
        .into_iter()
        .flatten()
        .filter(|command| command["source"] == "extension")
        .any(|command| matches(command["name"].as_str().unwrap_or_default(), command))
}

/// Upstream `isPiMcpAdapterCommand`.
pub(super) fn has_adapter(commands: &Value) -> bool {
    any_command(commands, |name, command| {
        let numbered = |rest: &str| {
            rest.strip_prefix(':').is_some_and(|number| {
                !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
            })
        };
        name.strip_prefix("mcp")
            .is_some_and(|rest| rest.is_empty() || numbered(rest))
            && match &command["sourceInfo"] {
                Value::Null => true,
                info => info.to_string().contains("pi-mcp-adapter"),
            }
    })
}

/// Upstream `isPiBuiltinMcpCommand`.
pub(super) fn has_builtin(commands: &Value) -> bool {
    any_command(commands, |name, command| {
        name == "mcp" && command["sourceInfo"]["path"] == "builtin:mcp"
    })
}
