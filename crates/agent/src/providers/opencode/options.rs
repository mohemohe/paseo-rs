//! What the options and the tool policy of an agent mean for OpenCode (upstream
//! `opencode/options.ts`).

use std::collections::BTreeMap;

use serde_json::Value;

use super::super::session::ProviderLaunchSpec;

pub(super) const AUTO_ACCEPT: &str = "auto_accept";

/// What OpenCode does without asking. It takes the last rule that matches.
#[derive(Debug, PartialEq)]
pub(super) struct Rule {
    pub(super) permission: String,
    pub(super) pattern: String,
    pub(super) action: String,
}

pub(super) fn auto_accept(options: &BTreeMap<String, Value>) -> bool {
    options.get(AUTO_ACCEPT) == Some(&Value::Bool(true))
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
