//! Local plugin discovery, validation, module graph construction, and Oxc transforms.
//!
//! This crate parses `paseo-plugin.json`, discovers supported client/server
//! entries, recursively loads approved relative TypeScript/TSX/JSX modules,
//! enforces fixture boundaries, transforms modules through Oxc, and preserves
//! diagnostics. Graphs can be emitted as CommonJS factories: the client's for
//! the catalog, and the server's when it has packages or CommonJS modules.
//! The compiler never executes plugins. It includes the npm packages installed
//! for a plugin; server modules may also import Node built-ins and the
//! Node-side `@getpaseo/plugin/server/*` SDK modules.
//! Transformation failure diagnostics prevent executable output. All output is
//! kept in memory; no Oxc or plugin cache is written into `PASEO_HOME`.
#![forbid(unsafe_code)]

mod bundle;
mod graph;
mod manifest;
mod packages;
mod transform;
mod types;

pub use bundle::{emit_client_bundle, emit_server_bundle};
pub use transform::normalize_module_source_for_boa;
pub use types::{
    BoundaryViolation, CompileDiagnostic, CompileError, CompiledModule, CompiledPlugin,
    ContentHash, DiagnosticPhase, DiagnosticSeverity, InvalidEntryError, InvalidPluginId, IoError,
    JSX_IMPORT_SOURCE, JSX_RUNTIME_SPECIFIER, ManifestError, ManifestErrorKind, MissingEntryError,
    ModuleFormat, ModuleGraph, ModuleLocation, ModuleSpecifier, PluginId, PluginManifest,
    PluginMedia, PluginRequirements, SemverRequirement, SourceSpan, UnsupportedModule,
    UnsupportedModuleKind,
};

use std::path::Path;

/// Paseo release whose plugin host API this implementation tracks. Plugin
/// manifests are checked against this value unless
/// `PASEO_PLUGIN_COMPATIBILITY_VERSION` overrides it at runtime.
pub const PASEO_PLUGIN_COMPATIBILITY_VERSION: &str = "0.22.0";

/// Resolve the Paseo version used for plugin manifest compatibility checks.
pub fn plugin_compatibility_version() -> String {
    std::env::var("PASEO_PLUGIN_COMPATIBILITY_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| PASEO_PLUGIN_COMPATIBILITY_VERSION.to_owned())
}

/// Stateless compiler facade. Compilation reads only the supplied plugin
/// directory and returns an immutable in-memory representation.
pub struct PluginCompiler;

impl PluginCompiler {
    pub fn compile_directory(
        path: &Path,
        expected_id: Option<&PluginId>,
    ) -> Result<CompiledPlugin, CompileError> {
        compile_directory(path, expected_id)
    }
}

/// Compile a local plugin directory.
///
/// `expected_id`, when present, must match the validated manifest id. Manifest
/// `build` argv arrays are parsed so unsupported acquisition formats remain
/// representable, but they are never executed by this crate.
pub fn compile_directory(
    path: &Path,
    expected_id: Option<&PluginId>,
) -> Result<CompiledPlugin, CompileError> {
    graph::compile_directory_impl(path, expected_id)
}

/// Read and validate only `paseo-plugin.json` of a local plugin directory,
/// applying the same manifest validation as [`compile_directory`] without
/// walking or transforming the module graph.
pub fn read_directory_manifest(
    path: &Path,
    expected_id: Option<&PluginId>,
) -> Result<PluginManifest, CompileError> {
    graph::read_directory_manifest_impl(path, expected_id)
}
