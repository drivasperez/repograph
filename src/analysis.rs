//! Language analyzers.
//!
//! Analyzers turn source bytes into facts. The public entry point is the
//! [`LanguageAnalyzer`] trait; the v1 implementation is oxc-based and handles TypeScript
//! and JavaScript.
//!
//! Analyzers receive source bytes and nothing else — they have no access to the git
//! layer or the cache. This keeps them trivially testable and cacheable by blob SHA.
//!
//! Requirements covered: `arch.layers.analysis`, `analysis.parser.oxc`,
//! `analysis.parser.version-recorded`, `analysis.facts.*`, `analysis.failure.*`.

use serde::{Deserialize, Serialize};

/// Raw byte-offset span into the original source plus the 1-indexed line range that covers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loc {
    pub start_byte: u32,
    pub end_byte: u32,
    /// 1-indexed start line.
    pub start_line: u32,
    /// 1-indexed end line.
    pub end_line: u32,
}

/// Facts extracted from one source file.
// r[impl analysis.facts.function-decls]
// r[impl analysis.facts.arrow-functions]
// r[impl analysis.facts.class-decls]
// r[impl analysis.facts.methods]
// r[impl analysis.facts.interface-decls]
// r[impl analysis.facts.type-aliases]
// r[impl analysis.facts.enum-decls]
// r[impl analysis.facts.imports]
// r[impl analysis.facts.exports]
// r[impl analysis.facts.line-counts]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub function_decls: Vec<FunctionDecl>,
    pub arrow_functions: Vec<ArrowFunctionDecl>,
    pub class_decls: Vec<ClassDecl>,
    pub interface_decls: Vec<InterfaceDecl>,
    pub type_alias_decls: Vec<TypeAliasDecl>,
    pub enum_decls: Vec<EnumDecl>,
    pub imports: Vec<Import>,
    pub exports: Vec<Export>,
    pub total_lines: u32,
    pub blank_lines: u32,
    /// Raw call sites discovered by the analyzer. These are pre-resolution records —
    /// resolving a receiver syntax like `foo.bar` to a concrete target function is
    /// `repograph::resolver`'s job (Phase C), not the analyzer's.
    // r[impl analysis.facts.call-sites]
    pub call_sites: Vec<CallSiteRecord>,
}

/// One call expression as seen in source. The analyzer records the raw receiver and
/// callee text plus a hint about the call shape; the resolver classifies these into
/// `Resolved | External | Unresolved` on demand.
// r[impl analysis.facts.call-sites]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSiteRecord {
    /// Qualified name of the enclosing function/method, or `<module>` for module-level
    /// calls. Stored as text so resolver ambiguities don't bleed into analysis.
    pub caller_ordinal: String,
    /// Surface text of any receiver expression (e.g. `foo.bar`, `this`). `None` for
    /// bare function calls like `foo()`.
    pub receiver_syntax: Option<String>,
    /// The name being called — the function name for bare calls, the method/property
    /// name for member-access calls.
    pub method_name: String,
    /// 1-indexed source line.
    pub line: u32,
    /// 1-indexed source column.
    pub column: u32,
    /// Coarse shape hint — `simple`, `property`, `new`, `super`.
    pub call_kind_hint: CallKindHint,
    /// Flat, DFS-ordered tree of argument nodes. Top-level positional args have
    /// `parent_node_ordinal: None`; object properties and array elements point
    /// back at their parent container. Enables keyed-call queries — permission
    /// checks, feature flags, logger tags — including nested shapes like
    /// `assertHasAccess(ctx, { allowList: [PermissionType.X] })`.
    pub args: Vec<CallArgRecord>,
}

impl CallSiteRecord {
    /// Iterate the top-level positional arguments in source order. Equivalent
    /// to `args.iter().filter(|a| a.parent_node_ordinal.is_none())` sorted by
    /// `position_in_parent` (the extractor already emits them in order).
    pub fn top_level_args(&self) -> impl Iterator<Item = &CallArgRecord> {
        self.args
            .iter()
            .filter(|a| a.parent_node_ordinal.is_none())
    }

    /// Direct children of a given parent node (object properties, array
    /// elements), in source order.
    pub fn children_of(&self, parent: u32) -> impl Iterator<Item = &CallArgRecord> {
        self.args
            .iter()
            .filter(move |a| a.parent_node_ordinal == Some(parent))
    }
}

/// One node in a call's argument expression tree.
///
/// The extractor emits one record per AST node it walks into on the argument side.
/// Top-level positional arguments have `parent_node_ordinal: None`; their children
/// (object-property values, array elements) point back via `parent_node_ordinal`.
/// Nodes are stored in depth-first-visit order, so `node_ordinal` doubles as a
/// sibling-disambiguator inside a single call-site.
///
/// The recursion bottoms out at [`CallArgKind::Other`] for shapes the extractor
/// doesn't descend into (nested calls, conditionals, templates with
/// interpolation, function expressions), and at the 64-deep walker safety cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallArgRecord {
    /// Depth-first index within the enclosing call-site. Acts as the PK tiebreaker
    /// for children with the same `position_in_parent` across sibling trees.
    pub node_ordinal: u32,
    /// `None` for top-level positional args; otherwise the `node_ordinal` of the
    /// parent object/array node.
    pub parent_node_ordinal: Option<u32>,
    /// Position among siblings: array element index, object-property source-order
    /// index, or positional argument ordinal at the top level.
    pub position_in_parent: u32,
    /// Non-`None` when the parent is an object and this node is the property value.
    /// Computed keys (`{ [expr]: value }`) and spread nodes leave this as `None`.
    pub key_name: Option<String>,
    pub kind: CallArgKind,
    /// For literal/identifier/member kinds, the canonical string form (literal
    /// text, identifier name, or rendered member chain). `None` for container
    /// kinds (`Object`, `Array`), `Spread` without a simple target, and `Other`.
    pub literal_value: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallArgKind {
    /// Plain string literal or template literal with no interpolation.
    String,
    /// Numeric literal. `literal_value` is the decimal text.
    Number,
    /// `true` or `false`.
    Boolean,
    /// `null` literal. `literal_value` is always `"null"`.
    Null,
    /// Bare identifier reference (e.g. `someVar`). `literal_value` is the name.
    Identifier,
    /// Static member access rendered as dot-text (`PermissionType.ViewFootprint`,
    /// `config.db.url`). Emitted when a call arg or a sub-node of one resolves to
    /// a chain of static property accesses with no intervening call/index/etc.
    Member,
    /// Object expression. `literal_value` is `None`; the properties are children
    /// with `key_name` set.
    Object,
    /// Array expression. `literal_value` is `None`; the elements are children
    /// indexed by `position_in_parent`.
    Array,
    /// Spread (`...foo` in arg/array/object position). `literal_value` is the
    /// identifier name if the spread target is a bare identifier, `None`
    /// otherwise. Spread nodes do not themselves have children.
    Spread,
    /// Anything else — nested calls, conditionals, templates with interpolation,
    /// function expressions, TS cast expressions, and so on.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallKindHint {
    Simple,
    Property,
    New,
    Super,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionDecl {
    pub name: Option<String>,
    pub is_exported: bool,
    pub is_async: bool,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrowFunctionDecl {
    pub binding_name: Option<String>,
    pub is_exported: bool,
    pub is_async: bool,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassDecl {
    pub name: Option<String>,
    pub is_exported: bool,
    pub loc: Loc,
    pub ctor_count: u32,
    pub methods: Vec<Method>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Method {
    pub name: String,
    pub is_static: bool,
    pub kind: MethodKind,
    pub loc: Loc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MethodKind {
    Method,
    Constructor,
    Get,
    Set,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceDecl {
    pub name: String,
    pub is_exported: bool,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeAliasDecl {
    pub name: String,
    pub is_exported: bool,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumDecl {
    pub name: String,
    pub is_exported: bool,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    pub specifier: String,
    pub is_type_only: bool,
    pub named_imports: Vec<NamedImport>,
    pub has_default: bool,
    pub has_namespace: bool,
    /// Local binding name for `import foo from './m'`. `None` when `has_default` is
    /// false. Captured so the cross-file resolver can treat `foo()` as a named
    /// `"default"` export in the target blob.
    pub default_local: Option<String>,
    /// Local binding name for `import * as ns from './m'`. `None` when
    /// `has_namespace` is false. Captured so `ns.method()` resolves to the target
    /// blob's `method` export.
    pub namespace_local: Option<String>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedImport {
    pub imported: String,
    pub local: String,
    pub is_type_only: bool,
}

/// Covers `export foo`, `export default foo`, `export * from …`, and
/// `export { a, b } from "c"` — see [`ExportKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Export {
    pub kind: ExportKind,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportKind {
    /// `export const foo = …`, `export function foo() {}`, `export class C {}`, …
    Named {
        names: Vec<String>,
    },
    /// `export default <expr or decl>`.
    Default {
        name: Option<String>,
    },
    /// `export * from "mod"`, optionally aliased as `export * as ns from "mod"`.
    ReExportAll {
        source: String,
        alias: Option<String>,
    },
    /// `export { a, b as c } from "mod"` — named re-export from another module.
    ReExportNamed {
        source: String,
        specifiers: Vec<ReExportSpecifier>,
    },
    /// TS-only: `export = foo` and `export as namespace foo`.
    TypeScriptAssignment,
    TypeScriptNamespace {
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReExportSpecifier {
    pub local: String,
    pub exported: String,
    pub is_type_only: bool,
}

/// Outcome of analyzing one source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParseOutcome {
    Ok(Facts),
    /// The analyzer reported syntax errors; `diagnostics` is a newline-separated rendering.
    // r[impl analysis.failure.parse-errors-captured]
    // r[impl arch.errors.malformed-source]
    Failed { diagnostics: String },
    /// Source was not valid UTF-8. Analyzers never do partial parses on non-UTF-8 input.
    // r[impl analysis.failure.non-utf8]
    NotUtf8,
}

/// Stable identity of an analyzer — persisted alongside cached parse results.
// r[impl analysis.parser.version-recorded]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzerDescriptor {
    pub language: &'static str,
    pub parser_name: &'static str,
    pub parser_version: &'static str,
}

/// A language analyzer. Implementations get raw source bytes and must be pure functions
/// of their input — never touch the filesystem, the git layer, or the cache.
// r[impl arch.layers.analysis]
pub trait LanguageAnalyzer: Send + Sync {
    fn descriptor(&self) -> AnalyzerDescriptor;
    fn supports_extension(&self, ext: &str) -> bool;
    fn analyze(&self, filename: &str, source: &[u8]) -> ParseOutcome;
}

/// Oxc package version, pinned at compile time via Cargo. Bump in lockstep with the oxc
/// dep so cached parse rows track the version that produced them.
// r[impl analysis.parser.version-recorded]
pub const OXC_PARSER_VERSION: &str = "0.127.0";

/// The oxc-backed TypeScript/JavaScript analyzer.
// r[impl analysis.parser.oxc]
#[derive(Debug, Default, Clone)]
pub struct OxcAnalyzer;

impl OxcAnalyzer {
    pub fn new() -> Self {
        Self
    }

    fn source_type_for(filename: &str) -> oxc_span::SourceType {
        let lower = filename.to_lowercase();
        if lower.ends_with(".d.ts") {
            oxc_span::SourceType::d_ts()
        } else if lower.ends_with(".tsx") {
            oxc_span::SourceType::tsx()
        } else if lower.ends_with(".ts") || lower.ends_with(".mts") || lower.ends_with(".cts") {
            oxc_span::SourceType::ts()
        } else if lower.ends_with(".jsx") {
            oxc_span::SourceType::jsx()
        } else if lower.ends_with(".cjs") {
            oxc_span::SourceType::cjs()
        } else if lower.ends_with(".mjs") {
            oxc_span::SourceType::mjs()
        } else {
            oxc_span::SourceType::unambiguous()
        }
    }
}

impl LanguageAnalyzer for OxcAnalyzer {
    fn descriptor(&self) -> AnalyzerDescriptor {
        AnalyzerDescriptor {
            language: "typescript",
            parser_name: "oxc",
            parser_version: OXC_PARSER_VERSION,
        }
    }

    // r[impl scope.typescript-javascript]
    fn supports_extension(&self, ext: &str) -> bool {
        matches!(
            ext,
            "ts" | "tsx" | "mts" | "cts" | "d.ts" | "js" | "jsx" | "mjs" | "cjs"
        )
    }

    fn analyze(&self, filename: &str, source: &[u8]) -> ParseOutcome {
        // r[impl analysis.failure.non-utf8]
        let Ok(source_str) = std::str::from_utf8(source) else {
            return ParseOutcome::NotUtf8;
        };

        let allocator = oxc_allocator::Allocator::default();
        let source_type = Self::source_type_for(filename);
        let ret = oxc_parser::Parser::new(&allocator, source_str, source_type).parse();

        if !ret.errors.is_empty() {
            // r[impl analysis.failure.parse-errors-captured]
            let diagnostics = ret
                .errors
                .iter()
                .map(|e| e.message.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            return ParseOutcome::Failed { diagnostics };
        }

        let lines = LineIndex::new(source_str);
        let facts = extract::extract_facts(&ret.program, &lines);
        ParseOutcome::Ok(facts)
    }
}

/// Maps byte offsets back to 1-indexed line numbers, and counts total / blank lines.
pub(crate) struct LineIndex {
    starts: Vec<u32>,
    total_lines: u32,
    blank_lines: u32,
}

impl LineIndex {
    pub(crate) fn new(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = vec![0u32];
        for (i, b) in bytes.iter().enumerate() {
            if *b == b'\n' {
                starts.push((i + 1) as u32);
            }
        }

        let total_lines = if bytes.is_empty() {
            0
        } else {
            let newlines = (starts.len() - 1) as u32;
            if bytes.ends_with(b"\n") {
                newlines
            } else {
                newlines + 1
            }
        };

        let mut blank_lines = 0u32;
        if !bytes.is_empty() {
            for i in 0..starts.len() {
                let start = starts[i] as usize;
                let end = if i + 1 < starts.len() {
                    (starts[i + 1] - 1) as usize
                } else {
                    bytes.len()
                };
                if start >= bytes.len() && end == start {
                    break;
                }
                let slice = &bytes[start..end.min(bytes.len())];
                if slice.iter().all(|b| matches!(b, b' ' | b'\t' | b'\r')) {
                    blank_lines += 1;
                }
            }
        }

        Self {
            starts,
            total_lines,
            blank_lines,
        }
    }

    pub(crate) fn line_for(&self, byte_offset: u32) -> u32 {
        match self.starts.binary_search(&byte_offset) {
            Ok(i) => (i + 1) as u32,
            Err(i) => i as u32,
        }
    }

    /// 1-indexed column for `byte_offset`. Columns count bytes, not codepoints — fine
    /// for diagnostics but don't treat this as a Unicode column.
    pub(crate) fn column_for(&self, byte_offset: u32) -> u32 {
        let line_idx = match self.starts.binary_search(&byte_offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        byte_offset - self.starts[line_idx] + 1
    }

    pub(crate) fn loc(&self, span: oxc_span::Span) -> Loc {
        let end_probe = if span.end > span.start {
            span.end - 1
        } else {
            span.start
        };
        Loc {
            start_byte: span.start,
            end_byte: span.end,
            start_line: self.line_for(span.start),
            end_line: self.line_for(end_probe),
        }
    }
}

mod extract {
    use super::*;
    use oxc_ast::ast::*;

    pub(super) fn extract_facts<'a>(program: &Program<'a>, lines: &LineIndex) -> Facts {
        let mut facts = Facts {
            total_lines: lines.total_lines,
            blank_lines: lines.blank_lines,
            ..Default::default()
        };
        for stmt in &program.body {
            visit_top_level(stmt, false, lines, &mut facts);
        }
        // Second pass: call-site extraction recurses into function / method / arrow
        // bodies with the enclosing-function qualified name as `caller_ordinal`.
        // r[impl analysis.facts.call-sites]
        call_sites::extract(program, lines, &mut facts.call_sites);
        facts
    }

    fn visit_top_level<'a>(
        stmt: &Statement<'a>,
        via_export: bool,
        lines: &LineIndex,
        facts: &mut Facts,
    ) {
        match stmt {
            Statement::FunctionDeclaration(func) => {
                facts.function_decls.push(FunctionDecl {
                    name: func.id.as_ref().map(|id| id.name.to_string()),
                    is_exported: via_export,
                    is_async: func.r#async,
                    loc: lines.loc(func.span),
                });
            }
            Statement::ClassDeclaration(class) => {
                facts.class_decls.push(class_to_fact(class, via_export, lines));
            }
            Statement::VariableDeclaration(var_decl) => {
                for declarator in &var_decl.declarations {
                    if let Some(init) = &declarator.init
                        && let Expression::ArrowFunctionExpression(arrow) = init
                    {
                        facts.arrow_functions.push(ArrowFunctionDecl {
                            binding_name: binding_pattern_name(&declarator.id),
                            is_exported: via_export,
                            is_async: arrow.r#async,
                            loc: lines.loc(arrow.span),
                        });
                    }
                }
            }
            Statement::TSInterfaceDeclaration(iface) => {
                facts.interface_decls.push(InterfaceDecl {
                    name: iface.id.name.to_string(),
                    is_exported: via_export,
                    loc: lines.loc(iface.span),
                });
            }
            Statement::TSTypeAliasDeclaration(ta) => {
                facts.type_alias_decls.push(TypeAliasDecl {
                    name: ta.id.name.to_string(),
                    is_exported: via_export,
                    loc: lines.loc(ta.span),
                });
            }
            Statement::TSEnumDeclaration(enum_decl) => {
                facts.enum_decls.push(EnumDecl {
                    name: enum_decl.id.name.to_string(),
                    is_exported: via_export,
                    loc: lines.loc(enum_decl.span),
                });
            }
            Statement::ImportDeclaration(import) => {
                facts.imports.push(import_to_fact(import, lines));
            }
            Statement::ExportNamedDeclaration(ex) => {
                handle_export_named(ex, lines, facts);
            }
            Statement::ExportDefaultDeclaration(ex) => {
                handle_export_default(ex, lines, facts);
            }
            Statement::ExportAllDeclaration(ex) => {
                let alias = ex.exported.as_ref().map(module_export_name);
                facts.exports.push(Export {
                    kind: ExportKind::ReExportAll {
                        source: ex.source.value.to_string(),
                        alias,
                    },
                    loc: lines.loc(ex.span),
                });
            }
            Statement::TSExportAssignment(ex) => {
                facts.exports.push(Export {
                    kind: ExportKind::TypeScriptAssignment,
                    loc: lines.loc(ex.span),
                });
            }
            Statement::TSNamespaceExportDeclaration(ex) => {
                facts.exports.push(Export {
                    kind: ExportKind::TypeScriptNamespace {
                        name: ex.id.name.to_string(),
                    },
                    loc: lines.loc(ex.span),
                });
            }
            _ => {}
        }
    }

    fn handle_export_named<'a>(
        ex: &ExportNamedDeclaration<'a>,
        lines: &LineIndex,
        facts: &mut Facts,
    ) {
        if let Some(decl) = &ex.declaration {
            let mut names = Vec::new();
            match decl {
                Declaration::FunctionDeclaration(func) => {
                    if let Some(id) = &func.id {
                        names.push(id.name.to_string());
                    }
                    facts.function_decls.push(FunctionDecl {
                        name: func.id.as_ref().map(|id| id.name.to_string()),
                        is_exported: true,
                        is_async: func.r#async,
                        loc: lines.loc(func.span),
                    });
                }
                Declaration::ClassDeclaration(class) => {
                    if let Some(id) = &class.id {
                        names.push(id.name.to_string());
                    }
                    facts
                        .class_decls
                        .push(class_to_fact(class, true, lines));
                }
                Declaration::VariableDeclaration(var_decl) => {
                    for declarator in &var_decl.declarations {
                        if let Some(name) = binding_pattern_name(&declarator.id) {
                            names.push(name.clone());
                        }
                        if let Some(Expression::ArrowFunctionExpression(arrow)) =
                            declarator.init.as_ref()
                        {
                            facts.arrow_functions.push(ArrowFunctionDecl {
                                binding_name: binding_pattern_name(&declarator.id),
                                is_exported: true,
                                is_async: arrow.r#async,
                                loc: lines.loc(arrow.span),
                            });
                        }
                    }
                }
                Declaration::TSInterfaceDeclaration(iface) => {
                    names.push(iface.id.name.to_string());
                    facts.interface_decls.push(InterfaceDecl {
                        name: iface.id.name.to_string(),
                        is_exported: true,
                        loc: lines.loc(iface.span),
                    });
                }
                Declaration::TSTypeAliasDeclaration(ta) => {
                    names.push(ta.id.name.to_string());
                    facts.type_alias_decls.push(TypeAliasDecl {
                        name: ta.id.name.to_string(),
                        is_exported: true,
                        loc: lines.loc(ta.span),
                    });
                }
                Declaration::TSEnumDeclaration(enum_decl) => {
                    names.push(enum_decl.id.name.to_string());
                    facts.enum_decls.push(EnumDecl {
                        name: enum_decl.id.name.to_string(),
                        is_exported: true,
                        loc: lines.loc(enum_decl.span),
                    });
                }
                _ => {}
            }
            facts.exports.push(Export {
                kind: ExportKind::Named { names },
                loc: lines.loc(ex.span),
            });
            return;
        }

        if let Some(source) = &ex.source {
            let specifiers = ex
                .specifiers
                .iter()
                .map(|s| ReExportSpecifier {
                    local: module_export_name(&s.local),
                    exported: module_export_name(&s.exported),
                    is_type_only: matches!(s.export_kind, ImportOrExportKind::Type),
                })
                .collect();
            facts.exports.push(Export {
                kind: ExportKind::ReExportNamed {
                    source: source.value.to_string(),
                    specifiers,
                },
                loc: lines.loc(ex.span),
            });
        } else {
            let names = ex
                .specifiers
                .iter()
                .map(|s| module_export_name(&s.exported))
                .collect();
            facts.exports.push(Export {
                kind: ExportKind::Named { names },
                loc: lines.loc(ex.span),
            });
        }
    }

    fn handle_export_default<'a>(
        ex: &ExportDefaultDeclaration<'a>,
        lines: &LineIndex,
        facts: &mut Facts,
    ) {
        let name = match &ex.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                facts.function_decls.push(FunctionDecl {
                    name: func.id.as_ref().map(|id| id.name.to_string()),
                    is_exported: true,
                    is_async: func.r#async,
                    loc: lines.loc(func.span),
                });
                func.id.as_ref().map(|id| id.name.to_string())
            }
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                facts
                    .class_decls
                    .push(class_to_fact(class, true, lines));
                class.id.as_ref().map(|id| id.name.to_string())
            }
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(iface) => {
                facts.interface_decls.push(InterfaceDecl {
                    name: iface.id.name.to_string(),
                    is_exported: true,
                    loc: lines.loc(iface.span),
                });
                Some(iface.id.name.to_string())
            }
            _ => None,
        };
        facts.exports.push(Export {
            kind: ExportKind::Default { name },
            loc: lines.loc(ex.span),
        });
    }

    fn class_to_fact<'a>(
        class: &Class<'a>,
        is_exported: bool,
        lines: &LineIndex,
    ) -> ClassDecl {
        let mut methods = Vec::new();
        let mut ctor_count = 0u32;
        for elem in &class.body.body {
            if let ClassElement::MethodDefinition(method) = elem {
                let name = property_key_name(&method.key).unwrap_or_else(|| "<computed>".into());
                let kind = match method.kind {
                    MethodDefinitionKind::Method => MethodKind::Method,
                    MethodDefinitionKind::Constructor => MethodKind::Constructor,
                    MethodDefinitionKind::Get => MethodKind::Get,
                    MethodDefinitionKind::Set => MethodKind::Set,
                };
                if matches!(kind, MethodKind::Constructor) {
                    ctor_count += 1;
                }
                methods.push(Method {
                    name,
                    is_static: method.r#static,
                    kind,
                    loc: lines.loc(method.span),
                });
            }
        }
        ClassDecl {
            name: class.id.as_ref().map(|id| id.name.to_string()),
            is_exported,
            loc: lines.loc(class.span),
            ctor_count,
            methods,
        }
    }

    fn import_to_fact<'a>(import: &ImportDeclaration<'a>, lines: &LineIndex) -> Import {
        let mut has_default = false;
        let mut has_namespace = false;
        let mut default_local: Option<String> = None;
        let mut namespace_local: Option<String> = None;
        let mut named_imports = Vec::new();
        if let Some(specifiers) = &import.specifiers {
            for spec in specifiers {
                match spec {
                    ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                        has_default = true;
                        default_local = Some(d.local.name.to_string());
                    }
                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                        has_namespace = true;
                        namespace_local = Some(n.local.name.to_string());
                    }
                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                        named_imports.push(NamedImport {
                            imported: module_export_name(&s.imported),
                            local: s.local.name.to_string(),
                            is_type_only: matches!(s.import_kind, ImportOrExportKind::Type),
                        });
                    }
                }
            }
        }
        Import {
            specifier: import.source.value.to_string(),
            is_type_only: matches!(import.import_kind, ImportOrExportKind::Type),
            named_imports,
            has_default,
            has_namespace,
            default_local,
            namespace_local,
            loc: lines.loc(import.span),
        }
    }

    fn module_export_name<'a>(name: &ModuleExportName<'a>) -> String {
        match name {
            ModuleExportName::IdentifierName(id) => id.name.to_string(),
            ModuleExportName::IdentifierReference(id) => id.name.to_string(),
            ModuleExportName::StringLiteral(lit) => lit.value.to_string(),
        }
    }

    fn property_key_name<'a>(key: &PropertyKey<'a>) -> Option<String> {
        match key {
            PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
            PropertyKey::PrivateIdentifier(id) => Some(format!("#{}", id.name)),
            PropertyKey::StringLiteral(lit) => Some(lit.value.to_string()),
            _ => None,
        }
    }

    fn binding_pattern_name<'a>(pattern: &BindingPattern<'a>) -> Option<String> {
        match pattern {
            BindingPattern::BindingIdentifier(id) => Some(id.name.to_string()),
            _ => None,
        }
    }

    // --- Call-site extraction -----------------------------------------------------------
    //
    // Ported from callslice/src/parser/call_sites.rs (~366 LOC) with oxc 0.113 → 0.127
    // API adjustments inline. The walker stops at nested function/class declarations so
    // each inner function generates its own call-site list under its own caller ordinal;
    // callbacks passed as arguments are visited inline (that's the callslice heuristic
    // and it matches repograph's "caller is the enclosing named scope" model).

    pub(super) mod call_sites {
        use super::*;

        pub(super) fn extract<'a>(
            program: &Program<'a>,
            lines: &LineIndex,
            out: &mut Vec<CallSiteRecord>,
        ) {
            for stmt in &program.body {
                visit_top_level_stmt(stmt, "<module>", lines, out);
            }
        }

        fn visit_top_level_stmt<'a>(
            stmt: &Statement<'a>,
            module_caller: &str,
            lines: &LineIndex,
            out: &mut Vec<CallSiteRecord>,
        ) {
            match stmt {
                Statement::FunctionDeclaration(func) => {
                    let caller = func
                        .id
                        .as_ref()
                        .map(|id| id.name.to_string())
                        .unwrap_or_else(|| "<anonymous>".into());
                    if let Some(body) = &func.body {
                        for s in &body.statements {
                            walk_statement(s, out, lines, &caller, None);
                        }
                    }
                }
                Statement::ClassDeclaration(class) => {
                    walk_class_body(class, lines, out);
                }
                Statement::VariableDeclaration(var_decl) => {
                    for declarator in &var_decl.declarations {
                        if let Some(init) = &declarator.init {
                            let caller =
                                binding_pattern_name(&declarator.id).unwrap_or_else(|| {
                                    module_caller.to_string()
                                });
                            walk_expression(init, out, lines, &caller, None);
                        }
                    }
                }
                Statement::ExportNamedDeclaration(ex) => {
                    if let Some(decl) = &ex.declaration {
                        match decl {
                            Declaration::FunctionDeclaration(func) => {
                                let caller = func
                                    .id
                                    .as_ref()
                                    .map(|id| id.name.to_string())
                                    .unwrap_or_else(|| "<anonymous>".into());
                                if let Some(body) = &func.body {
                                    for s in &body.statements {
                                        walk_statement(s, out, lines, &caller, None);
                                    }
                                }
                            }
                            Declaration::ClassDeclaration(class) => {
                                walk_class_body(class, lines, out);
                            }
                            Declaration::VariableDeclaration(var_decl) => {
                                for declarator in &var_decl.declarations {
                                    if let Some(init) = &declarator.init {
                                        let caller =
                                            binding_pattern_name(&declarator.id)
                                                .unwrap_or_else(|| module_caller.to_string());
                                        walk_expression(init, out, lines, &caller, None);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(ex) => {
                    use oxc_ast::ast::ExportDefaultDeclarationKind;
                    match &ex.declaration {
                        ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                            if let Some(body) = &func.body {
                                let caller = func
                                    .id
                                    .as_ref()
                                    .map(|id| id.name.to_string())
                                    .unwrap_or_else(|| "default".into());
                                for s in &body.statements {
                                    walk_statement(s, out, lines, &caller, None);
                                }
                            }
                        }
                        ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                            walk_class_body(class, lines, out);
                        }
                        _ => {
                            if let Some(expr) = ex.declaration.as_expression() {
                                walk_expression(expr, out, lines, "default", None);
                            }
                        }
                    }
                }
                // Module-level expressions get `<module>` as caller.
                other => walk_statement(other, out, lines, module_caller, None),
            }
        }

        fn walk_class_body<'a>(
            class: &Class<'a>,
            lines: &LineIndex,
            out: &mut Vec<CallSiteRecord>,
        ) {
            let class_name = class.id.as_ref().map(|id| id.name.to_string());
            let class_name_str = class_name.as_deref().unwrap_or("<anonymous-class>");
            for element in &class.body.body {
                if let ClassElement::MethodDefinition(method) = element {
                    let method_name = property_key_name(&method.key)
                        .unwrap_or_else(|| "<anonymous>".into());
                    let caller = format!("{class_name_str}.{method_name}");
                    if let Some(body) = &method.value.body {
                        for s in &body.statements {
                            walk_statement(s, out, lines, &caller, Some(class_name_str));
                        }
                    }
                }
            }
        }

        fn walk_statement<'a>(
            stmt: &Statement<'a>,
            out: &mut Vec<CallSiteRecord>,
            lines: &LineIndex,
            caller: &str,
            class_name: Option<&str>,
        ) {
            match stmt {
                Statement::FunctionDeclaration(_) | Statement::ClassDeclaration(_) => {}
                Statement::ExpressionStatement(s) => {
                    walk_expression(&s.expression, out, lines, caller, class_name);
                }
                Statement::ReturnStatement(s) => {
                    if let Some(arg) = &s.argument {
                        walk_expression(arg, out, lines, caller, class_name);
                    }
                }
                Statement::VariableDeclaration(s) => {
                    for d in &s.declarations {
                        if let Some(init) = &d.init {
                            walk_expression(init, out, lines, caller, class_name);
                        }
                    }
                }
                Statement::IfStatement(s) => {
                    walk_expression(&s.test, out, lines, caller, class_name);
                    walk_statement(&s.consequent, out, lines, caller, class_name);
                    if let Some(alt) = &s.alternate {
                        walk_statement(alt, out, lines, caller, class_name);
                    }
                }
                Statement::BlockStatement(s) => {
                    for inner in &s.body {
                        walk_statement(inner, out, lines, caller, class_name);
                    }
                }
                Statement::ForStatement(s) => {
                    if let Some(init) = &s.init {
                        match init {
                            ForStatementInit::VariableDeclaration(v) => {
                                for d in &v.declarations {
                                    if let Some(init) = &d.init {
                                        walk_expression(init, out, lines, caller, class_name);
                                    }
                                }
                            }
                            _ => {
                                if let Some(expr) = init.as_expression() {
                                    walk_expression(expr, out, lines, caller, class_name);
                                }
                            }
                        }
                    }
                    if let Some(test) = &s.test {
                        walk_expression(test, out, lines, caller, class_name);
                    }
                    if let Some(update) = &s.update {
                        walk_expression(update, out, lines, caller, class_name);
                    }
                    walk_statement(&s.body, out, lines, caller, class_name);
                }
                Statement::ForInStatement(s) => {
                    walk_expression(&s.right, out, lines, caller, class_name);
                    walk_statement(&s.body, out, lines, caller, class_name);
                }
                Statement::ForOfStatement(s) => {
                    walk_expression(&s.right, out, lines, caller, class_name);
                    walk_statement(&s.body, out, lines, caller, class_name);
                }
                Statement::WhileStatement(s) => {
                    walk_expression(&s.test, out, lines, caller, class_name);
                    walk_statement(&s.body, out, lines, caller, class_name);
                }
                Statement::DoWhileStatement(s) => {
                    walk_statement(&s.body, out, lines, caller, class_name);
                    walk_expression(&s.test, out, lines, caller, class_name);
                }
                Statement::SwitchStatement(s) => {
                    walk_expression(&s.discriminant, out, lines, caller, class_name);
                    for case in &s.cases {
                        if let Some(test) = &case.test {
                            walk_expression(test, out, lines, caller, class_name);
                        }
                        for inner in &case.consequent {
                            walk_statement(inner, out, lines, caller, class_name);
                        }
                    }
                }
                Statement::TryStatement(s) => {
                    for inner in &s.block.body {
                        walk_statement(inner, out, lines, caller, class_name);
                    }
                    if let Some(handler) = &s.handler {
                        for inner in &handler.body.body {
                            walk_statement(inner, out, lines, caller, class_name);
                        }
                    }
                    if let Some(finalizer) = &s.finalizer {
                        for inner in &finalizer.body {
                            walk_statement(inner, out, lines, caller, class_name);
                        }
                    }
                }
                Statement::ThrowStatement(s) => {
                    walk_expression(&s.argument, out, lines, caller, class_name);
                }
                Statement::LabeledStatement(s) => {
                    walk_statement(&s.body, out, lines, caller, class_name);
                }
                _ => {}
            }
        }

        fn walk_expression<'a>(
            expr: &Expression<'a>,
            out: &mut Vec<CallSiteRecord>,
            lines: &LineIndex,
            caller: &str,
            class_name: Option<&str>,
        ) {
            match expr {
                Expression::FunctionExpression(_)
                | Expression::ArrowFunctionExpression(_)
                | Expression::ClassExpression(_) => {}
                Expression::CallExpression(call) => {
                    handle_call(call, out, lines, caller, class_name);
                }
                Expression::NewExpression(new_expr) => {
                    handle_new(new_expr, out, lines, caller, class_name);
                }
                Expression::AssignmentExpression(s) => {
                    walk_expression(&s.right, out, lines, caller, class_name);
                }
                Expression::SequenceExpression(s) => {
                    for e in &s.expressions {
                        walk_expression(e, out, lines, caller, class_name);
                    }
                }
                Expression::ConditionalExpression(s) => {
                    walk_expression(&s.test, out, lines, caller, class_name);
                    walk_expression(&s.consequent, out, lines, caller, class_name);
                    walk_expression(&s.alternate, out, lines, caller, class_name);
                }
                Expression::LogicalExpression(s) => {
                    walk_expression(&s.left, out, lines, caller, class_name);
                    walk_expression(&s.right, out, lines, caller, class_name);
                }
                Expression::BinaryExpression(s) => {
                    walk_expression(&s.left, out, lines, caller, class_name);
                    walk_expression(&s.right, out, lines, caller, class_name);
                }
                Expression::UnaryExpression(s) => {
                    walk_expression(&s.argument, out, lines, caller, class_name);
                }
                Expression::AwaitExpression(s) => {
                    walk_expression(&s.argument, out, lines, caller, class_name);
                }
                Expression::YieldExpression(s) => {
                    if let Some(arg) = &s.argument {
                        walk_expression(arg, out, lines, caller, class_name);
                    }
                }
                Expression::ParenthesizedExpression(s) => {
                    walk_expression(&s.expression, out, lines, caller, class_name);
                }
                Expression::TemplateLiteral(s) => {
                    for e in &s.expressions {
                        walk_expression(e, out, lines, caller, class_name);
                    }
                }
                Expression::TaggedTemplateExpression(s) => {
                    walk_expression(&s.tag, out, lines, caller, class_name);
                    for e in &s.quasi.expressions {
                        walk_expression(e, out, lines, caller, class_name);
                    }
                }
                Expression::ArrayExpression(s) => {
                    for elem in &s.elements {
                        match elem {
                            ArrayExpressionElement::SpreadElement(spread) => {
                                walk_expression(&spread.argument, out, lines, caller, class_name);
                            }
                            _ => {
                                if let Some(e) = elem.as_expression() {
                                    walk_expression(e, out, lines, caller, class_name);
                                }
                            }
                        }
                    }
                }
                Expression::ObjectExpression(s) => {
                    for prop in &s.properties {
                        match prop {
                            ObjectPropertyKind::ObjectProperty(p) => {
                                walk_expression(&p.value, out, lines, caller, class_name);
                            }
                            ObjectPropertyKind::SpreadProperty(spread) => {
                                walk_expression(&spread.argument, out, lines, caller, class_name);
                            }
                        }
                    }
                }
                Expression::StaticMemberExpression(s) => {
                    walk_expression(&s.object, out, lines, caller, class_name);
                }
                Expression::ComputedMemberExpression(s) => {
                    walk_expression(&s.object, out, lines, caller, class_name);
                    walk_expression(&s.expression, out, lines, caller, class_name);
                }
                Expression::TSAsExpression(s) => {
                    walk_expression(&s.expression, out, lines, caller, class_name);
                }
                Expression::TSSatisfiesExpression(s) => {
                    walk_expression(&s.expression, out, lines, caller, class_name);
                }
                Expression::TSNonNullExpression(s) => {
                    walk_expression(&s.expression, out, lines, caller, class_name);
                }
                _ => {}
            }
        }

        fn handle_call<'a>(
            call: &CallExpression<'a>,
            out: &mut Vec<CallSiteRecord>,
            lines: &LineIndex,
            caller: &str,
            class_name: Option<&str>,
        ) {
            let line = lines.line_for(call.span.start);
            let column = lines.column_for(call.span.start);
            let call_args = extract_call_args(&call.arguments);
            match &call.callee {
                Expression::Identifier(id) => {
                    out.push(CallSiteRecord {
                        caller_ordinal: caller.to_string(),
                        receiver_syntax: None,
                        method_name: id.name.to_string(),
                        line,
                        column,
                        call_kind_hint: CallKindHint::Simple,
                        args: call_args.clone(),
                    });
                }
                Expression::StaticMemberExpression(member) => {
                    let method_name = member.property.name.to_string();
                    let (receiver, kind) = match &member.object {
                        Expression::Identifier(obj_id) => {
                            (Some(obj_id.name.to_string()), CallKindHint::Property)
                        }
                        Expression::ThisExpression(_) => (
                            // Bare `this.method()`: substitute the enclosing class
                            // name so the resolver's this-method lookup works. For
                            // deeper chains (`this.permissions.check()`) the
                            // substitution is suppressed below; we render `this`
                            // literally so the chain is queryable as source text.
                            class_name.map(|s| s.to_string()).or(Some("this".into())),
                            CallKindHint::Property,
                        ),
                        Expression::Super(_) => {
                            (Some("super".into()), CallKindHint::Super)
                        }
                        // `a.b.c(…)` / `ctx.permissions.check(…)` / `this.permissions.x(…)`
                        // — render the whole object chain as dot-path text so downstream
                        // queries can filter on e.g. `receiverSyntax = "this.permissions"`.
                        Expression::StaticMemberExpression(_)
                        | Expression::ComputedMemberExpression(_) => (
                            render_member_chain(&member.object),
                            CallKindHint::Property,
                        ),
                        _ => (None, CallKindHint::Property),
                    };
                    out.push(CallSiteRecord {
                        caller_ordinal: caller.to_string(),
                        receiver_syntax: receiver,
                        method_name,
                        line,
                        column,
                        call_kind_hint: kind,
                        args: call_args.clone(),
                    });
                }
                Expression::Super(_) => {
                    out.push(CallSiteRecord {
                        caller_ordinal: caller.to_string(),
                        receiver_syntax: Some("super".into()),
                        method_name: class_name.unwrap_or("super").to_string(),
                        line,
                        column,
                        call_kind_hint: CallKindHint::Super,
                        args: call_args.clone(),
                    });
                }
                _ => {}
            }
            walk_expression(&call.callee, out, lines, caller, class_name);
            for arg in &call.arguments {
                match arg {
                    Argument::SpreadElement(spread) => {
                        walk_expression(&spread.argument, out, lines, caller, class_name);
                    }
                    _ => {
                        if let Some(arg_expr) = arg.as_expression() {
                            match arg_expr {
                                Expression::ArrowFunctionExpression(arrow) => {
                                    for s in &arrow.body.statements {
                                        walk_statement(s, out, lines, caller, class_name);
                                    }
                                }
                                Expression::FunctionExpression(func) => {
                                    if let Some(body) = &func.body {
                                        for s in &body.statements {
                                            walk_statement(s, out, lines, caller, class_name);
                                        }
                                    }
                                }
                                other => {
                                    walk_expression(other, out, lines, caller, class_name);
                                }
                            }
                        }
                    }
                }
            }
        }

        fn handle_new<'a>(
            new_expr: &NewExpression<'a>,
            out: &mut Vec<CallSiteRecord>,
            lines: &LineIndex,
            caller: &str,
            class_name: Option<&str>,
        ) {
            let line = lines.line_for(new_expr.span.start);
            let column = lines.column_for(new_expr.span.start);
            let call_args = extract_call_args(&new_expr.arguments);
            if let Expression::Identifier(id) = &new_expr.callee {
                out.push(CallSiteRecord {
                    caller_ordinal: caller.to_string(),
                    receiver_syntax: Some(id.name.to_string()),
                    method_name: "constructor".into(),
                    line,
                    column,
                    call_kind_hint: CallKindHint::New,
                    args: call_args,
                });
            }
            for arg in &new_expr.arguments {
                match arg {
                    Argument::SpreadElement(spread) => {
                        walk_expression(&spread.argument, out, lines, caller, class_name);
                    }
                    _ => {
                        if let Some(arg_expr) = arg.as_expression() {
                            match arg_expr {
                                Expression::ArrowFunctionExpression(arrow) => {
                                    for s in &arrow.body.statements {
                                        walk_statement(s, out, lines, caller, class_name);
                                    }
                                }
                                Expression::FunctionExpression(func) => {
                                    if let Some(body) = &func.body {
                                        for s in &body.statements {
                                            walk_statement(s, out, lines, caller, class_name);
                                        }
                                    }
                                }
                                other => {
                                    walk_expression(other, out, lines, caller, class_name);
                                }
                            }
                        }
                    }
                }
            }
        }

        /// Safety cap for the recursive arg walker. Far above any realistic options
        /// bag; deeper structure degrades to [`CallArgKind::Other`] with no children
        /// rather than growing the stack.
        const MAX_ARG_DEPTH: usize = 64;

        /// Walk a call's argument list into a flat, DFS-ordered tree of records.
        /// Top-level positional arguments have `parent_node_ordinal = None`;
        /// everything else points back at its enclosing object / array node.
        pub(super) fn extract_call_args<'a>(
            args: &oxc_allocator::Vec<'a, Argument<'a>>,
        ) -> Vec<CallArgRecord> {
            let mut out: Vec<CallArgRecord> = Vec::with_capacity(args.len());
            for (i, arg) in args.iter().enumerate() {
                walk_argument(arg, None, i as u32, None, &mut out, 0);
            }
            out
        }

        fn walk_argument<'a>(
            arg: &Argument<'a>,
            parent: Option<u32>,
            position: u32,
            key: Option<String>,
            out: &mut Vec<CallArgRecord>,
            depth: usize,
        ) {
            match arg {
                Argument::SpreadElement(s) => {
                    let target_name = match &s.argument {
                        Expression::Identifier(id) => Some(id.name.to_string()),
                        _ => None,
                    };
                    push_leaf(out, parent, position, key, CallArgKind::Spread, target_name);
                }
                other => match other.as_expression() {
                    Some(expr) => walk_arg_expression(expr, parent, position, key, out, depth),
                    None => push_leaf(out, parent, position, key, CallArgKind::Other, None),
                },
            }
        }

        fn walk_arg_expression<'a>(
            expr: &Expression<'a>,
            parent: Option<u32>,
            position: u32,
            key: Option<String>,
            out: &mut Vec<CallArgRecord>,
            depth: usize,
        ) {
            if depth > MAX_ARG_DEPTH {
                push_leaf(out, parent, position, key, CallArgKind::Other, None);
                return;
            }
            match expr {
                Expression::StringLiteral(s) => {
                    push_leaf(out, parent, position, key, CallArgKind::String, Some(s.value.to_string()));
                }
                Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
                    push_leaf(
                        out,
                        parent,
                        position,
                        key,
                        CallArgKind::String,
                        t.quasis.first().map(|q| q.value.raw.to_string()),
                    );
                }
                Expression::NumericLiteral(n) => {
                    let value = n.raw.map(|r| r.to_string()).unwrap_or_else(|| n.value.to_string());
                    push_leaf(out, parent, position, key, CallArgKind::Number, Some(value));
                }
                Expression::BooleanLiteral(b) => {
                    push_leaf(
                        out,
                        parent,
                        position,
                        key,
                        CallArgKind::Boolean,
                        Some(if b.value { "true" } else { "false" }.into()),
                    );
                }
                Expression::NullLiteral(_) => {
                    push_leaf(out, parent, position, key, CallArgKind::Null, Some("null".into()));
                }
                Expression::Identifier(id) => {
                    push_leaf(out, parent, position, key, CallArgKind::Identifier, Some(id.name.to_string()));
                }
                Expression::StaticMemberExpression(_)
                | Expression::ComputedMemberExpression(_) => {
                    let rendered = render_member_chain(expr);
                    let (kind, value) = match rendered {
                        Some(text) => (CallArgKind::Member, Some(text)),
                        None => (CallArgKind::Other, None),
                    };
                    push_leaf(out, parent, position, key, kind, value);
                }
                Expression::ObjectExpression(obj) => {
                    let node_idx = push_container(out, parent, position, key, CallArgKind::Object);
                    for (i, prop) in obj.properties.iter().enumerate() {
                        match prop {
                            ObjectPropertyKind::ObjectProperty(p) => {
                                let prop_key = property_key_name_for_arg(&p.key);
                                walk_arg_expression(
                                    &p.value,
                                    Some(node_idx),
                                    i as u32,
                                    prop_key,
                                    out,
                                    depth + 1,
                                );
                            }
                            ObjectPropertyKind::SpreadProperty(s) => {
                                let target_name = match &s.argument {
                                    Expression::Identifier(id) => Some(id.name.to_string()),
                                    _ => None,
                                };
                                push_leaf(
                                    out,
                                    Some(node_idx),
                                    i as u32,
                                    None,
                                    CallArgKind::Spread,
                                    target_name,
                                );
                            }
                        }
                    }
                }
                Expression::ArrayExpression(arr) => {
                    let node_idx = push_container(out, parent, position, key, CallArgKind::Array);
                    for (i, elem) in arr.elements.iter().enumerate() {
                        match elem {
                            ArrayExpressionElement::SpreadElement(s) => {
                                let target_name = match &s.argument {
                                    Expression::Identifier(id) => Some(id.name.to_string()),
                                    _ => None,
                                };
                                push_leaf(
                                    out,
                                    Some(node_idx),
                                    i as u32,
                                    None,
                                    CallArgKind::Spread,
                                    target_name,
                                );
                            }
                            ArrayExpressionElement::Elision(_) => {
                                push_leaf(out, Some(node_idx), i as u32, None, CallArgKind::Null, Some("null".into()));
                            }
                            _ => {
                                if let Some(e) = elem.as_expression() {
                                    walk_arg_expression(
                                        e,
                                        Some(node_idx),
                                        i as u32,
                                        None,
                                        out,
                                        depth + 1,
                                    );
                                } else {
                                    push_leaf(out, Some(node_idx), i as u32, None, CallArgKind::Other, None);
                                }
                            }
                        }
                    }
                }
                Expression::ParenthesizedExpression(p) => {
                    walk_arg_expression(&p.expression, parent, position, key, out, depth);
                }
                Expression::TSAsExpression(e) => {
                    walk_arg_expression(&e.expression, parent, position, key, out, depth);
                }
                Expression::TSSatisfiesExpression(e) => {
                    walk_arg_expression(&e.expression, parent, position, key, out, depth);
                }
                Expression::TSNonNullExpression(e) => {
                    walk_arg_expression(&e.expression, parent, position, key, out, depth);
                }
                _ => {
                    push_leaf(out, parent, position, key, CallArgKind::Other, None);
                }
            }
        }

        fn push_leaf(
            out: &mut Vec<CallArgRecord>,
            parent: Option<u32>,
            position: u32,
            key: Option<String>,
            kind: CallArgKind,
            literal_value: Option<String>,
        ) {
            out.push(CallArgRecord {
                node_ordinal: out.len() as u32,
                parent_node_ordinal: parent,
                position_in_parent: position,
                key_name: key,
                kind,
                literal_value,
            });
        }

        fn push_container(
            out: &mut Vec<CallArgRecord>,
            parent: Option<u32>,
            position: u32,
            key: Option<String>,
            kind: CallArgKind,
        ) -> u32 {
            let idx = out.len() as u32;
            out.push(CallArgRecord {
                node_ordinal: idx,
                parent_node_ordinal: parent,
                position_in_parent: position,
                key_name: key,
                kind,
                literal_value: None,
            });
            idx
        }

        /// Property-key extraction specific to arg-walking: shorthand `{ foo }`,
        /// computed `{ [expr]: … }`, and private `{ #x }` all go through here.
        fn property_key_name_for_arg<'a>(key: &PropertyKey<'a>) -> Option<String> {
            match key {
                PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
                PropertyKey::PrivateIdentifier(id) => Some(format!("#{}", id.name)),
                PropertyKey::StringLiteral(s) => Some(s.value.to_string()),
                _ => None,
            }
        }

        /// Render a chained member-access expression as dot-text — `this.permissions`,
        /// `ctx.user.id`, `foo.bar[…]` — preserving `this` literally (no class-name
        /// substitution, because deeper chains don't benefit from the resolver's
        /// this-method shortcut). Returns `None` when the chain ends in something
        /// the analyzer can't render compactly (e.g. a nested call or a literal).
        fn render_member_chain<'a>(expr: &Expression<'a>) -> Option<String> {
            match expr {
                Expression::Identifier(id) => Some(id.name.to_string()),
                Expression::ThisExpression(_) => Some("this".into()),
                Expression::Super(_) => Some("super".into()),
                Expression::StaticMemberExpression(m) => {
                    let base = render_member_chain(&m.object)?;
                    Some(format!("{}.{}", base, m.property.name))
                }
                Expression::ComputedMemberExpression(m) => {
                    let base = render_member_chain(&m.object)?;
                    Some(format!("{}[\u{2026}]", base))
                }
                _ => None,
            }
        }

        fn property_key_name<'a>(key: &PropertyKey<'a>) -> Option<String> {
            match key {
                PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
                PropertyKey::StringLiteral(s) => Some(s.value.to_string()),
                _ => None,
            }
        }
    }
}
