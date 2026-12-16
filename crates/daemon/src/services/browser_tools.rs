//! Transport-independent browser tool catalog. Callers gate registration and
//! enforce workspace permissions using the definition's writes flag.
mod schema;
mod summary;
#[cfg(test)]
mod tests;

use super::browser::{BrowserExecutionContext, BrowserToolsBroker};
use paseo_protocol::{BrowserAutomationCommand, BrowserDialogEvent};

use serde_json::{Value, json};

#[derive(Debug)]
pub struct BrowserToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub writes: bool,
}

pub fn definitions() -> Vec<BrowserToolDefinition> {
    schema::definitions()
}

#[derive(Clone, Debug)]
pub struct BrowserToolCaller {
    pub agent_id: String,
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
}

#[derive(Debug)]
pub struct BrowserToolOutput {
    pub is_error: bool,
    pub content: Vec<Value>,
    pub structured_content: Value,
}

impl BrowserToolOutput {
    fn text(is_error: bool, text: String, structured_content: Value) -> Self {
        Self {
            is_error,
            content: vec![json!({"type":"text","text":text})],
            structured_content,
        }
    }

    fn invalid(message: String) -> Self {
        Self::text(true, message, Value::Null)
    }

    fn response(mut payload: Value, dialogs: Option<Vec<BrowserDialogEvent>>) -> Self {
        let is_error = payload["ok"] == false;
        if let Some(dialogs) = dialogs {
            payload["dialogs"] = json!(dialogs);
        }
        let text = summary::response(&payload);
        let mut output = Self::text(is_error, text, payload);
        if output.structured_content["result"]["command"] == "screenshot" {
            let result = &mut output.structured_content["result"];
            let data = result
                .as_object_mut()
                .and_then(|obj| obj.remove("dataBase64"));
            output
                .content
                .push(json!({"type":"image","data":data,"mimeType":result["mimeType"]}));
        }
        output
    }
}

// Preserve the original spelling (including path and case) after validation.
fn normalize_url(value: &str) -> Option<String> {
    let value = value.trim();
    let (url, rest) = match value.split_once("://") {
        Some((scheme, rest))
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
        {
            (value.to_owned(), rest)
        }
        Some((scheme, _))
            if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) =>
        {
            return None;
        }
        _ if value.contains(char::is_whitespace) => return None,
        _ => (format!("http://{value}"), value),
    };
    let authority = rest.split(['/', '?', '#', '\\']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let port = if let Some(ip) = host_port.strip_prefix('[') {
        let (ip, suffix) = ip.split_once(']')?;
        ip.parse::<std::net::Ipv6Addr>().ok()?;
        suffix
    } else {
        let end = host_port.find(':').unwrap_or(host_port.len());
        let (host, port) = host_port.split_at(end);
        if host.is_empty()
            || host
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || "<>[]^|".contains(c))
        {
            return None;
        }
        port
    };
    if !port.is_empty() && port != ":" {
        let digits = port.strip_prefix(':')?;
        if !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u16>().ok()?;
    }
    Some(url)
}

pub async fn call(
    broker: &BrowserToolsBroker,
    caller: &BrowserToolCaller,
    name: &str,
    arguments: Value,
) -> BrowserToolOutput {
    let mut args = match schema::validate(name, arguments) {
        Ok(args) => args,
        Err(message) => return BrowserToolOutput::invalid(message),
    };
    if name == "browser_list_hosts" {
        let hosts = broker.list_hosts();
        let mut text = String::from(if hosts.is_empty() {
            "No browser hosts are connected."
        } else {
            "Connected browser hosts"
        });
        let structured = json!({"browserHosts": hosts});
        summary::append_hosts(&mut text, &structured["browserHosts"]);
        return BrowserToolOutput::text(false, text, structured);
    }
    if matches!(name, "browser_new_tab" | "browser_navigate")
        && let Some(url) = args["url"].as_str()
    {
        let Some(url) = normalize_url(url) else {
            return BrowserToolOutput::invalid("URL must use http/https only".into());
        };
        args["url"] = Value::String(url);
    }
    let mut routing = BrowserExecutionContext {
        agent_id: (!caller.agent_id.is_empty()).then(|| caller.agent_id.clone()),
        cwd: caller.cwd.clone().filter(|s| !s.is_empty()),
        workspace_id: caller.workspace_id.clone().filter(|s| !s.is_empty()),
        ..Default::default()
    };
    let mut context = json!({});
    for (key, field) in [
        ("agentId", &routing.agent_id),
        ("cwd", &routing.cwd),
        ("workspaceId", &routing.workspace_id),
    ] {
        if let Some(value) = field {
            context[key] = json!(value);
        }
    }
    if routing.workspace_id.is_none() {
        return BrowserToolOutput::response(
            json!({
                "ok":false, "context":context, "error":{
                    "code":"browser_denied", "retryable":false,
                    "message":"This browser tool needs a workspace. Start the agent from a Paseo workspace before calling browser_new_tab or browser_list_tabs."
                }
            }),
            None,
        );
    }
    if let Some(id) = args.get("browserId") {
        context["browserId"] = id.clone();
    }
    if let Some(Value::String(id)) = args
        .as_object_mut()
        .and_then(|obj| obj.remove("browserHostId"))
    {
        routing.browser_host_id = Some(id);
    }
    let Ok(command) = serde_json::from_value(json!(name.trim_start_matches("browser_"))) else {
        return BrowserToolOutput::invalid(format!("Unknown browser tool: {name}"));
    };
    match broker
        .execute(BrowserAutomationCommand { command, args }, routing)
        .await
    {
        Ok(success) => {
            let mut payload = json!({"ok": true, "context": context});
            payload["result"] = success.result;
            BrowserToolOutput::response(payload, success.dialogs)
        }
        Err(error) => BrowserToolOutput::response(
            json!({"ok":false, "error":error, "context":context}),
            error.dialogs,
        ),
    }
}
