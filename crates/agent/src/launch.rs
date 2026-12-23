use crate::error::ClaudeError;
use crate::wire::{CLAUDE_AGENT_SDK_VERSION, FIXED_STREAMING_ARGV_PREFIX, JsonMap};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Claude permission modes the provider can launch with or switch to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudePermissionMode {
    Default,
    AcceptEdits,
    Plan,
    DontAsk,
    Auto,
    BypassPermissions,
}

impl ClaudePermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::Auto => "auto",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    /// Parse a wire mode id.
    pub fn parse(mode: &str) -> Result<Self, ClaudeError> {
        match mode {
            "default" => Ok(Self::Default),
            "acceptEdits" => Ok(Self::AcceptEdits),
            "plan" => Ok(Self::Plan),
            "dontAsk" => Ok(Self::DontAsk),
            "auto" => Ok(Self::Auto),
            "bypassPermissions" => Ok(Self::BypassPermissions),
            other => Err(ClaudeError::InvalidState {
                expected: "a Claude permission mode (default, acceptEdits, plan, dontAsk, auto, bypassPermissions)",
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
    /// Effective, schema-validated Claude provider options.
    pub provider_options: JsonMap,
    /// Native or mcp__server__tool names granted by the tool policy.
    pub preapproved_tools: Vec<String>,
    pub internal: bool,
    pub system_prompt: Option<String>,
    /// Configured MCP server names, used to read Claude's `mcp__<server>__<tool>` names.
    pub mcp_server_names: Vec<String>,
    /// Provider command arguments between the executable and the SDK flags.
    pub command_args: Vec<String>,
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
            provider_options: JsonMap::new(),
            preapproved_tools: Vec::new(),
            internal: false,
            system_prompt: None,
            mcp_server_names: Vec::new(),
            command_args: Vec::new(),
            include_partial_messages: false,
            session: ClaudeSessionSelection::New,
            env: BTreeMap::new(),
        }
    }
}

impl ClaudeSessionOptions {
    /// Keep extra arguments from changing the daemon's transport and session contract.
    pub fn validate_extra_arg(key: &str) -> Result<(), ClaudeError> {
        let reason = if key.is_empty()
            || key.starts_with('-')
            || key.contains('=')
            || key.contains(char::is_whitespace)
        {
            "expected a flag name without leading dashes, whitespace or '='"
        } else if matches!(
            key,
            "input-format"
                | "output-format"
                | "verbose"
                | "print"
                | "sdk-url"
                | "replay-user-messages"
                | "permission-prompt-tool"
                | "permission-mode"
                | "permission-prompts"
                | "dangerously-skip-permissions"
                | "allow-dangerously-skip-permissions"
                | "resume"
                | "session-id"
                | "continue"
                | "fork-session"
                | "resume-session-at"
                | "no-session-persistence"
                | "model"
                | "thinking"
                | "thinking-display"
                | "effort"
                | "include-partial-messages"
                | "allowedTools"
                | "disallowedTools"
                | "allowed-tools"
                | "disallowed-tools"
                | "add-dir"
                | "append-system-prompt"
                | "system-prompt"
        ) {
            "flag is reserved by the Claude launcher"
        } else {
            return Ok(());
        };
        Err(ClaudeError::Unsupported {
            feature: "extraArgs",
            reason: format!("{key:?}: {reason}"),
        })
    }

    fn strings(&self, key: &str) -> Vec<&str> {
        self.provider_options
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }

    fn read_cli_settings(&self, value: &str) -> Result<ParsedSettings, ClaudeError> {
        read_settings_object(value, &self.cwd)
    }

    fn push_extra_args(
        &self,
        args: &mut Vec<String>,
        command_settings: CommandSettings,
    ) -> Result<(), ClaudeError> {
        let (mut settings, mut from_file) = match command_settings {
            CommandSettings::Merged { map, from_file } => (map, from_file),
            CommandSettings::Absent | CommandSettings::Unreadable => (JsonMap::new(), false),
        };
        let mut explicit_settings = false;
        if let Some(extra) = self
            .provider_options
            .get("extraArgs")
            .and_then(Value::as_object)
        {
            for (key, value) in extra {
                Self::validate_extra_arg(key)?;
                if key == "settings" {
                    if let Some(raw) = value.as_str() {
                        let parsed = self.read_cli_settings(raw)?;
                        settings.extend(parsed.map);
                        from_file |= parsed.from_file;
                        explicit_settings = true;
                    }
                } else if let Some(value) = value.as_str() {
                    push_extra_arg(args, &format!("--{key}"), value);
                } else {
                    args.push(format!("--{key}"));
                }
            }
        }
        if let Some(provider) = self
            .provider_options
            .get("settings")
            .and_then(Value::as_object)
        {
            settings.extend(provider.clone());
            explicit_settings = true;
        }
        settings.extend(self.settings.to_json_map());
        if self.internal {
            settings.insert("disableAllHooks".into(), Value::Bool(true));
        }
        if let Some(overlay) = self
            .provider_options
            .get("sandbox")
            .and_then(Value::as_object)
        {
            let sandbox = settings
                .entry("sandbox")
                .or_insert_with(|| Value::Object(JsonMap::new()));
            merge_sandbox(sandbox, overlay, "");
        }
        if let Some(sandbox) = settings.get_mut("sandbox").and_then(Value::as_object_mut)
            && sandbox.get("enabled") == Some(&Value::Bool(true))
        {
            sandbox
                .entry("failIfUnavailable")
                .or_insert(Value::Bool(true));
        }
        if explicit_settings || !settings.is_empty() {
            emit_settings(args, settings, from_file)?;
        }
        Ok(())
    }
}

/// Emit the merged settings. File-derived settings may hold credentials that
/// were only referenced by path, so they are written to an owner-only file
/// instead of being exposed in argv. Everything else stays inline JSON.
fn emit_settings(
    args: &mut Vec<String>,
    settings: JsonMap,
    from_file: bool,
) -> Result<(), ClaudeError> {
    let json = Value::Object(settings).to_string();
    if from_file {
        let path = write_settings_file(&json)?;
        push_extra_arg(args, "--settings", &path.to_string_lossy());
    } else {
        push_extra_arg(args, "--settings", &json);
    }
    Ok(())
}

/// One `--settings` value as read from argv or provider options.
struct ParsedSettings {
    map: JsonMap,
    /// The value referenced a settings file rather than inline JSON.
    from_file: bool,
}

/// How the `--settings` values already present in configured command
/// arguments were resolved.
enum CommandSettings {
    /// The command arguments carry no `--settings`.
    Absent,
    /// Every existing `--settings` value parsed and merged in order.
    Merged { map: JsonMap, from_file: bool },
    /// One existing `--settings` value could not be read; keep it untouched.
    Unreadable,
}

/// Claude CLI accepts either a JSON object or a path to a JSON settings file
/// (expanded relative to the process cwd, `~/` relative to home).
fn read_settings_object(value: &str, cwd: &Path) -> Result<ParsedSettings, ClaudeError> {
    let value = value.trim();
    let (contents, from_file) = if value.starts_with('{') {
        (value.to_owned(), false)
    } else {
        let path = value
            .strip_prefix("~/")
            .and_then(|relative| std::env::home_dir().map(|home| home.join(relative)))
            .unwrap_or_else(|| cwd.join(value));
        let contents = std::fs::read_to_string(&path).map_err(|err| ClaudeError::InvalidState {
            expected: "readable Claude settings file",
            actual: format!("{}: {err}", path.display()),
        })?;
        (contents, true)
    };
    let map = serde_json::from_str(&contents).map_err(|err| ClaudeError::InvalidState {
        expected: "JSON object in Claude settings",
        actual: err.to_string(),
    })?;
    Ok(ParsedSettings { map, from_file })
}

/// Write merged settings to an owner-only file under a dedicated temp
/// directory and return its path. Names derive from the content hash so
/// repeated launches with the same settings reuse one file.
fn write_settings_file(contents: &str) -> Result<PathBuf, ClaudeError> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let dir = std::env::temp_dir().join("paseo-claude-settings");
    create_settings_dir(&dir).map_err(|err| ClaudeError::InvalidState {
        expected: "writable Claude settings directory",
        actual: format!("{}: {err}", dir.display()),
    })?;
    let name = settings_hash(contents);
    let path = dir.join(&name);
    let temp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || -> std::io::Result<()> {
        let mut file = create_private_file(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.flush()?;
        drop(file);
        std::fs::rename(&temp, &path)
    };
    if let Err(err) = write() {
        let _ = std::fs::remove_file(&temp);
        return Err(ClaudeError::InvalidState {
            expected: "writable Claude settings file",
            actual: format!("{}: {err}", path.display()),
        });
    }
    Ok(path)
}

fn settings_hash(contents: &str) -> String {
    // Two FNV-1a 64-bit passes give a stable 128-bit content name without
    // adding a dependency.
    let mut first: u64 = 0xcbf29ce484222325;
    let mut second: u64 = 0x84222325cbf29ce4;
    for byte in contents.bytes() {
        first ^= u64::from(byte);
        first = first.wrapping_mul(0x100000001b3);
        second = second.wrapping_mul(0x100000001b3);
        second ^= u64::from(byte);
    }
    format!("{first:016x}{second:016x}.json")
}

fn create_settings_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let file = options.open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

/// Remove every `--settings <value>` / `--settings=<value>` from configured
/// command arguments. Returns [`CommandSettings::Unreadable`] without touching
/// `args` when any value cannot be read as a JSON object or settings file.
fn take_command_settings(args: &mut Vec<String>, cwd: &Path) -> CommandSettings {
    let mut merged = JsonMap::new();
    let mut from_file = false;
    let mut indices = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--settings" {
            let Some(value) = args.get(index + 1) else {
                return CommandSettings::Unreadable;
            };
            let Ok(parsed) = read_settings_object(value, cwd) else {
                return CommandSettings::Unreadable;
            };
            merged.extend(parsed.map);
            from_file |= parsed.from_file;
            indices.extend([index, index + 1]);
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--settings=") {
            let Ok(parsed) = read_settings_object(value, cwd) else {
                return CommandSettings::Unreadable;
            };
            merged.extend(parsed.map);
            from_file |= parsed.from_file;
            indices.push(index);
        }
        index += 1;
    }
    if indices.is_empty() {
        return CommandSettings::Absent;
    }
    for index in indices.into_iter().rev() {
        args.remove(index);
    }
    CommandSettings::Merged {
        map: merged,
        from_file,
    }
}

/// Merge `generated` settings over an existing `--settings` in `command_args`
/// (later keys win) and emit `--settings` once. File-derived existing settings
/// are written to an owner-only file instead of being exposed in argv. When an
/// existing value cannot be read, keep the user's arguments untouched and
/// append the generated settings after them so CLI precedence keeps the
/// required values.
pub fn merge_command_settings(
    command_args: &[String],
    cwd: &Path,
    generated: &ClaudeFlagSettings,
) -> Result<Vec<String>, ClaudeError> {
    let generated = generated.to_json_map();
    if generated.is_empty() {
        return Ok(command_args.to_vec());
    }
    let mut args = command_args.to_vec();
    match take_command_settings(&mut args, cwd) {
        CommandSettings::Absent => emit_settings(&mut args, generated, false)?,
        CommandSettings::Merged { mut map, from_file } => {
            map.extend(generated);
            emit_settings(&mut args, map, from_file)?;
        }
        CommandSettings::Unreadable => {
            push_extra_arg(
                &mut args,
                "--settings",
                &Value::Object(generated).to_string(),
            );
        }
    }
    Ok(args)
}

// SDK sandbox settings merge recursively. Deny lists accumulate, while
// executable and certificate configurations replace their entire object.
fn merge_sandbox(base: &mut Value, overlay: &JsonMap, section: &str) {
    let Some(map) = base.as_object_mut() else {
        *base = Value::Object(overlay.clone());
        return;
    };
    if section == "filesystem"
        && !overlay.contains_key("disabled")
        && map.get("disabled") == Some(&Value::Bool(true))
    {
        map.remove("disabled");
    }
    if section == "network"
        && (overlay.contains_key("allowedDomains")
            || overlay
                .get("deniedDomains")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            || overlay.get("strictAllowlist") == Some(&Value::Bool(true)))
    {
        for port in ["httpProxyPort", "socksProxyPort"] {
            if !overlay.contains_key(port) {
                map.remove(port);
            }
        }
    }
    for (key, value) in overlay {
        let current = map.entry(key.clone()).or_insert(Value::Null);
        if let Some(nested) = value.as_object()
            && !matches!(key.as_str(), "ripgrep" | "tlsTerminate")
        {
            merge_sandbox(current, nested, key);
        } else if matches!(
            (section, key.as_str()),
            ("network", "deniedDomains") | ("filesystem", "denyRead" | "denyWrite")
        ) && let (Some(existing), Some(items)) =
            (current.as_array_mut(), value.as_array())
        {
            for item in items {
                if !existing.contains(item) {
                    existing.push(item.clone());
                }
            }
        } else {
            *current = value.clone();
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
    /// Configured MCP server names, used to read Claude's `mcp__<server>__<tool>` names.
    pub mcp_server_names: Vec<String>,
    /// An absolute executable and its arguments that start `program`, or nothing.
    pub wrap: Vec<String>,
}

impl ClaudeCommandSpec {
    /// Adds instructions after the ones the command already appends.
    pub fn append_system_prompt(&mut self, prompt: &str) {
        const FLAG: &str = "--append-system-prompt";
        let last = self.args.iter().rposition(|arg| {
            arg == FLAG
                || arg
                    .strip_prefix(FLAG)
                    .is_some_and(|rest| rest.starts_with('='))
        });
        let value = match last {
            Some(index) if self.args[index] == FLAG => self.args.get_mut(index + 1),
            Some(index) => self.args.get_mut(index),
            None => None,
        };
        match value {
            Some(value) => {
                value.push_str("\n\n");
                value.push_str(prompt);
            }
            None => push_extra_arg(&mut self.args, FLAG, prompt),
        }
    }

    pub(crate) fn selected_session(&self) -> Option<String> {
        self.args.iter().enumerate().find_map(|(i, arg)| {
            let (flag, value) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
            match flag {
                "--session-id" | "--resume" => value
                    .or_else(|| self.args.get(i + 1).map(String::as_str))
                    .map(str::to_owned),
                _ => None,
            }
        })
    }

    pub(crate) fn replace_flag(&mut self, flag: &str, value: Option<&str>) {
        let mut skip_value = false;
        self.args.retain(|arg| {
            if std::mem::take(&mut skip_value) {
                return false;
            }
            skip_value = arg == flag;
            !skip_value
                && !arg
                    .strip_prefix(flag)
                    .is_some_and(|rest| rest.starts_with('='))
        });
        if let Some(value) = value {
            self.args.push(joined_flag(flag, value));
        }
    }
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

        let mut args = options.command_args.clone();
        let command_settings = take_command_settings(&mut args, &options.cwd);
        args.extend(
            FIXED_STREAMING_ARGV_PREFIX
                .iter()
                .map(|value| (*value).to_string()),
        );
        if let Some(prompt) = &options.system_prompt {
            push_extra_arg(&mut args, "--append-system-prompt", prompt);
        }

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
        let mut allowed = options.strings("allowedTools");
        allowed.extend(options.preapproved_tools.iter().map(String::as_str));
        let mut seen = std::collections::HashSet::new();
        allowed.retain(|tool| seen.insert(*tool));
        if !allowed.is_empty() {
            args.push(joined_flag("--allowedTools", &allowed.join(",")));
        }
        let disallowed = options.strings("disallowedTools");
        if !disallowed.is_empty() {
            args.push(joined_flag("--disallowedTools", &disallowed.join(",")));
        }
        // Keep live bypass switching available across query restarts.
        args.push("--allow-dangerously-skip-permissions".to_string());
        if let Some(mode) = options.permission_mode {
            args.push(joined_flag("--permission-mode", mode.as_str()));
        }
        if options.include_partial_messages {
            args.push("--include-partial-messages".to_string());
        }
        for dir in options.strings("additionalDirectories") {
            args.push(joined_flag("--add-dir", dir));
        }
        if let ClaudeSessionSelection::FreshWithId(session_id) = &options.session {
            args.push(joined_flag("--session-id", session_id));
        }
        options.push_extra_args(&mut args, command_settings)?;

        if options.command_args.iter().any(|arg| {
            matches!(
                arg.split('=').next(),
                Some("--dangerously-skip-permissions" | "--allow-dangerously-skip-permissions")
            ) || arg == "--permission-mode=bypassPermissions"
        }) || options
            .command_args
            .windows(2)
            .any(|pair| pair == ["--permission-mode", "bypassPermissions"])
        {
            return Err(ClaudeError::Unsupported {
                feature: "bypassPermissions",
                reason: "use the permission mode instead of bypass command arguments".to_string(),
            });
        }

        let mut env = BTreeMap::new();
        env.insert(
            "CLAUDE_AGENT_SDK_VERSION".to_string(),
            CLAUDE_AGENT_SDK_VERSION.to_string(),
        );
        // SDK enableFileCheckpointing. The CLI owns checkpoint creation and restoration.
        env.insert(
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING".into(),
            "true".into(),
        );
        env.extend(options.env.clone());

        Ok(ClaudeCommandSpec {
            program: self.program.clone(),
            args,
            cwd: options.cwd.clone(),
            env,
            mcp_server_names: options.mcp_server_names.clone(),
            wrap: Vec::new(),
        })
    }

    /// Run [`Self::build_spec`] on Tokio's blocking pool so settings file reads
    /// and writes do not occupy an async worker.
    pub async fn build_spec_blocking(
        &self,
        options: &ClaudeSessionOptions,
    ) -> Result<ClaudeCommandSpec, ClaudeError> {
        let launcher = self.clone();
        let options = options.clone();
        tokio::task::spawn_blocking(move || launcher.build_spec(&options))
            .await
            .map_err(|error| {
                ClaudeError::io("build Claude launch command", std::io::Error::other(error))
            })?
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
            ..Default::default()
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
                "--allow-dangerously-skip-permissions",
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

    fn provider_options(value: Value) -> ClaudeSessionOptions {
        ClaudeSessionOptions {
            provider_options: value.as_object().unwrap().clone(),
            ..Default::default()
        }
    }

    #[test]
    fn command_prefix_tools_policy_prompt_directories_and_extra_args() {
        let mut options = provider_options(serde_json::json!({
            "allowedTools":["Read","Edit","Read"],
            "disallowedTools":["Write","Bash"],
            "additionalDirectories":["a b","c"],
            "extraArgs":{"debug":null,"foo":"-x","bar":"-","label":"two words"}
        }));
        options.command_args = vec!["wrapper.js".into(), "run".into()];
        options.preapproved_tools = vec!["Read".into(), "mcp__test__list".into(), "Glob".into()];
        options.system_prompt = Some("keep it short".into());
        let args = spec(&options);
        assert_eq!(&args[..3], ["wrapper.js", "run", "--output-format"]);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--append-system-prompt", "keep it short"])
        );
        assert!(args.contains(&"--allowedTools=Read,Edit,mcp__test__list,Glob".into()));
        assert!(args.contains(&"--disallowedTools=Write,Bash".into()));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--add-dir=a b", "--add-dir=c"])
        );
        assert!(args.contains(&"--debug".into()));
        assert!(args.contains(&"--foo=-x".into()));
        assert!(args.windows(2).any(|pair| pair == ["--bar", "-"]));
        assert!(args.windows(2).any(|pair| pair == ["--label", "two words"]));
        assert_eq!(
            spec(&provider_options(serde_json::json!({
                "allowedTools":[],"disallowedTools":[],"additionalDirectories":[]
            }))),
            spec(&Default::default())
        );
    }

    fn settings(options: &ClaudeSessionOptions) -> Value {
        let args = spec(options);
        assert_eq!(args.iter().filter(|arg| *arg == "--settings").count(), 1);
        assert_eq!(args[args.len() - 2], "--settings");
        serde_json::from_str(args.last().unwrap()).unwrap()
    }

    #[test]
    fn merges_command_arg_settings_once_and_keeps_unreadable_values() {
        let mut options = ClaudeSessionOptions {
            cwd: PathBuf::from("/tmp"),
            command_args: vec!["--settings".into(), r#"{"a":1}"#.into()],
            settings: ClaudeFlagSettings {
                effort_level: None,
                fast_mode: Some(false),
                ultracode: None,
            },
            ..Default::default()
        };
        let args = spec(&options);
        assert_eq!(args.iter().filter(|arg| *arg == "--settings").count(), 1);
        assert_eq!(args[args.len() - 2], "--settings");
        let merged: Value = serde_json::from_str(args.last().unwrap()).unwrap();
        assert_eq!(merged, serde_json::json!({"a":1,"fastMode":false}));

        options.command_args = vec!["--settings".into(), "missing-settings.json".into()];
        options.internal = true;
        let args = spec(&options);
        assert_eq!(args.iter().filter(|arg| *arg == "--settings").count(), 2);
        let user = args
            .windows(2)
            .position(|pair| pair == ["--settings", "missing-settings.json"])
            .expect("user settings kept");
        assert_eq!(args[args.len() - 2], "--settings");
        assert!(args.len() - 2 > user);
        let generated: Value = serde_json::from_str(args.last().unwrap()).unwrap();
        assert_eq!(
            generated,
            serde_json::json!({"fastMode":false,"disableAllHooks":true})
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_form_command_settings_are_written_to_a_private_file() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let user_settings = temp.path().join("user-settings.json");
        std::fs::write(
            &user_settings,
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"secret"},"a":1}"#,
        )
        .unwrap();
        let options = ClaudeSessionOptions {
            cwd: temp.path().to_path_buf(),
            command_args: vec![
                "--settings".into(),
                user_settings.to_string_lossy().into_owned(),
            ],
            settings: ClaudeFlagSettings {
                effort_level: None,
                fast_mode: Some(false),
                ultracode: None,
            },
            ..Default::default()
        };
        let args = spec(&options);
        assert_eq!(args.iter().filter(|arg| *arg == "--settings").count(), 1);
        assert_eq!(args[args.len() - 2], "--settings");
        assert!(!args.iter().any(|arg| arg.contains("secret")));
        let path = PathBuf::from(args.last().unwrap());
        assert!(path.is_file(), "{}", path.display());
        let contents = std::fs::read_to_string(&path).unwrap();
        let merged: Value = serde_json::from_str(&contents).unwrap();
        assert_eq!(
            merged,
            serde_json::json!({
                "env":{"ANTHROPIC_AUTH_TOKEN":"secret"},"a":1,"fastMode":false
            })
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir = path.parent().unwrap();
        assert_eq!(dir.file_name().unwrap(), "paseo-claude-settings");
        let dir_mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        // The same merged content reuses the same file.
        assert_eq!(spec(&options).last().unwrap(), args.last().unwrap());
    }

    #[test]
    fn merges_settings_once_and_disables_internal_hooks() {
        let mut options = provider_options(serde_json::json!({
            "extraArgs":{"settings":r#"{"fastMode":false,"disableAllHooks":false,"permissions":{"ask":["Read"]}}"#},
            "settings":{"ultracode":false,"disableAllHooks":false,"permissions":{"allow":["Glob"]},"sandbox":{
                "network":{"allowedDomains":["a"],"deniedDomains":["b"],"httpProxyPort":123},
                "enabled":false
            }},
            "sandbox":{"enabled":true,"network":{"deniedDomains":["b","c"]}}
        }));
        options.settings.fast_mode = Some(true);
        options.settings.ultracode = Some(true);
        options.internal = true;
        assert_eq!(
            settings(&options),
            serde_json::json!({
                "fastMode":true,"ultracode":true,"disableAllHooks":true,
                "permissions":{"allow":["Glob"]},
                "sandbox":{"enabled":true,"failIfUnavailable":true,"network":{
                    "allowedDomains":["a"],"deniedDomains":["b","c"]
                }}
            })
        );
    }

    #[test]
    fn resolves_settings_relative_to_cwd_and_preserves_explicit_fail_flag() {
        let temp = tempfile::tempdir().unwrap();
        let mut options = provider_options(serde_json::json!({
            "extraArgs":{"settings":"project.json"},
            "sandbox":{"enabled":true}
        }));
        options.cwd = temp.path().to_owned();
        let launcher = ClaudeCliLauncher::new("fake");
        assert!(launcher.build_spec(&options).is_err());
        let file = options.cwd.join("project.json");
        std::fs::write(&file, "[]").unwrap();
        assert!(launcher.build_spec(&options).is_err());
        std::fs::write(file, r#"{"sandbox":{"failIfUnavailable":false}}"#).unwrap();
        let args = spec(&options);
        assert_eq!(args.iter().filter(|arg| *arg == "--settings").count(), 1);
        assert_eq!(args[args.len() - 2], "--settings");
        let merged: Value =
            serde_json::from_str(&std::fs::read_to_string(args.last().unwrap()).unwrap()).unwrap();
        assert_eq!(
            merged,
            serde_json::json!({"sandbox":{"enabled":true,"failIfUnavailable":false}})
        );
    }

    #[test]
    fn rejects_transport_flags_and_permission_bypass() {
        let launcher = ClaudeCliLauncher::new("fake");
        for flag in [
            "input-format",
            "print",
            "sdk-url",
            "output-format",
            "permission-prompt-tool",
            "permission-mode",
            "resume",
            "session-id",
            "--resume",
            "session-id=bad",
            "dangerously-skip-permissions",
            "allow-dangerously-skip-permissions",
        ] {
            let options = provider_options(serde_json::json!({"extraArgs":{(flag):null}}));
            assert!(
                launcher
                    .build_spec(&options)
                    .unwrap_err()
                    .to_string()
                    .contains(flag)
            );
        }
        let mut options = ClaudeSessionOptions::default();
        options
            .command_args
            .push("--permission-mode=bypassPermissions".into());
        assert!(launcher.build_spec(&options).is_err());
    }

    #[test]
    fn permission_mode_launch_supports_bypass() {
        assert_eq!(
            ClaudePermissionMode::parse("auto").expect("auto"),
            ClaudePermissionMode::Auto
        );
        let mode = ClaudePermissionMode::parse("bypassPermissions").unwrap();
        let args = spec(&ClaudeSessionOptions {
            permission_mode: Some(mode),
            ..Default::default()
        });
        assert!(args.contains(&"--permission-mode=bypassPermissions".into()));
        assert!(args.contains(&"--allow-dangerously-skip-permissions".into()));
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
