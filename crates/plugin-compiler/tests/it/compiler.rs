use crate::test_paths;
use std::{
    fs,
    path::{Path, PathBuf},
};

use paseo_plugin_compiler::{
    CompileError, ContentHash, DiagnosticPhase, DiagnosticSeverity, JSX_IMPORT_SOURCE,
    JSX_RUNTIME_SPECIFIER, ManifestErrorKind, ModuleLocation, ModuleSpecifier,
    UnsupportedModuleKind, compile_directory,
};

fn fixture_root() -> PathBuf {
    test_paths::manifest_dir().join("../../tests/fixtures/upstream/plugin-examples/local-plugin")
}

#[test]
fn compiles_unchanged_local_plugin_fixture_deterministically() {
    let root = fixture_root();
    let compiled = compile_directory(&root, None).expect("fixture must compile");
    let compiled_again = compile_directory(&root, None).expect("fixture must compile twice");

    assert_eq!(compiled.manifest.id.as_str(), "local-example");
    assert!(compiled.client.is_some());
    assert!(compiled.server.is_some());
    assert_eq!(
        compiled, compiled_again,
        "output ordering and hashes must be deterministic"
    );

    let client = compiled.client.as_ref().unwrap();
    let server = compiled.server.as_ref().unwrap();
    assert!(
        client
            .modules
            .contains_key(&ModuleSpecifier::Local("index.client.tsx".to_owned()))
    );
    assert!(
        client
            .modules
            .contains_key(&ModuleSpecifier::Local("client/icons.ts".to_owned()))
    );
    assert!(
        client
            .modules
            .contains_key(&ModuleSpecifier::Local("client/main.tsx".to_owned()))
    );
    assert!(
        client
            .modules
            .contains_key(&ModuleSpecifier::Local("shared/increment.ts".to_owned()))
    );
    assert!(
        !client
            .modules
            .contains_key(&ModuleSpecifier::Local("server/increment.ts".to_owned()))
    );

    assert!(
        server
            .modules
            .contains_key(&ModuleSpecifier::Local("index.server.ts".to_owned()))
    );
    assert!(
        server
            .modules
            .contains_key(&ModuleSpecifier::Local("server/increment.ts".to_owned()))
    );
    assert!(
        server
            .modules
            .contains_key(&ModuleSpecifier::Local("shared/increment.ts".to_owned()))
    );
    assert!(
        !server
            .modules
            .contains_key(&ModuleSpecifier::Local("client/main.tsx".to_owned()))
    );

    let client_entry = client.entry_module().unwrap();
    assert!(
        client_entry
            .imports
            .contains(&ModuleSpecifier::Local("client/icons.ts".to_owned()))
    );
    assert!(
        client_entry
            .imports
            .contains(&ModuleSpecifier::Local("client/main.tsx".to_owned()))
    );

    let main = client
        .modules
        .get(&ModuleSpecifier::Local("client/main.tsx".to_owned()))
        .unwrap();
    for specifier in [
        "@getpaseo/plugin/client",
        "@getpaseo/plugin/client/ui",
        "@tanstack/react-query",
        "react",
        "react-native",
        JSX_RUNTIME_SPECIFIER,
    ] {
        assert!(
            main.imports
                .contains(&ModuleSpecifier::Host(specifier.to_owned())),
            "client/main.tsx output imports must contain {specifier}: {:?}",
            main.imports
        );
    }
    assert!(
        main.imports
            .contains(&ModuleSpecifier::Local("shared/increment.ts".to_owned()))
    );
    assert!(
        !main.source.contains(": PluginClientContext"),
        "TypeScript types must be removed"
    );

    let shared = server
        .modules
        .get(&ModuleSpecifier::Local("shared/increment.ts".to_owned()))
        .unwrap();
    assert!(
        shared
            .imports
            .contains(&ModuleSpecifier::Host("@getpaseo/plugin".to_owned()))
    );
    assert!(
        shared
            .imports
            .contains(&ModuleSpecifier::Host("zod".to_owned()))
    );

    for graph in [client, server] {
        for module in graph.modules.values() {
            assert_eq!(module.hash.as_str().len(), 64);
            assert!(
                module
                    .hash
                    .as_str()
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
            );
        }
    }
}

fn write_plugin(files: &[(&str, &str)]) -> tempfile::TempDir {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("plugin");
    fs::create_dir_all(&root).unwrap();
    write_file(
        &root,
        "paseo-plugin.json",
        r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
    );
    for (path, contents) in files {
        write_file(&root, path, contents);
    }
    temporary
}

fn write_file(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn compile_test_plugin(
    temporary: &tempfile::TempDir,
) -> Result<paseo_plugin_compiler::CompiledPlugin, CompileError> {
    compile_directory(&temporary.path().join("plugin"), None)
}

#[test]
fn rejects_invalid_manifest_id_and_accepts_legacy_requirements() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("plugin");
    fs::create_dir_all(&root).unwrap();
    write_file(&root, "paseo-plugin.json", r#"{"id":"Bad"}"#);
    let error = compile_directory(&root, None).unwrap_err();
    assert!(matches!(
        error,
        CompileError::Manifest(manifest) if matches!(manifest.kind, ManifestErrorKind::InvalidId { .. })
    ));

    write_file(&root, "paseo-plugin.json", r#"{"id":"local-example"}"#);
    write_file(
        &root,
        "index.server.ts",
        "export default function contribute() {}\n",
    );
    let compiled = compile_directory(&root, None).expect("legacy manifest must compile");
    assert!(compiled.manifest.requirements.is_none());
}

#[cfg(unix)]
#[test]
fn follows_symlink_to_regular_manifest_like_upstream_stat() {
    use std::os::unix::fs::symlink;

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("plugin");
    fs::create_dir_all(&root).unwrap();
    write_file(
        temporary.path(),
        "actual-manifest.json",
        r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
    );
    symlink(
        temporary.path().join("actual-manifest.json"),
        root.join("paseo-plugin.json"),
    )
    .unwrap();
    write_file(
        &root,
        "index.server.ts",
        "export default function contribute() {}\n",
    );

    let compiled = compile_directory(&root, None).expect("symlinked regular manifest must compile");
    assert_eq!(compiled.manifest.id.as_str(), "local-example");
}

#[cfg(unix)]
#[test]
fn rejects_non_regular_manifest_before_reading_it() {
    use std::os::unix::{fs::symlink, net::UnixListener};

    for use_symlink in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("plugin");
        fs::create_dir_all(&root).unwrap();
        let socket_path = if use_symlink {
            temporary.path().join("manifest-socket")
        } else {
            root.join("paseo-plugin.json")
        };
        let _listener = UnixListener::bind(&socket_path).unwrap();
        if use_symlink {
            symlink(&socket_path, root.join("paseo-plugin.json")).unwrap();
        }
        write_file(
            &root,
            "index.server.ts",
            "export default function contribute() {}\n",
        );

        let error = compile_directory(&root, None).unwrap_err();
        assert!(
            matches!(
                error,
                CompileError::Manifest(manifest)
                    if manifest.kind == ManifestErrorKind::NotRegularFile
            ),
            "non-regular manifest must be rejected before read; symlink: {use_symlink}"
        );
    }
}

#[test]
fn rejects_missing_entries() {
    let temporary = write_plugin(&[]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(error, CompileError::MissingEntry(_)));
}

#[test]
fn rejects_legacy_entry_with_structured_missing_entry_error() {
    let temporary = write_plugin(&[("index.ts", "export {};\n")]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::MissingEntry(missing) if missing.legacy_entry.as_deref() == Some("index.ts")
    ));
}

#[test]
fn rejects_relative_path_escape() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "import { value } from '../outside';\nexport const result = value;\n",
    )]);
    write_file(temporary.path(), "outside.ts", "export const value = 1;\n");
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(error, CompileError::BoundaryViolation(_)));
}

#[test]
fn root_files_only_matter_when_a_module_imports_them() {
    let tooling = ("eslint.config.mjs", "export default [];\n");
    let temporary = write_plugin(&[("index.server.ts", "export default () => {};\n"), tooling]);
    compile_test_plugin(&temporary).unwrap();
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "import config from './eslint.config.mjs'; export default config;\n",
        ),
        tooling,
    ]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(error, CompileError::BoundaryViolation(_)));
}

#[test]
fn resolves_dotted_names_and_explicit_mjs() {
    let temporary = write_plugin(&[
        (
            "index.client.ts",
            "import { a } from './client/notes.client'; import { b } from './client/util.mjs'; import { c } from './client/old.cjs';\nexport default () => a + b + c;\n",
        ),
        ("client/notes.client.ts", "export const a = 1;\n"),
        ("client/util.mjs", "export const b = 2;\n"),
        ("client/old.cts", "export const c: number = 3;\n"),
    ]);
    let compiled = compile_test_plugin(&temporary).unwrap();
    let modules = &compiled.client.as_ref().unwrap().modules;
    for module in [
        "client/notes.client.ts",
        "client/util.mjs",
        "client/old.cts",
    ] {
        assert!(
            modules.contains_key(&ModuleSpecifier::Local(module.to_owned())),
            "{module}"
        );
    }
}

#[test]
fn rejects_cross_boundary_import() {
    let temporary = write_plugin(&[
        (
            "index.client.tsx",
            "import { value } from './server/value';\nexport const x = value;\n",
        ),
        ("server/value.ts", "export const value = 1;\n"),
    ]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(error, CompileError::BoundaryViolation(_)));
}

#[test]
fn rejects_inline_import_type_crossing_client_server_boundaries() {
    let client_case = write_plugin(&[
        (
            "index.client.tsx",
            "type ServerValue = import('./server/value').Value;\nexport default function contribute() {}\n",
        ),
        ("server/value.ts", "export type Value = string;\n"),
    ]);
    let error = compile_test_plugin(&client_case).unwrap_err();
    let CompileError::BoundaryViolation(violation) = error else {
        panic!("client inline import type must be a boundary violation");
    };
    assert_eq!(violation.importer_location, ModuleLocation::Client);
    assert_eq!(violation.imported_location, ModuleLocation::Server);
    assert_eq!(violation.imported, "server/value");

    let server_case = write_plugin(&[
        (
            "index.server.ts",
            "type ClientValue = import('./client/value').Value;\nexport default function contribute() {}\n",
        ),
        ("client/value.ts", "export type Value = string;\n"),
    ]);
    let error = compile_test_plugin(&server_case).unwrap_err();
    let CompileError::BoundaryViolation(violation) = error else {
        panic!("server inline import type must be a boundary violation");
    };
    assert_eq!(violation.importer_location, ModuleLocation::Server);
    assert_eq!(violation.imported_location, ModuleLocation::Client);
    assert_eq!(violation.imported, "client/value");
}

#[test]
fn inline_import_type_shared_dependency_is_validation_only() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "type SharedValue = import('./shared/value').Value;\nexport default function contribute() {}\n",
        ),
        ("shared/value.ts", "export type Value = string;\n"),
    ]);

    let compiled = compile_test_plugin(&temporary).expect("shared inline import type must compile");
    let server = compiled.server.as_ref().unwrap();
    let entry = server.entry_module().unwrap();
    let shared = ModuleSpecifier::Local("shared/value.ts".to_owned());
    assert!(entry.validation_imports.contains(&shared));
    assert!(!entry.imports.contains(&shared));
    assert!(!entry.source.contains("./shared/value"));
    assert!(server.modules.contains_key(&shared));
}

#[test]
fn rejects_inline_import_type_path_escape() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "type OutsideValue = import('../outside').Value;\nexport default function contribute() {}\n",
    )]);
    write_file(
        temporary.path(),
        "outside.ts",
        "export type Value = string;\n",
    );

    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(error, CompileError::BoundaryViolation(_)));
}

#[test]
fn rejects_unknown_npm_but_allows_node_imports_in_server_modules() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "import value from 'left-pad';\nexport { value };\n",
    )]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported) if unsupported.kind == UnsupportedModuleKind::UnknownNpm
    ));

    let temporary = write_plugin(&[(
        "index.server.ts",
        "import fs from 'node:fs';\nexport default function contribute() { return fs; }\n",
    )]);
    let compiled =
        compile_test_plugin(&temporary).expect("node builtins are available to server plugins");
    assert!(
        compiled
            .server
            .as_ref()
            .unwrap()
            .entry_module()
            .unwrap()
            .imports
            .contains(&ModuleSpecifier::Host("node:fs".to_owned()))
    );
}

#[test]
fn resolves_typescript_esm_javascript_specifiers_to_authored_ts_files() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "import { value } from './server/value.js';\nexport default function contribute() { return value; }\n",
        ),
        ("server/value.ts", "export const value = 1;\n"),
    ]);
    let compiled = compile_test_plugin(&temporary).expect("TS .js specifier resolves to .ts");
    assert!(
        compiled
            .server
            .as_ref()
            .unwrap()
            .modules
            .contains_key(&ModuleSpecifier::Local("server/value.ts".to_owned()))
    );
}

#[test]
fn rejects_commonjs_and_computed_dynamic_import() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "const value = require('./server/value');\nexport { value };\n",
        ),
        ("server/value.ts", "export const value = 1;\n"),
    ]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported) if unsupported.kind == UnsupportedModuleKind::CommonJs
    ));

    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "export async function load(path: string) { return import(path); }\n",
        ),
        ("server/value.ts", "export const value = 1;\n"),
    ]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported) if unsupported.kind == UnsupportedModuleKind::DynamicImport
    ));
}

#[test]
fn accepts_const_string_dynamic_import_but_rejects_mutable_binding() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "const specifier = './server/value';\nexport default async function load() { return import(specifier); }\n",
        ),
        ("server/value.ts", "export const value = 1;\n"),
    ]);
    let compiled = compile_test_plugin(&temporary).expect("const string import compiles");
    assert!(
        compiled
            .server
            .as_ref()
            .unwrap()
            .entry_module()
            .unwrap()
            .imports
            .contains(&ModuleSpecifier::Local("server/value.ts".to_owned()))
    );

    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "let specifier = './server/value';\nexport default async function load() { return import(specifier); }\n",
        ),
        ("server/value.ts", "export const value = 1;\n"),
    ]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported) if unsupported.kind == UnsupportedModuleKind::DynamicImport
    ));
}

#[test]
fn rejects_computed_commonjs_export_assignments() {
    for assignment in [
        "module.exports['value'] = 1;",
        "module.exports[value] = 1;",
        "module['exports'] = {};",
        r#"module[("exports")] = {};"#,
        "module['exports'].value = 1;",
        r#"module[("exports")].value = 1;"#,
        "module['exports']['value'] = 1;",
        "module.exports.nested['value'] = 1;",
        "exports['value'] = 1;",
        "exports[value] = 1;",
        "exports.nested.value = 1;",
    ] {
        let source = format!(
            "export default function contribute() {{}}\nconst value = 'value';\n{assignment}\n"
        );
        let temporary = write_plugin(&[("index.server.ts", source.as_str())]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        assert!(
            matches!(
                &error,
                CompileError::UnsupportedModule(unsupported)
                    if unsupported.kind == UnsupportedModuleKind::CommonJs
            ),
            "{assignment} must produce a structured CommonJS error: {error}"
        );
    }
}

#[test]
fn rejects_parenthesized_computed_module_exports_assignment() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "export default function contribute() {}\nmodule[(\"exports\")] = contribute;\n",
    )]);

    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported)
            if unsupported.kind == UnsupportedModuleKind::CommonJs
    ));
}

#[test]
fn compiles_local_module_and_exports_bindings_as_esm() {
    for source in [
        "export default function contribute() {}\nconst exports: { value?: number } = {};\nexports['value'] = 1;\n",
        "export default function contribute() {}\nconst module = { exports: {} };\nmodule['exports'].value = 1;\nmodule[('exports')].other = 2;\nmodule.exports.third = 3;\n",
        "export default function contribute() {}\nfunction assign(exports: any, module: any) {\nexports['value'] = 1;\nmodule.exports.value = 1;\n}\n",
        "export default function contribute() {}\nfunction outer() {\nfunction inner(exports, module) {\nexports['value'] = 1;\nmodule.exports.value = 1;\n}\n}\n",
        "export default function contribute() {}\nconst exports = {};\nconst module = { exports: {} };\nfunction outer() {\nfunction inner() {\nexports['value'] = 1;\nmodule['exports'].value = 1;\n}\n}\n",
    ] {
        let temporary = write_plugin(&[("index.server.ts", source)]);
        let compiled = compile_test_plugin(&temporary).unwrap_or_else(|error| {
            panic!("local module/exports bindings must compile as ESM: {error}\n{source}")
        });
        let server = compiled.server.as_ref().unwrap();
        let entry = server.entry_module().unwrap();
        assert!(entry.source.contains("export default"));
        assert!(!entry.source.contains("require("));
    }
}

#[test]
fn compiles_imported_module_and_exports_bindings_as_esm() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "import exports from './shared/binding';\nimport module from './shared/binding';\nexports['value'] = 1;\nmodule['exports'].value = 1;\nexport default function contribute() {}\n",
        ),
        ("shared/binding.ts", "export default { exports: {} };\n"),
    ]);

    let compiled = compile_test_plugin(&temporary)
        .expect("imported module/exports bindings must compile as ESM");
    let server = compiled.server.as_ref().unwrap();
    let entry = server.entry_module().unwrap();
    assert!(entry.source.contains("export default"));
    assert!(!entry.source.contains("require("));
}

#[test]
fn rejects_commonjs_references_whose_only_binding_is_erased() {
    for (declaration, usage, expected_message) in [
        (
            "declare const module: { exports: unknown };",
            "module.exports = {};",
            "CommonJS exports assignment is unsupported",
        ),
        (
            "declare const exports: Record<string, unknown>;",
            "exports.value = 1;",
            "CommonJS exports assignment is unsupported",
        ),
        (
            "declare function require(specifier: string): unknown;",
            "require('./shared/value');",
            "CommonJS require() is unsupported",
        ),
    ] {
        let source = format!("export default function contribute() {{}}\n{declaration}\n{usage}\n");
        let temporary = write_plugin(&[("index.server.ts", source.as_str())]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        let unsupported = match error {
            CompileError::UnsupportedModule(unsupported) => unsupported,
            error => panic!(
                "erased declare-only binding must produce a structured CommonJS error: {error}"
            ),
        };
        assert_eq!(unsupported.kind, UnsupportedModuleKind::CommonJs);
        assert!(
            unsupported.message.contains(expected_message),
            "erased declare-only binding must retain the specialized diagnostic {expected_message:?}: {}",
            unsupported.message
        );
    }
}

#[test]
fn rejects_unresolved_commonjs_module_and_exports_runtime_references() {
    for usage in [
        "const read = module.exports;",
        "const read = exports;",
        "const read = exports.value;",
        "Object.defineProperty(exports, 'value', { value: 1 });",
        "Object.defineProperty(module.exports, 'value', { value: 1 });",
        "exports.value();",
        "module.exports.value();",
        "exports.value = 1;",
        "module.exports.value = 1;",
        "exports.value += 1;",
        "++module.exports.value;",
        "delete exports.value;",
    ] {
        let source = format!("export default function contribute() {{}}\n{usage}\n");
        let temporary = write_plugin(&[("index.server.ts", source.as_str())]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        assert!(
            matches!(
                &error,
                CompileError::UnsupportedModule(unsupported)
                    if unsupported.kind == UnsupportedModuleKind::CommonJs
            ),
            "unresolved runtime reference {usage} must produce a structured CommonJS error: {error}"
        );
    }
}

#[test]
fn compiles_local_module_and_exports_bindings_for_all_runtime_reference_forms() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "export default function contribute() {}\nconst exports = { value: () => 1 };\nconst module = { exports };\nconst read = module.exports;\nObject.defineProperty(exports, 'other', { value: 1 });\nexports.value();\nmodule.exports.value();\nexports.value = () => 2;\nmodule.exports.value = () => 3;\n",
    )]);

    let compiled = compile_test_plugin(&temporary)
        .expect("local module/exports bindings must allow reads, calls, and member assignments");
    let server = compiled.server.as_ref().unwrap();
    let entry = server.entry_module().unwrap();
    assert!(entry.source.contains("export default"));
}

#[test]
fn compiles_actual_local_require_bindings() {
    for source in [
        "export default function contribute() {}\nfunction require(specifier: string) { return specifier; }\nrequire('./shared/value');\n",
        "export default function contribute() {}\nfunction load(require: (specifier: string) => unknown) { require('./shared/value'); }\n",
        "import require from './shared/require';\nexport default function contribute() {}\nrequire('./shared/value');\n",
        "export default function contribute() {}\nfunction require(specifier: string) { return specifier; }\nfunction outer() {\nconst require = (specifier: string) => specifier;\nrequire('./shared/value');\n}\n",
    ] {
        let temporary = write_plugin(&[
            ("index.server.ts", source),
            (
                "shared/require.ts",
                "export default function require(specifier: string) { return specifier; }\n",
            ),
        ]);
        compile_test_plugin(&temporary).unwrap_or_else(|error| {
            panic!("actual local require binding must compile: {error}\n{source}")
        });
    }
}

#[test]
fn compiles_type_only_commonjs_names_that_are_erased() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "type ModuleShape = typeof module;\ntype ExportsShape = typeof exports;\ntype RequireShape = typeof require;\nexport default function contribute() {}\n",
    )]);

    compile_test_plugin(&temporary).expect(
        "erased type-only module/exports/require references must not be runtime CommonJS uses",
    );
}

#[test]
fn compiles_type_only_import_equals_aliases_that_are_erased() {
    for source in [
        "import Widget = module.Widget;\nexport default function contribute(widget: Widget): void {}\n",
        "declare namespace module { export interface Widget { value: string } }\nimport Widget = module.Widget;\nexport default function contribute(widget: Widget): void {}\n",
        "import Widget = module.Widget;\nimport WidgetFactory = Widget.Factory;\nexport default function contribute(factory: WidgetFactory): void {}\n",
        "import ModuleEntity = module;\nexport default function contribute(widget: ModuleEntity.Widget): void {}\n",
        "namespace Types { import Widget = module.Widget; export type Shape = Widget; }\nexport default function contribute(widget: Types.Shape): void {}\n",
    ] {
        let temporary = write_plugin(&[("index.server.ts", source)]);
        let compiled = compile_test_plugin(&temporary).unwrap_or_else(|error| {
            panic!("erased type-only import-equals alias must compile: {error}\n{source}")
        });
        let server = compiled.server.as_ref().unwrap();
        let entry = server.entry_module().unwrap();
        assert!(
            !entry.source.contains("module"),
            "erased type-only import-equals alias must not retain its module target: {}\n{source}",
            entry.source
        );
    }
}

#[test]
fn rejects_runtime_import_equals_aliases_in_rebuilt_output() {
    for source in [
        "import Widget = module.Widget;\nconst runtime = Widget;\nexport default function contribute() {}\n",
        "declare namespace module { export const Widget: unknown }\nimport Widget = module.Widget;\nconst runtime = Widget;\nexport default function contribute() {}\n",
        "import ModuleEntity = module;\nconst runtime = ModuleEntity;\nexport default function contribute() {}\n",
        "import Widget = module.Widget;\nexport { Widget };\nexport default function contribute() {}\n",
        "export import Widget = module.Widget;\nexport default function contribute() {}\n",
    ] {
        let temporary = write_plugin(&[("index.server.ts", source)]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        assert!(
            matches!(
                &error,
                CompileError::UnsupportedModule(unsupported)
                    if unsupported.kind == UnsupportedModuleKind::CommonJs
            ),
            "retained runtime import-equals alias must produce a structured CommonJS error: {error}\n{source}"
        );
    }
}

#[test]
fn rejects_commonjs_entity_use_outside_type_only_import_equals_target() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "import Widget = module.Widget;\nexport default function contribute(widget: Widget): void {}\nconst runtime = module;\n",
    )]);

    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported)
            if unsupported.kind == UnsupportedModuleKind::CommonJs
    ));
}

#[test]
fn rejects_true_global_require_references() {
    for (usage, expected_message) in [
        (
            "require('./shared/value');",
            "CommonJS require() is unsupported",
        ),
        (
            "(require)('./shared/value');",
            "CommonJS require() is unsupported",
        ),
        (
            "const loader = require;",
            "CommonJS require reference is unsupported",
        ),
    ] {
        let source = format!("export default function contribute() {{}}\n{usage}\n");
        let temporary = write_plugin(&[("index.server.ts", source.as_str())]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        let unsupported = match error {
            CompileError::UnsupportedModule(unsupported) => unsupported,
            error => {
                panic!("true global require must produce a structured CommonJS error: {error}")
            }
        };
        assert_eq!(unsupported.kind, UnsupportedModuleKind::CommonJs);
        assert!(
            unsupported.message.contains(expected_message),
            "true global require must retain diagnostic {expected_message:?}: {}",
            unsupported.message
        );
    }
}

#[test]
fn compiles_jsx_local_exports_binding_with_updated_transform_scoping() {
    let temporary = write_plugin(&[(
        "index.client.tsx",
        "export default function Component() {\nconst exports: { value?: number } = {};\nexports['value'] = 1;\nreturn <div />;\n}\n",
    )]);

    let compiled = compile_test_plugin(&temporary)
        .expect("JSX transform must preserve local exports binding resolution");
    let client = compiled.client.as_ref().unwrap();
    let entry = client.entry_module().unwrap();
    assert!(
        entry
            .imports
            .contains(&ModuleSpecifier::Host(JSX_RUNTIME_SPECIFIER.to_owned()))
    );
    assert!(entry.source.contains("export default"));
    assert!(!entry.source.contains("require("));
}

#[test]
fn rejects_unresolved_module_and_exports_globals_in_nested_scopes() {
    for assignment in [
        "exports['value'] = 1;",
        "exports.value = 1;",
        "module['exports'].value = 1;",
        "module.exports.value = 1;",
    ] {
        let source = format!(
            "export default function contribute() {{}}\nfunction outer() {{\nfunction inner() {{\n{assignment}\n}}\n}}\n"
        );
        let temporary = write_plugin(&[("index.server.ts", source.as_str())]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        assert!(
            matches!(
                &error,
                CompileError::UnsupportedModule(unsupported)
                    if unsupported.kind == UnsupportedModuleKind::CommonJs
            ),
            "nested unresolved global {assignment} must produce a structured CommonJS error: {error}"
        );
    }
}

#[test]
fn compiles_valid_default_arrow_export_as_esm_without_commonjs() {
    let temporary = write_plugin(&[(
        "index.server.ts",
        "const object: { exports: { value?: number } } = { exports: {} };\nobject.exports.value = 1;\nexport default () => () => 'actual exported behavior';\n",
    )]);

    let compiled = compile_test_plugin(&temporary).expect("valid default export must compile");
    let server = compiled.server.as_ref().unwrap();
    let entry = server.entry_module().unwrap();
    assert!(entry.source.contains("export default"));
    assert!(!entry.source.contains("module.exports"));
    assert!(!entry.source.contains("require("));
}

#[test]
fn preserves_typescript_and_jsx_error_diagnostics_without_executable_output() {
    let temporary = write_plugin(&[("index.server.ts", "const = 1;\n")]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    let CompileError::TransformDiagnostics(diagnostics) = error else {
        panic!("expected transform diagnostics");
    };
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.severity == DiagnosticSeverity::Error
            && diagnostic.path == "index.server.ts"
            && diagnostic.span.is_some()
            && !diagnostic.message.is_empty()
    }));

    let temporary = write_plugin(&[(
        "index.client.tsx",
        "export default function Component() { return <div>; }\n",
    )]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(error, CompileError::TransformDiagnostics(_)));
}

#[test]
fn rejects_entry_with_only_named_exports() {
    let temporary = write_plugin(&[("index.server.ts", "export function contribute() {}\n")]);
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::InvalidEntry(entry) if entry.reason.contains("default contribution")
    ));
}

#[test]
fn compiles_side_effect_only_jsx_dependencies_as_esm() {
    let temporary = write_plugin(&[
        (
            "index.client.tsx",
            "import './client/startup';\nimport './client/legacy';\nexport default function contribute() {}\n",
        ),
        ("client/startup.tsx", "<div />;\n"),
        ("client/legacy.jsx", "<span />;\n"),
    ]);
    let compiled =
        compile_test_plugin(&temporary).expect("side-effect-only JSX dependencies must compile");
    let client = compiled.client.as_ref().unwrap();

    for key in ["client/startup.tsx", "client/legacy.jsx"] {
        let module = client
            .modules
            .get(&ModuleSpecifier::Local(key.to_owned()))
            .unwrap();
        assert!(
            module
                .imports
                .contains(&ModuleSpecifier::Host(JSX_RUNTIME_SPECIFIER.to_owned())),
            "{key} must import the automatic JSX runtime: {:?}",
            module.imports
        );
        assert!(
            !module.source.contains("require("),
            "{key} must not contain CommonJS output"
        );
        assert!(module.source.contains("import"), "{key} must remain ESM");
    }
}

#[test]
fn rejects_classic_and_foreign_import_source_jsx_pragmas() {
    for (pragma, expected) in [
        ("@jsxRuntime classic", "@jsxRuntime classic"),
        ("@jsxImportSource react", "@jsxImportSource react"),
        ("@jsx h", "@jsx h"),
        ("@jsxFrag Fragment", "@jsxFrag Fragment"),
    ] {
        let source =
            format!("/** {pragma} */\nexport default function Component() {{ return <div />; }}\n");
        let temporary = write_plugin(&[("index.client.tsx", source.as_str())]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        let CompileError::TransformDiagnostics(diagnostics) = error else {
            panic!("{pragma} must produce structured transform diagnostics");
        };
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == DiagnosticSeverity::Error
                    && diagnostic.phase == DiagnosticPhase::Transform
                    && diagnostic.span.is_some()
                    && diagnostic.message.contains(expected)
            }),
            "{pragma} must be reported as incompatible: {diagnostics:?}"
        );
    }
}

#[test]
fn compatible_automatic_jsx_pragmas_keep_paseo_runtime() {
    for pragma in [
        "@jsxRuntime automatic",
        "@jsxImportSource @paseo/plugin-jsx",
    ] {
        let source =
            format!("/** {pragma} */\nexport default function Component() {{ return <div />; }}\n");
        let temporary = write_plugin(&[("index.client.tsx", source.as_str())]);
        let compiled = compile_test_plugin(&temporary)
            .unwrap_or_else(|error| panic!("{pragma} must remain compatible: {error}"));
        let client = compiled.client.as_ref().unwrap();
        let entry = client.entry_module().unwrap();
        assert!(
            entry
                .imports
                .contains(&ModuleSpecifier::Host(JSX_RUNTIME_SPECIFIER.to_owned())),
            "{pragma} must keep the Paseo automatic runtime import: {:?}",
            entry.imports
        );
        assert!(!entry.source.contains("React.createElement"));
        assert!(!entry.source.contains("react/jsx-runtime"));
    }
}

#[test]
fn spread_then_key_jsx_create_element_fallback_targets_paseo_runtime() {
    let temporary = write_plugin(&[(
        "index.client.tsx",
        "export default function Component() {\nconst props = { id: 'example' };\nreturn <div {...props} key=\"stable\" />;\n}\n",
    )]);

    let compiled = compile_test_plugin(&temporary)
        .expect("key after spread JSX createElement fallback must compile");
    let client = compiled.client.as_ref().unwrap();
    let entry = client.entry_module().unwrap();
    assert!(
        entry.source.contains("createElement as"),
        "Oxc fallback must preserve its createElement import: {}",
        entry.source
    );
    let generated_specifier = format!("from \"{JSX_IMPORT_SOURCE}\"");
    assert!(
        entry.source.contains(generated_specifier.as_str()),
        "Oxc fallback must keep its generated import specifier in emitted output: {}",
        entry.source
    );

    let runtime = ModuleSpecifier::Host(JSX_RUNTIME_SPECIFIER.to_owned());
    assert_eq!(
        entry.resolved_imports.get(JSX_IMPORT_SOURCE),
        Some(&runtime),
        "generated createElement fallback must resolve to the Paseo JSX runtime"
    );
    assert!(entry.imports.contains(&runtime));
    assert!(
        !entry
            .imports
            .contains(&ModuleSpecifier::Host(JSX_IMPORT_SOURCE.to_owned())),
        "generated fallback must not expose the base import source as a runtime import"
    );
}

#[test]
fn rejects_authored_paseo_jsx_create_element_import() {
    let temporary = write_plugin(&[(
        "index.client.tsx",
        "import { createElement } from '@paseo/plugin-jsx';\nexport default function Component() { return null; }\n",
    )]);

    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::UnsupportedModule(unsupported)
            if unsupported.kind == UnsupportedModuleKind::UnknownNpm
                && unsupported.specifier == JSX_IMPORT_SOURCE
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_imports_keep_loader_resolvable_emitted_specifiers() {
    use std::os::unix::fs::symlink;

    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "import './server/alias';\nexport default function contribute() {}\n",
        ),
        ("shared/target.ts", "export const value = 1;\n"),
    ]);
    let root = temporary.path().join("plugin");
    fs::create_dir_all(root.join("server")).unwrap();
    symlink(root.join("shared/target.ts"), root.join("server/alias.ts")).unwrap();

    let compiled = compile_test_plugin(&temporary).expect("symlinked import must compile");
    let server = compiled.server.as_ref().unwrap();
    let entry = server.entry_module().unwrap();
    let emitted = "./server/alias";
    assert!(
        entry.source.contains(emitted),
        "emitted source must contain the authored specifier"
    );

    let resolved = entry
        .resolved_imports
        .get(emitted)
        .expect("Boa loader resolution must find the emitted specifier");
    assert!(matches!(resolved, ModuleSpecifier::Local(key) if key.as_str() == "shared/target.ts"));
    assert!(server.modules.contains_key(resolved));
}

#[cfg(unix)]
#[test]
fn rejects_authored_cross_boundary_symlink_aliases_in_both_directions() {
    use std::os::unix::fs::symlink;

    let client_case = write_plugin(&[
        (
            "index.client.tsx",
            "import './server/alias';\nexport default function contribute() {}\n",
        ),
        ("shared/target.ts", "export const value = 1;\n"),
    ]);
    let client_root = client_case.path().join("plugin");
    fs::create_dir_all(client_root.join("server")).unwrap();
    symlink(
        client_root.join("shared/target.ts"),
        client_root.join("server/alias.ts"),
    )
    .unwrap();
    let error = compile_test_plugin(&client_case).unwrap_err();
    let CompileError::BoundaryViolation(violation) = error else {
        panic!("client import through a server alias must be a boundary violation");
    };
    assert_eq!(violation.importer_location, ModuleLocation::Client);
    assert_eq!(violation.imported_location, ModuleLocation::Server);
    assert_eq!(violation.imported, "server/alias");

    let server_case = write_plugin(&[
        (
            "index.server.ts",
            "import './client/alias';\nexport default function contribute() {}\n",
        ),
        ("shared/target.ts", "export const value = 1;\n"),
    ]);
    let server_root = server_case.path().join("plugin");
    fs::create_dir_all(server_root.join("client")).unwrap();
    symlink(
        server_root.join("shared/target.ts"),
        server_root.join("client/alias.ts"),
    )
    .unwrap();
    let error = compile_test_plugin(&server_case).unwrap_err();
    let CompileError::BoundaryViolation(violation) = error else {
        panic!("server import through a client alias must be a boundary violation");
    };
    assert_eq!(violation.importer_location, ModuleLocation::Server);
    assert_eq!(violation.imported_location, ModuleLocation::Client);
    assert_eq!(violation.imported, "client/alias");
}

#[cfg(unix)]
#[test]
fn retains_canonical_symlink_target_boundary_checks_in_both_directions() {
    use std::os::unix::fs::symlink;

    let server_case = write_plugin(&[
        (
            "index.server.ts",
            "import './shared/alias';\nexport default function contribute() {}\n",
        ),
        ("client/target.ts", "export const value = 1;\n"),
    ]);
    let server_root = server_case.path().join("plugin");
    fs::create_dir_all(server_root.join("shared")).unwrap();
    symlink(
        server_root.join("client/target.ts"),
        server_root.join("shared/alias.ts"),
    )
    .unwrap();
    let error = compile_test_plugin(&server_case).unwrap_err();
    let CompileError::BoundaryViolation(violation) = error else {
        panic!("canonical client target must remain unavailable to server code");
    };
    assert_eq!(violation.importer_location, ModuleLocation::Server);
    assert_eq!(violation.imported_location, ModuleLocation::Client);
    assert_eq!(violation.imported, "client/target.ts");

    let client_case = write_plugin(&[
        (
            "index.client.tsx",
            "import './shared/alias';\nexport default function contribute() {}\n",
        ),
        ("server/target.ts", "export const value = 1;\n"),
    ]);
    let client_root = client_case.path().join("plugin");
    fs::create_dir_all(client_root.join("shared")).unwrap();
    symlink(
        client_root.join("server/target.ts"),
        client_root.join("shared/alias.ts"),
    )
    .unwrap();
    let error = compile_test_plugin(&client_case).unwrap_err();
    let CompileError::BoundaryViolation(violation) = error else {
        panic!("canonical server target must remain unavailable to client code");
    };
    assert_eq!(violation.importer_location, ModuleLocation::Client);
    assert_eq!(violation.imported_location, ModuleLocation::Server);
    assert_eq!(violation.imported, "server/target.ts");
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_entry_outside_root_before_reading_it() {
    use std::os::unix::fs::symlink;

    let temporary = write_plugin(&[]);
    let root = temporary.path().join("plugin");
    write_file(
        temporary.path(),
        "outside.ts",
        "export default function contribute() {}\n",
    );
    symlink(
        temporary.path().join("outside.ts"),
        root.join("index.server.ts"),
    )
    .unwrap();

    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(matches!(
        error,
        CompileError::InvalidEntry(entry) if entry.reason.contains("outside the plugin root")
    ));
}

#[test]
fn literal_dynamic_imports_are_runtime_dependencies() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "export default () => [import('./server/a'), import(`./server/b`)];",
        ),
        ("server/a.ts", "export const a = 1;"),
        ("server/b.ts", "export const b = 2;"),
    ]);
    let graph = compile_test_plugin(&temporary).unwrap().server.unwrap();
    for name in ["a", "b"] {
        let target = ModuleSpecifier::Local(format!("server/{name}.ts"));
        assert!(graph.modules.contains_key(&target));
        assert_eq!(
            graph
                .entry_module()
                .unwrap()
                .resolved_imports
                .get(&format!("./server/{name}")),
            Some(&target)
        );
    }
}

#[test]
fn validates_dynamic_import_targets() {
    let missing = write_plugin(&[(
        "index.server.ts",
        "export default () => import('./server/missing');",
    )]);
    assert!(
        matches!(compile_test_plugin(&missing), Err(CompileError::UnsupportedModule(error)) if error.kind == UnsupportedModuleKind::MissingRelative)
    );
    let crossed = write_plugin(&[
        (
            "index.client.tsx",
            "export default () => import(`./server/value`);",
        ),
        ("server/value.ts", "export const value = 1;"),
    ]);
    assert!(matches!(
        compile_test_plugin(&crossed),
        Err(CompileError::BoundaryViolation(_))
    ));
}

const SVG: &str = "<svg id=\"icon\">\n<text>a\\b</text>\n</svg>\n";
const ICON_MODULE: &str = "import icon from './icon.svg'; export default { icon: { svg: icon } };";

#[cfg(unix)]
#[test]
fn rejects_entry_symlink_to_svg() {
    let temporary = write_plugin(&[("client/icon.svg", SVG)]);
    let root = temporary.path().join("plugin");
    std::os::unix::fs::symlink("client/icon.svg", root.join("index.client.ts")).unwrap();
    assert!(matches!(
        compile_test_plugin(&temporary),
        Err(CompileError::InvalidEntry(error))
            if error.path.ends_with("client/icon.svg")
                && error.reason.starts_with("unsupported module extension:")
    ));
}

#[test]
fn client_svg_preserves_markup_and_changes_bundle_hash() {
    let temporary = write_plugin(&[
        (
            "index.client.ts",
            "export { default } from './client/main';",
        ),
        ("client/main.ts", ICON_MODULE),
        ("client/icon.svg", SVG),
    ]);
    let bundle = || {
        let graph = compile_test_plugin(&temporary).unwrap().client.unwrap();
        paseo_plugin_compiler::emit_client_bundle(&graph).unwrap()
    };
    let before = bundle();
    assert!(
        before.contains(&serde_json::to_string(SVG).unwrap()),
        "{before}"
    );
    write_file(
        &temporary.path().join("plugin"),
        "client/icon.svg",
        "<svg/>",
    );
    assert_ne!(
        ContentHash::sha256(before.as_bytes()),
        ContentHash::sha256(bundle().as_bytes())
    );
}

#[test]
fn server_svg_is_a_default_export_with_no_dependencies() {
    let temporary = write_plugin(&[
        (
            "index.server.ts",
            "export { default } from './server/main';",
        ),
        ("server/main.ts", ICON_MODULE),
        ("server/icon.svg", SVG),
    ]);
    let graph = compile_test_plugin(&temporary).unwrap().server.unwrap();
    let key = ModuleSpecifier::Local("server/icon.svg".into());
    let main = &graph.modules[&ModuleSpecifier::Local("server/main.ts".into())];
    assert_eq!(main.resolved_imports["./icon.svg"], key);
    let icon = &graph.modules[&key];
    assert!(icon.imports.is_empty() && icon.validation_imports.is_empty());
    assert_eq!(
        icon.source,
        format!("export default {};", serde_json::to_string(SVG).unwrap())
    );
    assert_eq!(icon.hash, ContentHash::sha256(icon.source.as_bytes()));
}

#[test]
fn rejects_cross_boundary_svg_import() {
    let temporary = write_plugin(&[
        (
            "index.client.ts",
            "export { default } from './client/main';",
        ),
        (
            "client/main.ts",
            "import x from '../server/x.svg'; export default x;",
        ),
        ("server/x.svg", SVG),
    ]);
    assert!(matches!(
        compile_test_plugin(&temporary),
        Err(CompileError::BoundaryViolation(_))
    ));
}

#[test]
fn skips_svg_when_probing_and_rejects_other_assets() {
    for (specifier, kind) in [
        ("./icon", UnsupportedModuleKind::MissingRelative),
        ("./icons", UnsupportedModuleKind::MissingRelative),
        ("./icon.png", UnsupportedModuleKind::UnsupportedExtension),
        ("./icon.css", UnsupportedModuleKind::UnsupportedExtension),
    ] {
        let temporary = write_plugin(&[
            (
                "index.client.ts",
                "export { default } from './client/main';",
            ),
            (
                "client/main.ts",
                &format!("import x from '{specifier}'; export default x;"),
            ),
            ("client/icon.svg", SVG),
            ("client/icons/index.svg", SVG),
        ]);
        let error = compile_test_plugin(&temporary).unwrap_err();
        assert!(
            matches!(error, CompileError::UnsupportedModule(ref unsupported)
            if unsupported.kind == kind && unsupported.specifier == specifier),
            "{error:?}"
        );
    }
}

#[test]
fn compiles_explicit_json_imports_as_default_values() {
    let temporary = write_plugin(&[
        (
            "index.client.ts",
            "export { default } from './client/main';",
        ),
        (
            "client/main.ts",
            "import data from './data.json'; export default data;",
        ),
        ("client/data.json", r#"{"title":"Hello","count":2}"#),
    ]);
    let compiled = compile_test_plugin(&temporary).expect("JSON imports compile");
    let client = compiled.client.as_ref().unwrap();
    let module = client
        .modules
        .get(&ModuleSpecifier::Local("client/data.json".to_owned()))
        .expect("JSON module is part of the graph");
    assert_eq!(
        module.source,
        r#"export default {"title":"Hello","count":2};"#
    );
}

fn client_factory(files: &[(&str, &str)]) -> String {
    let plugin = compile_test_plugin(&write_plugin(files)).unwrap();
    let graph = plugin.client.unwrap();
    let source = paseo_plugin_compiler::emit_client_bundle(&graph).unwrap();
    assert_eq!(
        source,
        paseo_plugin_compiler::emit_client_bundle(&graph).unwrap()
    );
    assert!(source.starts_with("(function(require) {"), "{source}");
    assert!(source.ends_with("})"));
    assert!(!source.contains("@paseo/plugin-jsx"));
    let allocator = oxc_allocator::Allocator::default();
    let script =
        oxc_parser::Parser::new(&allocator, &source, oxc_span::SourceType::script()).parse();
    assert!(!script.diagnostics.has_errors(), "{:?}", script.diagnostics);
    assert_eq!(script.program.body.len(), 1);
    source
}

fn lowered_factory() -> String {
    client_factory(&[
        (
            "index.client.ts",
            r#"
            export { openExternal } from "./client/web";
            class Counter {
                #value = 1;
                async next() { this.#value += await Promise.resolve(1); return this.#value; }
            }
            async function* values() { yield await new Counter().next(); yield* [3]; }
            export default async () => {
                let sum = 0;
                for await (const value of values()) sum += value;
                return sum;
            };
        "#,
        ),
        (
            "client/web.ts",
            include_str!("../../../cli/src/commands/plugin_templates/client/web.ts"),
        ),
    ])
}

#[test]
fn lowers_client_async_syntax_and_scopes_helpers_to_factory() {
    let compiled = compile_directory(&fixture_root(), None).unwrap();
    let fixture =
        paseo_plugin_compiler::emit_client_bundle(compiled.client.as_ref().unwrap()).unwrap();
    let lowered = lowered_factory();
    for source in [&fixture, &lowered] {
        assert!(!source.contains("@oxc-project/runtime"));
        for token in source.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$') {
            assert!(!matches!(token, "async" | "await"), "{source}");
        }
    }
    assert!(!lowered.contains("#value"));
    assert_eq!(lowered.matches("const __helpers =").count(), 1);
}

fn interop_factory() -> String {
    client_factory(&[
        (
            "index.client.tsx",
            r#"
            import React, { useMemo as memo } from 'react';
            import zod from 'zod';
            import * as Native from 'react-native';
            import read, { next, count as current, Box, name, bare } from './client/barrel';
            import * as all from './client/barrel';
            import Empty from './client/empty';
            import Example from './client/example';
            export { current as counter };
            export * as state from './client/barrel';
            export const lazy = () => import('./client/lazy');
            export const broken = () => import('./client/broken');
            export const lazyAgain = () => import(`./client/lazy.ts`);
            export default function setup(client) {
                const before = current;
                next();
                const shadow = (current) => ({current});
                const __prequire = 'local';
                client.addWorkspacePanel({
                   id: 'hello', title: name, Component: () => <Native.Text>{memo(() => read())}</Native.Text>
                });
                client.check({ before, current, shadow: shadow(42), local: __prequire, react: React,
                    zod, bare: bare(), live: all.renamed, box: new Box().value,
                    empty: new Empty().value, example: new Example().value });
                return () => next();
            }
        "#,
        ),
        (
            "client/barrel.ts",
            r#"
            export * from './state';
            export { count as renamed, default } from './state';
            export const name = 'Counter';
        "#,
        ),
        (
            "client/state.ts",
            r#"
            export let count = 1;
            export function next() { count += 1; }
            export function bare() { return this; }
            export class Box { value = count; }
            export const { name } = { name: 'hidden' };
            export default () => count;
        "#,
        ),
        ("client/empty.ts", "export default class { value = 3; }"),
        (
            "client/broken.ts",
            "export const partial = true; throw new Error('evaluation failed');",
        ),
        (
            "client/example.ts",
            "export default class Example { value = 4; }",
        ),
        (
            "client/lazy.ts",
            r#"
            globalThis.lazyRuns ??= 0;
            globalThis.lazyRuns++;
            export default function() { return globalThis.lazyRuns; }
        "#,
        ),
    ])
}

#[test]
fn emits_script_with_resolved_paths_getters_and_lazy_imports() {
    let source = interop_factory();
    assert!(source.contains("react/jsx-runtime"));
    assert!(source.contains("client/lazy.ts"));
    assert!(!source.contains("import("));
    assert!(source.contains("Promise.resolve().then("));
    assert!(!source.contains("??="));
    assert!(source.contains("this.value = 3;"));
    for name in [
        "default", "count", "next", "Box", "name", "renamed", "counter", "state",
    ] {
        assert!(
            source.contains(&format!("\"{name}\", () =>")),
            "{name}: {source}"
        );
    }
}

#[test]
fn default_reexports_and_automatic_jsx_fallback_use_host_modules() {
    let source = client_factory(&[
        (
            "index.client.tsx",
            "export { default } from './client/view';",
        ),
        (
            "client/view.tsx",
            r#"
            import { Text } from 'react-native';
            import { Fragment } from 'react/jsx-runtime';
            import { Markdown } from '@getpaseo/plugin/client/react-native';
            export default (props) => <Fragment><Text {...props} key="a"/><Markdown/></Fragment>;
        "#,
        ),
    ]);
    assert!(source.contains("\"react\""));
    assert!(source.contains("\"react/jsx-runtime\""));
    assert!(source.contains("\"@getpaseo/plugin/client/react-native\""));
    assert!(source.contains("\"client/view.tsx\""));
}

#[test]
#[ignore = "requires Node.js on PATH"]
fn node_evaluates_client_factories() {
    let compiled = compile_directory(&fixture_root(), None).unwrap();
    let fixture =
        paseo_plugin_compiler::emit_client_bundle(compiled.client.as_ref().unwrap()).unwrap();
    let status = std::process::Command::new("node")
        .arg(test_paths::manifest_dir().join("tests/client_factory.cjs"))
        .arg(interop_factory())
        .arg(fixture)
        .arg(lowered_factory())
        .status()
        .expect("start Node.js");
    assert!(status.success());
}
