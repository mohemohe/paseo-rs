use crate::error::ClaudeError;
use crate::wire::{CLAUDE_AGENT_SDK_VERSION, FIXED_STREAMING_ARGV_PREFIX};
use std::collections::BTreeMap;
use std::path::PathBuf;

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

        if let Some(model) = &options.model {
            push_flag_value(&mut args, "--model", model);
        }
        args.push("--permission-prompt-tool=stdio".to_string());
        if let ClaudeSessionSelection::Resume(session_id) = &options.session {
            push_flag_value(&mut args, "--resume", session_id);
        }
        if let Some(mode) = options.permission_mode {
            push_flag_value(&mut args, "--permission-mode", mode.as_str());
        }
        if options.include_partial_messages {
            args.push("--include-partial-messages".to_string());
        }
        if let ClaudeSessionSelection::FreshWithId(session_id) = &options.session {
            push_flag_value(&mut args, "--session-id", session_id);
        }

        if args
            .iter()
            .any(|arg| arg == "--dangerously-skip-permissions")
        {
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

fn push_flag_value(args: &mut Vec<String>, flag: &str, value: &str) {
    // Verified SDK value encoder: values longer than one character that begin
    // with '-' must be joined as --flag=value; other values use two argv items.
    if value.len() > 1 && value.starts_with('-') {
        args.push(format!("{flag}={value}"));
    } else {
        args.push(flag.to_string());
        args.push(value.to_string());
    }
}
