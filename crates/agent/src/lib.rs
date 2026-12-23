//! Native Claude Code CLI agent provider.
//!
//! This crate implements the verified `stream-json`/control protocol used by the
//! Claude Agent SDK 0.3.326 / Claude Code 2.1.326. It spawns the native executable
//! directly (no shell or Node sidecar), owns stdin/stdout/stderr through Tokio,
//! and exposes provider-neutral `paseo_protocol` events rather than raw process or
//! SDK types.
//!
//! Host control requests cover `initialize`, `interrupt`,
//! `cancel_async_message`, `rewind_files`, `set_permission_mode`, `set_model` and
//! `apply_flag_settings`; launch options cover the SDK's model, thinking,
//! effort and `settings` flags; prompts carry text, base64 image and rendered
//! attachment blocks. `models` ports upstream Paseo's Claude model manifest and
//! option resolution.
//!
//! Deliberate MVP boundaries are documented in `translator.rs` and returned as
//! structured errors by `ClaudeError::Unsupported`: CLI-originated control subtypes other than `can_use_tool` are
//! answered as unsupported, and unverified option forms are not guessed.

#![forbid(unsafe_code)]

mod control;
mod discovery;
mod error;
mod launch;
mod locator;
pub mod login_shell;
mod metrics;
mod models;
mod persisted_sessions;
pub use persisted_sessions::envelope;
mod process;
mod prompt;
mod provider_image;
pub mod providers;
pub use provider_image::ProviderImageStore;
mod rewind;
mod session;
mod stderr;
pub mod structured_generation;
mod subagents;
mod translator;
mod wire;

pub use control::{
    ClaudeControlClient, ClaudeInitializeResponse, ClaudeInterruptReceipt,
    DEFAULT_CONTROL_REQUEST_TIMEOUT,
};
pub use discovery::{DiscoveredModel, discover_claude_commands, discover_claude_models};
pub use error::{ClaudeControlError, ClaudeError, ClaudeProtocolError};
pub use launch::{
    ClaudeCliLauncher, ClaudeCommandSpec, ClaudeEffortLevel, ClaudeFlagSettings,
    ClaudePermissionMode, ClaudeSessionOptions, ClaudeSessionSelection, ClaudeThinkingConfig,
    ClaudeThinkingDisplay, merge_command_settings,
};
pub use locator::{ClaudeCliLocator, ClaudeCliProbe, probe_executable_version};
pub use models::{
    CLAUDE_DEFAULT_THINKING_OPTION_ID, CLAUDE_DISABLED_THINKING_OPTION_ID,
    CLAUDE_INDEPENDENT_ULTRACODE_MIN_VERSION, CLAUDE_MODEL_MANIFEST,
    CLAUDE_ULTRACODE_THINKING_OPTION_ID, ClaudeModelDefinition, ClaudeModelManifestEntry,
    ClaudeModelSettings, claude_context_window_max_tokens, claude_manifest_models,
    claude_model_supports_fast_mode, claude_model_supports_ultracode, claude_option_controls,
    normalize_claude_manifest_model_id, normalize_claude_runtime_model_id,
    normalize_generation_thinking_option_id, parse_claude_code_version,
    resolve_claude_disabled_thinking_for_model, supports_independent_claude_ultracode,
};
pub use paseo_protocol::AgentRewindMode;
pub use persisted_sessions::{
    ChildHistoryEntry, PersistedSession, SessionHistoryEntry, claude_config_dir,
    claude_project_dir, list_persisted_sessions, read_persisted_session, read_session_history,
};
pub use prompt::{
    CLAUDE_IMAGE_MIME_TYPES, ClaudePromptBlock, ClaudePromptInput, build_claude_prompt,
    render_prompt_attachment_as_text,
};
pub use rewind::{
    CLAUDE_REWIND_CAPABILITIES, ClaudeRewindCapabilities, ClaudeRewindCut, ClaudeRewindOutcome,
};
pub use session::{
    ClaudeAgentSession, ClaudeProcessState, DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT, SdkMcpHandler,
    stock_claude_launch,
};
pub use structured_generation::{
    StructuredGenerationError, StructuredGenerationRequest, StructuredGenerationSpec,
    generate_structured, preferred_metadata_model,
};
pub use translator::{ClaudeEventTranslator, ObservedUsageWindow, strip_ansi};
pub use wire::{
    CLAUDE_AGENT_SDK_VERSION, CLAUDE_CODE_VERSION_PIN, ClaudeApplyFlagSettingsRequest,
    ClaudeAssistantMessage, ClaudeBackgroundTask, ClaudeCanUseToolRequest,
    ClaudeCancelAsyncMessageRequest, ClaudeControlRequest, ClaudeControlRequestInner,
    ClaudeControlResponse, ClaudeControlResponseError, ClaudeControlResponsePayload,
    ClaudeControlResponseSuccess, ClaudeInboundFrame, ClaudeInitializeRequest,
    ClaudeInterruptRequest, ClaudeOutboundFrame, ClaudeResultMessage, ClaudeResultSubtype,
    ClaudeSetModelRequest, ClaudeSetPermissionModeRequest, ClaudeStreamEvent, ClaudeSystemInit,
    ClaudeTaskEvent, ClaudeTaskPatch, ClaudeUserMessage, ClaudeUserOutputMessage, ClaudeWireCodec,
    FIXED_STREAMING_ARGV_PREFIX,
};
