use crate::error::ClaudeError;
use crate::wire::{CLAUDE_AGENT_SDK_VERSION, FIXED_STREAMING_ARGV_PREFIX, JsonMap};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Claude permission modes the provider can launch with or switch to.
///
/// `bypassPermissions` is deliberately absent: upstream Paseo launches every
/// Claude query with `--allow-dangerously-skip-permissions` so a later
/// `set_permission_mode("bypassPermissions")` works, but paseo-rs keeps its
/// documented policy of never enabling bypass (docs/known-limitations.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudePermissionMode {
    Default,
    AcceptEdits,
    Plan,
    DontAsk,
    Auto,
}

impl ClaudePermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::Auto => "auto",
        }
    }

    /// Parse a wire mode id. `bypassPermissions` is refused with a structured
    /// error instead of being treated as unknown.
    pub fn parse(mode: &str) -> Result<Self, ClaudeError> {
        match mode {
            "default" => Ok(Self::Default),
            "acceptEdits" => Ok(Self::AcceptEdits),
            "plan" => Ok(Self::Plan),
            "dontAsk" => Ok(Self::DontAsk),
            "auto" => Ok(Self::Auto),
            "bypassPermissions" => Err(ClaudeError::Unsupported {
                feature: "bypassPermissions",
                reason: "the provider never enables bypassPermissions".to_string(),
            }),
            other => Err(ClaudeError::InvalidState {
                expected: "a Claude permission mode (default, acceptEdits, plan, dontAsk, auto)",
                actual: other.to_string(),
            }),
        }
    }
}

/// Claude Code effort levels (SDK `EffortLevel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ClaudeEffortLevel {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ClaudeEffortLevel {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == value)
    }
}

/// SDK `ThinkingAdaptive.display`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeThinkingDisplay {
    Summarized,
    Omitted,
}

impl ClaudeThinkingDisplay {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::Omitted => "omitted",
        }
    }
}

/// The SDK `thinking` option forms upstream Paseo uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeThinkingConfig {
    /// `{type:"adaptive", display?}` → `--thinking=adaptive [--thinking-display=<display>]`.
    Adaptive {
        display: Option<ClaudeThinkingDisplay>,
    },
    /// `{type:"disabled"}` → `--thinking=disabled`.
    Disabled,
}

/// Session-scoped flag settings (`--settings <json>` at launch, or the
/// `apply_flag_settings` control request on a live process). Only the keys
/// upstream Paseo sends for Claude are modelled; `None` omits the key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClaudeFlagSettings {
    pub effort_level: Option<ClaudeEffortLevel>,
    pub fast_mode: Option<bool>,
    pub ultracode: Option<bool>,
}

impl ClaudeFlagSettings {
    pub fn is_empty(&self) -> bool {
        self.effort_level.is_none() && self.fast_mode.is_none() && self.ultracode.is_none()
    }

    /// The settings object as Claude Code receives it (`effortLevel`,
    /// `fastMode`, `ultracode`).
    pub fn to_json_map(&self) -> JsonMap {
        let mut map = JsonMap::new();
        if let Some(effort) = self.effort_level {
            map.insert(
                "effortLevel".to_string(),
                Value::String(effort.as_str().to_string()),
            );
        }
        if let Some(fast_mode) = self.fast_mode {
            map.insert("fastMode".to_string(), Value::Bool(fast_mode));
        }
        if let Some(ultracode) = self.ultracode {
            map.insert("ultracode".to_string(), Value::Bool(ultracode));
        }
        map
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ClaudeSessionSelection {
    #[default]
    New,
    FreshWithId(String),
    Resume(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeSessionOptions {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub permission_mode: Option<ClaudePermissionMode>,
    /// SDK `thinking` option (`--thinking=…`, `--thinking-display=…`).
    pub thinking: Option<ClaudeThinkingConfig>,
    /// SDK `effort` option (`--effort=…`).
    pub effort: Option<ClaudeEffortLevel>,
    /// SDK `settings` option, serialized as `--settings <json>` when non-empty.
    pub settings: ClaudeFlagSettings,
    pub include_partial_messages: bool,
    pub session: ClaudeSessionSelection,
    /// Environment additions/overrides. The child otherwise inherits this process's environment.
    pub env: BTreeMap<String, String>,
}

impl Default for ClaudeSessionOptions {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            model: None,
            permission_mode: None,
            thinking: None,
            effort: None,
            settings: ClaudeFlagSettings::default(),
            include_partial_messages: false,
            session: ClaudeSessionSelection::New,
            env: BTreeMap::new(),
        }
    }
}

/// Pure, shell-free spawn description. Tests can inspect it without exposing a child process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCliLauncher {
    program: PathBuf,
}

impl ClaudeCliLauncher {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    pub fn program(&self) -> &PathBuf {
        &self.program
    }

    /// Build argv in the order and encoding of Claude Agent SDK 0.3.326's
    /// `ProcessTransport.initialize`: option flags use its `--flag=value`
    /// encoder, and `settings` is appended last through the extra-args encoder
    /// (`--settings <json>`).
    pub fn build_spec(
        &self,
        options: &ClaudeSessionOptions,
    ) -> Result<ClaudeCommandSpec, ClaudeError> {
        if self.program.as_os_str().is_empty() {
            return Err(ClaudeError::ExecutableNotFound {
                program: String::new(),
            });
        }

        let mut args = FIXED_STREAMING_ARGV_PREFIX
            .iter()
            .map(|value| (*value).to_string())
            .collect::<Vec<_>>();

        match options.thinking {
            Some(ClaudeThinkingConfig::Adaptive { display }) => {
                args.push(joined_flag("--thinking", "adaptive"));
                if let Some(display) = display {
                    args.push(joined_flag("--thinking-display", display.as_str()));
                }
            }
            Some(ClaudeThinkingConfig::Disabled) => {
                args.push(joined_flag("--thinking", "disabled"));
            }
            None => {}
        }
        if let Some(effort) = options.effort {
            args.push(joined_flag("--effort", effort.as_str()));
        }
        if let Some(model) = &options.model {
            args.push(joined_flag("--model", model));
        }
        args.push("--permission-prompt-tool=stdio".to_string());
        if let ClaudeSessionSelection::Resume(session_id) = &options.session {
            args.push(joined_flag("--resume", session_id));
        }
        if let Some(mode) = options.permission_mode {
            args.push(joined_flag("--permission-mode", mode.as_str()));
        }
        if options.include_partial_messages {
            args.push("--include-partial-messages".to_string());
        }
        if let ClaudeSessionSelection::FreshWithId(session_id) = &options.session {
            args.push(joined_flag("--session-id", session_id));
        }
        if !options.settings.is_empty() {
            let settings = serde_json::to_string(&Value::Object(options.settings.to_json_map()))
                .map_err(|error| ClaudeError::InvalidState {
                    expected: "serializable Claude flag settings",
                    actual: error.to_string(),
                })?;
            push_extra_arg(&mut args, "--settings", &settings);
        }

        if args.iter().any(|arg| {
            arg == "--dangerously-skip-permissions" || arg == "--allow-dangerously-skip-permissions"
        }) {
            return Err(ClaudeError::Unsupported {
                feature: "bypassPermissions",
                reason: "the provider never enables bypassPermissions implicitly".to_string(),
            });
        }

        let mut env = BTreeMap::new();
        env.insert(
            "CLAUDE_AGENT_SDK_VERSION".to_string(),
            CLAUDE_AGENT_SDK_VERSION.to_string(),
        );
        env.extend(options.env.clone());

        Ok(ClaudeCommandSpec {
            program: self.program.clone(),
            args,
            cwd: options.cwd.clone(),
            env,
        })
    }
}

/// SDK option encoder (`rt` in sdk.mjs 0.3.326): always one argv item.
fn joined_flag(flag: &str, value: &str) -> String {
    format!("{flag}={value}")
}

/// SDK extra-args encoder (`eb` in sdk.mjs 0.3.326): values longer than one
/// character that begin with '-' are joined as `--flag=value`; other values
/// use two argv items.
fn push_extra_arg(args: &mut Vec<String>, flag: &str, value: &str) {
    if value.len() > 1 && value.starts_with('-') {
        args.push(joined_flag(flag, value));
    } else {
        args.push(flag.to_string());
        args.push(value.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(options: &ClaudeSessionOptions) -> Vec<String> {
        ClaudeCliLauncher::new("/bin/claude")
            .build_spec(options)
            .expect("spec")
            .args
    }

    #[test]
    fn sdk_option_flags_use_joined_encoding_in_sdk_order() {
        let options = ClaudeSessionOptions {
            cwd: PathBuf::from("/tmp"),
            model: Some("claude-opus-5-5".to_string()),
            permission_mode: Some(ClaudePermissionMode::Auto),
            thinking: Some(ClaudeThinkingConfig::Adaptive {
                display: Some(ClaudeThinkingDisplay::Summarized),
            }),
            effort: Some(ClaudeEffortLevel::High),
            settings: ClaudeFlagSettings {
                effort_level: None,
                fast_mode: Some(true),
                ultracode: Some(false),
            },
            include_partial_messages: true,
            session: ClaudeSessionSelection::Resume("session-1".to_string()),
            env: BTreeMap::new(),
        };
        assert_eq!(
            spec(&options),
            vec![
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--thinking=adaptive",
                "--thinking-display=summarized",
                "--effort=high",
                "--model=claude-opus-5-5",
                "--permission-prompt-tool=stdio",
                "--resume=session-1",
                "--permission-mode=auto",
                "--include-partial-messages",
                "--settings",
                "{\"fastMode\":true,\"ultracode\":false}",
            ]
        );
    }

    #[test]
    fn disabled_thinking_has_no_display_and_fresh_session_id_follows_partial_flag() {
        let options = ClaudeSessionOptions {
            cwd: PathBuf::from("/tmp"),
            thinking: Some(ClaudeThinkingConfig::Disabled),
            include_partial_messages: true,
            session: ClaudeSessionSelection::FreshWithId("fresh".to_string()),
            ..ClaudeSessionOptions::default()
        };
        let args = spec(&options);
        assert_eq!(args[5], "--thinking=disabled");
        assert!(!args.iter().any(|arg| arg.starts_with("--thinking-display")));
        assert!(!args.iter().any(|arg| arg.starts_with("--effort")));
        assert!(!args.iter().any(|arg| arg == "--settings"));
        let partial = args
            .iter()
            .position(|arg| arg == "--include-partial-messages")
            .expect("partial flag");
        assert_eq!(args[partial + 1], "--session-id=fresh");
    }

    #[test]
    fn dash_leading_values_stay_joined() {
        let options = ClaudeSessionOptions {
            cwd: PathBuf::from("/tmp"),
            model: Some("-weird".to_string()),
            ..ClaudeSessionOptions::default()
        };
        assert!(spec(&options).iter().any(|arg| arg == "--model=-weird"));
        let mut args = Vec::new();
        push_extra_arg(&mut args, "--settings", "-x");
        assert_eq!(args, vec!["--settings=-x"]);
        let mut args = Vec::new();
        push_extra_arg(&mut args, "--settings", "-");
        assert_eq!(args, vec!["--settings", "-"]);
    }

    #[test]
    fn permission_mode_parse_refuses_bypass() {
        assert_eq!(
            ClaudePermissionMode::parse("auto").expect("auto"),
            ClaudePermissionMode::Auto
        );
        assert!(matches!(
            ClaudePermissionMode::parse("bypassPermissions"),
            Err(ClaudeError::Unsupported {
                feature: "bypassPermissions",
                ..
            })
        ));
        assert!(matches!(
            ClaudePermissionMode::parse("yolo"),
            Err(ClaudeError::InvalidState { .. })
        ));
    }

    #[test]
    fn flag_settings_serialize_only_present_keys() {
        assert!(ClaudeFlagSettings::default().is_empty());
        let settings = ClaudeFlagSettings {
            effort_level: Some(ClaudeEffortLevel::XHigh),
            fast_mode: None,
            ultracode: Some(true),
        };
        assert_eq!(
            Value::Object(settings.to_json_map()),
            serde_json::json!({"effortLevel":"xhigh","ultracode":true})
        );
    }
}
