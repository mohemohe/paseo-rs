//! Unified provider session abstraction wrapping Claude and all non-Claude backends.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

use paseo_protocol::{
    AgentCapabilityFlags, AgentMode, AgentModelDefinition, AgentOptionControl,
    AgentPermissionResponse, AgentRewindMode, AgentSlashCommand, AgentStreamEvent, UsageBalance,
};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::ChildHistoryEntry;
use crate::control::{ClaudeControlClient, ClaudeInterruptReceipt};
use crate::error::ClaudeError;
use crate::launch::ClaudeFlagSettings;
use crate::prompt::ClaudePromptInput;
use crate::provider_image::ProviderImageStore;
use crate::session::{ClaudeAgentSession, ClaudeProcessState};
use crate::translator::ObservedUsageWindow;

use super::acp::{AcpAgentSession, AcpFlavor};
use super::codex::CodexAgentSession;
use super::common::rewrite_event_provider;
use super::manifest::{
    ProviderKind, acp_option_controls, codex_option_controls, opencode_option_controls,
};
use super::muse::MuseAgentSession;
use super::omp::OmpAgentSession;
use super::opencode;
use super::opencode::v2::OpenCodeV2Session;
use super::opencode::{OpenCodeAgentSession, Server as OpenCodeServer, read_legacy_mode};
use super::plugin::PluginAgentSession;

/// Resolved launch specification for any non-Claude provider session.
#[derive(Clone, Debug)]
pub struct ProviderLaunchSpec {
    pub provider_id: String,
    pub label: String,
    pub kind: ProviderKind,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub mode_id: Option<String>,
    pub thinking_option_id: Option<String>,
    pub system_prompt: Option<String>,
    pub provider_options: BTreeMap<String, Value>,
    pub mcp_servers: BTreeMap<String, Value>,
    pub resume_session_id: Option<String>,
    pub native_handle: Option<Value>,
    pub disallowed_tools: Vec<String>,
    /// The MCP tools approved in advance, and whether everything else is denied.
    pub tool_policy: Option<Value>,
    /// An absolute executable and its arguments that start the provider, or nothing.
    pub launch_wrap: Vec<String>,
    /// What [`ProviderSession::instruction_receipt`] gave for the session to resume.
    pub instruction_receipt: Option<Value>,
    /// Whether `system_prompt` has instructions of plugins, which can change later.
    pub plugin_instructions: bool,
    /// Whether an OpenCode service that runs already may take the session. Paseo then installs
    /// its plugin in the user's OpenCode configuration.
    pub opencode_service: bool,
}

/// Upstream `LaunchWrapUnsupportedError`. Running without the wrap would drop a sandbox.
pub fn launch_wrap_unsupported(provider_id: &str) -> String {
    format!("Provider '{provider_id}'{NO_LAUNCH_WRAP}")
}

const NO_LAUNCH_WRAP: &str = " cannot run a session behind a launch wrap";

/// Whether a session did not start because of [`launch_wrap_unsupported`].
pub fn is_launch_wrap_unsupported(error: &str) -> bool {
    error.ends_with(NO_LAUNCH_WRAP)
}

/// The command that starts `executable` behind `wrap`.
pub(crate) fn wrapped_command(
    wrap: &[String],
    executable: PathBuf,
    args: &[String],
) -> (PathBuf, Vec<String>) {
    match wrap {
        [] => (executable, args.to_vec()),
        [program, wrap_args @ ..] => {
            let command = [executable.to_string_lossy().into_owned()];
            (PathBuf::from(program), [wrap_args, &command, args].concat())
        }
    }
}

/// Discovered models and modes for a provider.
#[derive(Clone, Debug, Default)]
pub struct ProviderCatalogData {
    pub models: Vec<AgentModelDefinition>,
    pub modes: Vec<AgentMode>,
    pub default_mode_id: Option<String>,
    pub error: Option<String>,
}

/// Account usage a provider reported while working (upstream `usage_observed`).
#[derive(Clone, Debug, PartialEq)]
pub struct ObservedAccountUsage {
    /// The usage source whose reports it updates.
    pub source_id: &'static str,
    pub windows: Vec<ObservedAccountWindow>,
    pub balances: Vec<UsageBalance>,
    pub plan_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ObservedAccountWindow {
    pub id: String,
    pub used_pct: f64,
    pub remaining_pct: f64,
    pub resets_at_ms: Option<i64>,
}

/// A prompt as the provider keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPrompt {
    pub id: String,
    pub turn_id: Option<String>,
    pub text: String,
}

impl StoredPrompt {
    /// Whether `id` names the prompt or the turn it started.
    pub fn is(&self, id: &str) -> bool {
        self.id == id || self.turn_id.as_deref() == Some(id)
    }
}

/// How long an ACP agent gets to name its commands. It does so after the session opened.
const ACP_COMMANDS_WAIT: Duration = Duration::from_millis(1500);

/// The commands that a new session of these settings offers. Opens one to find out.
pub async fn list_session_commands(
    spec: ProviderLaunchSpec,
) -> Result<Vec<AgentSlashCommand>, String> {
    let waits = matches!(
        spec.kind,
        ProviderKind::GenericAcp | ProviderKind::Copilot | ProviderKind::Antigravity
    );
    let mut session = ProviderSession::start_non_claude(spec).await?;
    let mut commands = session.list_commands();
    let deadline = Instant::now() + ACP_COMMANDS_WAIT;
    while waits && commands.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        commands = session.list_commands();
    }
    if let Err(error) = session.close().await {
        eprintln!("The session that listed commands did not close: {error}");
    }
    Ok(commands)
}

/// Resolves once a background task is gone.
pub type StoppingTask = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Live session for any supported provider. One lives per agent actor and is moved only
/// when the actor starts, so the variants stay unboxed.
#[allow(clippy::large_enum_variant)]
pub enum ProviderSession {
    Claude {
        public_provider: String,
        inner: ClaudeAgentSession,
    },
    Codex(CodexAgentSession),
    Acp(AcpAgentSession),
    OpenCode(OpenCodeAgentSession),
    OpenCode2(OpenCodeV2Session),
    Pi(PiAgentSession),
    Omp(OmpAgentSession),
    Muse(MuseAgentSession),
    Plugin(PluginAgentSession),
}

use super::pi::PiAgentSession;

impl ProviderSession {
    pub fn wrap_claude(public_provider: impl Into<String>, inner: ClaudeAgentSession) -> Self {
        Self::Claude {
            public_provider: public_provider.into(),
            inner,
        }
    }

    pub async fn start_non_claude(mut spec: ProviderLaunchSpec) -> Result<Self, String> {
        if spec.kind == ProviderKind::OpenCode {
            read_legacy_mode(&mut spec.mode_id, &mut spec.provider_options);
        }
        match spec.kind {
            ProviderKind::Claude => {
                Err("Claude sessions must be started via ClaudeAgentSession".to_owned())
            }
            ProviderKind::Codex => Ok(Self::Codex(CodexAgentSession::start(spec).await?)),
            ProviderKind::Copilot => Ok(Self::Acp(
                AcpAgentSession::start(spec, AcpFlavor::Copilot).await?,
            )),
            ProviderKind::Antigravity => Ok(Self::Acp(
                AcpAgentSession::start(spec, AcpFlavor::Antigravity).await?,
            )),
            ProviderKind::GenericAcp => Ok(Self::Acp(
                AcpAgentSession::start(spec, AcpFlavor::Generic).await?,
            )),
            ProviderKind::OpenCode => {
                // The user sees the session in OpenCode too when the service runs it.
                if let Some(service) = opencode::v2::service::discover(&spec).await {
                    match OpenCodeV2Session::start(spec.clone(), service).await {
                        Ok(session) => return Ok(Self::OpenCode2(session)),
                        Err(error) => {
                            eprintln!("The running OpenCode service refused the session: {error}");
                        }
                    }
                }
                let server = OpenCodeServer::for_session(&spec).await?;
                Ok(if server.is_v2() {
                    Self::OpenCode2(OpenCodeV2Session::start(spec, server).await?)
                } else {
                    Self::OpenCode(OpenCodeAgentSession::start(spec, server).await?)
                })
            }
            ProviderKind::Pi => Ok(Self::Pi(PiAgentSession::start(spec).await?)),
            ProviderKind::Omp => Ok(Self::Omp(OmpAgentSession::start(spec).await?)),
            ProviderKind::Muse => Ok(Self::Muse(MuseAgentSession::start(spec).await?)),
            ProviderKind::Plugin => {
                Err("Plugin sessions must be started via PluginAgentSession".to_owned())
            }
        }
    }

    pub fn provider_id(&self) -> &str {
        match self {
            Self::Claude {
                public_provider, ..
            } => public_provider.as_str(),
            Self::Codex(s) => s.provider_id(),
            Self::Acp(s) => s.provider_id(),
            Self::OpenCode(s) => s.provider_id(),
            Self::OpenCode2(s) => s.provider_id(),
            Self::Pi(s) => s.provider_id(),
            Self::Omp(s) => s.provider_id(),
            Self::Muse(s) => s.provider_id(),
            Self::Plugin(s) => s.provider_id(),
        }
    }

    pub fn is_claude(&self) -> bool {
        matches!(self, Self::Claude { .. })
    }

    pub fn as_claude(&self) -> Option<&ClaudeAgentSession> {
        match self {
            Self::Claude { inner, .. } => Some(inner),
            _ => None,
        }
    }

    pub fn as_claude_mut(&mut self) -> Option<&mut ClaudeAgentSession> {
        match self {
            Self::Claude { inner, .. } => Some(inner),
            _ => None,
        }
    }

    pub fn process_state(&self) -> ClaudeProcessState {
        match self {
            Self::Claude { inner, .. } => inner.process_state(),
            Self::Codex(s) => s.process_state(),
            Self::Acp(s) => s.process_state(),
            Self::OpenCode(s) => s.process_state(),
            Self::OpenCode2(s) => s.process_state(),
            Self::Pi(s) => s.process_state(),
            Self::Omp(s) => s.process_state(),
            Self::Muse(s) => s.process_state(),
            Self::Plugin(s) => s.process_state(),
        }
    }

    pub fn session_id(&self) -> Option<String> {
        match self {
            Self::Claude { inner, .. } => inner.session_id(),
            Self::Codex(s) => s.session_id(),
            Self::Acp(s) => s.session_id(),
            Self::OpenCode(s) => s.session_id(),
            Self::OpenCode2(s) => s.session_id(),
            Self::Pi(s) => s.session_id(),
            Self::Omp(s) => s.session_id(),
            Self::Muse(s) => s.session_id(),
            Self::Plugin(s) => s.session_id(),
        }
    }

    pub fn native_handle(&self) -> Option<Value> {
        match self {
            Self::Pi(s) => s.native_handle(),
            Self::Omp(s) => s.native_handle(),
            _ => None,
        }
    }

    /// Which of Paseo's instructions the session was told last, to be kept for a resume.
    pub fn instruction_receipt(&self) -> Option<Value> {
        match self {
            Self::Codex(s) => s.instruction_receipt(),
            _ => None,
        }
    }

    /// The options that the composer can change.
    pub fn option_controls(&self) -> Vec<AgentOptionControl> {
        match self {
            Self::Codex(_) => codex_option_controls(),
            Self::OpenCode(_) | Self::OpenCode2(_) => opencode_option_controls(),
            Self::Acp(_) => acp_option_controls(),
            _ => Vec::new(),
        }
    }

    pub fn capabilities(&self) -> AgentCapabilityFlags {
        match self {
            Self::Claude { .. } => AgentCapabilityFlags {
                supports_streaming: true,
                supports_session_persistence: true,
                supports_session_listing: Some(true),
                supports_dynamic_modes: true,
                supports_mcp_servers: true,
                supports_reasoning_stream: true,
                supports_tool_invocations: true,
                supports_rewind_conversation: true,
                supports_rewind_files: true,
                supports_rewind_both: true,
                extra: BTreeMap::new(),
            },
            Self::Codex(s) => s.capabilities(),
            Self::Acp(s) => s.capabilities(),
            Self::OpenCode(s) => s.capabilities(),
            Self::OpenCode2(s) => s.capabilities(),
            Self::Pi(s) => s.capabilities(),
            Self::Omp(s) => s.capabilities(),
            Self::Muse(s) => s.capabilities(),
            Self::Plugin(s) => s.capabilities(),
        }
    }

    pub fn received_event_count(&mut self) -> usize {
        match self {
            Self::Claude { inner, .. } => inner.received_event_count(),
            Self::Codex(s) => s.received_event_count(),
            Self::Acp(s) => s.received_event_count(),
            Self::OpenCode(s) => s.received_event_count(),
            Self::OpenCode2(s) => s.received_event_count(),
            Self::Pi(s) => s.received_event_count(),
            Self::Omp(s) => s.received_event_count(),
            Self::Muse(s) => s.received_event_count(),
            Self::Plugin(s) => s.received_event_count(),
        }
    }

    pub fn try_next_event(&mut self) -> Option<AgentStreamEvent> {
        match self {
            Self::Claude {
                public_provider,
                inner,
            } => {
                let ev = inner.try_next_event()?;
                if public_provider == "claude" {
                    Some(ev)
                } else {
                    Some(rewrite_event_provider(ev, public_provider))
                }
            }
            Self::Codex(s) => s.try_next_event(),
            Self::Acp(s) => s.try_next_event(),
            Self::OpenCode(s) => s.try_next_event(),
            Self::OpenCode2(s) => s.try_next_event(),
            Self::Pi(s) => s.try_next_event(),
            Self::Omp(s) => s.try_next_event(),
            Self::Muse(s) => s.try_next_event(),
            Self::Plugin(s) => s.try_next_event(),
        }
    }

    pub async fn next_event(&mut self) -> Option<AgentStreamEvent> {
        match self {
            Self::Claude {
                public_provider,
                inner,
            } => {
                let ev = inner.next_event().await?;
                if public_provider == "claude" {
                    Some(ev)
                } else {
                    Some(rewrite_event_provider(ev, public_provider))
                }
            }
            Self::Codex(s) => s.next_event().await,
            Self::Acp(s) => s.next_event().await,
            Self::OpenCode(s) => s.next_event().await,
            Self::OpenCode2(s) => s.next_event().await,
            Self::Pi(s) => s.next_event().await,
            Self::Omp(s) => s.next_event().await,
            Self::Muse(s) => s.next_event().await,
            Self::Plugin(s) => s.next_event().await,
        }
    }

    pub async fn send_prompt(&mut self, input: ClaudePromptInput) -> Result<String, ClaudeError> {
        match self {
            Self::Claude { inner, .. } => inner.send_prompt(input).await,
            Self::Codex(s) => s.send_prompt(input).await,
            Self::Acp(s) => s.send_prompt(input).await,
            Self::OpenCode(s) => s.send_prompt(input).await,
            Self::OpenCode2(s) => s.send_prompt(input).await,
            Self::Pi(s) => s.send_prompt(input).await,
            Self::Omp(s) => s.send_prompt(input).await,
            Self::Muse(s) => s.send_prompt(input).await,
            Self::Plugin(s) => s.send_prompt(input).await,
        }
    }

    /// Sends a prompt whose final answer is to follow the JSON schema. A provider without
    /// structured output gets the prompt alone, as the caller asks for the schema in its text too.
    pub async fn send_structured_prompt(
        &mut self,
        input: ClaudePromptInput,
        schema: &Value,
    ) -> Result<String, ClaudeError> {
        match self {
            Self::Codex(s) => s.send_turn(input, Some(schema)).await,
            Self::OpenCode(s) => s.send_turn(input, Some(schema)).await,
            Self::OpenCode2(s) => s.send_turn(input, Some(schema)).await,
            Self::Plugin(s) => s.send_turn(input, Some(schema)).await,
            _ => self.send_prompt(input).await,
        }
    }

    pub fn current_permission_mode_id(&self) -> Option<String> {
        match self {
            Self::Claude { inner, .. } => inner.current_permission_mode_id(),
            _ => None,
        }
    }

    /// Whether the prompt is a command that Paseo runs itself instead of the provider.
    pub fn is_own_command(&self, input: &ClaudePromptInput) -> bool {
        match self {
            Self::Codex(session) => session.is_own_command(input),
            _ => false,
        }
    }

    /// Whether the prompt is a command that leaves the running turn alone.
    pub fn runs_beside_turn(&self, input: &ClaudePromptInput) -> bool {
        match self {
            Self::Codex(session) => session.runs_beside_turn(input),
            _ => false,
        }
    }

    /// Whether the provider can take a prompt into a running turn. It can still refuse one.
    pub fn can_steer(&self) -> bool {
        match self {
            Self::Acp(_) => false,
            Self::Plugin(s) => s.can_steer(),
            _ => true,
        }
    }

    /// Adds the prompt to the running turn. After [`ClaudeError::CannotSteer`] it can replace
    /// the turn instead.
    pub async fn steer(
        &mut self,
        input: impl Into<ClaudePromptInput>,
    ) -> Result<String, ClaudeError> {
        let input = input.into();
        match self {
            Self::Claude { inner, .. } => inner.steer(input).await,
            Self::Codex(s) => s.steer(input).await,
            Self::Pi(s) => s.steer(&input).await,
            Self::Omp(s) => s.steer(&input).await,
            Self::Muse(s) => s.steer(input).await,
            Self::Plugin(s) => s.steer(input).await,
            Self::OpenCode2(s) => s.steer(input).await,
            Self::OpenCode(s) => s.steer(&input).await,
            Self::Acp(_) => Err(ClaudeError::CannotSteer {
                reason: format!(
                    "Provider '{}' does not support steering",
                    self.provider_id()
                ),
            }),
        }
    }

    pub async fn interrupt(
        &mut self,
        cancel_queued: bool,
    ) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        match self {
            Self::Claude { inner, .. } => inner.interrupt(cancel_queued).await,
            Self::Codex(s) => s.interrupt().await,
            Self::Acp(s) => s.interrupt().await,
            Self::OpenCode(s) => s.interrupt().await,
            Self::OpenCode2(s) => s.interrupt().await,
            Self::Pi(s) => s.interrupt().await,
            Self::Omp(s) => s.interrupt().await,
            Self::Muse(s) => s.interrupt().await,
            Self::Plugin(s) => s.interrupt().await,
        }
    }

    /// Whether the session itself reports an answered permission request.
    pub fn reports_answers(&self) -> bool {
        matches!(
            self,
            Self::Claude { .. } | Self::OpenCode2(_) | Self::Plugin(_)
        )
    }

    pub async fn respond_permission(
        &mut self,
        request_id: &str,
        response: AgentPermissionResponse,
    ) -> Result<(), ClaudeError> {
        match self {
            Self::Claude { inner, .. } => inner.respond_permission(request_id, response).await,
            Self::Codex(s) => s.respond_permission(request_id, response).await,
            Self::Acp(s) => s.respond_permission(request_id, response).await,
            Self::OpenCode(s) => s.respond_permission(request_id, response).await,
            Self::OpenCode2(s) => s.respond_permission(request_id, response).await,
            Self::Pi(s) => s.respond_permission(request_id, response).await,
            Self::Omp(s) => s.respond_permission(request_id, response).await,
            Self::Muse(s) => s.respond_permission(request_id, response).await,
            Self::Plugin(s) => s.respond_permission(request_id, response).await,
        }
    }

    pub async fn set_mode(&mut self, mode_id: &str) -> Result<(), ClaudeError> {
        match self {
            Self::Claude { inner, .. } => {
                let mode = crate::launch::ClaudePermissionMode::parse(mode_id)?;
                inner.set_permission_mode(mode).await
            }
            Self::Codex(s) => s.set_mode(mode_id).await,
            Self::Acp(s) => s.set_mode(mode_id).await,
            Self::OpenCode(s) => s.set_mode(mode_id).await,
            Self::OpenCode2(s) => s.set_mode(mode_id).await,
            Self::Muse(s) => s.set_mode(mode_id).await,
            Self::Plugin(s) => s.set_mode(mode_id).await,
            Self::Omp(s) => s.set_mode(mode_id).await,
            Self::Pi(_) => Ok(()),
        }
    }

    pub async fn set_model(&mut self, model: Option<&str>) -> Result<(), ClaudeError> {
        match self {
            Self::Claude { inner, .. } => inner.set_model(model).await,
            Self::Codex(s) => s.set_model(model).await,
            Self::Acp(s) => s.set_model(model).await,
            Self::OpenCode(s) => s.set_model(model).await,
            Self::OpenCode2(s) => s.set_model(model).await,
            Self::Pi(s) => s.set_model(model).await,
            Self::Omp(s) => s.set_model(model).await,
            Self::Muse(s) => s.set_model(model).await,
            Self::Plugin(s) => s.set_model(model).await,
        }
    }

    pub async fn set_thinking(&mut self, thinking: Option<&str>) -> Result<(), ClaudeError> {
        match self {
            Self::Codex(s) => s.set_thinking(thinking).await,
            Self::Acp(s) => s.set_thinking(thinking).await,
            Self::OpenCode(s) => s.set_thinking(thinking).await,
            Self::OpenCode2(s) => s.set_thinking(thinking).await,
            Self::Pi(s) => s.set_thinking(thinking).await,
            Self::Omp(s) => s.set_thinking(thinking).await,
            Self::Muse(s) => s.set_thinking(thinking).await,
            Self::Plugin(s) => s.set_thinking(thinking).await,
            Self::Claude { .. } => Ok(()),
        }
    }

    pub async fn apply_options(
        &mut self,
        patch: &BTreeMap<String, Value>,
    ) -> Result<(), ClaudeError> {
        match self {
            Self::Codex(s) => s.apply_options(patch).await,
            Self::Omp(s) => s.apply_options(patch).await,
            Self::Plugin(s) => s.apply_options(patch).await,
            Self::OpenCode(s) => {
                s.apply_options(patch);
                Ok(())
            }
            Self::OpenCode2(s) => s.apply_options(patch).await,
            Self::Acp(s) => {
                s.apply_options(patch);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn list_commands(&self) -> Vec<AgentSlashCommand> {
        match self {
            Self::Claude { inner, .. } => inner.list_commands(),
            Self::Codex(s) => s.list_commands(),
            Self::Acp(s) => s.list_commands(),
            Self::OpenCode(s) => s.list_commands(),
            Self::OpenCode2(s) => s.list_commands(),
            Self::Pi(s) => s.list_commands(),
            Self::Omp(s) => s.list_commands(),
            Self::Muse(s) => s.list_commands(),
            Self::Plugin(s) => s.list_commands(),
        }
    }

    /// The commands each time the provider replaces them, for a provider that reports it.
    pub fn take_command_updates(&mut self) -> Option<UnboundedReceiver<Vec<AgentSlashCommand>>> {
        match self {
            Self::Codex(s) => s.take_command_updates(),
            Self::Muse(s) => s.take_command_updates(),
            Self::Plugin(s) => s.take_command_updates(),
            _ => None,
        }
    }

    /// What the subagents of a resumed session did before, once it is read.
    pub fn take_child_history(&mut self) -> Option<UnboundedReceiver<Vec<ChildHistoryEntry>>> {
        match self {
            Self::Codex(s) => s.take_child_history(),
            Self::Omp(s) => s.take_child_history(),
            Self::OpenCode(s) => s.take_child_history(),
            Self::OpenCode2(s) => s.take_child_history(),
            _ => None,
        }
    }

    pub fn can_stop_runtime(&self) -> bool {
        match self {
            Self::Claude { inner, .. } => inner.can_stop_runtime(),
            Self::Codex(s) => s.can_stop_runtime(),
            Self::Acp(s) => s.can_stop_runtime(),
            Self::OpenCode(s) => s.can_stop_runtime(),
            Self::OpenCode2(s) => s.can_stop_runtime(),
            Self::Pi(s) => s.can_stop_runtime(),
            Self::Omp(s) => s.can_stop_runtime(),
            Self::Muse(s) => s.can_stop_runtime(),
            Self::Plugin(s) => s.can_stop_runtime(),
        }
    }

    /// Asks the provider itself, when it can tell more than [`Self::can_stop_runtime`].
    pub async fn confirm_can_stop_runtime(&self) -> bool {
        match self {
            Self::Codex(s) => s.confirm_can_stop_runtime().await,
            Self::OpenCode(s) => s.confirm_can_stop_runtime().await,
            Self::OpenCode2(s) => s.confirm_can_stop_runtime().await,
            Self::Pi(s) => s.confirm_can_stop_runtime().await,
            Self::Omp(s) => s.confirm_can_stop_runtime().await,
            Self::Plugin(s) => s.confirm_can_stop_runtime().await,
            Self::Claude { .. } | Self::Acp(_) | Self::Muse(_) => self.can_stop_runtime(),
        }
    }

    pub fn uses_daemon_login(&self) -> bool {
        match self {
            Self::Claude { inner, .. } => inner.uses_daemon_login(),
            _ => false,
        }
    }

    pub fn take_usage_observations(
        &mut self,
    ) -> Option<UnboundedReceiver<Vec<ObservedUsageWindow>>> {
        match self {
            Self::Claude { inner, .. } => inner.take_usage_observations(),
            _ => None,
        }
    }

    /// Account limits for a plugin's usage source. Codex is the only such provider whose
    /// protocol reports them, as upstream.
    pub fn take_account_usage(&mut self) -> Option<UnboundedReceiver<ObservedAccountUsage>> {
        match self {
            Self::Codex(s) => s.take_account_usage(),
            _ => None,
        }
    }

    pub fn set_image_store(&mut self, store: ProviderImageStore) {
        match self {
            Self::Claude { inner, .. } => inner.set_image_store(store),
            Self::Codex(s) => s.set_image_store(store),
            Self::OpenCode(s) => s.set_image_store(store),
            Self::OpenCode2(s) => s.set_image_store(store),
            Self::Pi(s) => s.set_image_store(store),
            Self::Omp(s) => s.set_image_store(store),
            _ => {}
        }
    }

    pub async fn apply_flag_settings(
        &mut self,
        settings: &ClaudeFlagSettings,
    ) -> Result<(), ClaudeError> {
        if let Self::Claude { inner, .. } = self {
            inner.apply_flag_settings(settings).await
        } else {
            Ok(())
        }
    }

    pub fn control(&self) -> Option<&ClaudeControlClient> {
        self.as_claude().map(|inner| inner.control())
    }

    /// Stops a background task without holding the session, or `None` when the provider cannot.
    pub fn stop_task(&self, task_id: &str) -> Option<StoppingTask> {
        match self {
            Self::Claude { inner, .. } => Some(Box::pin(inner.control().stop_task(task_id))),
            Self::Omp(s) => Some(Box::pin(s.stop_task(task_id))),
            Self::OpenCode2(s) => Some(Box::pin(s.stop_task(task_id))),
            _ => None,
        }
    }

    pub async fn rewind(
        &mut self,
        message_id: &str,
        mode: AgentRewindMode,
    ) -> crate::rewind::ClaudeRewindOutcome {
        match self {
            Self::Claude { inner, .. } => inner.rewind(message_id, mode).await,
            Self::Plugin(s) => s.rewind(message_id, mode).await,
            Self::Codex(s) if mode == AgentRewindMode::Conversation => s.rewind(message_id).await,
            Self::Pi(s) if mode == AgentRewindMode::Conversation => s.rewind(message_id).await,
            Self::Omp(s) if mode == AgentRewindMode::Conversation => s.rewind(message_id).await,
            Self::OpenCode(s) if mode == AgentRewindMode::Both => s.rewind(message_id).await,
            Self::OpenCode2(s) if mode != AgentRewindMode::Files => {
                let files = mode == AgentRewindMode::Both;
                s.rewind(message_id, files).await
            }
            _ => crate::rewind::ClaudeRewindOutcome::NotApplied(format!(
                "Provider '{}' does not support rewind",
                self.provider_id()
            )),
        }
    }

    /// The prompts of the conversation in order, from a provider that has its own ids for them.
    pub async fn stored_prompts(&self) -> Option<Result<Vec<StoredPrompt>, String>> {
        Some(match self {
            Self::Codex(s) => s.stored_prompts().await,
            Self::OpenCode(s) => s.stored_prompts().await,
            Self::OpenCode2(s) => s.stored_prompts().await,
            Self::Pi(s) => s.stored_prompts().await,
            Self::Omp(s) => s.stored_prompts().await,
            _ => return None,
        })
    }

    /// What [`PluginAgentSession::take_message_ids`] returns; nothing for other providers.
    pub fn take_message_ids(&mut self) -> Vec<(String, String)> {
        match self {
            Self::Plugin(s) => s.take_message_ids(),
            _ => Vec::new(),
        }
    }

    pub async fn cancel_message(&mut self, message_id: String) -> Result<bool, ClaudeError> {
        match self {
            Self::Claude { inner, .. } => inner.cancel_message(message_id).await,
            _ => Ok(false),
        }
    }

    pub fn expire_pending_interrupts(&mut self) {
        if let Self::Claude { inner, .. } = self {
            inner.expire_pending_interrupts();
        }
    }

    pub async fn close(&mut self) -> Result<(), ClaudeError> {
        match self {
            Self::Claude { inner, .. } => inner.close().await,
            Self::Codex(s) => s.close().await,
            Self::Acp(s) => s.close().await,
            Self::OpenCode(s) => s.close().await,
            Self::OpenCode2(s) => s.close().await,
            Self::Pi(s) => s.close().await,
            Self::Omp(s) => s.close().await,
            Self::Muse(s) => s.close().await,
            Self::Plugin(s) => s.close().await,
        }
    }
}
