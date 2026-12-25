//! Thread-confined Boa plugin execution and lifecycle management.
//!
//! This crate runs compiler-produced server ESM in Boa on one dedicated thread
//! per plugin instance. Boa contexts, modules, functions, and values never
//! cross that thread boundary. Public handles exchange owned serializable
//! commands, outputs, metadata, logs, and errors.
//!
//! The server runtime supports RPC and subscription contracts registered
//! with the server context, lifecycle hooks, settings, provider/usage/tunnel
//! registrations, and an expanded `zod` subset for input and event validation.
//! Plugins whose server graph uses Node built-ins or the Node-side SDK run in
//! the embedded Node-compatible host instead of Boa. Arbitrary npm packages,
//! CommonJS, and client UI runtime behavior are not implemented here.
#![forbid(unsafe_code)]

mod bundle;
mod dispatcher;
mod error;
mod host;
mod jobs;
mod loader;
mod logging;
mod protocol;
mod runtime;
mod schema;
mod settings;

pub use bundle::{
    RpcMethodDescriptor, RuntimeCompiledModule, RuntimeModuleGraph, RuntimeModuleSpecifier,
    RuntimePluginBundle, default_permissions,
};
#[doc(hidden)]
pub use dispatcher::{
    InvocationDispatcher, MAX_CONCURRENT_INVOCATIONS, PluginHostEventSink, PluginInvocationExecutor,
};
pub use error::PluginError;
pub use jobs::PluginJobExecutor;
pub use logging::{PluginLogEntry, PluginLogSink, PluginLogStore, PluginLogStream};
pub use protocol::{
    LifecycleCapabilities, LifecycleReply, PLUGIN_HOST_PROTOCOL,
    PluginAuthenticationSourceMetadata, PluginHostCommand, PluginHostEvent, PluginOutput,
    PluginProviderInstallationMetadata, PluginProviderInstanceMetadata, PluginProviderMetadata,
    PluginTunnelProviderMetadata, PluginUsageSourceMetadata, WorktreeManagerCapabilities,
    WorktreeManagerMethod,
};
pub use runtime::{
    LifecycleTarget, PLUGIN_JSON_DEPTH_LIMIT, PLUGIN_JSON_SERIALIZED_SIZE_LIMIT,
    PLUGIN_LOOP_ITERATION_LIMIT, PLUGIN_RECURSION_LIMIT, PLUGIN_STACK_SIZE_LIMIT, PluginRuntime,
    PluginShutdownReport,
};
pub use schema::{PluginSchemaShape, StringFormat, validate_schema_value};

/// Shared AbortController/AbortSignal implementation evaluated by both plugin runtimes.
pub const PLUGIN_ABORT_JS: &str = include_str!("runtime/abort.js");

/// The Paseo SDK over a session, `(native) => paseo`.
pub const PLUGIN_SDK_JS: &str = include_str!("runtime/sdk.js");

/// The factory of the `paseo` that server plugins get, in either plugin host.
#[doc(hidden)]
pub const SERVER_PASEO_JS: &str = concat!(
    "((createSdk) => ",
    include_str!("runtime/paseo.js"),
    ")(",
    include_str!("runtime/sdk.js"),
    ")"
);
