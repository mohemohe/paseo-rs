use serde::{Deserialize, Serialize};
use std::fmt;

/// Structured runtime failure information.
///
/// The `kind` tag is stable inside the Rust workspace so failures cannot be
/// mistaken for successful plugin execution or flattened into opaque strings by
/// the daemon and the internal plugin-host process.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PluginError {
    InvalidBundle {
        message: String,
    },
    MissingServerEntry,
    ModuleResolution {
        specifier: String,
        importer: Option<String>,
        message: String,
    },
    UnsupportedModule {
        specifier: String,
        message: String,
    },
    ModuleParse {
        module: String,
        message: String,
    },
    ModuleLoad {
        module: String,
        message: String,
    },
    ModuleLink {
        module: String,
        message: String,
    },
    ModuleEvaluation {
        module: String,
        message: String,
    },
    MissingDefaultExport {
        module: String,
    },
    InvalidDefaultExport {
        module: String,
        message: String,
    },
    ContributionValidation {
        message: String,
    },
    MissingCleanup,
    InvalidCleanup {
        message: String,
    },
    Cleanup {
        message: String,
    },
    RpcUnknownMethod {
        method: String,
    },
    RpcSchema {
        method: String,
        message: String,
    },
    RpcInputValidation {
        method: String,
        message: String,
    },
    RpcHandler {
        method: String,
        message: String,
    },
    RpcTransport {
        method: String,
        message: String,
    },
    ExecutionLimit {
        phase: String,
        limit: String,
        message: String,
    },
    Job {
        phase: String,
        message: String,
    },
    Shutdown {
        message: String,
    },
    WorkerExited {
        plugin_id: String,
    },
    Transport {
        message: String,
    },
}

impl PluginError {
    pub fn invalid_bundle(message: impl Into<String>) -> Self {
        Self::InvalidBundle {
            message: message.into(),
        }
    }

    pub fn job(phase: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Job {
            phase: phase.into(),
            message: message.into(),
        }
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::Transport {
            message: message.into(),
        }
    }

    pub fn rpc_handler(method: impl Into<String>, message: impl Into<String>) -> Self {
        Self::RpcHandler {
            method: method.into(),
            message: message.into(),
        }
    }

    pub fn rpc_transport(method: impl Into<String>, message: impl Into<String>) -> Self {
        Self::RpcTransport {
            method: method.into(),
            message: message.into(),
        }
    }

    pub fn execution_limit(
        phase: impl Into<String>,
        limit: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::ExecutionLimit {
            phase: phase.into(),
            limit: limit.into(),
            message: message.into(),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::InvalidBundle { .. } => "invalid plugin bundle",
            Self::MissingServerEntry => "missing server entry",
            Self::ModuleResolution { .. } => "module resolution error",
            Self::UnsupportedModule { .. } => "unsupported module",
            Self::ModuleParse { .. } => "module parse error",
            Self::ModuleLoad { .. } => "module load error",
            Self::ModuleLink { .. } => "module link error",
            Self::ModuleEvaluation { .. } => "module evaluation error",
            Self::MissingDefaultExport { .. } => "missing default export",
            Self::InvalidDefaultExport { .. } => "invalid default export",
            Self::ContributionValidation { .. } => "contribution validation error",
            Self::MissingCleanup => "missing cleanup",
            Self::InvalidCleanup { .. } => "invalid cleanup",
            Self::Cleanup { .. } => "cleanup error",
            Self::RpcUnknownMethod { .. } => "unknown RPC method",
            Self::RpcSchema { .. } => "RPC schema error",
            Self::RpcInputValidation { .. } => "RPC input validation error",
            Self::RpcHandler { .. } => "RPC handler error",
            Self::RpcTransport { .. } => "RPC transport error",
            Self::ExecutionLimit { .. } => "plugin execution limit exceeded",
            Self::Job { .. } => "job error",
            Self::Shutdown { .. } => "shutdown error",
            Self::WorkerExited { .. } => "Plugin process exited",
            Self::Transport { .. } => "transport error",
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::WorkerExited { plugin_id } => plugin_id.clone(),
            Self::InvalidBundle { message }
            | Self::UnsupportedModule { message, .. }
            | Self::ModuleParse { message, .. }
            | Self::ModuleLoad { message, .. }
            | Self::ModuleLink { message, .. }
            | Self::ModuleEvaluation { message, .. }
            | Self::InvalidDefaultExport { message, .. }
            | Self::ContributionValidation { message }
            | Self::InvalidCleanup { message }
            | Self::Cleanup { message }
            | Self::RpcSchema { message, .. }
            | Self::RpcInputValidation { message, .. }
            | Self::RpcHandler { message, .. }
            | Self::RpcTransport { message, .. }
            | Self::Job { message, .. }
            | Self::Shutdown { message }
            | Self::Transport { message } => message.clone(),
            Self::ExecutionLimit {
                phase,
                limit,
                message,
            } => format!("{phase} exceeded {limit}: {message}"),
            Self::MissingServerEntry => {
                "compiled plugin does not contain a server module graph".to_owned()
            }
            Self::ModuleResolution {
                specifier,
                importer,
                message,
            } => {
                let importer = importer.as_deref().unwrap_or("<unknown>");
                format!("{message} (specifier {specifier:?}, importer {importer:?})")
            }
            Self::MissingDefaultExport { module } => {
                format!("server entry module {module:?} does not export a default contribution")
            }
            Self::MissingCleanup => {
                "plugin contribution did not return a cleanup function".to_owned()
            }
            Self::RpcUnknownMethod { method } => format!("unknown RPC method {method:?}"),
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.label(), self.detail())
    }
}

impl std::error::Error for PluginError {}
