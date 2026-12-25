//! The options that Claude, Codex and OpenCode take (upstream `validateProviderOptions` with
//! each provider's `options.ts`). Upstream describes them with zod, whose words the issues keep.

use paseo_agent::providers::ProviderKind;
use paseo_agent::{ClaudeError, ClaudeSessionOptions};
use paseo_protocol::{HubExecutionAgentCreateError, HubExecutionIssue, ProviderOptions};
use serde_json::{Map, Value};

/// What a value has to look like.
enum Shape {
    Bool,
    Text,
    PositiveInt,
    TextOrNull,
    Choice(&'static [&'static str]),
    List(&'static Shape),
    /// An object with any keys.
    Map(&'static Shape),
    /// An object with only these keys, which may all be missing except a [`Shape::Required`].
    Object(&'static [(&'static str, Shape)]),
    Required(&'static Shape),
    AnyOf(&'static [Shape]),
}

use Shape::{AnyOf, Bool, Choice, List, Map as MapOf, Object, PositiveInt, Text};

const TEXTS: Shape = List(&Text);

const CLAUDE_NETWORK: Shape = Object(&[
    ("allowedDomains", TEXTS),
    ("deniedDomains", TEXTS),
    ("strictAllowlist", Bool),
    ("allowManagedDomainsOnly", Bool),
    ("allowUnixSockets", TEXTS),
    ("allowAllUnixSockets", Bool),
    ("allowLocalBinding", Bool),
    ("allowMachLookup", TEXTS),
    ("httpProxyPort", PositiveInt),
    ("socksProxyPort", PositiveInt),
    (
        "tlsTerminate",
        Object(&[("caCertPath", Text), ("caKeyPath", Text)]),
    ),
]);

const CLAUDE_FILESYSTEM: Shape = Object(&[
    ("allowWrite", TEXTS),
    ("denyWrite", TEXTS),
    ("denyRead", TEXTS),
    ("allowRead", TEXTS),
    ("allowManagedReadPathsOnly", Bool),
    ("disabled", Bool),
]);

const CLAUDE: Shape = Object(&[
    ("fast_mode", Bool),
    ("ultracode", Bool),
    ("allowedTools", TEXTS),
    ("disallowedTools", TEXTS),
    ("additionalDirectories", TEXTS),
    ("extraArgs", MapOf(&Shape::TextOrNull)),
    (
        "sandbox",
        Object(&[
            ("enabled", Bool),
            ("failIfUnavailable", Bool),
            ("autoAllowBashIfSandboxed", Bool),
            ("excludedCommands", TEXTS),
            ("allowUnsandboxedCommands", Bool),
            ("network", CLAUDE_NETWORK),
            ("filesystem", CLAUDE_FILESYSTEM),
            ("ignoreViolations", MapOf(&TEXTS)),
            ("enableWeakerNestedSandbox", Bool),
            (
                "ripgrep",
                Object(&[("command", Shape::Required(&Text)), ("args", TEXTS)]),
            ),
        ]),
    ),
    (
        "settings",
        Object(&[
            (
                "permissions",
                Object(&[("allow", TEXTS), ("ask", TEXTS), ("deny", TEXTS)]),
            ),
            (
                "sandbox",
                Object(&[
                    ("enabled", Bool),
                    ("failIfUnavailable", Bool),
                    ("autoAllowBashIfSandboxed", Bool),
                    ("excludedCommands", TEXTS),
                    ("allowUnsandboxedCommands", Bool),
                    ("network", CLAUDE_NETWORK),
                    ("filesystem", CLAUDE_FILESYSTEM),
                ]),
            ),
        ]),
    ),
]);

const CODEX_ACCESS: Shape = MapOf(&Choice(&["allow", "deny"]));

const CODEX: Shape = Object(&[
    ("service_tier", Text),
    ("plan_mode", Bool),
    (
        "approval_policy",
        AnyOf(&[
            Choice(&["untrusted", "on-request", "never"]),
            Object(&[(
                "granular",
                Shape::Required(&Object(&[
                    ("sandbox_approval", Bool),
                    ("rules", Bool),
                    ("mcp_elicitations", Bool),
                    ("request_permissions", Bool),
                    ("skill_approval", Bool),
                ])),
            )]),
        ]),
    ),
    (
        "sandbox_mode",
        Choice(&["read-only", "workspace-write", "danger-full-access"]),
    ),
    (
        "sandbox_workspace_write",
        Object(&[
            ("writable_roots", TEXTS),
            ("network_access", Bool),
            ("exclude_slash_tmp", Bool),
            ("exclude_tmpdir_env_var", Bool),
        ]),
    ),
    (
        "web_search",
        Choice(&["disabled", "cached", "indexed", "live"]),
    ),
    (
        "features",
        Object(&[
            (
                "network_proxy",
                AnyOf(&[
                    Bool,
                    Object(&[
                        ("enabled", Bool),
                        ("proxy_url", Text),
                        ("socks_url", Text),
                        ("enable_socks5", Bool),
                        ("enable_socks5_udp", Bool),
                        ("allow_local_binding", Bool),
                        ("allow_upstream_proxy", Bool),
                        ("dangerously_allow_all_unix_sockets", Bool),
                        ("dangerously_allow_non_loopback_proxy", Bool),
                        ("domains", CODEX_ACCESS),
                        ("unix_sockets", CODEX_ACCESS),
                    ]),
                ]),
            ),
            ("multi_agent_v2", Bool),
        ]),
    ),
]);

const OPENCODE_ACTION: Shape = Choice(&["ask", "allow", "deny"]);
const OPENCODE_RULE: Shape = AnyOf(&[OPENCODE_ACTION, MapOf(&OPENCODE_ACTION)]);

const OPENCODE: Shape = Object(&[
    ("auto_accept", Bool),
    (
        "permission",
        AnyOf(&[
            OPENCODE_ACTION,
            Object(&[
                ("read", OPENCODE_RULE),
                ("edit", OPENCODE_RULE),
                ("glob", OPENCODE_RULE),
                ("grep", OPENCODE_RULE),
                ("list", OPENCODE_RULE),
                ("bash", OPENCODE_RULE),
                ("task", OPENCODE_RULE),
                ("external_directory", OPENCODE_RULE),
                ("todowrite", OPENCODE_ACTION),
                ("question", OPENCODE_ACTION),
                ("webfetch", OPENCODE_ACTION),
                ("websearch", OPENCODE_ACTION),
                ("codesearch", OPENCODE_ACTION),
                ("repo_clone", OPENCODE_RULE),
                ("repo_overview", OPENCODE_RULE),
                ("lsp", OPENCODE_RULE),
                ("doom_loop", OPENCODE_ACTION),
                ("skill", OPENCODE_RULE),
            ]),
        ]),
    ),
]);

/// Options that a provider does not take.
#[derive(Debug, PartialEq)]
pub(crate) struct InvalidOptions {
    provider: &'static str,
    issues: Vec<HubExecutionIssue>,
}

impl std::fmt::Display for InvalidOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid providerOptions for '{}': ", self.provider)?;
        for (index, issue) in self.issues.iter().enumerate() {
            let separator = if index == 0 { "" } else { "; " };
            write!(f, "{separator}{}: {}", path(&issue.path), issue.message)?;
        }
        Ok(())
    }
}

impl From<InvalidOptions> for String {
    fn from(error: InvalidOptions) -> Self {
        error.to_string()
    }
}

impl From<InvalidOptions> for HubExecutionAgentCreateError {
    fn from(error: InvalidOptions) -> Self {
        Self::ProviderOptionsInvalid {
            provider: error.provider.to_owned(),
            message: error.to_string(),
            issues: error.issues,
        }
    }
}

/// Upstream `formatProviderOptionPath`.
fn path(segments: &[Value]) -> String {
    let mut path = "providerOptions".to_owned();
    for segment in segments {
        let name = segment.as_str().filter(|name| {
            !name.starts_with(|c: char| c.is_ascii_digit())
                && !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
        });
        match name {
            Some(name) => path.extend([".", name]),
            None => path.push_str(&format!("[{segment}]")),
        }
    }
    path
}

fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn quoted<'a>(names: impl IntoIterator<Item = &'a str>, separator: &str) -> String {
    let names = names.into_iter().map(|name| format!("\"{name}\""));
    names.collect::<Vec<_>>().join(separator)
}

struct Check {
    path: Vec<Value>,
    issues: Vec<HubExecutionIssue>,
}

impl Check {
    fn issue(&mut self, message: String) {
        let path = self.path.clone();
        self.issues.push(HubExecutionIssue { path, message });
    }

    fn expect(&mut self, matches: bool, expected: &str, value: Option<&Value>) {
        if !matches {
            let received = received(value);
            self.issue(format!(
                "Invalid input: expected {expected}, received {received}"
            ));
        }
    }

    fn at(&mut self, segment: Value, shape: &Shape, value: Option<&Value>) {
        self.path.push(segment);
        self.value(shape, value);
        self.path.pop();
    }

    fn value(&mut self, shape: &Shape, value: Option<&Value>) {
        match shape {
            Bool => self.expect(value.is_some_and(Value::is_boolean), "boolean", value),
            Text => self.expect(value.is_some_and(Value::is_string), "string", value),
            Shape::TextOrNull => {
                let matches = value.is_some_and(|value| value.is_string() || value.is_null());
                self.expect(matches, "string", value);
            }
            PositiveInt => match value.and_then(Value::as_f64) {
                None => self.expect(false, "number", value),
                // JavaScript has no exact integers beyond this.
                Some(number)
                    if number.fract() != 0.0 || number.abs() >= 9_007_199_254_740_992.0 =>
                {
                    self.expect(false, "int", value);
                }
                Some(number) if number <= 0.0 => {
                    self.issue("Too small: expected number to be >0".to_owned());
                }
                Some(_) => {}
            },
            Choice(choices) => {
                let chosen = value.and_then(Value::as_str);
                if !chosen.is_some_and(|chosen| choices.contains(&chosen)) {
                    let choices = quoted(choices.iter().copied(), "|");
                    self.issue(format!("Invalid option: expected one of {choices}"));
                }
            }
            List(item) => match value {
                Some(Value::Array(items)) => {
                    for (index, value) in items.iter().enumerate() {
                        self.at(index.into(), item, Some(value));
                    }
                }
                _ => self.expect(false, "array", value),
            },
            MapOf(item) => match value {
                Some(Value::Object(items)) => {
                    for (key, value) in items {
                        self.at(key.as_str().into(), item, Some(value));
                    }
                }
                _ => self.expect(false, "record", value),
            },
            Object(fields) => match value {
                Some(Value::Object(items)) => self.object(fields, items),
                _ => self.expect(false, "object", value),
            },
            Shape::Required(shape) => self.value(shape, value),
            AnyOf(shapes) => {
                let before = self.issues.len();
                for shape in *shapes {
                    let tried = self.issues.len();
                    self.value(shape, value);
                    if self.issues.len() == tried {
                        self.issues.truncate(before);
                        return;
                    }
                }
            }
        }
    }

    fn object(&mut self, fields: &[(&str, Shape)], items: &Map<String, Value>) {
        for (key, shape) in fields {
            let value = items.get(*key);
            if value.is_some() || matches!(shape, Shape::Required(_)) {
                self.at((*key).into(), shape, value);
            }
        }
        let known = |key: &str| fields.iter().any(|(field, _)| *field == key);
        let unknown: Vec<&str> = items.keys().map(String::as_str).collect();
        let unknown: Vec<&str> = unknown.into_iter().filter(|key| !known(key)).collect();
        if !unknown.is_empty() {
            let plural = if unknown.len() > 1 { "s" } else { "" };
            let keys = quoted(unknown, ", ");
            self.issue(format!("Unrecognized key{plural}: {keys}"));
        }
    }
}

/// The options of a provider, and those among them that a running session can change.
fn schema(kind: ProviderKind) -> Option<(Shape, &'static [&'static str])> {
    Some(match kind {
        ProviderKind::Claude => (CLAUDE, &["fast_mode", "ultracode"]),
        ProviderKind::Codex => (CODEX, &["service_tier", "plan_mode"]),
        ProviderKind::OpenCode => (OPENCODE, &["auto_accept"]),
        _ => return None,
    })
}

/// Whether an agent of a provider of this kind can start with these options.
pub(super) fn check(kind: ProviderKind, options: &ProviderOptions) -> Result<(), InvalidOptions> {
    let Some((shape, _)) = schema(kind) else {
        return Ok(());
    };
    let mut check = Check {
        path: Vec::new(),
        issues: Vec::new(),
    };
    let options = options.clone().into_iter().collect();
    let options = Value::Object(options);
    check.value(&shape, Some(&options));
    if kind == ProviderKind::Claude
        && let Some(flags) = options.get("extraArgs").and_then(Value::as_object)
    {
        for flag in flags.keys() {
            let message = match ClaudeSessionOptions::validate_extra_arg(flag) {
                Ok(()) => continue,
                Err(ClaudeError::Unsupported { reason, .. }) => reason,
                Err(error) => error.to_string(),
            };
            check.path = vec!["extraArgs".into(), flag.as_str().into()];
            check.issue(message);
        }
    }
    finish(kind, check.issues)
}

/// Whether a running session can take the patch (upstream `assertChangesAreLive`). A value that
/// the session already has is no change.
pub(super) fn check_live(
    kind: ProviderKind,
    patch: &ProviderOptions,
    current: &ProviderOptions,
) -> Result<(), InvalidOptions> {
    let Some((_, live)) = schema(kind) else {
        return Ok(());
    };
    let fixed = patch.iter().filter(|(key, value)| {
        !live.contains(&key.as_str()) && current.get(*key).unwrap_or(&Value::Null) != *value
    });
    let message = "cannot change on a running session; it applies when the agent is opened";
    let issues = fixed.map(|(key, _)| HubExecutionIssue {
        path: vec![key.as_str().into()],
        message: message.to_owned(),
    });
    finish(kind, issues.collect())
}

fn finish(kind: ProviderKind, issues: Vec<HubExecutionIssue>) -> Result<(), InvalidOptions> {
    if issues.is_empty() {
        return Ok(());
    }
    Err(InvalidOptions {
        provider: kind.as_str(),
        issues,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn error(kind: ProviderKind, options: Value) -> String {
        let options = serde_json::from_value(options).unwrap();
        check(kind, &options).unwrap_err().to_string()
    }

    fn accepts(kind: ProviderKind, options: Value) {
        check(kind, &serde_json::from_value(options).unwrap()).unwrap();
    }

    #[test]
    fn accepts_what_upstream_does() {
        accepts(
            ProviderKind::Codex,
            json!({
                "approval_policy": {"granular": {"rules": true}},
                "sandbox_mode": "workspace-write",
                "sandbox_workspace_write": {"writable_roots": ["/tmp"], "network_access": false},
                "web_search": "disabled",
                "features": {"network_proxy": {"enabled": true, "domains": {"*": "deny"}}},
            }),
        );
        accepts(
            ProviderKind::Claude,
            json!({
                "fast_mode": true,
                "extraArgs": {"chrome": null, "max-turns": "2"},
                "sandbox": {
                    "ignoreViolations": {"*": ["/tmp/*"]},
                    "ripgrep": {"command": "rg", "args": ["-L"]},
                    "network": {"httpProxyPort": 8080},
                },
                "settings": {
                    "permissions": {"allow": ["Read"], "ask": [], "deny": ["Write"]},
                    "sandbox": {"network": {"tlsTerminate": {"caCertPath": "cert"}}},
                },
            }),
        );
        accepts(
            ProviderKind::OpenCode,
            json!({"permission": {"bash": {"*": "ask", "git status": "allow"}, "lsp": "deny"}}),
        );
        accepts(ProviderKind::OpenCode, json!({"permission": "ask"}));
        // The others check their own options as they start.
        accepts(ProviderKind::Plugin, json!({"anything": 1}));
    }

    #[test]
    fn names_what_is_wrong_and_where() {
        assert_eq!(
            error(
                ProviderKind::Codex,
                json!({"sandbox_workspace_write": {"writable_roots": ["/tmp", 42]}, "x": 1, "y": 2}),
            ),
            "Invalid providerOptions for 'codex': \
             providerOptions.sandbox_workspace_write.writable_roots[1]: \
             Invalid input: expected string, received number; \
             providerOptions: Unrecognized keys: \"x\", \"y\""
        );
        assert_eq!(
            error(
                ProviderKind::OpenCode,
                json!({"permission": {"bash": {"git status": "sometimes"}}}),
            ),
            "Invalid providerOptions for 'opencode': \
             providerOptions.permission: \
             Invalid option: expected one of \"ask\"|\"allow\"|\"deny\"; \
             providerOptions.permission.bash: \
             Invalid option: expected one of \"ask\"|\"allow\"|\"deny\"; \
             providerOptions.permission.bash[\"git status\"]: \
             Invalid option: expected one of \"ask\"|\"allow\"|\"deny\""
        );
        for (options, expected) in [
            (
                json!({"fast_mode": null}),
                "providerOptions.fast_mode: Invalid input: expected boolean, received null",
            ),
            (
                json!({"extraArgs": ["--chrome"]}),
                "providerOptions.extraArgs: Invalid input: expected record, received array",
            ),
            (
                json!({"extraArgs": {"resume": null}}),
                "providerOptions.extraArgs.resume: \"resume\": flag is reserved by the Claude launcher",
            ),
            (
                json!({"sandbox": {"ripgrep": {}}}),
                "sandbox.ripgrep.command: Invalid input: expected string, received undefined",
            ),
            (
                json!({"sandbox": {"network": {"httpProxyPort": 0}}}),
                "sandbox.network.httpProxyPort: Too small: expected number to be >0",
            ),
            (
                json!({"settings": {"sandbox": {"network": {"socksProxyPort": 1.5}}}}),
                "network.socksProxyPort: Invalid input: expected int, received number",
            ),
            (
                json!({"settings": {"sandbox": {"ripgrep": {"command": "rg"}}}}),
                "providerOptions.settings.sandbox: Unrecognized key: \"ripgrep\"",
            ),
        ] {
            let error = error(ProviderKind::Claude, options);
            assert!(error.ends_with(expected), "{error}");
        }
    }

    #[test]
    fn a_running_session_keeps_what_it_started_with() {
        let options = |value: Value| -> ProviderOptions { serde_json::from_value(value).unwrap() };
        let current = options(json!({"sandbox_mode": "read-only"}));
        let live = |patch| check_live(ProviderKind::Codex, &options(patch), &current);
        live(json!({"plan_mode": true, "sandbox_mode": "read-only", "web_search": null})).unwrap();
        assert_eq!(
            live(json!({"sandbox_mode": "danger-full-access"}))
                .unwrap_err()
                .to_string(),
            "Invalid providerOptions for 'codex': providerOptions.sandbox_mode: \
             cannot change on a running session; it applies when the agent is opened"
        );
    }
}
