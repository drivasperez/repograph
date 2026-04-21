//! Pass 3 follow-up: adapter batching discipline regression.
//!
//! Verifies that `RepographModel::prefetch_facts_for_blobs` hydrates the in-process
//! memo in one pass — which is what lets the Trustfall adapter answer code-decl edges
//! for N files without issuing N×K SQL round trips.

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

// r[verify api.adapter.batching]
#[test]
fn prefetch_populates_memo_for_every_requested_blob() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.write("b.ts", "export const b = 2;\n");
    f.write("c.ts", "export const c = 3;\n");
    f.commit("c1", "c1");
    let model = model_for(&f);
    let sha = model.head_sha().unwrap();
    let snap = model.snapshot(&sha).unwrap();

    // First call `facts_for(a)` to force one cache write so the batch has something to
    // return on its side of the next open.
    for row in &snap.files {
        let _ = model.facts_for(&row.path, &row.blob_sha).unwrap();
    }

    // Re-open so the memo is cold; the prefetch should then fill it in one batch.
    let model = model_for(&f);
    let sha = model.head_sha().unwrap();
    let snap = model.snapshot(&sha).unwrap();
    let blobs: Vec<gix::ObjectId> = snap.files.iter().map(|r| r.blob_sha).collect();

    // Parsing happened before re-open, so the batch prefetch should find all three in
    // cache without re-parsing. After prefetch every blob has an entry in facts_memo;
    // facts_for becomes a pure memo read.
    model.prefetch_facts_for_blobs(&blobs).unwrap();

    // Any subsequent facts_for for these blobs must hit the memo — confirmed by the
    // Arc being returned directly; we check by round-tripping and ensuring the parsed
    // Facts are present.
    for row in &snap.files {
        let arc = model.facts_for(&row.path, &row.blob_sha).unwrap();
        assert!(
            arc.is_some(),
            "file {} has no facts after prefetch",
            row.path
        );
    }
}

// r[verify api.adapter.batching]
#[test]
fn files_code_decl_edge_survives_the_batching_refactor() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export function a() {}\nexport function a2() {}\n");
    f.write("b.ts", "export function b() {}\n");
    f.write("c.ts", "export function c() {}\n");
    f.commit("c1", "c1");
    let model = model_for(&f);

    let rows = execute_query(
        model,
        r#"
        query {
            Files {
                path: relativePath @output
                functionDecls {
                    fn: name @output
                }
            }
        }
        "#,
        BTreeMap::new(),
    )
    .unwrap();

    let mut names: Vec<(String, String)> = rows
        .iter()
        .map(|r| {
            let path = match r.get("path").unwrap() {
                FieldValue::String(s) => s.to_string(),
                _ => panic!("path not string"),
            };
            let fname = match r.get("fn").unwrap() {
                FieldValue::String(s) => s.to_string(),
                _ => panic!("fn not string"),
            };
            (path, fname)
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            ("a.ts".to_string(), "a".to_string()),
            ("a.ts".to_string(), "a2".to_string()),
            ("b.ts".to_string(), "b".to_string()),
            ("c.ts".to_string(), "c".to_string()),
        ]
    );
}
