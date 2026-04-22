//! Analysis-layer verification tests. Each fixture gets an exact-value assertion on the
//! facts extracted by the oxc analyzer.

use repograph::analysis::{
    ExportKind, LanguageAnalyzer, MethodKind, OxcAnalyzer, ParseOutcome,
};

fn facts(filename: &str, src: &str) -> repograph::analysis::Facts {
    match OxcAnalyzer::new().analyze(filename, src.as_bytes()) {
        ParseOutcome::Ok(f) => f,
        other => panic!("expected Ok facts for {filename}, got {other:?}"),
    }
}

// r[verify analysis.facts.function-decls]
// r[verify analysis.facts.line-counts]
#[test]
fn extracts_function_decls_with_export_and_async_flags() {
    let src = "\
async function loadUser(id: string): Promise<string> {
    return id;
}

export function sync(): number {
    return 1;
}

export async function syncAsync(): Promise<number> {
    return 1;
}
";
    let f = facts("src/user.ts", src);
    assert_eq!(f.function_decls.len(), 3);
    let load = &f.function_decls[0];
    assert_eq!(load.name.as_deref(), Some("loadUser"));
    assert!(!load.is_exported);
    assert!(load.is_async);
    assert_eq!(load.loc.start_line, 1);
    assert_eq!(load.loc.end_line, 3);

    let sync = &f.function_decls[1];
    assert_eq!(sync.name.as_deref(), Some("sync"));
    assert!(sync.is_exported);
    assert!(!sync.is_async);

    let sync_async = &f.function_decls[2];
    assert!(sync_async.is_exported);
    assert!(sync_async.is_async);

    assert_eq!(f.total_lines, 11);
    assert_eq!(f.blank_lines, 2);
}

// r[verify analysis.facts.arrow-functions]
#[test]
fn extracts_arrow_functions_for_top_level_bindings() {
    let src = "\
const add = (a: number, b: number) => a + b;
export const asyncAdd = async (a: number, b: number) => a + b;
let handler = () => {};
";
    let f = facts("add.ts", src);
    assert_eq!(f.arrow_functions.len(), 3);
    assert_eq!(f.arrow_functions[0].binding_name.as_deref(), Some("add"));
    assert!(!f.arrow_functions[0].is_exported);
    assert!(!f.arrow_functions[0].is_async);

    assert_eq!(
        f.arrow_functions[1].binding_name.as_deref(),
        Some("asyncAdd")
    );
    assert!(f.arrow_functions[1].is_exported);
    assert!(f.arrow_functions[1].is_async);

    assert_eq!(
        f.arrow_functions[2].binding_name.as_deref(),
        Some("handler")
    );
}

// r[verify analysis.facts.class-decls]
// r[verify analysis.facts.methods]
#[test]
fn extracts_class_decls_with_methods() {
    let src = "\
export class Counter {
    private count = 0;

    constructor(initial: number) {
        this.count = initial;
    }

    get value(): number {
        return this.count;
    }

    set value(v: number) {
        this.count = v;
    }

    static zero(): Counter {
        return new Counter(0);
    }

    bump(): void {
        this.count += 1;
    }
}
";
    let f = facts("counter.ts", src);
    assert_eq!(f.class_decls.len(), 1);
    let c = &f.class_decls[0];
    assert_eq!(c.name.as_deref(), Some("Counter"));
    assert!(c.is_exported);
    assert_eq!(c.ctor_count, 1);
    let names: Vec<(&str, MethodKind, bool)> = c
        .methods
        .iter()
        .map(|m| (m.name.as_str(), m.kind, m.is_static))
        .collect();
    assert_eq!(
        names,
        vec![
            ("constructor", MethodKind::Constructor, false),
            ("value", MethodKind::Get, false),
            ("value", MethodKind::Set, false),
            ("zero", MethodKind::Method, true),
            ("bump", MethodKind::Method, false),
        ]
    );
}

// r[verify analysis.facts.interface-decls]
// r[verify analysis.facts.type-aliases]
// r[verify analysis.facts.enum-decls]
#[test]
fn extracts_ts_declarations() {
    let src = "\
export interface User {
    id: string;
    name: string;
}

type UserId = string;

export enum Role {
    Admin,
    User,
}
";
    let f = facts("types.ts", src);
    assert_eq!(f.interface_decls.len(), 1);
    assert_eq!(f.interface_decls[0].name, "User");
    assert!(f.interface_decls[0].is_exported);

    assert_eq!(f.type_alias_decls.len(), 1);
    assert_eq!(f.type_alias_decls[0].name, "UserId");
    assert!(!f.type_alias_decls[0].is_exported);

    assert_eq!(f.enum_decls.len(), 1);
    assert_eq!(f.enum_decls[0].name, "Role");
    assert!(f.enum_decls[0].is_exported);
}

// r[verify analysis.facts.imports]
#[test]
fn extracts_imports_with_kinds() {
    let src = "\
import React from 'react';
import * as ns from 'lodash';
import { useState, useEffect as use } from 'react';
import type { FC } from 'react';
import type { Merge } from './types';
";
    let f = facts("x.tsx", src);
    assert_eq!(f.imports.len(), 5);

    let react = &f.imports[0];
    assert_eq!(react.specifier, "react");
    assert!(react.has_default);
    assert!(!react.has_namespace);
    assert!(!react.is_type_only);

    let ns = &f.imports[1];
    assert_eq!(ns.specifier, "lodash");
    assert!(ns.has_namespace);
    assert!(!ns.has_default);

    let named = &f.imports[2];
    assert_eq!(named.named_imports.len(), 2);
    assert_eq!(named.named_imports[0].imported, "useState");
    assert_eq!(named.named_imports[0].local, "useState");
    assert_eq!(named.named_imports[1].imported, "useEffect");
    assert_eq!(named.named_imports[1].local, "use");

    assert!(f.imports[3].is_type_only);
    assert!(f.imports[4].is_type_only);
}

// r[verify analysis.facts.exports]
#[test]
fn extracts_exports_including_re_exports_and_default() {
    let src = "\
export const foo = 1;
export function bar() {}
export default function baz() {}
export * from './a';
export * as ns from './b';
export { x, y as z } from './c';
export { a };
const a = 1;
";
    let f = facts("x.ts", src);
    let kinds: Vec<&ExportKind> = f.exports.iter().map(|e| &e.kind).collect();
    assert_eq!(
        kinds.len(),
        7,
        "expected 7 export statements, got {}: {:#?}",
        kinds.len(),
        kinds
    );

    assert!(matches!(
        &kinds[0],
        ExportKind::Named { names } if names == &vec!["foo".to_string()]
    ));
    assert!(matches!(
        &kinds[1],
        ExportKind::Named { names } if names == &vec!["bar".to_string()]
    ));
    assert!(matches!(
        &kinds[2],
        ExportKind::Default { name } if name.as_deref() == Some("baz")
    ));
    assert!(matches!(
        &kinds[3],
        ExportKind::ReExportAll { source, alias: None } if source == "./a"
    ));
    assert!(matches!(
        &kinds[4],
        ExportKind::ReExportAll { source, alias } if source == "./b" && alias.as_deref() == Some("ns")
    ));
    assert!(matches!(
        &kinds[5],
        ExportKind::ReExportNamed { source, specifiers }
            if source == "./c" && specifiers.len() == 2
    ));
    assert!(matches!(
        &kinds[6],
        ExportKind::Named { names } if names == &vec!["a".to_string()]
    ));
}

// r[verify analysis.failure.parse-errors-captured]
// r[verify arch.errors.malformed-source]
#[test]
fn parse_error_returns_failed_not_panic() {
    let src = "function broken(: { return 1; }";
    let outcome = OxcAnalyzer::new().analyze("broken.ts", src.as_bytes());
    match outcome {
        ParseOutcome::Failed { diagnostics } => {
            assert!(
                !diagnostics.is_empty(),
                "diagnostics must surface something"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

// r[verify analysis.failure.non-utf8]
#[test]
fn non_utf8_source_is_reported_explicitly() {
    let bytes = b"\xff\xfeexport const x = 1;";
    let outcome = OxcAnalyzer::new().analyze("oops.ts", bytes);
    assert!(matches!(outcome, ParseOutcome::NotUtf8));
}

// r[verify correctness.differential.analyzer-ground-truth]
#[test]
fn facts_match_a_direct_oxc_parse_of_the_same_input() {
    // Ground truth: parse with oxc directly, check the same top-level shape.
    let src = "\
export function a() {}
export class B { constructor() {} }
type T = string;
";
    let alloc = oxc_allocator::Allocator::default();
    let source_type = oxc_span::SourceType::ts();
    let ret = oxc_parser::Parser::new(&alloc, src, source_type).parse();
    assert!(ret.errors.is_empty());
    let mut gt_fns = 0u32;
    let mut gt_classes = 0u32;
    let mut gt_type_aliases = 0u32;
    for stmt in &ret.program.body {
        use oxc_ast::ast::*;
        match stmt {
            Statement::FunctionDeclaration(_) => gt_fns += 1,
            Statement::ClassDeclaration(_) => gt_classes += 1,
            Statement::TSTypeAliasDeclaration(_) => gt_type_aliases += 1,
            Statement::ExportNamedDeclaration(ex) => {
                if let Some(decl) = &ex.declaration {
                    match decl {
                        Declaration::FunctionDeclaration(_) => gt_fns += 1,
                        Declaration::ClassDeclaration(_) => gt_classes += 1,
                        Declaration::TSTypeAliasDeclaration(_) => gt_type_aliases += 1,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let f = facts("x.ts", src);
    assert_eq!(f.function_decls.len() as u32, gt_fns);
    assert_eq!(f.class_decls.len() as u32, gt_classes);
    assert_eq!(f.type_alias_decls.len() as u32, gt_type_aliases);
}

// r[verify analysis.parser.version-recorded]
#[test]
fn analyzer_descriptor_records_parser_version() {
    let desc = OxcAnalyzer::new().descriptor();
    assert_eq!(desc.parser_name, "oxc");
    assert_eq!(desc.language, "typescript");
    assert!(!desc.parser_version.is_empty());
}

// r[verify analysis.facts.call-sites]
#[test]
fn call_sites_are_extracted_with_caller_ordinals() {
    use repograph::analysis::CallKindHint;

    let src = r#"
function top() {
    helper();
    obj.foo();
    return new Worker(42);
}

class Service {
    run() {
        this.helper();
        return super.setup();
    }
}
"#;
    let f = facts("call.ts", src);
    let mut by_caller: std::collections::BTreeMap<String, Vec<(String, String, CallKindHint)>> =
        std::collections::BTreeMap::new();
    for cs in &f.call_sites {
        by_caller
            .entry(cs.caller_ordinal.clone())
            .or_default()
            .push((
                cs.receiver_syntax.clone().unwrap_or_default(),
                cs.method_name.clone(),
                cs.call_kind_hint,
            ));
    }

    let top = by_caller.get("top").expect("top caller missing");
    assert!(top.contains(&(
        "".to_string(),
        "helper".into(),
        CallKindHint::Simple
    )));
    assert!(top.contains(&(
        "obj".to_string(),
        "foo".into(),
        CallKindHint::Property
    )));
    assert!(top.contains(&(
        "Worker".to_string(),
        "constructor".into(),
        CallKindHint::New
    )));

    let run = by_caller
        .get("Service.run")
        .expect("Service.run caller missing");
    assert!(run.contains(&(
        "Service".to_string(),
        "helper".into(),
        CallKindHint::Property
    )));
    assert!(run.contains(&(
        "super".to_string(),
        "setup".into(),
        CallKindHint::Super
    )));
}

// r[verify analysis.facts.call-sites]
#[test]
fn call_site_args_expose_nested_object_and_array_structure() {
    use repograph::analysis::CallArgKind;

    // Shape matches the ghg `assertHasAccess(context, { allowList: [PermissionType.X] })`
    // idiom. We want to recover PermissionType.X even though it lives inside
    // an array inside an object inside the second positional argument.
    let src = r#"
enum PermissionType { ViewFootprint, EditFootprint }
function handle(context: any) {
    assertHasAccess(context, {
        allowList: [PermissionType.ViewFootprint, PermissionType.EditFootprint],
        allowAnyObject: false,
    });
}
"#;
    let f = facts("assert.ts", src);
    let call = f
        .call_sites
        .iter()
        .find(|cs| cs.method_name == "assertHasAccess")
        .expect("assertHasAccess call missing");

    let top: Vec<_> = call.top_level_args().collect();
    assert_eq!(top.len(), 2, "two positional args");
    assert_eq!(top[0].kind, CallArgKind::Identifier);
    assert_eq!(top[0].literal_value.as_deref(), Some("context"));
    assert_eq!(top[1].kind, CallArgKind::Object);

    // The options object has two properties.
    let options: Vec<_> = call.children_of(top[1].node_ordinal).collect();
    assert_eq!(options.len(), 2);

    let allow_list = options
        .iter()
        .find(|n| n.key_name.as_deref() == Some("allowList"))
        .expect("allowList property missing");
    assert_eq!(allow_list.kind, CallArgKind::Array);

    let allow_any = options
        .iter()
        .find(|n| n.key_name.as_deref() == Some("allowAnyObject"))
        .expect("allowAnyObject property missing");
    assert_eq!(allow_any.kind, CallArgKind::Boolean);
    assert_eq!(allow_any.literal_value.as_deref(), Some("false"));

    // The array elements are rendered as member-chain text.
    let perms: Vec<_> = call.children_of(allow_list.node_ordinal).collect();
    assert_eq!(perms.len(), 2);
    assert!(perms
        .iter()
        .all(|p| matches!(p.kind, CallArgKind::Member)));
    let names: Vec<_> = perms
        .iter()
        .filter_map(|p| p.literal_value.as_deref())
        .collect();
    assert!(names.contains(&"PermissionType.ViewFootprint"));
    assert!(names.contains(&"PermissionType.EditFootprint"));
}

// r[verify analysis.facts.call-sites]
#[test]
fn call_site_args_walk_arbitrarily_deep() {
    use repograph::analysis::CallArgKind;

    // Nested object / array / object chain. Depth > 3 to prove the walker
    // isn't capped at a shallow bound.
    let src = r#"
function handle() {
    deepCall({
        outer: {
            middle: [
                { inner: [PermissionType.A] },
            ],
        },
    });
}
"#;
    let f = facts("deep.ts", src);
    let call = f
        .call_sites
        .iter()
        .find(|cs| cs.method_name == "deepCall")
        .expect("deepCall missing");

    // Dig: top-level arg (object) → outer (object) → middle (array) →
    // element 0 (object) → inner (array) → element 0 (member).
    let top: Vec<_> = call.top_level_args().collect();
    let outer = call
        .children_of(top[0].node_ordinal)
        .find(|n| n.key_name.as_deref() == Some("outer"))
        .unwrap();
    let middle = call
        .children_of(outer.node_ordinal)
        .find(|n| n.key_name.as_deref() == Some("middle"))
        .unwrap();
    assert_eq!(middle.kind, CallArgKind::Array);
    let mid_obj = call.children_of(middle.node_ordinal).next().unwrap();
    assert_eq!(mid_obj.kind, CallArgKind::Object);
    let inner = call
        .children_of(mid_obj.node_ordinal)
        .find(|n| n.key_name.as_deref() == Some("inner"))
        .unwrap();
    assert_eq!(inner.kind, CallArgKind::Array);
    let leaf = call.children_of(inner.node_ordinal).next().unwrap();
    assert_eq!(leaf.kind, CallArgKind::Member);
    assert_eq!(leaf.literal_value.as_deref(), Some("PermissionType.A"));
}

// r[verify analysis.facts.call-sites]
#[test]
fn call_site_args_capture_literals_and_identifiers() {
    use repograph::analysis::CallArgKind;

    let src = r#"
function top(user: string) {
    permissions.check("user:delete", user, { strict: true });
    featureFlags.enabled(`experiment:alpha`);
    logger.info("no args here");
    logger.info();
}
"#;
    let f = facts("args.ts", src);
    let check = f
        .call_sites
        .iter()
        .find(|cs| cs.method_name == "check")
        .expect("permissions.check missing");
    let check_top: Vec<_> = check.top_level_args().collect();
    assert_eq!(check_top.len(), 3);
    // arg 0: string literal
    assert_eq!(check_top[0].kind, CallArgKind::String);
    assert_eq!(check_top[0].literal_value.as_deref(), Some("user:delete"));
    // arg 1: identifier reference
    assert_eq!(check_top[1].kind, CallArgKind::Identifier);
    assert_eq!(check_top[1].literal_value.as_deref(), Some("user"));
    // arg 2: object literal -> Object container, with a child `strict: true`.
    assert_eq!(check_top[2].kind, CallArgKind::Object);
    assert!(check_top[2].literal_value.is_none());
    let strict = check
        .children_of(check_top[2].node_ordinal)
        .next()
        .expect("object should have a strict property");
    assert_eq!(strict.key_name.as_deref(), Some("strict"));
    assert_eq!(strict.kind, CallArgKind::Boolean);
    assert_eq!(strict.literal_value.as_deref(), Some("true"));

    // Template literal with no interpolation is captured as a string.
    let enabled = f
        .call_sites
        .iter()
        .find(|cs| cs.method_name == "enabled")
        .expect("featureFlags.enabled missing");
    let enabled_top: Vec<_> = enabled.top_level_args().collect();
    assert_eq!(enabled_top.len(), 1);
    assert_eq!(enabled_top[0].kind, CallArgKind::String);
    assert_eq!(
        enabled_top[0].literal_value.as_deref(),
        Some("experiment:alpha")
    );

    // The zero-arg call has no args at all.
    let noargs = f
        .call_sites
        .iter()
        .filter(|cs| cs.method_name == "info")
        .find(|cs| cs.args.is_empty())
        .expect("zero-arg logger.info missing");
    assert!(noargs.args.is_empty());
}

// r[verify analysis.facts.call-sites]
#[test]
fn call_sites_inside_callback_bodies_are_captured() {
    let src = r#"
import { list } from 'x';
list.forEach(item => {
    process(item);
});
"#;
    let f = facts("cb.ts", src);
    let names: Vec<&str> = f
        .call_sites
        .iter()
        .map(|c| c.method_name.as_str())
        .collect();
    assert!(names.contains(&"forEach"));
    assert!(names.contains(&"process"));
}

// r[verify analysis.failure.parse-errors-captured]
#[test]
fn robustness_corpus_never_panics() {
    let inputs: &[&str] = &[
        "function {)",
        "class { { {",
        "import",
        "export = ;",
        "const x: = 1;",
        "/////",
        "`${`${`",
        "enum Foo { , }",
        "type T = ;",
        "interface I extends",
        "if (",
        "<div",
    ];
    for src in inputs {
        let outcome = OxcAnalyzer::new().analyze("robust.ts", src.as_bytes());
        // Either it's ok or failed — never a panic. We accept both because oxc is lenient.
        match outcome {
            ParseOutcome::Ok(_) | ParseOutcome::Failed { .. } => {}
            ParseOutcome::NotUtf8 => panic!("utf8 input mis-reported"),
        }
    }
}
