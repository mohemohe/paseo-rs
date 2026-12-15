//! Catalog wire format. Oxc 0.161's Module::CommonJS handles TS-specific syntax,
//! but leaves ordinary ESM declarations in place. Rewrite the transformed JS,
//! using the graph's canonical resolutions and Oxc's lexical reference IDs.
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Declaration, ExportDefaultDeclarationKind, Expression, IdentifierReference,
    ImportDeclarationSpecifier, ImportExpression, ObjectProperty, Statement, StringLiteral,
};
use oxc_ast_visit::{Visit, walk};
use oxc_codegen::Codegen;
use oxc_diagnostics::Diagnostics;
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_transformer::{TransformOptions, Transformer};

use crate::transform::{convert_diagnostics, dynamic_specifier};
use crate::{
    CompileError, CompiledModule, DiagnosticPhase, InvalidEntryError, JSX_IMPORT_SOURCE,
    JSX_RUNTIME_SPECIFIER, ModuleGraph, ModuleSpecifier,
};

/// Emit the expression consumed by Paseo's factory(runtimeRequire) evaluator.
pub fn emit_client_bundle(graph: &ModuleGraph) -> Result<String, CompileError> {
    let entry = graph.entry.as_str();
    if graph.entry_module().is_none() {
        return Err(invalid(entry, "missing client entry"));
    }
    let mut source = String::from(
        "(function(require) {\nconst module = { exports: {} };\nconst exports = module.exports;\n",
    );
    source.push_str(include_str!("client_factory.js"));
    for (key, module) in &graph.modules {
        let ModuleSpecifier::Local(path) = key else {
            return Err(invalid(key.as_str(), "expected a local client module"));
        };
        emit_module(&mut source, path, module)?;
    }
    writeln!(source, "module.exports = __require({});", quote(entry)).unwrap();
    source.push_str("return module.exports;\n})");
    lower_script(entry, &source)
}

fn invalid(path: &str, reason: &str) -> CompileError {
    CompileError::InvalidEntry(InvalidEntryError {
        path: path.into(),
        reason: reason.into(),
    })
}

fn check(path: &str, diagnostics: Diagnostics, phase: DiagnosticPhase) -> Result<(), CompileError> {
    if diagnostics.has_errors() {
        return Err(CompileError::TransformDiagnostics(convert_diagnostics(
            diagnostics,
            path,
            phase,
        )));
    }
    Ok(())
}

// Lower only the catalog script. The server and the legacy Boa loader still use
// the original ESM graph. Parsing as a script also catches top-level await.
fn lower_script(entry: &str, source: &str) -> Result<String, CompileError> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::script()).parse();
    check(entry, parsed.diagnostics, DiagnosticPhase::Parse)?;
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new_compiler().build(&program);
    check(entry, semantic.diagnostics, DiagnosticPhase::Semantic)?;
    let mut options = TransformOptions::from_target("es2020").expect("valid ES target");
    // v0.20.3 compiler-build.ts disables esbuild's async-await feature
    // even at ES2020. Oxc splits that lowering across two passes.
    options.env.es2017.async_to_generator = true;
    options.env.es2018.async_generator_functions = true;
    options.assumptions.set_public_class_fields = true;
    let result = Transformer::new(&allocator, Path::new("client.js"), &options)
        .build_with_scoping(semantic.semantic.into_scoping(), &mut program);
    check(entry, result.diagnostics, DiagnosticPhase::Transform)?;
    let [imports @ .., Statement::ExpressionStatement(factory)] = program.body.as_mut_slice()
    else {
        return Err(invalid(entry, "expected a client factory expression"));
    };
    if !imports.is_empty() {
        // Oxc's inline mode is unimplemented. Keep its collision-free names,
        // binding them to local implementations instead of host dependencies.
        let mut helpers = String::from(include_str!("client_helpers.js"));
        let mut needed = HashSet::new();
        for import in imports {
            let Some((binding, name)) = helper_import(import) else {
                return Err(invalid(
                    entry,
                    "unexpected statement outside client factory",
                ));
            };
            needed.insert(name);
            match name {
                "classPrivateFieldGet2" | "classPrivateFieldSet2" => {
                    needed.insert("assertClassBrand");
                }
                "asyncGeneratorDelegate" => {
                    needed.insert("awaitAsyncGenerator");
                }
                _ => {}
            }
            writeln!(helpers, "const {binding} = __helpers.{name};").unwrap();
        }
        let mut parsed = Parser::new(
            &allocator,
            allocator.alloc_str(&helpers),
            SourceType::script(),
        )
        .parse();
        check(entry, parsed.diagnostics, DiagnosticPhase::Parse)?;
        let Statement::VariableDeclaration(decl) = &mut parsed.program.body[0] else {
            unreachable!("client_helpers.js starts with a variable declaration")
        };
        let Some(Expression::ObjectExpression(object)) = &mut decl.declarations[0].init else {
            unreachable!("client_helpers.js defines an object")
        };
        object.properties.retain(|property| {
            property
                .key()
                .is_some_and(|key| needed.iter().any(|name| key.is_specific_literal_name(name)))
        });
        if object.properties.len() != needed.len() {
            return Err(invalid(entry, "unsupported client helper"));
        }
        let Expression::FunctionExpression(function) =
            factory.expression.get_inner_expression_mut()
        else {
            return Err(invalid(entry, "expected a client factory function"));
        };
        let statements = &mut function.body.as_mut().unwrap().statements;
        let count = parsed.program.body.len();
        statements.extend(parsed.program.body);
        statements.rotate_right(count);
    }
    let mut codegen = Codegen::new();
    codegen.print_expression(factory.expression.get_inner_expression());
    // Oxc parenthesizes a leading function expression. Print just the
    // expression, as a trailing statement semicolon breaks the app evaluator.
    Ok(codegen.into_source_text())
}

fn helper_import<'a>(statement: &'a Statement<'_>) -> Option<(&'a str, &'a str)> {
    let Statement::VariableDeclaration(declaration) = statement else {
        return None;
    };
    let [declarator] = declaration.declarations.as_slice() else {
        return None;
    };
    let binding = declarator.id.get_binding_identifier()?;
    let Expression::CallExpression(call) = declarator.init.as_ref()? else {
        return None;
    };
    let path = call.common_js_require()?.value.as_str()?;
    Some((
        binding.name.as_str(),
        path.strip_prefix("@oxc-project/runtime/helpers/")?,
    ))
}

fn quote(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize to JSON")
}

fn resolve(module: &CompiledModule, specifier: &str) -> Option<String> {
    let target = module.resolved_imports.get(specifier)?;
    let name = match target {
        // Oxc uses the package root for the createElement fallback when a key
        // follows a spread. React exports that function on the root module.
        ModuleSpecifier::Host(host) if host == JSX_RUNTIME_SPECIFIER => {
            if specifier == JSX_IMPORT_SOURCE {
                "react"
            } else {
                "react/jsx-runtime"
            }
        }
        _ => target.as_str(),
    };
    Some(quote(name))
}

fn emit_module(out: &mut String, path: &str, module: &CompiledModule) -> Result<(), CompileError> {
    let allocator = Allocator::default();
    let source = &module.source;
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    check(path, parsed.diagnostics, DiagnosticPhase::Parse)?;
    let program = parsed.program;
    let semantic = SemanticBuilder::new_compiler().build(&program);
    check(path, semantic.diagnostics, DiagnosticPhase::Semantic)?;
    let scoping = semantic.semantic.into_scoping();

    let mut prefix = String::from("__p");
    while source.contains(&prefix) {
        prefix.push('$');
    }
    let require = format!("{prefix}require");
    let exports = format!("{prefix}exports");
    writeln!(
        out,
        "__modules[{}] = function({prefix}module, {exports}, {require}) {{\n\"use strict\";",
        quote(path)
    )
    .unwrap();
    let mut references = References {
        module,
        require: &require,
        scoping: &scoping,
        bindings: HashMap::new(),
        edits: Vec::new(),
        unresolved: false,
    };
    // All explicit getters must exist before loading dependencies (cycles,
    // and explicit exports taking precedence over star exports).
    let mut export = |key: &str, value: &str| {
        writeln!(
            out,
            "{require}.export({exports}, {}, () => {value});",
            quote(key)
        )
        .unwrap();
    };
    let mut loads = String::new();
    let mut dependency = |literal: &StringLiteral<'_>| {
        let target = literal
            .value
            .as_str()
            .and_then(|s| resolve(module, s))
            .ok_or_else(|| invalid(path, "unresolved client import"))?;
        let name = format!("{prefix}dep{}", literal.span.start);
        writeln!(loads, "const {name} = {require}.esm({require}({target}));").unwrap();
        Ok::<_, CompileError>(name)
    };
    let mut stars = String::new();
    let mut aliases = Vec::new();
    for statement in &program.body {
        let span = statement.span();
        match statement {
            Statement::ImportDeclaration(import) => {
                let ns = dependency(&import.source)?;
                for spec in import.specifiers.iter().flatten() {
                    let value = match spec {
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                            format!("{ns}.default")
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => ns.clone(),
                        ImportDeclarationSpecifier::ImportSpecifier(item) => {
                            format!("{ns}[{}]", quote(item.imported.name().as_str()))
                        }
                    };
                    references.bindings.insert(spec.symbol_id(), value);
                }
            }
            Statement::ExportFromDeclaration(from) => {
                let ns = dependency(&from.source)?;
                for spec in &from.specifiers {
                    export(
                        spec.exported.name().as_str(),
                        &format!("{ns}[{}]", quote(spec.local.name().as_str())),
                    );
                }
            }
            Statement::ExportAllDeclaration(all) => {
                let ns = dependency(&all.source)?;
                if let Some(name) = &all.exported {
                    export(name.name().as_str(), &ns);
                } else {
                    writeln!(stars, "{require}.star({exports}, {ns});").unwrap();
                }
            }
            Statement::ExportNamedDeclaration(named) => aliases.extend(&named.specifiers),
            Statement::ExportDeclaration(decl) => {
                let declaration = &decl.declaration;
                if let Declaration::VariableDeclaration(vars) = declaration {
                    for var in &vars.declarations {
                        for id in var.id.get_binding_identifiers() {
                            export(id.name.as_str(), id.name.as_str());
                        }
                    }
                } else if let Some(id) = declaration.id() {
                    export(id.name.as_str(), id.name.as_str());
                }
                references.edits.push((
                    Span::new(span.start, declaration.span().start),
                    String::new(),
                ));
                continue;
            }
            Statement::ExportDefaultDeclaration(default) => {
                let declaration = &default.declaration;
                let id = match declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => f.id.as_ref(),
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => c.id.as_ref(),
                    _ => None,
                };
                let replacement = if let Some(id) = id {
                    export("default", id.name.as_str());
                    String::new()
                } else {
                    export("default", &format!("{prefix}default"));
                    references
                        .edits
                        .push((Span::new(span.end, span.end), ";\n".into()));
                    format!("const {prefix}default = ")
                };
                references
                    .edits
                    .push((Span::new(span.start, declaration.span().start), replacement));
                continue;
            }
            _ => continue,
        }
        references.edits.push((span, String::new()));
    }
    // An export list can precede the corresponding import declaration.
    for spec in aliases {
        let local = spec.local.name();
        let value = references.bindings.get(
            &scoping
                .get_root_binding(local.into())
                .ok_or_else(|| invalid(path, "unbound client export"))?,
        );
        export(
            spec.exported.name().as_str(),
            value.map_or(local.as_str(), String::as_str),
        );
    }

    out.push_str(&loads);
    out.push_str(&stars);
    references.visit_program(&program);
    if references.unresolved {
        return Err(invalid(path, "unresolved client dynamic import"));
    }
    references
        .edits
        .sort_by_key(|(span, _)| (span.start, span.end));
    let mut at = 0;
    for (span, replacement) in references.edits {
        out.push_str(&source[at..span.start as usize]);
        out.push_str(&replacement);
        at = span.end as usize;
    }
    out.push_str(&source[at..]);
    out.push_str("\n};\n");
    Ok(())
}

struct References<'a> {
    module: &'a CompiledModule,
    require: &'a str,
    scoping: &'a Scoping,
    bindings: HashMap<SymbolId, String>,
    edits: Vec<(Span, String)>,
    unresolved: bool,
}

impl References<'_> {
    fn binding(&self, id: &IdentifierReference<'_>) -> Option<&str> {
        let symbol = self
            .scoping
            .get_reference(id.reference_id.get()?)
            .symbol_id()?;
        self.bindings.get(&symbol).map(String::as_str)
    }
}

impl<'a> Visit<'a> for References<'_> {
    // Replaced in full above, including local references inside export lists.
    fn visit_export_named_declaration(&mut self, _: &oxc_ast::ast::ExportNamedDeclaration<'a>) {}

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if let Some(value) = self.binding(id) {
            // Read on each use for live bindings. The comma strips the namespace
            // receiver so a bare imported function call still has undefined this.
            self.edits.push((id.span, format!("(0, {value})")));
        }
    }

    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if property.shorthand
            && let Some(id) = property.value.get_identifier_reference()
            && let Some(value) = self.binding(id)
        {
            self.edits
                .push((property.span, format!("{}: {value}", id.name)));
        } else {
            walk::walk_object_property(self, property);
        }
    }

    fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
        if let Some(path) = dynamic_specifier(import).and_then(|s| resolve(self.module, s)) {
            self.edits
                .push((import.span, format!("{}.dynamic({path})", self.require)));
        } else {
            self.unresolved = true;
        }
    }
}
