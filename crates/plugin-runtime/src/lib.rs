//! Thread-confined Boa plugin execution and lifecycle management.
//!
//! This crate runs compiler-produced server ESM in Boa on one dedicated thread
//! per plugin instance. Boa contexts, modules, functions, and values never
//! cross that thread boundary. Public handles exchange owned serializable
//! commands, outputs, metadata, logs, and errors.
//!
//! The server runtime intentionally supports only the host-module subset used
//! by the fixed upstream `local-plugin` fixture: `@getpaseo/plugin` RPC type
//! erasure, the server context `handle` registration surface, and the
//! object/number/string `zod` subset needed for pre-handler input validation.
//! It does not implement arbitrary npm, CommonJS, Node built-ins, React, or UI
//! runtime behavior.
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

pub use bundle::{
    RpcMethodDescriptor, RuntimeCompiledModule, RuntimeModuleGraph, RuntimeModuleSpecifier,
    RuntimePluginBundle,
};
#[doc(hidden)]
pub use dispatcher::{
    InvocationDispatcher, MAX_CONCURRENT_INVOCATIONS, PluginHostEventSink, PluginInvocationExecutor,
};
pub use error::PluginError;
pub use jobs::PluginJobExecutor;
pub use logging::{PluginLogEntry, PluginLogSink, PluginLogStore, PluginLogStream};
pub use protocol::{PLUGIN_HOST_PROTOCOL, PluginHostCommand, PluginHostEvent};
pub use runtime::{
    PLUGIN_JSON_DEPTH_LIMIT, PLUGIN_JSON_SERIALIZED_SIZE_LIMIT, PLUGIN_LOOP_ITERATION_LIMIT,
    PLUGIN_RECURSION_LIMIT, PLUGIN_STACK_SIZE_LIMIT, PluginRuntime, PluginShutdownReport,
};
pub use schema::{PluginSchemaShape, validate_schema_value};
