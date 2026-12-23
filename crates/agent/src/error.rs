use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io;

/// A malformed or unsupported frame on the Claude Code stream-json channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeProtocolError {
    InvalidJson {
        line_preview: String,
        message: String,
    },
    InvalidUtf8 {
        line_preview: String,
    },
    MissingField {
        frame_type: String,
        field: &'static str,
    },
    InvalidField {
        frame_type: String,
        field: &'static str,
        reason: String,
    },
    UnsupportedControlSubtype {
        subtype: String,
        request_id: Option<String>,
    },
    OversizedLine {
        limit_bytes: usize,
    },
    UnterminatedLine {
        line_preview: String,
    },
    CodecPoisoned,
}

impl ClaudeProtocolError {
    pub(crate) fn missing_field(frame_type: impl Into<String>, field: &'static str) -> Self {
        Self::MissingField {
            frame_type: frame_type.into(),
            field,
        }
    }

    pub(crate) fn invalid_field(
        frame_type: impl Into<String>,
        field: &'static str,
        reason: impl Into<String>,
    ) -> Self {
        Self::InvalidField {
            frame_type: frame_type.into(),
            field,
            reason: reason.into(),
        }
    }
}

impl Display for ClaudeProtocolError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson {
                line_preview,
                message,
            } => write!(
                formatter,
                "malformed JSONL frame ({message}): {line_preview}"
            ),
            Self::InvalidUtf8 { line_preview } => {
                write!(formatter, "JSONL frame is not valid UTF-8: {line_preview}")
            }
            Self::MissingField { frame_type, field } => {
                write!(
                    formatter,
                    "{frame_type} frame is missing required field `{field}`"
                )
            }
            Self::InvalidField {
                frame_type,
                field,
                reason,
            } => write!(
                formatter,
                "{frame_type} frame has invalid field `{field}`: {reason}"
            ),
            Self::UnsupportedControlSubtype {
                subtype,
                request_id,
            } => write!(
                formatter,
                "unsupported control request subtype `{subtype}`{}",
                request_id
                    .as_deref()
                    .map(|id| format!(" for request `{id}`"))
                    .unwrap_or_default()
            ),
            Self::OversizedLine { limit_bytes } => {
                write!(
                    formatter,
                    "JSONL frame exceeds the {limit_bytes}-byte limit"
                )
            }
            Self::UnterminatedLine { line_preview } => write!(
                formatter,
                "stdout ended with an unterminated JSONL frame: {line_preview}"
            ),
            Self::CodecPoisoned => write!(formatter, "JSONL codec is already failed"),
        }
    }
}

impl Error for ClaudeProtocolError {}

/// A control-operation failure independent of transport I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeControlError {
    Remote {
        request_id: String,
        error: String,
        error_code: Option<String>,
    },
    ChannelClosed {
        request_id: String,
        reason: String,
    },
    Cancelled {
        request_id: String,
    },
    MalformedResponse {
        request_id: String,
        reason: String,
    },
    /// The CLI did not answer a host control request in time. The host has
    /// already sent `control_cancel_request` for it, as the SDK does on abort.
    Timeout {
        request_id: String,
        subtype: String,
        timeout_ms: u64,
    },
}

impl Display for ClaudeControlError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Remote {
                request_id,
                error,
                error_code,
            } => write!(
                formatter,
                "control request `{request_id}` failed: {error}{}",
                error_code
                    .as_deref()
                    .map(|code| format!(" (code {code})"))
                    .unwrap_or_default()
            ),
            Self::ChannelClosed { request_id, reason } => write!(
                formatter,
                "control request `{request_id}` could not complete because the channel closed: {reason}"
            ),
            Self::Cancelled { request_id } => {
                write!(formatter, "control request `{request_id}` was cancelled")
            }
            Self::MalformedResponse { request_id, reason } => write!(
                formatter,
                "control response for `{request_id}` was malformed: {reason}"
            ),
            Self::Timeout {
                request_id,
                subtype,
                timeout_ms,
            } => write!(
                formatter,
                "control request `{request_id}` ({subtype}) timed out after {timeout_ms}ms"
            ),
        }
    }
}

impl Error for ClaudeControlError {}

/// Structured errors surfaced by the Claude CLI provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeError {
    ExecutableNotFound {
        program: String,
    },
    VersionProbeFailed {
        program: String,
        message: String,
        stderr_tail: String,
    },
    VersionProbeTimeout {
        program: String,
        timeout_ms: u64,
    },
    InitializeTimeout {
        program: String,
        timeout_ms: u64,
        stderr_tail: String,
    },
    SpawnFailed {
        program: String,
        kind: io::ErrorKind,
        message: String,
    },
    Io {
        operation: &'static str,
        kind: io::ErrorKind,
        message: String,
    },
    Protocol(ClaudeProtocolError),
    Control(ClaudeControlError),
    UnexpectedEof {
        message: String,
        stderr_tail: String,
    },
    UnexpectedExit {
        code: Option<i32>,
        signal: Option<i32>,
        stderr_tail: String,
        message: String,
    },
    Unsupported {
        feature: &'static str,
        reason: String,
    },
    /// The prompt cannot join the running turn, and nothing was sent.
    CannotSteer {
        reason: String,
    },
    InvalidState {
        expected: &'static str,
        actual: String,
    },
    UnknownPermission {
        id: String,
    },
    Closed,
}

impl ClaudeError {
    pub(crate) fn io(operation: &'static str, error: io::Error) -> Self {
        Self::Io {
            operation,
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    pub fn is_protocol_failure(&self) -> bool {
        matches!(
            self,
            Self::Protocol(_) | Self::UnexpectedEof { .. } | Self::UnexpectedExit { .. }
        )
    }
}

impl Display for ClaudeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExecutableNotFound { program } => {
                write!(formatter, "Claude executable `{program}` was not found")
            }
            Self::VersionProbeFailed {
                program,
                message,
                stderr_tail,
            } => write!(
                formatter,
                "failed to probe Claude executable `{program}`: {message}{}",
                if stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("; stderr: {stderr_tail}")
                }
            ),
            Self::VersionProbeTimeout {
                program,
                timeout_ms,
            } => write!(
                formatter,
                "timed out probing Claude executable `{program}` after {timeout_ms}ms"
            ),
            Self::InitializeTimeout {
                program,
                timeout_ms,
                stderr_tail,
            } => write!(
                formatter,
                "timed out waiting for Claude executable `{program}` to complete the initialize handshake after {timeout_ms}ms{}",
                if stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("; stderr: {stderr_tail}")
                }
            ),
            Self::SpawnFailed {
                program,
                kind,
                message,
            } => write!(
                formatter,
                "failed to spawn Claude executable `{program}` ({kind:?}): {message}"
            ),
            Self::Io {
                operation,
                kind,
                message,
            } => write!(formatter, "{operation} failed ({kind:?}): {message}"),
            Self::Protocol(error) => write!(formatter, "Claude protocol error: {error}"),
            Self::Control(error) => write!(formatter, "{error}"),
            Self::UnexpectedEof {
                message,
                stderr_tail,
            } => write!(
                formatter,
                "{message}{}",
                if stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("; stderr: {stderr_tail}")
                }
            ),
            Self::UnexpectedExit {
                code,
                signal,
                stderr_tail,
                message,
            } => write!(
                formatter,
                "{message} (code: {}, signal: {}){}",
                code.map(|value| value.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                signal
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                if stderr_tail.is_empty() {
                    String::new()
                } else {
                    format!("; stderr: {stderr_tail}")
                }
            ),
            Self::CannotSteer { reason } => formatter.write_str(reason),
            Self::Unsupported { feature, reason } => {
                write!(
                    formatter,
                    "unsupported Claude provider feature `{feature}`: {reason}"
                )
            }
            Self::InvalidState { expected, actual } => {
                write!(
                    formatter,
                    "invalid Claude session state: expected {expected}, got {actual}"
                )
            }
            Self::UnknownPermission { id } => {
                write!(formatter, "no pending permission request with id `{id}`")
            }
            Self::Closed => write!(formatter, "Claude session is closed"),
        }
    }
}

impl Error for ClaudeError {}

impl From<ClaudeProtocolError> for ClaudeError {
    fn from(error: ClaudeProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl From<ClaudeControlError> for ClaudeError {
    fn from(error: ClaudeControlError) -> Self {
        Self::Control(error)
    }
}
