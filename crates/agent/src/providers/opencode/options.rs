//! What the options and the tool policy of an agent mean for OpenCode (upstream
//! `opencode/options.ts`).

use serde_json::{Value, json};

use super::super::manifest::AUTO_ACCEPT;
use super::super::session::ProviderLaunchSpec;
use super::{HTTP_TIMEOUT, HttpTarget, url_encode};

/// What OpenCode does without asking. It takes the last rule that matches.
#[derive(Debug, PartialEq)]
pub(super) struct Rule {
    pub(super) permission: String,
    pub(super) pattern: String,
    pub(super) action: String,
}

/// The rules for a new session. `tool_name` names a tool of an MCP server.
pub(super) fn permission_rules(
    spec: &ProviderLaunchSpec,
    tool_name: impl Fn(&str, &str) -> String,
) -> Vec<Rule> {
    let rule = |permission: &str, pattern: &str, action: &Value| {
        Some(Rule {
            permission: permission.to_owned(),
            pattern: pattern.to_owned(),
            action: action.as_str()?.to_owned(),
        })
    };
    let mut rules = Vec::new();
    match spec.provider_options.get("permission") {
        Some(Value::Object(permissions)) => {
            for (name, set) in permissions {
                match set {
                    Value::Object(patterns) => {
                        let own = patterns.iter();
                        rules.extend(own.filter_map(|(pattern, set)| rule(name, pattern, set)));
                    }
                    set => rules.extend(rule(name, "*", set)),
                }
            }
        }
        Some(set) => rules.extend(rule("*", "*", set)),
        None => {}
    }
    let policy = spec.tool_policy.as_ref();
    let granted = policy.and_then(|policy| policy["preapproved"].as_array());
    for tool in granted.into_iter().flatten() {
        if let (Some(server), Some(tool)) = (tool["server"].as_str(), tool["tool"].as_str()) {
            rules.extend(rule(&tool_name(server, tool), "*", &Value::from("allow")));
        }
    }
    // Rejecting a question ends the turn, so when nobody can answer, OpenCode cannot ask.
    if policy.is_some_and(|policy| policy["unmatched"] == "deny") {
        rules.extend(rule("question", "*", &Value::from("deny")));
    }
    rules
}

/// The mode that older versions of Paseo offered for what [`AUTO_ACCEPT`] does now.
const FULL_ACCESS: &str = "full-access";

/// Reads the mode of an older version. Returns whether it was one.
pub fn read_legacy_mode<O>(mode: &mut Option<String>, options: &mut O) -> bool
where
    O: Extend<(String, Value)>,
{
    if mode.as_deref().map(str::trim) != Some(FULL_ACCESS) {
        return false;
    }
    *mode = Some("build".to_owned());
    options.extend([(AUTO_ACCEPT.to_owned(), Value::Bool(true))]);
    true
}

/// The rules as OpenCode 1 takes them.
pub(super) fn to_v1(rules: Vec<Rule>) -> Vec<Value> {
    let rules = rules.into_iter().map(|rule| {
        json!({"permission": rule.permission, "pattern": rule.pattern, "action": rule.action})
    });
    rules.collect()
}

/// Makes the rules of an OpenCode 1 session those of the agent `mode` and then `own`.
///
/// OpenCode only ever adds rules to a session, and the last one that matches wins. So what the
/// session still has from before is covered by the rules of the agent.
pub(super) async fn sync_rules(
    target: &HttpTarget,
    session: &Value,
    cwd: &str,
    mode: Option<&str>,
    own: &[Value],
) -> Result<(), String> {
    let stored = session["permission"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if stored.is_empty() && own.is_empty() {
        return Ok(());
    }
    let directory = url_encode(cwd);
    let get = async |path: &str| {
        let path = format!("{path}?directory={directory}");
        target.request_json("GET", &path, None, HTTP_TIMEOUT).await
    };
    let mut rules = Vec::new();
    if !stored.is_empty() {
        let agents = get("/agent").await?;
        let agents = agents.as_array().map_or(&[][..], Vec::as_slice);
        let named = |name: &str| agents.iter().find(|agent| agent["name"] == name);
        let agent = match mode
            .map(str::trim)
            .filter(|mode| !matches!(*mode, "" | "default"))
        {
            Some(mode) => named(mode),
            None => match get("/config").await?["default_agent"].as_str() {
                Some(name) if !name.trim().is_empty() => named(name.trim()),
                _ => None,
            },
        };
        let defaults = agent.or_else(|| named("build"));
        let defaults = defaults.and_then(|agent| agent["permission"].as_array());
        rules.extend(defaults.into_iter().flatten().map(essence));
        if rules.is_empty() {
            return Err("OpenCode did not report the permission rules of its agent".to_owned());
        }
    }
    rules.extend(own.iter().cloned());
    let covered = stored.iter().map(essence).collect::<Vec<_>>();
    if covered.ends_with(&rules) {
        return Ok(());
    }
    let id = url_encode(session["id"].as_str().unwrap_or_default());
    let path = format!("/session/{id}?directory={directory}");
    let body = json!({ "permission": rules });
    let sent = target.request_json("PATCH", &path, Some(&body), HTTP_TIMEOUT);
    sent.await.map(|_| ())
}

/// The fields of a rule that matter.
fn essence(rule: &Value) -> Value {
    json!({"permission": rule["permission"], "pattern": rule["pattern"], "action": rule["action"]})
}
