//! Thread-confined Boa plugin execution and lifecycle management.
//!
//! This crate runs compiler-produced server ESM in Boa on one dedicated thread
//! per plugin instance. Boa contexts, modules, functions, and values never
//! cross that thread boundary. Public handles exchange owned serializable
//! commands, outputs, metadata, logs, and errors.
//!
//! The server runtime supports RPC and subscription contracts registered
//! with the server context, and a subset of `zod` for input and event validation.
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
pub use protocol::{
    LifecycleCapabilities, LifecycleReply, PLUGIN_HOST_PROTOCOL, PluginHostCommand,
    PluginHostEvent, PluginOutput, WorktreeManagerCapabilities, WorktreeManagerMethod,
};
pub use runtime::{
    LifecycleTarget, PLUGIN_JSON_DEPTH_LIMIT, PLUGIN_JSON_SERIALIZED_SIZE_LIMIT,
    PLUGIN_LOOP_ITERATION_LIMIT, PLUGIN_RECURSION_LIMIT, PLUGIN_STACK_SIZE_LIMIT, PluginRuntime,
    PluginShutdownReport,
};
pub use schema::{PluginSchemaShape, validate_schema_value};
