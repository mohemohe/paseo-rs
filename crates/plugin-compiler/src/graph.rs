use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use crate::{
    manifest::read_manifest,
    transform::{RequestedImport, TransformedModule, transform_module},
    types::{
        BoundaryViolation, CompileError, CompiledModule, CompiledPlugin, ContentHash,
        InvalidEntryError, IoError, JSX_IMPORT_SOURCE, JSX_RUNTIME_SPECIFIER, MissingEntryError,
        ModuleGraph, ModuleLocation, ModuleSpecifier, PluginId, PluginManifest, SourceSpan,
        UnsupportedModule, UnsupportedModuleKind,
    },
};

const CLIENT_ENTRY_TS: &str = "index.client.ts";
const CLIENT_ENTRY_TSX: &str = "index.client.tsx";
const SERVER_ENTRY_TS: &str = "index.server.ts";
const SERVER_ENTRY_TSX: &str = "index.server.tsx";
const SUPPORTED_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx"];
const SHARED_HOSTS: &[&str] = &["@getpaseo/plugin", "zod"];
const CLIENT_ONLY_HOSTS: &[&str] = &[
    "@getpaseo/plugin/client",
    "@getpaseo/plugin/client/ui",
    "@getpaseo/plugin/client/react-native",
    "react",
    "react/jsx-runtime",
    "react-native",
    "@tanstack/react-query",
];
const SERVER_ONLY_HOSTS: &[&str] = &[
    "@getpaseo/plugin/server",
    "@getpaseo/plugin/server/provider",
    "@getpaseo/plugin/server/usage",
    "@getpaseo/plugin/server/acp",
];
const NODE_BARE_BUILTINS: &[&str] = &[
    "assert",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "sqlite",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "worker_threads",
    "zlib",
];

pub(crate) fn compile_directory_impl(
    directory: &Path,
    expected_id: Option<&PluginId>,
) -> Result<CompiledPlugin, CompileError> {
    let canonical_root = canonicalize_directory(directory)?;
    let manifest = read_manifest(&canonical_root, expected_id)?;
    let entries = discover_entries(&canonical_root)?;

    let mut diagnostics = Vec::new();
    let client = entries
        .client
        .map(|entry| compile_graph(&canonical_root, entry, &mut diagnostics))
        .transpose()?;
    let server = entries
        .server
        .map(|entry| compile_graph(&canonical_root, entry, &mut diagnostics))
        .transpose()?;

    Ok(CompiledPlugin {
        manifest,
        server,
        client,
        diagnostics,
    })
}

/// Read and validate only the manifest of a plugin directory, without
/// discovering entries or compiling any module.
pub(crate) fn read_directory_manifest_impl(
    directory: &Path,
    expected_id: Option<&PluginId>,
) -> Result<PluginManifest, CompileError> {
    let canonical_root = canonicalize_directory(directory)?;
    read_manifest(&canonical_root, expected_id)
}

fn canonicalize_directory(directory: &Path) -> Result<PathBuf, CompileError> {
    let canonical = fs::canonicalize(directory).map_err(|error| {
        CompileError::Io(IoError {
            path: directory.to_path_buf(),
            operation: "canonicalize plugin directory",
            kind: error.kind(),
            message: error.to_string(),
        })
    })?;
    if !canonical.is_dir() {
        return Err(CompileError::InvalidEntry(InvalidEntryError {
            path: directory.to_path_buf(),
            reason: "plugin path is not a directory".to_owned(),
        }));
    }
    Ok(canonical)
}

struct Entries {
    client: Option<Entry>,
    server: Option<Entry>,
}

struct Entry {
    name: String,
    location: ModuleLocation,
}

fn discover_entries(root: &Path) -> Result<Entries, CompileError> {
    let mut names = Vec::new();
    let entries = fs::read_dir(root).map_err(|error| {
        CompileError::Io(IoError {
            path: root.to_path_buf(),
            operation: "read plugin directory",
            kind: error.kind(),
            message: error.to_string(),
        })
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            CompileError::Io(IoError {
                path: root.to_path_buf(),
                operation: "read plugin directory entry",
                kind: error.kind(),
                message: error.to_string(),
            })
        })?;
        if entry.path().is_file()
            && let Some(name) = entry.file_name().to_str()
        {
            if name.ends_with(".d.ts") || name.contains(".test.") || name.contains(".spec.") {
                continue;
            }
            names.push(name.to_owned());
        }
    }
    names.sort();

    let client = if names.iter().any(|name| name == CLIENT_ENTRY_TS) {
        Some(CLIENT_ENTRY_TS.to_owned())
    } else if names.iter().any(|name| name == CLIENT_ENTRY_TSX) {
        Some(CLIENT_ENTRY_TSX.to_owned())
    } else {
        None
    };
    let server = if names.iter().any(|name| name == SERVER_ENTRY_TS) {
        Some(SERVER_ENTRY_TS.to_owned())
    } else if names.iter().any(|name| name == SERVER_ENTRY_TSX) {
        Some(SERVER_ENTRY_TSX.to_owned())
    } else {
        None
    };

    let legacy_entry = if names.iter().any(|name| name == "index.ts") {
        Some("index.ts")
    } else if names.iter().any(|name| name == "index.tsx") {
        Some("index.tsx")
    } else {
        None
    };

    if client.is_none() && server.is_none() {
        return Err(CompileError::MissingEntry(MissingEntryError {
            directory: root.to_path_buf(),
            expected_client: "index.client.ts or index.client.tsx",
            expected_server: "index.server.ts or index.server.tsx",
            legacy_entry: legacy_entry.map(|entry| entry.to_owned()),
        }));
    }

    for name in names {
        if matches!(
            name.as_str(),
            CLIENT_ENTRY_TS | CLIENT_ENTRY_TSX | SERVER_ENTRY_TS | SERVER_ENTRY_TSX
        ) {
            continue;
        }
        let implementation = name.rsplit('.').next().is_some_and(|extension| {
            matches!(
                extension,
                "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs"
            )
        });
        if implementation {
            return Err(CompileError::InvalidEntry(InvalidEntryError {
                path: root.join(name),
                reason: "implementation modules must be named index.client.ts[x] or index.server.ts[x], or live in client/, server/, or shared/".to_owned(),
            }));
        }
    }

    Ok(Entries {
        client: client.map(|name| Entry {
            name,
            location: ModuleLocation::Client,
        }),
        server: server.map(|name| Entry {
            name,
            location: ModuleLocation::Server,
        }),
    })
}

fn compile_graph(
    root: &Path,
    entry: Entry,
    diagnostics: &mut Vec<crate::types::CompileDiagnostic>,
) -> Result<ModuleGraph, CompileError> {
    let mut compiler = GraphCompiler {
        root: root.to_path_buf(),
        modules: BTreeMap::new(),
        visiting: BTreeSet::new(),
        diagnostics: Vec::new(),
        default_exports: BTreeSet::new(),
    };
    let entry_key = compiler.compile_entry(&entry.name, entry.location)?;
    let has_default_export = compiler.default_exports.contains(&entry_key);
    diagnostics.extend(compiler.diagnostics);
    if !has_default_export {
        return Err(CompileError::InvalidEntry(InvalidEntryError {
            path: root.join(&entry_key),
            reason: format!(
                "entry point {} must export a default contribution; named exports alone are insufficient",
                entry.name
            ),
        }));
    }
    Ok(ModuleGraph {
        entry: ModuleSpecifier::Local(entry_key),
        modules: compiler.modules,
    })
}

struct GraphCompiler {
    root: PathBuf,
    modules: BTreeMap<ModuleSpecifier, CompiledModule>,
    visiting: BTreeSet<String>,
    diagnostics: Vec<crate::types::CompileDiagnostic>,
    default_exports: BTreeSet<String>,
}

impl GraphCompiler {
    fn compile_entry(
        &mut self,
        entry_name: &str,
        expected_location: ModuleLocation,
    ) -> Result<String, CompileError> {
        let (canonical_path, key) = self.canonicalize_module(entry_name)?;
        let location = location_for_key(&key);
        if location != expected_location {
            return Err(CompileError::InvalidEntry(InvalidEntryError {
                path: canonical_path,
                reason: format!(
                    "entry point {entry_name} resolves to {location:?} module {key}; expected a {expected_location:?} entry module"
                ),
            }));
        }
        self.compile_canonical(canonical_path, &key, false, false)?;
        Ok(key)
    }

    fn canonicalize_module(&self, key: &str) -> Result<(PathBuf, String), CompileError> {
        let requested_path = self.root.join(key);
        let canonical_path = fs::canonicalize(&requested_path).map_err(|error| {
            CompileError::Io(IoError {
                path: requested_path.clone(),
                operation: "canonicalize plugin module",
                kind: error.kind(),
                message: error.to_string(),
            })
        })?;
        if !canonical_path.starts_with(&self.root) {
            return Err(CompileError::InvalidEntry(InvalidEntryError {
                path: canonical_path,
                reason: "module path resolves outside the plugin root".to_owned(),
            }));
        }
        if !canonical_path.is_file() {
            return Err(CompileError::InvalidEntry(InvalidEntryError {
                path: canonical_path,
                reason: "module path does not resolve to a file".to_owned(),
            }));
        }
        let canonical_key = key_for_path(&self.root, &canonical_path).map_err(|reason| {
            CompileError::InvalidEntry(InvalidEntryError {
                path: canonical_path.clone(),
                reason,
            })
        })?;
        Ok((canonical_path, canonical_key))
    }

    fn compile_local(&mut self, key: &str) -> Result<(), CompileError> {
        let (canonical_path, canonical_key) = self.canonicalize_module(key)?;
        self.compile_canonical(
            canonical_path,
            &canonical_key,
            extension_of(key) == Some("svg"),
            extension_of(key) == Some("json"),
        )
    }

    fn compile_canonical(
        &mut self,
        absolute_path: PathBuf,
        key: &str,
        allow_svg: bool,
        allow_json: bool,
    ) -> Result<(), CompileError> {
        let local_specifier = ModuleSpecifier::Local(key.to_owned());
        if self.modules.contains_key(&local_specifier) || !self.visiting.insert(key.to_owned()) {
            return Ok(());
        }

        let source = fs::read_to_string(&absolute_path).map_err(|error| {
            CompileError::Io(IoError {
                path: absolute_path.clone(),
                operation: "read plugin module",
                kind: error.kind(),
                message: error.to_string(),
            })
        })?;
        let transformed = if allow_svg && extension_of(key) == Some("svg") {
            svg_module(&source)
        } else if allow_json && extension_of(key) == Some("json") {
            json_module(&source, key)?
        } else {
            transform_module(&absolute_path, key, &source)?
        };
        self.diagnostics.extend(transformed.diagnostics);
        if transformed.has_default_export {
            self.default_exports.insert(key.to_owned());
        }

        if let Some(unsupported) = transformed.unsupported_syntax.first() {
            return Err(CompileError::UnsupportedModule(UnsupportedModule {
                importer: key.to_owned(),
                specifier: match unsupported.kind {
                    UnsupportedModuleKind::DynamicImport => "import()".to_owned(),
                    UnsupportedModuleKind::GeneratedHelper => "@oxc-project/runtime".to_owned(),
                    _ => "CommonJS".to_owned(),
                },
                span: Some(unsupported.span),
                kind: unsupported.kind,
                message: format!(
                    "{} in plugin module {key} at byte range {}..{}",
                    unsupported.detail, unsupported.span.start, unsupported.span.end
                ),
            }));
        }

        let importer_location = location_for_key(key);
        let mut validation_imports = BTreeSet::new();
        let mut validation_local_dependencies = BTreeSet::new();
        for import in &transformed.requested_imports {
            match self.classify_authored_import(key, importer_location, import)? {
                ClassifiedImport::Local(dependency) => {
                    validation_local_dependencies.insert(dependency.clone());
                    validation_imports.insert(ModuleSpecifier::Local(dependency));
                }
                ClassifiedImport::Host(specifier) => {
                    validation_imports.insert(ModuleSpecifier::Host(specifier));
                }
            }
        }

        let mut runtime_imports = BTreeSet::new();
        let mut resolved_imports = BTreeMap::new();
        for (specifier, specifier_span) in &transformed.output_specifiers {
            let classified =
                self.classify_output_import(key, importer_location, specifier, *specifier_span)?;
            let target = match classified {
                ClassifiedImport::Local(dependency) => ModuleSpecifier::Local(dependency),
                ClassifiedImport::Host(specifier) => ModuleSpecifier::Host(specifier),
            };
            resolved_imports.insert(specifier.clone(), target.clone());
            runtime_imports.insert(target);
        }

        self.modules.insert(
            local_specifier,
            CompiledModule {
                source: transformed.source,
                imports: runtime_imports.into_iter().collect(),
                validation_imports: validation_imports.into_iter().collect(),
                resolved_imports,
                hash: transformed.hash,
            },
        );

        for dependency in validation_local_dependencies {
            self.compile_local(&dependency)?;
        }
        self.visiting.remove(key);
        Ok(())
    }

    fn classify_authored_import(
        &self,
        importer: &str,
        importer_location: ModuleLocation,
        import: &RequestedImport,
    ) -> Result<ClassifiedImport, CompileError> {
        // Upstream erases type-only protocol imports from plugin bundles.
        if import.is_type && import.specifier.starts_with("@getpaseo/protocol/") {
            return Ok(ClassifiedImport::Host(import.specifier.clone()));
        }
        self.classify_import(
            importer,
            importer_location,
            &import.specifier,
            import.span,
            false,
        )
    }

    fn classify_output_import(
        &self,
        importer: &str,
        importer_location: ModuleLocation,
        specifier: &str,
        span: SourceSpan,
    ) -> Result<ClassifiedImport, CompileError> {
        if specifier.starts_with("@oxc-project/runtime/helpers/") {
            return Err(CompileError::UnsupportedModule(UnsupportedModule {
                importer: importer.to_owned(),
                specifier: specifier.to_owned(),
                span: Some(span),
                kind: UnsupportedModuleKind::GeneratedHelper,
                message: format!(
                    "Oxc generated unsupported runtime helper import {specifier:?} in {importer}; this syntax requires a helper runtime that Paseo does not provide"
                ),
            }));
        }
        if specifier == JSX_RUNTIME_SPECIFIER {
            return Ok(ClassifiedImport::Host(specifier.to_owned()));
        }
        if specifier == JSX_IMPORT_SOURCE && is_oxc_generated_import_span(span) {
            return Ok(ClassifiedImport::Host(JSX_RUNTIME_SPECIFIER.to_owned()));
        }
        self.classify_import(importer, importer_location, specifier, span, true)
    }

    fn classify_import(
        &self,
        importer: &str,
        importer_location: ModuleLocation,
        specifier: &str,
        span: SourceSpan,
        _output: bool,
    ) -> Result<ClassifiedImport, CompileError> {
        if is_relative_specifier(specifier) {
            let dependency = self.resolve_relative(importer, importer_location, specifier, span)?;
            let canonical_location = location_for_key(&dependency);
            boundary_check(
                importer,
                importer_location,
                &dependency,
                canonical_location,
                span,
            )?;
            return Ok(ClassifiedImport::Local(dependency));
        }

        if specifier.starts_with('/') {
            return Err(CompileError::UnsupportedModule(self.unsupported(
                importer,
                specifier,
                span,
                UnsupportedModuleKind::AbsolutePath,
                "absolute module paths are outside the plugin root",
            )));
        }

        if host_allowed(importer_location, specifier) {
            return Ok(ClassifiedImport::Host(specifier.to_owned()));
        }

        let kind = unsupported_host_kind(importer_location, specifier);
        Err(CompileError::UnsupportedModule(self.unsupported(
            importer,
            specifier,
            span,
            kind,
            match kind {
                UnsupportedModuleKind::NodeBuiltin => "Node builtin modules are unsupported in paseo-rs plugins",
                UnsupportedModuleKind::HostPrivate => "this Paseo SDK module is private to the host",
                UnsupportedModuleKind::UnknownSdk => "unknown Paseo SDK module",
                UnsupportedModuleKind::ClientOnly => "client-only module cannot be imported here",
                UnsupportedModuleKind::ServerOnly => "server-only module cannot be imported here",
                _ => "only exact host modules used by the local-plugin fixture are supported; arbitrary npm packages are unsupported",
            },
        )))
    }

    fn unsupported(
        &self,
        importer: &str,
        specifier: &str,
        span: SourceSpan,
        kind: UnsupportedModuleKind,
        reason: &str,
    ) -> UnsupportedModule {
        UnsupportedModule {
            importer: importer.to_owned(),
            specifier: specifier.to_owned(),
            span: Some(span),
            kind,
            message: format!(
                "{reason}: {specifier:?} imported by {importer} at byte range {}..{}",
                span.start, span.end
            ),
        }
    }

    fn resolve_relative(
        &self,
        importer: &str,
        importer_location: ModuleLocation,
        specifier: &str,
        span: SourceSpan,
    ) -> Result<String, CompileError> {
        let base = match lexical_join(importer, specifier) {
            Some(base) => base,
            None => {
                return Err(CompileError::BoundaryViolation(BoundaryViolation {
                    importer: importer.to_owned(),
                    imported: specifier.to_owned(),
                    importer_location,
                    imported_location: ModuleLocation::Invalid,
                    span: Some(span),
                    message: format!(
                        "relative import {specifier:?} escapes the plugin root; imported by {importer}"
                    ),
                }));
            }
        };

        let authored_location = location_for_key(&base);
        boundary_check(importer, importer_location, &base, authored_location, span)?;

        // Probing must not select SVGs or JSON, even through a .ts symlink.
        let explicit_svg = extension_of(&base) == Some("svg");
        let explicit_json = extension_of(&base) == Some("json");
        let unsupported = |extension: &str| {
            !(SUPPORTED_EXTENSIONS.contains(&extension)
                || (explicit_svg && extension == "svg")
                || (explicit_json && extension == "json"))
        };
        if extension_of(&base).is_some_and(unsupported) {
            return Err(CompileError::UnsupportedModule(self.unsupported(
                importer,
                specifier,
                span,
                UnsupportedModuleKind::UnsupportedExtension,
                "only .ts, .tsx, .js, .jsx, explicit .svg and .json relative imports are supported",
            )));
        }

        let mut candidates = Vec::new();
        if let Some(extension) = extension_of(&base) {
            candidates.push(base.clone());
            // TypeScript ESM source imports its emitted JavaScript extension
            // ("./protocol.js"); resolve it back to the authored TS file.
            let mapped = match extension {
                "js" | "jsx" => Some(["ts", "tsx"].as_slice()),
                "mjs" => Some(["mts", "ts"].as_slice()),
                "cjs" => Some(["cts", "ts"].as_slice()),
                _ => None,
            };
            if let Some(mapped) = mapped {
                let stem = base.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&base);
                for extension in mapped {
                    candidates.push(format!("{stem}.{extension}"));
                }
                candidates.push(format!("{stem}.d.ts"));
            }
        } else {
            for extension in SUPPORTED_EXTENSIONS {
                candidates.push(format!("{base}.{extension}"));
            }
            candidates.push(format!("{base}.d.ts"));
            candidates.push(format!("{base}.json"));
            for extension in SUPPORTED_EXTENSIONS {
                candidates.push(format!("{base}/index.{extension}"));
            }
        }

        for candidate in candidates {
            let path = self.root.join(&candidate);
            if !path.exists() {
                continue;
            }
            let canonical = fs::canonicalize(&path).map_err(|error| {
                CompileError::Io(IoError {
                    path: path.clone(),
                    operation: "canonicalize plugin module",
                    kind: error.kind(),
                    message: error.to_string(),
                })
            })?;
            if !canonical.starts_with(&self.root) {
                return Err(CompileError::BoundaryViolation(BoundaryViolation {
                    importer: importer.to_owned(),
                    imported: specifier.to_owned(),
                    importer_location,
                    imported_location: ModuleLocation::Invalid,
                    span: Some(span),
                    message: format!(
                        "relative import {specifier:?} resolves outside the plugin root through a symlink; imported by {importer}"
                    ),
                }));
            }
            if canonical.is_file() {
                let key = key_for_path(&self.root, &canonical).map_err(|reason| {
                    CompileError::InvalidEntry(InvalidEntryError {
                        path: canonical.clone(),
                        reason,
                    })
                })?;
                if extension_of(&key).is_some_and(unsupported) {
                    return Err(CompileError::UnsupportedModule(self.unsupported(
                        importer,
                        specifier,
                        span,
                        UnsupportedModuleKind::UnsupportedExtension,
                        "only .ts, .tsx, .js, .jsx, and explicit .svg relative imports are supported",
                    )));
                }
                return Ok(key);
            }
        }

        Err(CompileError::UnsupportedModule(self.unsupported(
            importer,
            specifier,
            span,
            UnsupportedModuleKind::MissingRelative,
            "relative module could not be resolved",
        )))
    }
}

enum ClassifiedImport {
    Local(String),
    Host(String),
}

fn is_oxc_generated_import_span(span: SourceSpan) -> bool {
    span.start == 0 && span.end == 0
}

fn is_relative_specifier(specifier: &str) -> bool {
    specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
}

fn svg_module(source: &str) -> TransformedModule {
    let literal = serde_json::to_string(source).expect("strings serialize to JSON");
    let source = format!("export default {literal};");
    TransformedModule {
        hash: ContentHash::sha256(source.as_bytes()),
        source,
        requested_imports: Vec::new(),
        output_specifiers: Vec::new(),
        unsupported_syntax: Vec::new(),
        diagnostics: Vec::new(),
        has_default_export: true,
    }
}

fn json_module(source: &str, key: &str) -> Result<TransformedModule, CompileError> {
    let value: serde_json::Value = serde_json::from_str(source).map_err(|error| {
        CompileError::InvalidEntry(InvalidEntryError {
            path: key.into(),
            reason: format!("invalid JSON module: {error}"),
        })
    })?;
    let literal = serde_json::to_string(&value).expect("JSON serializes");
    let source = format!("export default {literal};");
    Ok(TransformedModuleFromJson { source }.into_module())
}

struct TransformedModuleFromJson {
    source: String,
}

impl TransformedModuleFromJson {
    fn into_module(self) -> TransformedModule {
        TransformedModule {
            hash: ContentHash::sha256(self.source.as_bytes()),
            source: self.source,
            requested_imports: Vec::new(),
            output_specifiers: Vec::new(),
            unsupported_syntax: Vec::new(),
            diagnostics: Vec::new(),
            has_default_export: true,
        }
    }
}

fn extension_of(path: &str) -> Option<&str> {
    let filename = path.rsplit('/').next()?;
    filename.rsplit_once('.').map(|(_, extension)| extension)
}

fn lexical_join(importer: &str, specifier: &str) -> Option<String> {
    let mut segments: Vec<&str> = importer.split('/').collect();
    segments.pop();
    for segment in specifier.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

fn key_for_path(root: &Path, path: &Path) -> Result<String, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "module path escaped the plugin root".to_owned())?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let text = component
            .as_os_str()
            .to_str()
            .ok_or_else(|| format!("module path {} is not valid UTF-8", path.display()))?;
        parts.push(text);
    }
    Ok(parts.join("/"))
}

fn location_for_key(key: &str) -> ModuleLocation {
    if key == CLIENT_ENTRY_TS || key == CLIENT_ENTRY_TSX {
        return ModuleLocation::Client;
    }
    if key == SERVER_ENTRY_TS || key == SERVER_ENTRY_TSX {
        return ModuleLocation::Server;
    }
    match key.split('/').next() {
        Some("client") => ModuleLocation::Client,
        Some("server") => ModuleLocation::Server,
        Some("shared") => ModuleLocation::Shared,
        _ => ModuleLocation::Invalid,
    }
}

fn boundary_check(
    importer: &str,
    importer_location: ModuleLocation,
    dependency: &str,
    dependency_location: ModuleLocation,
    span: SourceSpan,
) -> Result<(), CompileError> {
    let violation = dependency_location == ModuleLocation::Invalid
        || importer_location == ModuleLocation::Invalid
        || (importer_location == ModuleLocation::Shared
            && dependency_location != ModuleLocation::Shared)
        || (importer_location == ModuleLocation::Client
            && dependency_location == ModuleLocation::Server)
        || (importer_location == ModuleLocation::Server
            && dependency_location == ModuleLocation::Client);
    if !violation {
        return Ok(());
    }
    let message = if dependency_location == ModuleLocation::Invalid {
        format!(
            "plugin modules belong in client/, server/, or shared/: {dependency} imported by {importer}"
        )
    } else {
        format!(
            "{dependency_location:?}-only module cannot be imported from {importer_location:?} module {importer}: {dependency}"
        )
    };
    Err(CompileError::BoundaryViolation(BoundaryViolation {
        importer: importer.to_owned(),
        imported: dependency.to_owned(),
        importer_location,
        imported_location: dependency_location,
        span: Some(span),
        message,
    }))
}

fn host_allowed(location: ModuleLocation, specifier: &str) -> bool {
    match location {
        ModuleLocation::Shared => SHARED_HOSTS.contains(&specifier),
        ModuleLocation::Client => {
            SHARED_HOSTS.contains(&specifier) || CLIENT_ONLY_HOSTS.contains(&specifier)
        }
        ModuleLocation::Server => {
            SHARED_HOSTS.contains(&specifier)
                || SERVER_ONLY_HOSTS.contains(&specifier)
                || is_node_builtin(specifier)
        }
        ModuleLocation::Invalid => false,
    }
}

fn is_node_builtin(specifier: &str) -> bool {
    let without_scheme = specifier.strip_prefix("node:").unwrap_or(specifier);
    let first_segment = without_scheme.split('/').next().unwrap_or(without_scheme);
    NODE_BARE_BUILTINS.contains(&first_segment)
}

fn unsupported_host_kind(location: ModuleLocation, specifier: &str) -> UnsupportedModuleKind {
    if specifier == "@getpaseo/plugin/client/host" {
        return UnsupportedModuleKind::HostPrivate;
    }
    if specifier == "@getpaseo/plugin"
        || specifier.starts_with("@getpaseo/plugin/")
        || specifier == "@paseo/plugin"
        || specifier.starts_with("@paseo/plugin/")
    {
        if SERVER_ONLY_HOSTS.contains(&specifier) && location != ModuleLocation::Server {
            return UnsupportedModuleKind::ServerOnly;
        }
        if CLIENT_ONLY_HOSTS.contains(&specifier) && location != ModuleLocation::Client {
            return UnsupportedModuleKind::ClientOnly;
        }
        return UnsupportedModuleKind::UnknownSdk;
    }
    if is_node_builtin(specifier) {
        return UnsupportedModuleKind::NodeBuiltin;
    }
    if SERVER_ONLY_HOSTS.contains(&specifier) {
        return UnsupportedModuleKind::ServerOnly;
    }
    if CLIENT_ONLY_HOSTS.contains(&specifier) {
        return UnsupportedModuleKind::ClientOnly;
    }
    UnsupportedModuleKind::UnknownNpm
}

#[cfg(test)]
mod tests {
    #[test]
    fn plugin_compiler_svg_treats_script_text_as_data() {
        let module = super::svg_module(r#"<svg><script>import("x")</script></svg>"#);
        assert!(module.has_default_export);
        assert!(module.requested_imports.is_empty());
        assert!(module.output_specifiers.is_empty());
        assert_eq!(
            module.source,
            r#"export default "<svg><script>import(\"x\")</script></svg>";"#
        );
    }
}
