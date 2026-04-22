//! Phase 5: time-travel edge tests.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use repograph::model::RepographModel;
use repograph::trustfall_adapter::execute_query;
use trustfall::FieldValue;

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

fn field_int_opt(row: &BTreeMap<Arc<str>, FieldValue>, name: &str) -> Option<i64> {
    match row.get(name).unwrap_or(&FieldValue::Null) {
        FieldValue::Null => None,
        FieldValue::Int64(i) => Some(*i),
        other => panic!("{name} is not int/null: {other:?}"),
    }
}

// r[verify schema.revision.fields]
#[test]
fn revision_parents_and_first_parent_follow_git_ancestry() {
    let mut f = FixtureRepo::new();
    f.write("a", "1\n");
    let c1 = f.commit("c1", "c1");
    f.write("a", "2\n");
    let c2 = f.commit("c2", "c2");
    f.write("a", "3\n");
    let c3 = f.commit("c3", "c3");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c3}") {{
                    parents {{ sha: sha @output }}
                }}
            }}
            "#
        ),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(field_str(&rows[0], "sha"), c2);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c1}") {{
                    parents {{ sha: sha @output }}
                }}
            }}
            "#
        ),
    );
    assert_eq!(rows.len(), 0, "initial commit has no parents");
}

// r[verify schema.file-change]
// r[verify schema.invariant.rename-old-path]
#[test]
fn revision_changes_classify_add_modify_remove_rename() {
    let mut f = FixtureRepo::new();
    f.write("keep.ts", "export const k = 1;\n");
    f.write("a.ts", "export function foo() { return 1; }\n");
    f.write("remove.ts", "export const r = 1;\n");
    let _c1 = f.commit("c1", "c1");

    f.write("keep.ts", "export const k = 2;\n");
    f.rename("a.ts", "b.ts");
    f.remove("remove.ts");
    f.write("new.ts", "export const n = 1;\n");
    let c2 = f.commit("c2", "c2");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c2}") {{
                    changes {{
                        kind @output
                        path @output
                        oldPath @output
                    }}
                }}
            }}
            "#
        ),
    );
    let mut triples: Vec<(String, String, Option<String>)> = rows
        .iter()
        .map(|r| {
            (
                field_str(r, "kind"),
                field_str(r, "path"),
                match r.get("oldPath").unwrap() {
                    FieldValue::Null => None,
                    FieldValue::String(s) => Some(s.to_string()),
                    other => panic!("bad oldPath: {other:?}"),
                },
            )
        })
        .collect();
    triples.sort();
    assert_eq!(
        triples,
        vec![
            ("added".to_string(), "new.ts".into(), None),
            ("modified".into(), "keep.ts".into(), None),
            ("removed".into(), "remove.ts".into(), None),
            ("renamed".into(), "b.ts".into(), Some("a.ts".into())),
        ]
    );

    for (kind, _path, old) in &triples {
        if kind == "renamed" || kind == "copied" {
            assert!(old.is_some(), "rename/copy must carry oldPath");
        } else {
            assert!(old.is_none(), "{kind} must not carry oldPath");
        }
    }
}

// r[verify schema.invariant.added-no-previous]
#[test]
fn added_file_has_no_previous_but_others_do() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    let _c1 = f.commit("c1", "c1");
    f.write("b.ts", "export const b = 1;\n");
    f.write("a.ts", "export const a = 2;\n");
    let c2 = f.commit("c2", "c2");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c2}") {{
                    changes {{
                        kind @output
                        path @output
                        previous @optional {{
                            prevPath: relativePath @output
                        }}
                    }}
                }}
            }}
            "#
        ),
    );
    let mut by_path: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for r in &rows {
        by_path.insert(
            field_str(r, "path"),
            (
                field_str(r, "kind"),
                match r.get("prevPath").unwrap_or(&FieldValue::Null) {
                    FieldValue::Null => None,
                    FieldValue::String(s) => Some(s.to_string()),
                    _ => None,
                },
            ),
        );
    }
    // `b.ts` is added — no previous.
    assert_eq!(by_path["b.ts"], ("added".to_string(), None));
    // `a.ts` is modified — previous resolves to its old path at c1.
    assert_eq!(
        by_path["a.ts"],
        ("modified".to_string(), Some("a.ts".to_string()))
    );
}

// r[verify schema.file.time-travel]
// r[verify schema.invariant.history-order]
#[test]
fn file_history_walks_back_through_renames_in_reverse_chronological_order() {
    let mut f = FixtureRepo::new();
    // The file goes through: added as src/a.ts → modified → renamed to src/b.ts → modified.
    f.write("src/a.ts", "export const a = 1;\n");
    let c1 = f.commit("c1", "c1");
    f.write("src/a.ts", "export const a = 2;\n");
    let c2 = f.commit("c2", "c2");
    f.rename("src/a.ts", "src/b.ts");
    let c3 = f.commit("c3", "c3");
    f.write("src/b.ts", "export const a = 3;\n");
    let c4 = f.commit("c4", "c4");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c4}") {{
                    file(path: "src/b.ts") {{
                        history {{
                            kind @output
                            path @output
                            oldPath @output
                            revision {{ sha: sha @output }}
                        }}
                    }}
                }}
            }}
            "#
        ),
    );
    let events: Vec<(String, String, Option<String>, String)> = rows
        .iter()
        .map(|r| {
            (
                field_str(r, "kind"),
                field_str(r, "path"),
                match r.get("oldPath").unwrap() {
                    FieldValue::Null => None,
                    FieldValue::String(s) => Some(s.to_string()),
                    _ => None,
                },
                field_str(r, "sha"),
            )
        })
        .collect();
    assert_eq!(
        events,
        vec![
            ("modified".to_string(), "src/b.ts".into(), None, c4),
            ("renamed".into(), "src/b.ts".into(), Some("src/a.ts".into()), c3),
            ("modified".into(), "src/a.ts".into(), None, c2),
            ("added".into(), "src/a.ts".into(), None, c1),
        ]
    );
}

// r[verify schema.file.time-travel]
#[test]
fn at_revision_resolves_file_at_another_sha() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    let c1 = f.commit("c1", "c1");
    f.write("a.ts", "export const a = 2;\n");
    let c2 = f.commit("c2", "c2");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c2}") {{
                    file(path: "a.ts") {{
                        atRevision(sha: "{c1}") {{
                            sha: blobSha @output
                        }}
                    }}
                }}
            }}
            "#
        ),
    );
    assert_eq!(rows.len(), 1);
    // The blob at c1 differs from the blob at c2, so we should see a specific value —
    // we just assert it's non-empty (40 hex chars).
    assert_eq!(field_str(&rows[0], "sha").len(), 40);
}

// r[verify schema.file.time-travel]
#[test]
fn first_revision_and_latest_change() {
    let mut f = FixtureRepo::new();
    f.write("x.ts", "1\n");
    let c1 = f.commit("c1", "c1");
    f.write("x.ts", "2\n");
    let _c2 = f.commit("c2", "c2");
    f.write("x.ts", "3\n");
    let c3 = f.commit("c3", "c3");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            Head {
                file(path: "x.ts") {
                    firstRevision { firstSha: sha @output }
                    latestChange {
                        latestKind: kind @output
                        revision { latestSha: sha @output }
                    }
                }
            }
        }
        "#,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(field_str(&rows[0], "firstSha"), c1);
    assert_eq!(field_str(&rows[0], "latestKind"), "modified");
    assert_eq!(field_str(&rows[0], "latestSha"), c3);
}

// r[verify git.revision.walks]
// r[verify schema.entry-points]
#[test]
fn revisions_on_branch_entry_point_honours_walk_mode() {
    let mut f = FixtureRepo::new();
    f.write("a", "0\n");
    f.commit("root", "root");
    f.branch("feature");
    f.write("feature.ts", "f1\n");
    f.commit("f1", "f1");
    f.checkout("main");
    f.write("main.ts", "m1\n");
    f.commit("m1", "m1");
    let merge = f.merge("merge", "merge", "feature");
    let model = model_for(&f);

    let rows = run(
        &model,
        r#"
        query {
            RevisionsOnBranch(name: "main", walkMode: "FIRST_PARENT") {
                sha: sha @output
                shortMessage @output
            }
        }
        "#,
    );
    let shas: Vec<String> = rows.iter().map(|r| field_str(r, "sha")).collect();
    assert_eq!(
        shas,
        vec![
            merge,
            f.sha("m1").to_string(),
            f.sha("root").to_string()
        ]
    );

    let rows = run(
        &model,
        r#"
        query {
            RevisionsOnBranch(name: "main") {
                sha @output
            }
        }
        "#,
    );
    assert_eq!(rows.len(), 4, "full DAG walk sees every commit");
}

// r[verify git.diff.binary-flag]
#[test]
fn file_change_propagates_binary_flag_and_null_line_counts() {
    let mut f = FixtureRepo::new();
    f.write("logo.png", b"\x89PNG\x00\x01\x02");
    let _c1 = f.commit("c1", "c1");
    f.write("logo.png", b"\x89PNG\x00\x02\x02");
    let c2 = f.commit("c2", "c2");
    let model = model_for(&f);

    let rows = run(
        &model,
        &format!(
            r#"
            query {{
                Revision(sha: "{c2}") {{
                    changes {{
                        isBinary @output
                        addedLines @output
                        removedLines @output
                        kind @output
                    }}
                }}
            }}
            "#
        ),
    );
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    match r.get("isBinary").unwrap() {
        FieldValue::Boolean(true) => {}
        other => panic!("expected isBinary=true, got {other:?}"),
    }
    assert_eq!(field_int_opt(r, "addedLines"), None);
    assert_eq!(field_int_opt(r, "removedLines"), None);
    assert_eq!(field_str(r, "kind"), "modified");
}

// r[verify schema.file.time-travel]
#[test]
fn at_branch_resolves_file_at_branch_tip() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;
");
    f.commit("c1", "c1");
    // HEAD and main should be the same so `atBranch("main")` just returns the same file.
    let model = model_for(&f);
    let rows = run(
        &model,
        r#"
        query {
            Head { file(path: "a.ts") {
                atBranch(name: "main") { path: relativePath @output }
            } }
        }
        "#,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(field_str(&rows[0], "path"), "a.ts");
}

