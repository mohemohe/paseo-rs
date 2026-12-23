use std::collections::HashMap;
use std::path::Path;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingIdentifier, CallExpression, Declaration, Expression, IdentifierReference,
    ImportExpression, ObjectProperty, Program, Statement, TSImportEqualsDeclaration, TSImportType,
    TSModuleReference, TryStatement,
};
use oxc_ast_visit::{Visit, VisitMut, walk, walk_mut};
use oxc_codegen::Codegen;
use oxc_diagnostics::{Diagnostics, Severity};
use oxc_parser::Parser;
use oxc_semantic::{IsGlobalReference, Scoping, SemanticBuilder, SymbolId};
use oxc_span::{FileExtension, GetSpan, SourceType, Span};
use oxc_transformer::{JsxRuntime, Module, TransformOptions, Transformer};

use crate::types::{
    CompileDiagnostic, CompileError, ContentHash, DiagnosticPhase, DiagnosticSeverity,
    InvalidEntryError, JSX_IMPORT_SOURCE, ModuleFormat, SourceSpan, UnsupportedModuleKind,
};

#[derive(Clone, Debug)]
pub(crate) struct RequestedImport {
    pub specifier: String,
    pub span: SourceSpan,
    pub is_type: bool,
}

/// An import that remains in the transformed module.
#[derive(Clone, Debug)]
pub(crate) struct OutputImport {
    pub specifier: String,
    pub span: SourceSpan,
    /// `import()` rather than a declaration.
    pub dynamic: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct RequiredModule {
    pub specifier: String,
    pub span: SourceSpan,
    /// Inside `try`, so that the module can do without the package.
    pub guarded: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct UnsupportedSyntaxUse {
    pub kind: UnsupportedModuleKind,
    pub span: SourceSpan,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub(crate) struct TransformedModule {
    pub source: String,
    pub hash: ContentHash,
    pub requested_imports: Vec<RequestedImport>,
    pub output_specifiers: Vec<OutputImport>,
    pub required: Vec<RequiredModule>,
    pub format: ModuleFormat,
    pub uses_commonjs: bool,
    pub unsupported_syntax: Vec<UnsupportedSyntaxUse>,
    pub diagnostics: Vec<CompileDiagnostic>,
    pub has_default_export: bool,
}

pub(crate) fn transform_module(
    absolute_path: &Path,
    relative_path: &str,
    source: &str,
    dependency: bool,
) -> Result<TransformedModule, CompileError> {
    let source_type = SourceType::from_path(absolute_path).map_err(|error| {
        CompileError::InvalidEntry(InvalidEntryError {
            path: absolute_path.to_path_buf(),
            reason: format!("unsupported module extension: {error}"),
        })
    })?;

    let allocator = Allocator::default();
    let parse = |source_type| Parser::new(&allocator, source, source_type).parse();
    // Like esbuild, tell CommonJS from ES modules by syntax rather than by name.
    let commonjs = !source_type.is_module()
        && !source_type.is_typescript_definition()
        && {
            let parsed = parse(source_type.with_unambiguous(true));
            !parsed.module_record.has_module_syntax || has_export_assignment(&parsed.program)
        }
        && {
            // Only top-level await can make such a file an ES module. Report the
            // errors of a broken one as for every other ES module.
            let parsed = parse(source_type.with_commonjs(true));
            let by_name = matches!(
                source_type.extension(),
                Some(FileExtension::Cjs | FileExtension::Cts)
            );
            !parsed.diagnostics.has_errors()
                && (dependency || by_name || uses_commonjs(&parsed.program))
        };
    let parsed = parse(if commonjs {
        source_type.with_commonjs(true)
    } else {
        source_type.with_module(true)
    });
    let mut program = parsed.program;
    let module_record = parsed.module_record;

    let mut diagnostics =
        convert_diagnostics(parsed.diagnostics, relative_path, DiagnosticPhase::Parse);
    if has_errors(&diagnostics) {
        return Err(CompileError::TransformDiagnostics(diagnostics));
    }
    // Packages ship compiled JSX that can still carry the pragma comment.
    if !dependency
        && let Some(diagnostic) =
            incompatible_jsx_pragma_diagnostic(&program, source, relative_path)
    {
        diagnostics.push(diagnostic);
        return Err(CompileError::TransformDiagnostics(diagnostics));
    }

    let mut requested_imports = Vec::new();
    for (specifier, requests) in &module_record.requested_modules {
        for request in requests {
            requested_imports.push(RequestedImport {
                specifier: specifier.as_str().to_owned(),
                span: span(request.span),
                is_type: request.is_type,
            });
        }
    }
    let mut import_type_scan = InlineImportTypeScan::default();
    import_type_scan.visit_program(&program);
    requested_imports.extend(import_type_scan.requests);
    let mut unsupported_syntax = Vec::new();
    let semantic = SemanticBuilder::new_compiler()
        .with_excess_capacity(2.0)
        .with_enum_eval(true)
        .build(&program);
    let semantic_diagnostics = convert_diagnostics(
        semantic.diagnostics,
        relative_path,
        DiagnosticPhase::Semantic,
    );
    let semantic_had_errors = has_errors(&semantic_diagnostics);
    diagnostics.extend(semantic_diagnostics);
    if semantic_had_errors {
        return Err(CompileError::TransformDiagnostics(diagnostics));
    }

    let scoping = semantic.semantic.into_scoping();
    let const_strings = collect_const_string_bindings(&program, &scoping);
    let mut pre_transform_scan = ModuleSyntaxScan::new(&scoping, const_strings);
    pre_transform_scan.visit_program(&program);
    requested_imports.extend(pre_transform_scan.dynamic);
    requested_imports.sort_by(|left, right| {
        (left.span.start, left.span.end, &left.specifier).cmp(&(
            right.span.start,
            right.span.end,
            &right.specifier,
        ))
    });
    requested_imports.dedup_by(|left, right| {
        left.specifier == right.specifier
            && left.span == right.span
            && left.is_type == right.is_type
    });

    unsupported_syntax.extend(pre_transform_scan.uses);

    let mut options = TransformOptions::default();
    options.jsx.runtime = JsxRuntime::Automatic;
    options.jsx.import_source = Some(JSX_IMPORT_SOURCE.to_owned());
    options.jsx.development = false;
    options.jsx.refresh = None;
    options.env.module = if has_typescript_commonjs_syntax(&program) {
        Module::CommonJS
    } else {
        Module::Esm
    };

    let transformed = Transformer::new(&allocator, absolute_path, &options)
        .build_with_scoping(scoping, &mut program);
    let transform_diagnostics = convert_diagnostics(
        transformed.diagnostics,
        relative_path,
        DiagnosticPhase::Transform,
    );
    let transform_had_errors = has_errors(&transform_diagnostics);
    diagnostics.extend(transform_diagnostics);
    if transform_had_errors {
        return Err(CompileError::TransformDiagnostics(diagnostics));
    }

    let output_semantic = SemanticBuilder::new_compiler().build(&program);
    let output_semantic_diagnostics = convert_diagnostics(
        output_semantic.diagnostics,
        relative_path,
        DiagnosticPhase::Semantic,
    );
    let output_semantic_had_errors = has_errors(&output_semantic_diagnostics);
    diagnostics.extend(output_semantic_diagnostics);
    if output_semantic_had_errors {
        return Err(CompileError::TransformDiagnostics(diagnostics));
    }
    let output_scoping = output_semantic.semantic.into_scoping();
    let output_const_strings = collect_const_string_bindings(&program, &output_scoping);

    let mut output_scan = ModuleSyntaxScan::new(&output_scoping, output_const_strings);
    output_scan.visit_program(&program);
    unsupported_syntax.extend(output_scan.uses);
    unsupported_syntax.sort_by_key(|usage| (usage.span.start, usage.span.end));
    unsupported_syntax.dedup_by(|left, right| {
        left.kind == right.kind && left.span == right.span && left.detail == right.detail
    });

    if dependency {
        // A package may import what it only learns at run time.
        unsupported_syntax.retain(|usage| usage.kind != UnsupportedModuleKind::DynamicImport);
    }
    let format = if commonjs {
        ModuleFormat::CommonJs
    } else {
        ModuleFormat::Esm
    };
    let uses_commonjs = output_scan.uses_commonjs;
    let required = output_scan.requires;

    let has_default_export = has_default_export(&program);
    let output_specifiers = collect_output_specifiers(&program, output_scan.dynamic);
    // Boa's parser treats the contextual keyword `using` as reserved in
    // expression position (for example `...using > 0 ? ...`). Rename only
    // bindings/references with that name so TypeScript/JavaScript using it as
    // an ordinary identifier keeps working in both plugin runtimes.
    if source_uses_identifier(&program, "using") {
        let replacement = if source.contains("__paseo_kw_using") {
            "__paseo_kw_using_"
        } else {
            "__paseo_kw_using"
        };
        let replacement: &str = allocator.alloc_str(replacement);
        let mut renamer = BoaIdentifierRenamer {
            from: "using",
            to: replacement,
        };
        renamer.visit_program(&mut program);
    }
    program.hashbang = None;
    let source = Codegen::new().build(&program).code;
    let hash = ContentHash::sha256(source.as_bytes());

    Ok(TransformedModule {
        source,
        hash,
        requested_imports,
        output_specifiers,
        required,
        format,
        uses_commonjs,
        unsupported_syntax,
        diagnostics,
        has_default_export,
    })
}

/// Rewrite ordinary identifiers named `using` in already-compiled JavaScript so
/// Boa's parser does not treat them as the reserved contextual keyword. Upstream
/// daemons can emit bundles from code such as `const using = ...; using > 0`
/// that does not pass through this crate's TypeScript transform.
pub fn normalize_module_source_for_boa(source: &str) -> String {
    if !source.contains("using") {
        return source.to_owned();
    }
    let Ok(source_type) = SourceType::from_path(Path::new("module.js")) else {
        return source.to_owned();
    };
    let source_type = source_type.with_module(true);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
    {
        return source.to_owned();
    }
    let mut program = parsed.program;
    if !source_uses_identifier(&program, "using") {
        return source.to_owned();
    }
    let mut replacement = "__paseo_kw_using".to_owned();
    while source.contains(&replacement) {
        replacement.push('_');
    }
    let replacement: &str = allocator.alloc_str(&replacement);
    let mut renamer = BoaIdentifierRenamer {
        from: "using",
        to: replacement,
    };
    renamer.visit_program(&mut program);
    Codegen::new().build(&program).code
}

fn has_errors(diagnostics: &[CompileDiagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
}

fn span(value: Span) -> SourceSpan {
    SourceSpan {
        start: value.start,
        end: value.end,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsxPragmaType {
    Jsx,
    JsxRuntime,
    JsxImportSource,
    JsxFrag,
}

struct JsxPragma<'a> {
    kind: JsxPragmaType,
    value: &'a str,
    start: usize,
    end: usize,
    next_index: usize,
}

fn incompatible_jsx_pragma_diagnostic(
    program: &Program<'_>,
    source: &str,
    relative_path: &str,
) -> Option<CompileDiagnostic> {
    if !program.source_type.is_jsx() {
        return None;
    }
    let first_statement = program.body.first()?;
    let leading_comments_end = program
        .comments
        .partition_point(|comment| comment.span.start < first_statement.span().start);

    for comment in &program.comments[..leading_comments_end] {
        let content_span = comment.content_span();
        let content = content_span.source_text(source);
        let mut index = 0;
        while let Some(pragma) = find_jsx_pragma(content, index) {
            index = pragma.next_index;
            let Some(message) = incompatible_jsx_pragma_message(&pragma) else {
                continue;
            };
            return Some(CompileDiagnostic {
                path: relative_path.to_owned(),
                span: Some(SourceSpan {
                    start: content_span.start + pragma.start as u32,
                    end: content_span.start + pragma.end as u32,
                }),
                message,
                severity: DiagnosticSeverity::Error,
                phase: DiagnosticPhase::Transform,
            });
        }
    }
    None
}

fn incompatible_jsx_pragma_message(pragma: &JsxPragma<'_>) -> Option<String> {
    match pragma.kind {
        JsxPragmaType::JsxRuntime if pragma.value == "automatic" => None,
        JsxPragmaType::JsxImportSource if pragma.value == JSX_IMPORT_SOURCE => None,
        JsxPragmaType::JsxRuntime => Some(format!(
            "JSX pragma @jsxRuntime {} is incompatible with Paseo; only @jsxRuntime automatic is supported",
            pragma.value
        )),
        JsxPragmaType::JsxImportSource => Some(format!(
            "JSX pragma @jsxImportSource {} is incompatible with Paseo; only {JSX_IMPORT_SOURCE} is supported",
            pragma.value
        )),
        JsxPragmaType::Jsx => Some(format!(
            "JSX pragma @jsx {} is incompatible with Paseo's automatic JSX runtime",
            pragma.value
        )),
        JsxPragmaType::JsxFrag => Some(format!(
            "JSX pragma @jsxFrag {} is incompatible with Paseo's automatic JSX runtime",
            pragma.value
        )),
    }
}

fn find_jsx_pragma(text: &str, from: usize) -> Option<JsxPragma<'_>> {
    let bytes = text.as_bytes();
    let mut index = from;
    let kind;
    let pragma_start;
    loop {
        let at = bytes
            .get(index..)?
            .iter()
            .position(|byte| *byte == b'@')
            .map(|position| index + position)?;
        if at > index && !matches!(bytes[at - 1], b' ' | b'\t' | b'\r' | b'\n' | b'*') {
            index = at + 1;
            continue;
        }
        if bytes.get(at..at + 4) != Some(&b"@jsx"[..]) {
            index = at + 1;
            continue;
        }

        let keyword_start = at + 4;
        let space_index = bytes[keyword_start..]
            .iter()
            .position(|byte| matches!(*byte, b' ' | b'\t'))
            .map(|position| keyword_start + position)?;
        let keyword = &text[keyword_start..space_index];
        index = space_index + 1;
        let matched = match keyword {
            "" => JsxPragmaType::Jsx,
            "Runtime" => JsxPragmaType::JsxRuntime,
            "ImportSource" => JsxPragmaType::JsxImportSource,
            "Frag" => JsxPragmaType::JsxFrag,
            _ => continue,
        };
        kind = matched;
        pragma_start = at;
        break;
    }

    while bytes
        .get(index)
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
    {
        index += 1;
    }
    let value_start = index;
    while bytes
        .get(index)
        .is_some_and(|byte| !is_jsx_pragma_whitespace(*byte))
    {
        index += 1;
    }
    let value_end = index;
    if value_start == value_end {
        return None;
    }
    let next_index = if value_end < bytes.len() {
        value_end + 1
    } else {
        value_end
    };
    Some(JsxPragma {
        kind,
        value: &text[value_start..value_end],
        start: pragma_start,
        end: value_end,
        next_index,
    })
}

fn is_jsx_pragma_whitespace(byte: u8) -> bool {
    const VT: u8 = 0x0B;
    const FF: u8 = 0x0C;
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | VT | FF)
}

pub(crate) fn convert_diagnostics(
    diagnostics: Diagnostics,
    relative_path: &str,
    phase: DiagnosticPhase,
) -> Vec<CompileDiagnostic> {
    diagnostics
        .into_iter()
        .map(|diagnostic| {
            let inner = diagnostic.inner_owned();
            let first_label = inner.labels.first();
            CompileDiagnostic {
                path: relative_path.to_owned(),
                span: first_label.map(|label| SourceSpan {
                    start: label.offset(),
                    end: label.offset() + label.len(),
                }),
                message: inner.message.into_owned(),
                severity: match inner.severity {
                    Severity::Advice => DiagnosticSeverity::Advice,
                    Severity::Warning => DiagnosticSeverity::Warning,
                    Severity::Error => DiagnosticSeverity::Error,
                },
                phase,
            }
        })
        .collect()
}

fn has_default_export(program: &Program<'_>) -> bool {
    program.body.iter().any(|statement| match statement {
        Statement::ExportDefaultDeclaration(_) => true,
        Statement::ExportNamedDeclaration(declaration) => declaration
            .specifiers
            .iter()
            .any(|specifier| specifier.exported.name().as_str() == "default"),
        Statement::ExportFromDeclaration(declaration) => declaration
            .specifiers
            .iter()
            .any(|specifier| specifier.exported.name().as_str() == "default"),
        Statement::ExportAllDeclaration(declaration) => declaration
            .exported
            .as_ref()
            .is_some_and(|exported| exported.name().as_str() == "default"),
        _ => false,
    })
}

fn collect_output_specifiers(
    program: &Program<'_>,
    dynamic: Vec<RequestedImport>,
) -> Vec<OutputImport> {
    let declared = |specifier: &str, at: Span| OutputImport {
        specifier: specifier.to_owned(),
        span: span(at),
        dynamic: false,
    };
    let mut specifiers = Vec::new();
    for statement in &program.body {
        match statement {
            Statement::ImportDeclaration(declaration) => {
                if let Some(value) = declaration.source.value.as_str() {
                    specifiers.push(declared(value, declaration.source.span));
                }
            }
            Statement::ExportAllDeclaration(declaration) => {
                if let Some(value) = declaration.source.value.as_str() {
                    specifiers.push(declared(value, declaration.source.span));
                }
            }
            Statement::ExportFromDeclaration(declaration) => {
                if let Some(value) = declaration.source.value.as_str() {
                    specifiers.push(declared(value, declaration.source.span));
                }
            }
            _ => {}
        }
    }
    specifiers.extend(dynamic.into_iter().map(|import| OutputImport {
        specifier: import.specifier,
        span: import.span,
        dynamic: true,
    }));
    specifiers.sort_by_key(|import| (import.span.start, import.span.end));
    specifiers
}

#[derive(Default)]
struct InlineImportTypeScan {
    requests: Vec<RequestedImport>,
}

impl<'a> Visit<'a> for InlineImportTypeScan {
    fn visit_ts_import_type(&mut self, import_type: &TSImportType<'a>) {
        if let Some(specifier) = import_type.source.value.as_str() {
            self.requests.push(RequestedImport {
                specifier: specifier.to_owned(),
                span: span(import_type.source.span),
                is_type: true,
            });
        }
        walk::walk_ts_import_type(self, import_type);
    }
}

fn collect_const_string_bindings(
    program: &Program<'_>,
    scoping: &Scoping,
) -> HashMap<SymbolId, String> {
    struct Collector<'scoping> {
        scoping: &'scoping Scoping,
        strings: HashMap<SymbolId, String>,
    }
    impl<'a> Visit<'a> for Collector<'_> {
        fn visit_variable_declaration(
            &mut self,
            declaration: &oxc_ast::ast::VariableDeclaration<'a>,
        ) {
            if declaration.kind == oxc_ast::ast::VariableDeclarationKind::Const {
                for declarator in &declaration.declarations {
                    let Some(init) = &declarator.init else {
                        continue;
                    };
                    let value = match init {
                        Expression::StringLiteral(literal) => {
                            literal.value.as_str().map(str::to_owned)
                        }
                        Expression::TemplateLiteral(template)
                            if template.expressions.is_empty() =>
                        {
                            template.quasis.first().and_then(|quasi| {
                                quasi
                                    .value
                                    .cooked
                                    .as_ref()
                                    .and_then(|value| value.as_str())
                                    .map(str::to_owned)
                            })
                        }
                        _ => None,
                    };
                    if let Some(value) = value
                        && let Some(identifier) = declarator.id.get_binding_identifier()
                        && let Some(symbol_id) = identifier.symbol_id.get()
                        && self.scoping.symbol_name(symbol_id) == identifier.name.as_str()
                    {
                        self.strings.insert(symbol_id, value);
                    }
                }
            }
            walk::walk_variable_declaration(self, declaration);
        }
    }
    let mut collector = Collector {
        scoping,
        strings: HashMap::new(),
    };
    collector.visit_program(program);
    collector.strings
}

struct ModuleSyntaxScan<'scoping> {
    dynamic: Vec<RequestedImport>,
    requires: Vec<RequiredModule>,
    uses: Vec<UnsupportedSyntaxUse>,
    /// Whether `require`, `module` or `exports` is used without being declared.
    uses_commonjs: bool,
    try_depth: usize,
    scoping: &'scoping Scoping,
    const_strings: HashMap<SymbolId, String>,
}

impl<'scoping> ModuleSyntaxScan<'scoping> {
    fn new(scoping: &'scoping Scoping, const_strings: HashMap<SymbolId, String>) -> Self {
        Self {
            dynamic: Vec::new(),
            requires: Vec::new(),
            uses: Vec::new(),
            uses_commonjs: false,
            try_depth: 0,
            scoping,
            const_strings,
        }
    }
}

pub(crate) fn dynamic_specifier<'a>(import: &'a ImportExpression<'_>) -> Option<&'a str> {
    literal_string(&import.source)
}

fn literal_string<'a>(expression: &'a Expression<'_>) -> Option<&'a str> {
    match expression {
        Expression::StringLiteral(value) => value.value.as_str(),
        Expression::TemplateLiteral(template) if template.expressions.is_empty() => {
            template.quasis.first()?.value.cooked.as_ref()?.as_str()
        }
        _ => None,
    }
}

/// The literal argument of a call to the CommonJS `require`.
pub(crate) fn required_specifier<'a>(
    call: &'a CallExpression<'_>,
    scoping: &Scoping,
) -> Option<(&'a str, Span)> {
    let Expression::Identifier(identifier) = call.callee.get_inner_expression() else {
        return None;
    };
    if !is_unresolved_global_runtime_reference(identifier, "require", scoping) {
        return None;
    }
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    let argument = argument.as_expression()?;
    Some((literal_string(argument)?, argument.span()))
}

impl<'a> Visit<'a> for ModuleSyntaxScan<'_> {
    fn visit_import_expression(&mut self, import: &ImportExpression<'a>) {
        if let Some(specifier) = dynamic_specifier(import) {
            self.dynamic.push(RequestedImport {
                specifier: specifier.to_owned(),
                span: span(import.source.span()),
                is_type: false,
            });
        } else if let Expression::Identifier(identifier) = &import.source
            && let Some(specifier) = identifier
                .reference_id
                .get()
                .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
                .and_then(|symbol_id| self.const_strings.get(&symbol_id))
        {
            self.dynamic.push(RequestedImport {
                specifier: specifier.clone(),
                span: span(import.source.span()),
                is_type: false,
            });
        } else {
            self.uses.push(UnsupportedSyntaxUse {
                kind: UnsupportedModuleKind::DynamicImport,
                span: span(import.span),
                detail: "dynamic import requires a string literal, a template literal without substitutions, or a constant string binding".to_owned(),
            });
        }
        walk::walk_import_expression(self, import);
    }

    fn visit_call_expression(&mut self, expression: &CallExpression<'a>) {
        if let Some((specifier, argument)) = required_specifier(expression, self.scoping) {
            if specifier.starts_with("@oxc-project/runtime/helpers/") {
                self.uses.push(UnsupportedSyntaxUse {
                    kind: UnsupportedModuleKind::GeneratedHelper,
                    span: span(expression.span),
                    detail: "Oxc generated an unsupported runtime helper require()".to_owned(),
                });
            } else {
                self.requires.push(RequiredModule {
                    specifier: specifier.to_owned(),
                    span: span(argument),
                    guarded: self.try_depth > 0,
                });
            }
        }
        walk::walk_call_expression(self, expression);
    }

    fn visit_try_statement(&mut self, statement: &TryStatement<'a>) {
        self.try_depth += 1;
        self.visit_block_statement(&statement.block);
        self.try_depth -= 1;
        if let Some(handler) = &statement.handler {
            self.visit_catch_clause(handler);
        }
        if let Some(finalizer) = &statement.finalizer {
            self.visit_block_statement(finalizer);
        }
    }

    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        self.uses_commonjs |= ["require", "module", "exports"]
            .iter()
            .any(|name| is_unresolved_global_runtime_reference(identifier, name, self.scoping));
        walk::walk_identifier_reference(self, identifier);
    }
}

/// Whether a file without ES module syntax is a CommonJS module, rather than
/// one that only has side effects.
fn uses_commonjs(program: &Program<'_>) -> bool {
    let scoping = SemanticBuilder::new_compiler()
        .build(program)
        .semantic
        .into_scoping();
    let mut scan = ModuleSyntaxScan::new(&scoping, HashMap::new());
    scan.visit_program(program);
    scan.uses_commonjs || has_typescript_commonjs_syntax(program)
}

fn has_export_assignment(program: &Program<'_>) -> bool {
    program
        .body
        .iter()
        .any(|statement| matches!(statement, Statement::TSExportAssignment(_)))
}

/// Whether the file uses TypeScript's own syntax for CommonJS modules.
fn has_typescript_commonjs_syntax(program: &Program<'_>) -> bool {
    let requires = |declaration: &TSImportEqualsDeclaration<'_>| {
        matches!(
            declaration.module_reference,
            TSModuleReference::ExternalModuleReference(_)
        )
    };
    program.body.iter().any(|statement| match statement {
        Statement::TSExportAssignment(_) => true,
        Statement::TSImportEqualsDeclaration(declaration) => requires(declaration),
        Statement::ExportDeclaration(export) => matches!(
            &export.declaration,
            Declaration::TSImportEqualsDeclaration(declaration) if requires(declaration)
        ),
        _ => false,
    })
}

fn is_unresolved_global_runtime_reference(
    identifier: &IdentifierReference<'_>,
    name: &str,
    scoping: &Scoping,
) -> bool {
    identifier.name == name
        && identifier.is_global_reference(scoping)
        && identifier
            .reference_id
            .get()
            .is_some_and(|reference_id| scoping.get_reference(reference_id).is_value())
}

struct BoaIdentifierRenamer<'a> {
    from: &'a str,
    to: &'a str,
}

impl<'a> VisitMut<'a> for BoaIdentifierRenamer<'a> {
    fn visit_binding_identifier(&mut self, identifier: &mut BindingIdentifier<'a>) {
        if identifier.name.as_str() == self.from {
            identifier.name = self.to.into();
        }
    }

    fn visit_identifier_reference(&mut self, identifier: &mut IdentifierReference<'a>) {
        if identifier.name.as_str() == self.from {
            identifier.name = self.to.into();
        }
    }

    fn visit_object_property(&mut self, property: &mut ObjectProperty<'a>) {
        if property.shorthand
            && let oxc_ast::ast::PropertyKey::StaticIdentifier(key) = &mut property.key
            && key.name.as_str() == self.from
        {
            key.name = self.to.into();
        }
        walk_mut::walk_object_property(self, property);
    }
}

fn source_uses_identifier(program: &Program<'_>, name: &str) -> bool {
    struct Scan<'a> {
        name: &'a str,
        found: bool,
    }
    impl<'a> Visit<'a> for Scan<'_> {
        fn visit_binding_identifier(&mut self, identifier: &BindingIdentifier<'a>) {
            if identifier.name.as_str() == self.name {
                self.found = true;
            }
        }
        fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
            if identifier.name.as_str() == self.name {
                self.found = true;
            }
        }
    }
    let mut scan = Scan { name, found: false };
    scan.visit_program(program);
    scan.found
}
