//! Native Claude Code CLI agent provider.
//!
//! This crate implements the verified `stream-json`/control protocol used by the
//! Claude Agent SDK 0.3.326 / Claude Code 2.1.326. It spawns the native executable
//! directly (no shell or Node sidecar), owns stdin/stdout/stderr through Tokio,
//! and exposes provider-neutral `paseo_protocol` events rather than raw process or
//! SDK types.
//!
//! Deliberate MVP boundaries are documented in `translator.rs` and returned as
//! structured errors by `ClaudeError::Unsupported`: bypass permissions are never
//! enabled implicitly, machine-serving control subtypes other than `can_use_tool`
//! are answered as unsupported, and unverified option forms are not guessed.

#![forbid(unsafe_code)]

mod control;
mod error;
mod launch;
mod locator;
mod process;
mod session;
mod stderr;
mod translator;
mod wire;

pub use control::{ClaudeControlClient, ClaudeInitializeResponse, ClaudeInterruptReceipt};
pub use error::{ClaudeControlError, ClaudeError, ClaudeProtocolError};
pub use launch::{
    ClaudeCliLauncher, ClaudeCommandSpec, ClaudePermissionMode, ClaudeSessionOptions,
    ClaudeSessionSelection,
};
pub use locator::{ClaudeCliLocator, ClaudeCliProbe, probe_executable_version};
pub use session::{ClaudeAgentSession, ClaudeProcessState, DEFAULT_INITIALIZE_HANDSHAKE_TIMEOUT};
pub use translator::ClaudeEventTranslator;
pub use wire::{
    CLAUDE_AGENT_SDK_VERSION, CLAUDE_CODE_VERSION_PIN, ClaudeAssistantMessage,
    ClaudeCanUseToolRequest, ClaudeCancelAsyncMessageRequest, ClaudeControlRequest,
    ClaudeControlRequestInner, ClaudeControlResponse, ClaudeControlResponseError,
    ClaudeControlResponsePayload, ClaudeControlResponseSuccess, ClaudeInboundFrame,
    ClaudeInitializeRequest, ClaudeInterruptRequest, ClaudeOutboundFrame, ClaudeResultMessage,
    ClaudeResultSubtype, ClaudeStreamEvent, ClaudeSystemInit, ClaudeUserMessage,
    ClaudeUserOutputMessage, ClaudeWireCodec, FIXED_STREAMING_ARGV_PREFIX,
};
