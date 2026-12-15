//! Local plugin discovery, validation, module graph construction, and Oxc transforms.
//!
//! This crate parses `paseo-plugin.json`, discovers supported client/server
//! entries, recursively loads approved relative TypeScript/TSX/JSX modules,
//! enforces fixture boundaries, transforms modules through Oxc, and preserves
//! diagnostics. Client ESM graphs can be emitted as CommonJS catalog factories.
//! The compiler never executes plugins. CommonJS source modules, arbitrary npm
//! dependencies and Node builtins are unsupported.
//! Transformation failure diagnostics prevent executable output. All output is
//! kept in memory; no Oxc or plugin cache is written into `PASEO_HOME`.
#![forbid(unsafe_code)]

mod bundle;
mod graph;
mod manifest;
mod transform;
mod types;

pub use bundle::emit_client_bundle;
pub use types::{
    BoundaryViolation, CompileDiagnostic, CompileError, CompiledModule, CompiledPlugin,
    ContentHash, DiagnosticPhase, DiagnosticSeverity, InvalidEntryError, InvalidPluginId, IoError,
    JSX_IMPORT_SOURCE, JSX_RUNTIME_SPECIFIER, ManifestError, ManifestErrorKind, MissingEntryError,
    ModuleGraph, ModuleLocation, ModuleSpecifier, PluginId, PluginManifest, PluginMedia,
    PluginRequirements, SemverRequirement, SourceSpan, UnsupportedModule, UnsupportedModuleKind,
};

use std::path::Path;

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
