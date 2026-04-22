//! Trustfall adapter verification tests — single-revision queries against fixture repos.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use repograph::model::RepographModel;
use repograph::trustfall_adapter::{RepographAdapter, execute_query, schema, schema_sdl};
use trustfall::FieldValue;
use trustfall::provider::check_adapter_invariants;

use crate::support::fixture::FixtureRepo;

fn model_for(fixture: &FixtureRepo) -> Arc<RepographModel> {
    Arc::new(RepographModel::open_with_memory_cache(fixture.path()).unwrap())
}

fn run(
    model: &Arc<RepographModel>,
    query: &str,
) -> Vec<BTreeMap<Arc<str>, FieldValue>> {
    execute_query(model.clone(), query, BTreeMap::new()).unwrap()
}

fn field_str(row: &BTreeMap<Arc<str>, FieldValue>, name: &str) -> String {
    match row.get(name).unwrap_or(&FieldValue::Null) {
        FieldValue::String(s) => s.to_string(),
        other => panic!("{name} is not a string: {other:?}"),
    }
}

fn field_int(row: &BTreeMap<Arc<str>, FieldValue>, name: &str) -> i64 {
    match row.get(name).unwrap_or(&FieldValue::Null) {
        FieldValue::Int64(i) => *i,
        FieldValue::Uint64(i) => *i as i64,
        other => panic!("{name} is not an int: {other:?}"),
    }
}

fn field_bool(row: &BTreeMap<Arc<str>, FieldValue>, name: &str) -> bool {
    match row.get(name).unwrap_or(&FieldValue::Null) {
        FieldValue::Boolean(b) => *b,
        other => panic!("{name} is not a bool: {other:?}"),
    }
}

// r[verify api.schema-sdl-published]
#[test]
fn schema_sdl_matches_parsed_schema() {
    // If the SDL parses without error, the published SDL and the Schema used by the
    // adapter agree — the adapter uses `schema()` which parses the same SDL.
    let _ = schema();
    assert!(schema_sdl().contains("type Revision"));
}

// r[verify arch.layers.trustfall]
// r[verify schema.revision-scoped]
#[test]
fn head_returns_a_revision_with_all_fields() {
    let mut f = FixtureRepo::new();
    f.write("src/index.ts", "export const x = 1;\n");
    let sha = f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Head {
                sha @output
                shortSha @output
                authorName @output
                authorEmail @output
                authoredTs @output
                committerTs @output
                shortMessage @output
            }
        }
        "#,
    );
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(field_str(r, "sha"), sha);
    assert_eq!(field_str(r, "shortSha").len(), 7);
    assert_eq!(field_str(r, "authorName"), "Fixture");
    assert_eq!(field_str(r, "authorEmail"), "fixture@example.com");
    assert_eq!(field_str(r, "shortMessage"), "c1");
    // Authored/committer ts are the fixture clock: 2000-01-01 + 0 * 60s.
    assert_eq!(field_int(r, "authoredTs"), 946_684_800);
    assert_eq!(field_int(r, "committerTs"), 946_684_800);
}

// r[verify schema.entry-points]
#[test]
fn revision_lookup_by_sha_and_branch() {
    let mut f = FixtureRepo::new();
    f.write("a", "1\n");
    let sha = f.commit("c1", "only");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{sha}") {{
                    sha @output
                }}
            }}
            "#
        ),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(field_str(&rows[0], "sha"), sha);

    let rows = run(
        &model,
        r#"
        query {
            Branch(name: "main") {
                sha @output
                shortMessage @output
            }
        }
        "#,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(field_str(&rows[0], "sha"), sha);
    assert_eq!(field_str(&rows[0], "shortMessage"), "only");
}

// r[verify schema.directory.fields]
// r[verify schema.invariant.subfiles]
#[test]
fn directory_all_files_equals_union_of_subdirs() {
    let mut f = FixtureRepo::new();
    f.write("src/a.ts", "export const a = 1;\n");
    f.write("src/nested/b.ts", "export const b = 1;\n");
    f.write("src/nested/deeper/c.ts", "export const c = 1;\n");
    f.write("README.md", "hi\n");
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Root {
                allFiles { path: relativePath @output }
            }
        }
        "#,
    );
    let paths: Vec<String> = rows.iter().map(|r| field_str(r, "path")).collect();
    let mut paths = paths;
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "README.md".to_string(),
            "src/a.ts".into(),
            "src/nested/b.ts".into(),
            "src/nested/deeper/c.ts".into(),
        ]
    );

    // And under `src`, allFiles == its files ∪ its subdirs' allFiles.
    let rows = run(
        &model,
        r#"
        query {
            Head {
                root {
                    subdirectories {
                        dir: relativePath @output
                        allFiles { path: relativePath @output }
                    }
                }
            }
        }
        "#,
    );
    let src_rows: Vec<_> = rows
        .iter()
        .filter(|r| field_str(r, "dir") == "src")
        .map(|r| field_str(r, "path"))
        .collect();
    assert_eq!(src_rows.len(), 3);
    let mut src_rows = src_rows;
    src_rows.sort();
    assert_eq!(
        src_rows,
        vec![
            "src/a.ts".to_string(),
            "src/nested/b.ts".into(),
            "src/nested/deeper/c.ts".into(),
        ]
    );
}

// r[verify schema.file.fields]
// r[verify schema.code-decls]
#[test]
fn file_fields_and_code_decl_edges() {
    let mut f = FixtureRepo::new();
    let src = "\
export function foo() {
    return 1;
}

export class Bar {
    constructor() {}
    method() {}
}

export interface I { x: number }
export type T = string;
export enum E { A, B }
import { useState } from 'react';
";
    f.write("src/x.ts", src);
    let sha = f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{sha}") {{
                    file(path: "src/x.ts") {{
                        path: relativePath @output
                        language @output
                        isBinary @output
                        functionDecls {{
                            fn: name @output
                            isExported @output
                        }}
                    }}
                }}
            }}
            "#
        ),
    );
    // oxc expands a class with two methods into… functionDecls should only include `foo`.
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(field_str(r, "path"), "src/x.ts");
    assert_eq!(field_str(r, "language"), "typescript");
    assert!(!field_bool(r, "isBinary"));
    assert_eq!(field_str(r, "fn"), "foo");
    assert!(field_bool(r, "isExported"));

    // Class + method extraction.
    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                classDecls {
                    cls: name @output
                    methods {
                        method: name @output
                        kind @output
                    }
                }
            }
        }
        "#,
    );
    let mut methods: Vec<(String, String)> = rows
        .iter()
        .map(|r| (field_str(r, "method"), field_str(r, "kind")))
        .collect();
    methods.sort();
    assert_eq!(
        methods,
        vec![
            ("constructor".to_string(), "constructor".into()),
            ("method".into(), "method".into()),
        ]
    );

    // Interfaces, types, enums, imports, exports all exist.
    let rows = run(
        &model,
        r#"
        query {
            Files {
                interfaceDecls { i: name @output }
            }
        }
        "#,
    );
    let names: Vec<String> = rows.iter().map(|r| field_str(r, "i")).collect();
    assert_eq!(names, vec!["I".to_string()]);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                imports { spec: specifier @output }
            }
        }
        "#,
    );
    let specs: Vec<String> = rows.iter().map(|r| field_str(r, "spec")).collect();
    assert_eq!(specs, vec!["react".to_string()]);
}

// r[verify correctness.differential.analyzer-ground-truth]
#[test]
fn facts_via_adapter_match_direct_oxc_parse() {
    let mut f = FixtureRepo::new();
    let src = "\
export function a() {}
export const b = () => 1;
class C { constructor() {} }
";
    f.write("x.ts", src);
    f.commit("c1", "c1");
    let model = model_for(&f);

    // Ground truth via direct oxc parse.
    let alloc = oxc_allocator::Allocator::default();
    let source_type = oxc_span::SourceType::ts();
    let ret = oxc_parser::Parser::new(&alloc, src, source_type).parse();
    assert!(ret.errors.is_empty());
    let mut gt_fns = 0usize;
    for stmt in &ret.program.body {
        use oxc_ast::ast::*;
        if let Statement::FunctionDeclaration(_) = stmt {
            gt_fns += 1;
        }
        if let Statement::ExportNamedDeclaration(ex) = stmt
            && let Some(Declaration::FunctionDeclaration(_)) = &ex.declaration
        {
            gt_fns += 1;
        }
    }

    let rows = run(
        &model,
        r#"
        query {
            Files {
                functionDecls {
                    name @output
                }
            }
        }
        "#,
    );
    assert_eq!(rows.len(), gt_fns);
}

// r[verify schema.invariant.blob-identity]
#[test]
fn two_files_with_same_blob_sha_produce_equivalent_facts() {
    let mut f = FixtureRepo::new();
    let src = "export const shared = 1;\n";
    f.write("a/x.ts", src);
    f.write("b/x.ts", src);
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                blobSha @output
                exports {
                    kind @output
                    names @output
                }
            }
        }
        "#,
    );
    let mut by_path: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut blob_by_path: BTreeMap<String, String> = BTreeMap::new();
    for r in &rows {
        let p = field_str(r, "path");
        let kind = field_str(r, "kind");
        let names = field_str(r, "names");
        by_path.entry(p.clone()).or_default().push((kind, names));
        blob_by_path.insert(p, field_str(r, "blobSha"));
    }
    assert_eq!(blob_by_path["a/x.ts"], blob_by_path["b/x.ts"]);
    assert_eq!(by_path["a/x.ts"], by_path["b/x.ts"]);
}

// r[verify callgraph.schema.callsite-vertex]
#[test]
fn call_sites_appear_on_file_edge() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/x.ts",
        "export function top() { helper(); obj.foo(); new Worker(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                callSites {
                    caller: callerOrdinal @output
                    receiver: receiverSyntax @output
                    method: methodName @output
                    kind: callKindHint @output
                }
            }
        }
        "#,
    );
    // We expect at least helper (Simple), obj.foo (Property), Worker.constructor (New).
    let kinds: Vec<String> = rows.iter().map(|r| field_str(r, "kind")).collect();
    assert!(kinds.contains(&"simple".to_string()));
    assert!(kinds.contains(&"property".to_string()));
    assert!(kinds.contains(&"new".to_string()));
    let methods: Vec<String> = rows.iter().map(|r| field_str(r, "method")).collect();
    assert!(methods.contains(&"helper".to_string()));
    assert!(methods.contains(&"foo".to_string()));
    assert!(methods.contains(&"constructor".to_string()));
    // Caller ordinal is the enclosing function for every call.
    for row in &rows {
        assert_eq!(field_str(row, "caller"), "top");
    }
}

// r[verify correctness.no-order-assumptions]
#[test]
fn adapter_invariants_hold() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.commit("c1", "c1");
    let model = model_for(&f);
    let adapter = RepographAdapter::new(model);
    // Trustfall's built-in adapter invariant checker — exercises starting edges and
    // basic consistency.
    check_adapter_invariants(schema(), adapter);
}

// r[verify callgraph.resolver.cross-file]
// r[verify callgraph.correctness.resolution-status-visible]
#[test]
fn cross_file_named_import_resolves_via_trustfall() {
    let mut f = FixtureRepo::new();
    // Helper file defines the callee.
    f.write(
        "src/helpers.ts",
        "export function verifyOwnership(u: string, r: string) { return true; }\n",
    );
    // Caller imports the helper by name and invokes it.
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"./helpers\";\n\
         export function handle(u: string, r: string) { verifyOwnership(u, r); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                callSites {
                    method: methodName @output
                    status: resolutionStatus @output
                    resolvedTo {
                        fnName: name @output
                        file {
                            targetPath: relativePath @output
                        }
                    }
                }
            }
        }
        "#,
    );

    let row = rows
        .iter()
        .find(|r| {
            field_str(r, "path") == "src/handler.ts"
                && field_str(r, "method") == "verifyOwnership"
        })
        .expect("verifyOwnership call site on handler.ts should appear");

    assert_eq!(field_str(row, "status"), "resolved");
    assert_eq!(field_str(row, "fnName"), "verifyOwnership");
    assert_eq!(field_str(row, "targetPath"), "src/helpers.ts");
}

// r[verify callgraph.resolver.default-import]
#[test]
fn default_import_resolves_via_trustfall() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/helpers.ts",
        "export default function doWork() {}\n",
    );
    f.write(
        "src/handler.ts",
        "import doWork from \"./helpers\";\n\
         export function handle() { doWork(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                callSites {
                    method: methodName @output
                    status: resolutionStatus @output
                    resolvedTo {
                        fnName: name @output
                        file {
                            targetPath: relativePath @output
                        }
                    }
                }
            }
        }
        "#,
    );
    let row = rows
        .iter()
        .find(|r| field_str(r, "path") == "src/handler.ts" && field_str(r, "method") == "doWork")
        .expect("doWork call site should appear");
    assert_eq!(field_str(row, "status"), "resolved");
    assert_eq!(field_str(row, "fnName"), "doWork");
    assert_eq!(field_str(row, "targetPath"), "src/helpers.ts");
}

// r[verify callgraph.resolver.namespace-import]
#[test]
fn namespace_import_resolves_via_trustfall() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/helpers.ts",
        "export function ping() {}\n",
    );
    f.write(
        "src/handler.ts",
        "import * as helpers from \"./helpers\";\n\
         export function handle() { helpers.ping(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                callSites {
                    method: methodName @output
                    receiver: receiverSyntax @output
                    status: resolutionStatus @output
                    resolvedTo {
                        fnName: name @output
                        file {
                            targetPath: relativePath @output
                        }
                    }
                }
            }
        }
        "#,
    );
    let row = rows
        .iter()
        .find(|r| field_str(r, "path") == "src/handler.ts" && field_str(r, "method") == "ping")
        .expect("helpers.ping() should appear");
    assert_eq!(field_str(row, "receiver"), "helpers");
    assert_eq!(field_str(row, "status"), "resolved");
    assert_eq!(field_str(row, "fnName"), "ping");
    assert_eq!(field_str(row, "targetPath"), "src/helpers.ts");
}

// r[verify callgraph.resolver.cross-file-class-methods]
#[test]
fn cross_file_class_method_resolves_via_trustfall() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/svc.ts",
        "export class PermissionsService {\n\
           check(_: string) { return true; }\n\
         }\n",
    );
    f.write(
        "src/handler.ts",
        "import { PermissionsService } from \"./svc\";\n\
         export function handle() { PermissionsService.check(\"read\"); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                callSites {
                    receiver: receiverSyntax @output
                    method: methodName @output
                    status: resolutionStatus @output
                    resolvedToMethod {
                        targetMethod: name @output
                        file {
                            targetPath: relativePath @output
                        }
                    }
                }
            }
        }
        "#,
    );
    let row = rows
        .iter()
        .find(|r| {
            field_str(r, "path") == "src/handler.ts"
                && field_str(r, "receiver") == "PermissionsService"
                && field_str(r, "method") == "check"
        })
        .expect("PermissionsService.check() call should appear");
    assert_eq!(field_str(row, "status"), "resolved");
    assert_eq!(field_str(row, "targetMethod"), "check");
    assert_eq!(field_str(row, "targetPath"), "src/svc.ts");
}

// r[verify callgraph.resolver.tsconfig-paths]
#[test]
fn tsconfig_paths_map_bare_specifier_to_internal_file() {
    let mut f = FixtureRepo::new();
    f.write(
        "tsconfig.json",
        "{\n\
           \"compilerOptions\": {\n\
             \"baseUrl\": \".\",\n\
             \"paths\": {\n\
               \"@app/*\": [\"src/*\"]\n\
             }\n\
           }\n\
         }\n",
    );
    f.write(
        "src/helpers.ts",
        "export function verifyOwnership() {}\n",
    );
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"@app/helpers\";\n\
         export function handle() { verifyOwnership(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                callSites {
                    method: methodName @output
                    status: resolutionStatus @output
                    resolvedTo {
                        fnName: name @output
                        file {
                            targetPath: relativePath @output
                        }
                    }
                }
            }
        }
        "#,
    );
    let row = rows
        .iter()
        .find(|r| {
            field_str(r, "path") == "src/handler.ts"
                && field_str(r, "method") == "verifyOwnership"
        })
        .expect("@app/helpers → verifyOwnership should resolve");
    assert_eq!(field_str(row, "status"), "resolved");
    assert_eq!(field_str(row, "fnName"), "verifyOwnership");
    assert_eq!(field_str(row, "targetPath"), "src/helpers.ts");
}

// r[verify callgraph.schema.callable-call-edges]
// Proves the `§L8` permissions-drift lint shape actually surfaces a permission
// key reached through a helper chain — handler → verifyOwnership →
// permissions.check("write").
#[test]
fn transitive_permission_key_is_surfaced_through_helper_chain() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/perms.ts",
        "export const permissions = {\n\
           check(_: string) { return true; }\n\
         };\n",
    );
    f.write(
        "src/helpers.ts",
        "import { permissions } from \"./perms\";\n\
         export function verifyOwnership() { permissions.check(\"write\"); }\n",
    );
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"./helpers\";\n\
         export function handle() { verifyOwnership(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    // Same shape as `docs/queries.md §L8`, without the atRevision-diff half — we
    // just want to see that `handle → permissions.check("write")` comes back.
    let rows = run(
        &model,
        r#"
        query {
            Files {
                functionDecls {
                    fn: name @output
                    transitiveCallees(maxDepth: 10) {
                        outgoingCalls {
                            receiver: receiverSyntax @output
                            method: methodName @output
                            args {
                                ordinal: ordinal @output
                                kind: kind @output
                                perm: literalValue @output
                            }
                        }
                    }
                }
            }
        }
        "#,
    );

    let hit = rows
        .iter()
        .find(|r| {
            field_str(r, "fn") == "handle"
                && field_str(r, "receiver") == "permissions"
                && field_str(r, "method") == "check"
                && field_int(r, "ordinal") == 0
                && field_str(r, "kind") == "string"
                && field_str(r, "perm") == "write"
        });
    assert!(
        hit.is_some(),
        "expected handle → permissions.check(\"write\") via transitive walk; got {rows:?}"
    );
}

// r[verify callgraph.schema.callable-call-edges]
// Gain-direction permission-drift lint: HEAD gained a transitive
// `permissions.check("X")` that main's same-named function didn't have. Pins
// the shape of `query-perms-gained.sh` so a schema rename would fail loudly.
#[test]
fn newly_required_permission_is_surfaced_against_main_baseline() {
    let mut f = FixtureRepo::new();
    // main: helper is a pass-through with no permission check.
    f.write(
        "src/perms.ts",
        "export const permissions = {\n\
           check(_: string) { return true; }\n\
         };\n",
    );
    f.write(
        "src/helpers.ts",
        "import { permissions as _p } from \"./perms\";\n\
         export function verifyOwnership() { /* no check yet */ }\n",
    );
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"./helpers\";\n\
         export function handle() { verifyOwnership(); }\n",
    );
    f.commit("main-baseline", "main: no permission gate");

    // feature: helper now calls permissions.check("admin"). handler unchanged.
    f.branch("feature");
    f.write(
        "src/helpers.ts",
        "import { permissions } from \"./perms\";\n\
         export function verifyOwnership() { permissions.check(\"admin\"); }\n",
    );
    f.commit("feature-tip", "feature: add admin permission gate in helper");

    let model = model_for(&f);

    // `run` doesn't thread variables, but `@filter` needs them. Drop down to
    // `execute_query` directly.
    let vars: BTreeMap<String, FieldValue> = [
        ("recv".to_string(), FieldValue::String("permissions".into())),
        ("m".to_string(), FieldValue::String("check".into())),
        ("string".to_string(), FieldValue::String("string".into())),
        ("zero".to_string(), FieldValue::Int64(0)),
    ]
    .into_iter()
    .collect();
    // Exactly the shape of query-perms-gained.sh (without the shell wrapper).
    let rows = execute_query(
        model.clone(),
        r#"
        query {
            Head {
                files {
                    filePath: relativePath @output
                    functionDecls {
                        fn: name @output @tag(name: "f")
                        transitiveCallees(maxDepth: 10) {
                            outgoingCalls {
                                receiverSyntax @filter(op: "=", value: ["$recv"])
                                methodName @filter(op: "=", value: ["$m"])
                                args {
                                    ordinal @filter(op: "=", value: ["$zero"])
                                    kind @filter(op: "=", value: ["$string"])
                                    perm: literalValue @output @tag(name: "p")
                                }
                            }
                        }
                        file {
                            atBranch(name: "main") {
                                functionDecls
                                    @fold @transform(op: "count")
                                    @filter(op: "=", value: ["$zero"]) {
                                    name @filter(op: "=", value: ["%f"])
                                    transitiveCallees(maxDepth: 10) {
                                        outgoingCalls {
                                            receiverSyntax @filter(op: "=", value: ["$recv"])
                                            methodName @filter(op: "=", value: ["$m"])
                                            args {
                                                ordinal @filter(op: "=", value: ["$zero"])
                                                kind @filter(op: "=", value: ["$string"])
                                                literalValue @filter(op: "=", value: ["%p"])
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        "#,
        vars,
    )
    .unwrap();

    assert_eq!(
        rows.len(),
        1,
        "expected one gained-permission row for handle/admin; got {rows:?}"
    );
    let row = &rows[0];
    assert_eq!(field_str(row, "filePath"), "src/handler.ts");
    assert_eq!(field_str(row, "fn"), "handle");
    assert_eq!(field_str(row, "perm"), "admin");
}

// r[verify callgraph.schema.callable-call-edges]
// r[verify analysis.facts.call-sites]
// End-to-end pin for `query-assert-has-access-diff.sh`. Fixture mirrors the
// real ghg pattern: a class method transitively calls `assertHasAccess` with
// an `allowList: [PermissionType.X]` options bag. On the feature branch, a
// new permission key is added to the allowList — the query surfaces exactly
// that pair and nothing else.
#[test]
fn assert_has_access_gained_permission_is_surfaced() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/permissions/AuthorizationService.ts",
        "export async function assertHasAccess(_ctx: any, _opts: any): Promise<void> {}\n",
    );
    f.write(
        "src/permissions/types.ts",
        "export enum PermissionType {\n\
           ViewFootprint,\n\
           EditFootprint,\n\
         }\n",
    );
    f.write(
        "src/handler.ts",
        "import { assertHasAccess } from \"./permissions/AuthorizationService\";\n\
         import { PermissionType } from \"./permissions/types\";\n\
         export async function assertCanViewFootprint(context: any, opts: any) {\n\
           await assertHasAccess(context, {\n\
             allowList: [PermissionType.ViewFootprint],\n\
             allowAnyObject: false,\n\
             objectId: opts.footprintId,\n\
             identifier: opts.identifier,\n\
           });\n\
         }\n",
    );
    f.commit("main-baseline", "main: only ViewFootprint gate");

    f.branch("feature");
    f.write(
        "src/handler.ts",
        "import { assertHasAccess } from \"./permissions/AuthorizationService\";\n\
         import { PermissionType } from \"./permissions/types\";\n\
         export async function assertCanViewFootprint(context: any, opts: any) {\n\
           await assertHasAccess(context, {\n\
             allowList: [PermissionType.ViewFootprint, PermissionType.EditFootprint],\n\
             allowAnyObject: false,\n\
             objectId: opts.footprintId,\n\
             identifier: opts.identifier,\n\
           });\n\
         }\n",
    );
    f.commit("feature-tip", "feature: also require EditFootprint");

    let model = model_for(&f);

    // Same shape as query-assert-has-access-diff.sh. We don't have the
    // transitiveCallees-hop version wired (the caller invokes
    // assertHasAccess directly, not through an extra helper), but the lint's
    // script wraps this same `args / children` subtree inside a transitive
    // walk — proving the children-edge + atBranch-diff structure is what
    // matters here.
    let vars: BTreeMap<String, FieldValue> = [
        ("checker".to_string(), FieldValue::String("assertHasAccess".into())),
        ("optArg".to_string(), FieldValue::Int64(1)),
        ("objectKind".to_string(), FieldValue::String("object".into())),
        ("allowList".to_string(), FieldValue::String("allowList".into())),
        ("arrayKind".to_string(), FieldValue::String("array".into())),
        ("memberKind".to_string(), FieldValue::String("member".into())),
        ("zero".to_string(), FieldValue::Int64(0)),
    ]
    .into_iter()
    .collect();

    let rows = execute_query(
        model,
        r#"
        query {
            Head {
                files {
                    filePath: relativePath @output
                    functionDecls {
                        fn: name @output @tag(name: "f")
                        outgoingCalls {
                            methodName @filter(op: "=", value: ["$checker"])
                            args {
                                ordinal @filter(op: "=", value: ["$optArg"])
                                kind @filter(op: "=", value: ["$objectKind"])
                                children {
                                    keyName @filter(op: "=", value: ["$allowList"])
                                    kind @filter(op: "=", value: ["$arrayKind"])
                                    children {
                                        kind @filter(op: "=", value: ["$memberKind"])
                                        perm: literalValue @output @tag(name: "p")
                                    }
                                }
                            }
                        }
                        file {
                            atBranch(name: "main") {
                                functionDecls
                                    @fold @transform(op: "count")
                                    @filter(op: "=", value: ["$zero"]) {
                                    name @filter(op: "=", value: ["%f"])
                                    outgoingCalls {
                                        methodName @filter(op: "=", value: ["$checker"])
                                        args {
                                            ordinal @filter(op: "=", value: ["$optArg"])
                                            kind @filter(op: "=", value: ["$objectKind"])
                                            children {
                                                keyName @filter(op: "=", value: ["$allowList"])
                                                kind @filter(op: "=", value: ["$arrayKind"])
                                                children {
                                                    kind @filter(op: "=", value: ["$memberKind"])
                                                    literalValue @filter(op: "=", value: ["%p"])
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        "#,
        vars,
    )
    .unwrap();

    assert_eq!(
        rows.len(),
        1,
        "expected exactly one gained permission; got {rows:?}"
    );
    let row = &rows[0];
    assert_eq!(field_str(row, "filePath"), "src/handler.ts");
    assert_eq!(field_str(row, "fn"), "assertCanViewFootprint");
    assert_eq!(field_str(row, "perm"), "PermissionType.EditFootprint");
}

// r[verify analysis.facts.call-sites]
#[test]
fn nested_call_args_are_traversable_through_children() {
    // Pins the `CallArg.children` edge shape: the ghg
    // `assertHasAccess(ctx, { allowList: [PermissionType.X] })` pattern is
    // reachable two `children` hops deep, with `keyName` and `member`-kind
    // values intact.
    let mut f = FixtureRepo::new();
    f.write(
        "src/a.ts",
        "enum PermissionType { ViewFootprint }\n\
         function handle(context: any) {\n\
           assertHasAccess(context, {\n\
             allowList: [PermissionType.ViewFootprint],\n\
           });\n\
         }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                callSites {
                    method: methodName @output
                    args {
                        topOrdinal: ordinal @output
                        topKind: kind @output
                        children {
                            optKey: keyName @output
                            children {
                                elemIdx: ordinal @output
                                elemKind: kind @output
                                perm: literalValue @output
                            }
                        }
                    }
                }
            }
        }
        "#,
    );

    let row = rows
        .iter()
        .find(|r| {
            field_str(r, "method") == "assertHasAccess"
                && field_str(r, "optKey") == "allowList"
                && field_str(r, "elemKind") == "member"
        })
        .expect("expected to reach PermissionType.ViewFootprint two hops down");
    assert_eq!(field_int(row, "topOrdinal"), 1);
    assert_eq!(field_str(row, "topKind"), "object");
    assert_eq!(field_int(row, "elemIdx"), 0);
    assert_eq!(field_str(row, "perm"), "PermissionType.ViewFootprint");
}

// r[verify callgraph.resolver.tsconfig-paths]
#[test]
fn tsconfig_paths_do_not_map_unrelated_bare_specifiers() {
    let mut f = FixtureRepo::new();
    f.write(
        "tsconfig.json",
        "{\n\
           \"compilerOptions\": {\n\
             \"paths\": { \"@app/*\": [\"src/*\"] }\n\
           }\n\
         }\n",
    );
    f.write(
        "src/a.ts",
        "import { useState } from \"react\";\n\
         export function App() { useState(0); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                callSites {
                    method: methodName @output
                    status: resolutionStatus @output
                    externalModule: externalModule @output
                }
            }
        }
        "#,
    );
    let row = rows
        .iter()
        .find(|r| field_str(r, "method") == "useState")
        .expect("useState should appear");
    assert_eq!(field_str(row, "status"), "external");
    assert_eq!(field_str(row, "externalModule"), "react");
}

// r[verify callgraph.correctness.resolution-status-visible]
#[test]
fn external_bare_specifier_surface_carries_module_name() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/a.ts",
        "import { useState } from \"react\";\nexport function App() { useState(0); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                callSites {
                    method: methodName @output
                    status: resolutionStatus @output
                    externalModule: externalModule @output
                }
            }
        }
        "#,
    );

    let row = rows
        .iter()
        .find(|r| field_str(r, "method") == "useState")
        .expect("useState call site should appear");
    assert_eq!(field_str(row, "status"), "external");
    assert_eq!(field_str(row, "externalModule"), "react");
}

// r[verify callgraph.schema.callable-call-edges]
#[test]
fn function_decl_outgoing_calls_lists_only_calls_in_its_body() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/a.ts",
        "export function a() { b(); c(); }\n\
         export function b() { helper(); }\n\
         export function helper() {}\n\
         export function c() {}\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                functionDecls {
                    fn: name @output
                    outgoingCalls {
                        method: methodName @output
                    }
                }
            }
        }
        "#,
    );
    let a_calls: Vec<String> = rows
        .iter()
        .filter(|r| field_str(r, "fn") == "a")
        .map(|r| field_str(r, "method"))
        .collect();
    assert!(a_calls.contains(&"b".to_string()));
    assert!(a_calls.contains(&"c".to_string()));
    assert!(!a_calls.contains(&"helper".to_string()));
    let b_calls: Vec<String> = rows
        .iter()
        .filter(|r| field_str(r, "fn") == "b")
        .map(|r| field_str(r, "method"))
        .collect();
    assert_eq!(b_calls, vec!["helper".to_string()]);
}

// r[verify callgraph.schema.callable-call-edges]
#[test]
fn function_decl_incoming_calls_includes_cross_file_callers() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/helpers.ts",
        "export function verifyOwnership() {}\n",
    );
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"./helpers\";\n\
         export function handle() { verifyOwnership(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                functionDecls {
                    fn: name @output
                    incomingCalls {
                        method: methodName @output
                        file {
                            fromFile: relativePath @output
                        }
                    }
                }
            }
        }
        "#,
    );
    let row = rows
        .iter()
        .find(|r| {
            field_str(r, "path") == "src/helpers.ts" && field_str(r, "fn") == "verifyOwnership"
        })
        .expect("verifyOwnership should appear");
    assert_eq!(field_str(row, "method"), "verifyOwnership");
    assert_eq!(field_str(row, "fromFile"), "src/handler.ts");
}

// r[verify callgraph.schema.callable-call-edges]
#[test]
fn transitive_callees_surfaces_indirect_targets() {
    let mut f = FixtureRepo::new();
    // handler → verifyOwnership → lowLevel
    f.write(
        "src/lowlevel.ts",
        "export function lowLevel() {}\n",
    );
    f.write(
        "src/helpers.ts",
        "import { lowLevel } from \"./lowlevel\";\n\
         export function verifyOwnership() { lowLevel(); }\n",
    );
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"./helpers\";\n\
         export function handle() { verifyOwnership(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                functionDecls {
                    fn: name @output
                    transitiveCallees(maxDepth: 5) {
                        reached: name @output
                    }
                }
            }
        }
        "#,
    );
    let reached_from_handle: Vec<String> = rows
        .iter()
        .filter(|r| field_str(r, "path") == "src/handler.ts" && field_str(r, "fn") == "handle")
        .map(|r| field_str(r, "reached"))
        .collect();
    assert!(reached_from_handle.contains(&"verifyOwnership".to_string()));
    assert!(reached_from_handle.contains(&"lowLevel".to_string()));
}

// r[verify callgraph.schema.callable-call-edges]
#[test]
fn transitive_callers_walks_backwards_through_imports() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/lowlevel.ts",
        "export function lowLevel() {}\n",
    );
    f.write(
        "src/helpers.ts",
        "import { lowLevel } from \"./lowlevel\";\n\
         export function verifyOwnership() { lowLevel(); }\n",
    );
    f.write(
        "src/handler.ts",
        "import { verifyOwnership } from \"./helpers\";\n\
         export function handle() { verifyOwnership(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                path: relativePath @output
                functionDecls {
                    fn: name @output
                    transitiveCallers(maxDepth: 5) {
                        caller: name @output
                    }
                }
            }
        }
        "#,
    );
    let callers_of_low: Vec<String> = rows
        .iter()
        .filter(|r| {
            field_str(r, "path") == "src/lowlevel.ts" && field_str(r, "fn") == "lowLevel"
        })
        .map(|r| field_str(r, "caller"))
        .collect();
    assert!(callers_of_low.contains(&"verifyOwnership".to_string()));
    assert!(callers_of_low.contains(&"handle".to_string()));
}

// r[verify callgraph.schema.callable-call-edges]
#[test]
fn transitive_callees_respects_max_depth() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/a.ts",
        "export function a() { b(); }\n\
         export function b() { c(); }\n\
         export function c() { d(); }\n\
         export function d() {}\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                functionDecls {
                    fn: name @output
                    transitiveCallees(maxDepth: 1) {
                        reached: name @output
                    }
                }
            }
        }
        "#,
    );
    let depth1_from_a: Vec<String> = rows
        .iter()
        .filter(|r| field_str(r, "fn") == "a")
        .map(|r| field_str(r, "reached"))
        .collect();
    assert_eq!(depth1_from_a, vec!["b".to_string()]);
}

// r[verify callgraph.correctness.resolution-status-visible]
#[test]
fn unresolved_call_still_appears_with_unresolved_status() {
    let mut f = FixtureRepo::new();
    f.write(
        "src/a.ts",
        // `obj` is a parameter — receiver is untracked, so this call is unresolvable.
        "export function stuff(obj: any) { obj.doThing(); }\n",
    );
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Files {
                callSites {
                    method: methodName @output
                    status: resolutionStatus @output
                }
            }
        }
        "#,
    );

    let row = rows
        .iter()
        .find(|r| field_str(r, "method") == "doThing")
        .expect("doThing call site should appear");
    assert_eq!(field_str(row, "status"), "unresolved");
}
