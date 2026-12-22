use crate::{PluginError, PluginSchemaShape};
use paseo_plugin_compiler::{CompiledPlugin, ModuleGraph, ModuleSpecifier};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Serializable mirror of the compiler's server module graph.
///
/// Compiler types intentionally remain Rust-only and non-serializable. The
/// runtime converts them once into this owned representation before crossing a
/// thread or process boundary.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimePluginBundle {
    pub plugin_id: String,
    pub server: RuntimeModuleGraph,
    /// True when the server graph uses Node.js built-ins or server SDK
    /// capabilities that need the Node-compatible host process.
    #[serde(default)]
    pub requires_node: bool,
}

impl RuntimePluginBundle {
    pub fn from_compiled(plugin: &CompiledPlugin) -> Result<Self, PluginError> {
        let server = plugin
            .server
            .as_ref()
            .ok_or(PluginError::MissingServerEntry)?;
        let server = RuntimeModuleGraph::from_server_module_graph(server)?;
        let requires_node = server.modules.values().any(|module| {
            // Only the Node host answers usage and provider calls.
            module.source.contains("registerUsageSource")
                || module.source.contains("registerProvider")
                || module.resolved_imports.values().any(|target| match target {
                    RuntimeModuleSpecifier::Host(specifier) => is_node_host_specifier(specifier),
                    RuntimeModuleSpecifier::Local(_) => false,
                })
        });
        Ok(Self {
            plugin_id: plugin.manifest.id.to_string(),
            server,
            requires_node,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeModuleGraph {
    /// Canonical plugin-relative key of the entry module.
    pub entry: String,
    /// Canonical plugin-relative module keys using `/` separators.
    pub modules: BTreeMap<String, RuntimeCompiledModule>,
}

impl RuntimeModuleGraph {
    /// Converts a compiler module graph into the owned serializable runtime shape.
    pub fn from_module_graph(graph: &ModuleGraph) -> Result<Self, PluginError> {
        Self::from_compiler_graph(graph, "plugin")
    }

    fn from_server_module_graph(graph: &ModuleGraph) -> Result<Self, PluginError> {
        Self::from_compiler_graph(graph, "server")
    }

    fn from_compiler_graph(graph: &ModuleGraph, subject: &str) -> Result<Self, PluginError> {
        let entry = match &graph.entry {
            ModuleSpecifier::Local(path) => path.clone(),
            ModuleSpecifier::Host(specifier) => {
                return Err(PluginError::invalid_bundle(format!(
                    "{subject} entry is host specifier {specifier:?}; expected a local module"
                )));
            }
        };

        let mut modules = BTreeMap::new();
        for (specifier, module) in &graph.modules {
            let ModuleSpecifier::Local(path) = specifier else {
                return Err(PluginError::invalid_bundle(format!(
                    "{subject} module graph contains non-local key {}",
                    specifier.as_str()
                )));
            };
            let resolved_imports = module
                .resolved_imports
                .iter()
                .map(|(specifier, target)| {
                    (
                        specifier.clone(),
                        RuntimeModuleSpecifier::from_compiler(target),
                    )
                })
                .collect();
            modules.insert(
                path.clone(),
                RuntimeCompiledModule {
                    source: module.source.clone(),
                    resolved_imports,
                    hash: module.hash.to_string(),
                },
            );
        }

        if !modules.contains_key(&entry) {
            return Err(PluginError::invalid_bundle(format!(
                "{subject} entry {entry:?} is absent from the module graph"
            )));
        }

        Ok(Self { entry, modules })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeCompiledModule {
    /// Transformed modern ESM JavaScript produced by the compiler.
    pub source: String,
    /// Exact transformed-output specifier to canonical runtime target.
    pub resolved_imports: BTreeMap<String, RuntimeModuleSpecifier>,
    /// SHA-256 hex digest assigned by the compiler.
    pub hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum RuntimeModuleSpecifier {
    Local(String),
    Host(String),
}

impl RuntimeModuleSpecifier {
    fn from_compiler(specifier: &ModuleSpecifier) -> Self {
        match specifier {
            ModuleSpecifier::Local(path) => Self::Local(path.clone()),
            ModuleSpecifier::Host(specifier) => Self::Host(specifier.clone()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Local(path) | Self::Host(path) => path,
        }
    }
}

/// RPC and subscription metadata exported by initialization.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcMethodDescriptor {
    pub name: String,
    pub input: PluginSchemaShape,
    /// RPC output schema (validated by the caller) or subscription event
    /// schema (also checked in the worker on every push).
    pub output: PluginSchemaShape,
    #[serde(default)]
    pub subscription: bool,
}

fn is_node_host_specifier(specifier: &str) -> bool {
    specifier.starts_with("node:")
        || matches!(
            specifier,
            "@getpaseo/plugin/server"
                | "@getpaseo/plugin/server/provider"
                | "@getpaseo/plugin/server/usage"
                | "@getpaseo/plugin/server/acp"
        )
        || matches!(
            specifier.split('/').next().unwrap_or(specifier),
            "assert"
                | "buffer"
                | "child_process"
                | "cluster"
                | "console"
                | "constants"
                | "crypto"
                | "dgram"
                | "diagnostics_channel"
                | "dns"
                | "domain"
                | "events"
                | "fs"
                | "http"
                | "http2"
                | "https"
                | "inspector"
                | "module"
                | "net"
                | "os"
                | "path"
                | "perf_hooks"
                | "process"
                | "punycode"
                | "querystring"
                | "readline"
                | "repl"
                | "stream"
                | "string_decoder"
                | "sys"
                | "timers"
                | "tls"
                | "tty"
                | "url"
                | "util"
                | "v8"
                | "vm"
                | "worker_threads"
                | "zlib"
        )
}
