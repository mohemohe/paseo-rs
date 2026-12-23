//! npm packages and CommonJS modules, evaluated by Node where it matters.
use crate::compiler::{compile_test_plugin, write_file, write_plugin};
use std::process::Command;

use paseo_plugin_compiler::{
    CompileError, ModuleFormat, ModuleGraph, ModuleSpecifier, UnsupportedModuleKind,
    emit_client_bundle, emit_server_bundle,
};

/// Run a bundle with Node's own `require` and return what its default export returns.
fn run(factory: &str) -> String {
    let directory = tempfile::tempdir().unwrap();
    let script = directory.path().join("run.cjs");
    std::fs::write(
        &script,
        format!(
            "const factory = (0, eval)({});\nPromise.resolve(factory(require).default()).then(value => console.log(JSON.stringify(value)));",
            serde_json::to_string(factory).unwrap()
        ),
    )
    .unwrap();
    let output = Command::new("node").arg(&script).output().expect("node");
    assert!(
        output.status.success(),
        "{}\n{factory}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn server(files: &[(&str, &str)]) -> ModuleGraph {
    compile_test_plugin(&write_plugin(files))
        .unwrap()
        .server
        .unwrap()
}

fn unsupported(files: &[(&str, &str)]) -> (UnsupportedModuleKind, String) {
    match compile_test_plugin(&write_plugin(files)).unwrap_err() {
        CompileError::UnsupportedModule(error) => (error.kind, error.message),
        error => panic!("{error}"),
    }
}

#[test]
fn bundles_packages_of_either_format() {
    let files = [
        (
            "index.server.ts",
            r#"
            import esm, { twice } from "esm-package/twice";
            import classic, { shout } from "@scope/classic";
            import data from "@scope/classic/data.json";
            import type { Missing } from "not-installed";
            import path from "path";
            const local = require("./server/local.cjs");
            export default async (): Promise<Missing> => {
                const lazy = await import("lazy");
                return [esm, twice(2), classic.shout("a"), shout("b"), data.name,
                    path.sep.length, local.answer, local.self, lazy.default.name, lazy.name] as any;
            };
        "#,
        ),
        (
            "server/local.cjs",
            // Only sloppy mode has octal literals and assigns undeclared names.
            r#"undeclared = 042; exports.answer = undeclared; exports.self = this === exports;"#,
        ),
        (
            "node_modules/esm-package/package.json",
            r##"{"name":"esm-package","type":"module","exports":{"./twice":{"import":"./lib/twice.js"}},"imports":{"#factor":{"node":"./lib/two.js","default":"./missing.js"}}}"##,
        ),
        (
            "node_modules/esm-package/lib/twice.js",
            r##"import factor from "#factor"; import * as all from "./re-export.js"; export const twice = n => n * factor; export default Object.keys(all).sort().join();"##,
        ),
        ("node_modules/esm-package/lib/two.js", "export default 2;"),
        (
            "node_modules/esm-package/lib/re-export.js",
            r#"export * from "@scope/classic"; export const own = 1;"#,
        ),
        (
            "node_modules/@scope/classic/package.json",
            r#"{"name":"@scope/classic","main":"./lib"}"#,
        ),
        (
            "node_modules/@scope/classic/lib/index.js",
            r#"
            "use strict";
            let optional = "none";
            try { optional = require("not-installed"); } catch {}
            const os = require("node:os");
            module.exports = { shout: require("./shout").shout, optional, eol: os.EOL };
        "#,
        ),
        (
            "node_modules/@scope/classic/lib/shout.js",
            r#"(function (root, factory) {
                if (typeof define === "function" && define.amd) define(["exports"], factory);
                else if (typeof exports === "object") factory(exports);
                else factory(root.shout = {});
            })(this, function (exports) { exports.shout = text => text.toUpperCase() + "!"; });"#,
        ),
        (
            "node_modules/@scope/classic/data.json",
            r#"{"name":"data"}"#,
        ),
        (
            "node_modules/lazy/index.js",
            "module.exports = function named() {};",
        ),
    ];
    let graph = server(&files);
    assert!(graph.uses_commonjs());
    assert!(graph.has_dependencies());
    let format = |key: &str| graph.modules[&ModuleSpecifier::Local(key.to_owned())].format;
    assert_eq!(
        format("node_modules/esm-package/lib/twice.js"),
        ModuleFormat::Esm
    );
    assert_eq!(format("server/local.cjs"), ModuleFormat::CommonJs);
    assert_eq!(
        run(&emit_server_bundle(&graph).unwrap()),
        r#"["eol,optional,own,shout",4,"A!","B!","data",1,34,true,"named","named"]"#
    );
}

#[test]
fn packages_answer_import_and_require_with_their_own_files() {
    let graph = server(&[
        (
            "index.server.ts",
            r#"import * as imported from "dual"; export default () => [imported.kind, require("dual").kind];"#,
        ),
        (
            "node_modules/dual/package.json",
            r#"{"name":"dual","exports":{"require":"./index.cjs","import":"./index.mjs"}}"#,
        ),
        (
            "node_modules/dual/index.mjs",
            r#"export const kind = "import";"#,
        ),
        (
            "node_modules/dual/index.cjs",
            r#"exports.kind = "require";"#,
        ),
    ]);
    assert_eq!(
        run(&emit_server_bundle(&graph).unwrap()),
        r#"["import","require"]"#
    );
}

#[test]
fn default_imports_of_transpiled_modules_follow_the_importer() {
    let transpiled =
        "Object.defineProperty(exports, '__esModule', { value: true }); exports.default = 'inner';";
    let graph = server(&[
        (
            "index.server.ts",
            r#"import own from "transpiled"; import fromNode from "node-package"; export default () => [own, fromNode];"#,
        ),
        ("node_modules/transpiled/index.js", transpiled),
        (
            "node_modules/node-package/package.json",
            r#"{"type":"module","main":"index.js"}"#,
        ),
        (
            "node_modules/node-package/index.js",
            r#"import value from "transpiled"; export default value.default;"#,
        ),
    ]);
    assert_eq!(
        run(&emit_server_bundle(&graph).unwrap()),
        r#"["inner","inner"]"#
    );
}

#[test]
fn compiles_typescript_commonjs_syntax() {
    let graph = server(&[
        (
            "index.server.ts",
            r#"import add = require("./server/add"); import path = require("node:path"); export default () => [add(1, 2), path.posix.sep];"#,
        ),
        (
            "server/add.ts",
            "function add(a: number, b: number): number { return a + b; }\nexport = add;\n",
        ),
    ]);
    assert_eq!(run(&emit_server_bundle(&graph).unwrap()), r#"[3,"/"]"#);
}

#[test]
fn client_bundles_read_the_module_field_and_lower_packages() {
    let plugin = compile_test_plugin(&write_plugin(&[
        (
            "index.client.ts",
            r#"import { kind } from "browserish"; import { load } from "browserish/load"; export default async () => [kind, await load()];"#,
        ),
        (
            "node_modules/browserish/package.json",
            r#"{"name":"browserish","main":"main.js","module":"module.js","browser":"browser.js"}"#,
        ),
        ("node_modules/browserish/main.js", r#"exports.kind = "main";"#),
        ("node_modules/browserish/module.js", r#"export const kind = "module";"#),
        ("node_modules/browserish/browser.js", r#"export const kind = "browser";"#),
        (
            "node_modules/browserish/load.js",
            r#"exports.load = async () => { const { value } = await import("./value"); return value; };"#
        ),
        ("node_modules/browserish/value.js", "exports.value = typeof exports;"),
    ]))
    .unwrap();
    let bundle = emit_client_bundle(plugin.client.as_ref().unwrap()).unwrap();
    assert!(!bundle.contains("async ("), "{bundle}");
    assert_eq!(run(&bundle), r#"["module","object"]"#);
}

#[test]
fn packages_run_under_the_rules_of_their_importer() {
    let (kind, _) = unsupported(&[
        (
            "index.client.ts",
            r#"import "needs-node"; export default () => {};"#,
        ),
        ("node_modules/needs-node/index.js", r#"require("fs");"#),
    ]);
    assert_eq!(kind, UnsupportedModuleKind::NodeBuiltin);

    let (kind, message) = unsupported(&[
        (
            "index.server.ts",
            r#"import "needs-react"; export default () => {};"#,
        ),
        ("node_modules/needs-react/index.js", r#"require("react");"#),
    ]);
    assert_eq!(kind, UnsupportedModuleKind::ClientOnly, "{message}");

    let (kind, message) = unsupported(&[
        (
            "index.server.ts",
            r#"import "./shared/value"; export default () => {};"#,
        ),
        ("shared/value.ts", r#"import "outer"; export {};"#),
        ("node_modules/outer/index.js", r#"require("inner");"#),
        ("node_modules/inner/index.js", r#"require("fs");"#),
    ]);
    assert_eq!(kind, UnsupportedModuleKind::NodeBuiltin, "{message}");
    assert!(message.contains("node_modules/inner/index.js"), "{message}");

    let (kind, message) = unsupported(&[
        (
            "index.server.ts",
            r#"import "outer"; export default () => {};"#,
        ),
        ("node_modules/outer/index.js", r#"require("missing");"#),
    ]);
    assert_eq!(kind, UnsupportedModuleKind::UnknownNpm, "{message}");
    assert!(message.contains("\"missing\""), "{message}");
}

#[cfg(unix)]
#[test]
fn accepts_linked_packages_but_not_other_files_outside() {
    use std::os::unix::fs::symlink;

    let temporary = write_plugin(&[(
        "index.server.ts",
        r#"import { value } from "linked"; export default () => value;"#,
    )]);
    let outside = temporary.path().join("workspace/linked");
    write_file(&outside, "package.json", r#"{"name":"linked"}"#);
    write_file(
        &outside,
        "index.js",
        r#"exports.value = require("./lib/value").value;"#,
    );
    write_file(&outside, "lib/value.ts", "export const value: number = 7;");
    let plugin = temporary.path().join("plugin");
    std::fs::create_dir(plugin.join("node_modules")).unwrap();
    symlink(&outside, plugin.join("node_modules/linked")).unwrap();
    let graph = compile_test_plugin(&temporary).unwrap().server.unwrap();
    assert!(
        graph.modules.contains_key(&ModuleSpecifier::Local(
            "@linked/linked/lib/value.ts".into()
        )),
        "{:?}",
        graph.modules.keys()
    );
    assert_eq!(run(&emit_server_bundle(&graph).unwrap()), "7");

    // The rest of the workspace does not come with the package.
    write_file(temporary.path(), "workspace/other.js", "exports.value = 8;");
    write_file(
        &outside,
        "index.js",
        r#"module.exports = require("../other");"#,
    );
    let error = compile_test_plugin(&temporary).unwrap_err();
    assert!(
        matches!(error, CompileError::BoundaryViolation(_)),
        "{error}"
    );
}

#[test]
fn deep_import_chains_do_not_exhaust_the_stack() {
    let mut files = vec![(
        "index.server.ts".to_owned(),
        r#"import { value } from "deep"; export default () => value;"#.to_owned(),
    )];
    files.push((
        "node_modules/deep/index.js".to_owned(),
        r#"export { value } from "./0.js";"#.to_owned(),
    ));
    for index in 0..1500 {
        files.push((
            format!("node_modules/deep/{index}.js"),
            format!(r#"export {{ value }} from "./{}.js";"#, index + 1),
        ));
    }
    files.push((
        "node_modules/deep/1500.js".to_owned(),
        "export const value = 1;".to_owned(),
    ));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    assert_eq!(server(&files).modules.len(), 1503);
}
