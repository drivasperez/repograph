//! Pass 1 regression tests: lazy cache behaviour.

mod support;

use std::path::PathBuf;

use repograph::cache::{CacheReader, MaterializationKind};
use repograph::model::{RepographModel, WarmScope};

use crate::support::fixture::FixtureRepo;

fn hex_to_bytes(sha: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(sha.len() / 2);
    let bytes = sha.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = hex_digit(bytes[i]);
        let lo = hex_digit(bytes[i + 1]);
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_digit(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

fn db_path(root: &std::path::Path) -> PathBuf {
    root.join(".repograph/index.db")
}

// r[verify cache.open.no-index-phase]
// r[verify cache.open.lazy-commit-dag]
#[test]
fn open_without_index_hydrates_commit_lazily_on_first_query() {
    let mut f = FixtureRepo::new();
    f.write("README.md", "hi\n");
    let sha = f.commit("c1", "c1");

    let cache_path = db_path(f.path());
    let model = RepographModel::open(f.path(), &cache_path).unwrap();
    // Fresh open: the commit DAG is NOT populated yet — open is O(1) regardless of
    // history depth. The commit header is hydrated the first time something asks for
    // it (here: via `snapshot`, which goes through `commit_meta`).
    assert!(
        model
            .cache_reader()
            .commit_header(&hex_to_bytes(&sha))
            .unwrap()
            .is_none(),
        "open should not walk the commit DAG eagerly"
    );

    let snap = model.snapshot(&sha).unwrap();
    assert_eq!(snap.files.len(), 1);
    assert_eq!(snap.files[0].path, "README.md");

    // After the first query touches this commit, it's cached.
    let header = model
        .cache_reader()
        .commit_header(&hex_to_bytes(&sha))
        .unwrap()
        .expect("snapshot() should have lazily hydrated the commit header");
    assert_eq!(header.author_email, "fixture@example.com");
}

// r[verify cache.lazy.tree-listings-table]
// r[verify cache.lazy.commit-materialization-log]
#[test]
fn snapshot_persists_tree_listing_on_first_call() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.write("sub/b.ts", "export const b = 1;\n");
    let sha = f.commit("c1", "c1");

    let cache_path = db_path(f.path());
    let model = RepographModel::open(f.path(), &cache_path).unwrap();

    // Before snapshot(), tree not materialized.
    assert!(!model
        .cache_reader()
        .materialization_flag(&hex_to_bytes(&sha), MaterializationKind::Tree)
        .unwrap());
    assert!(model
        .cache_reader()
        .tree_rows(&hex_to_bytes(&sha))
        .unwrap()
        .is_empty());

    let _ = model.snapshot(&sha).unwrap();

    // After snapshot(), tree is persisted and the materialization flag is set.
    assert!(model
        .cache_reader()
        .materialization_flag(&hex_to_bytes(&sha), MaterializationKind::Tree)
        .unwrap());
    let rows = model
        .cache_reader()
        .tree_rows(&hex_to_bytes(&sha))
        .unwrap();
    let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["a.ts", "sub/b.ts"]);
}

// r[verify cache.lazy.fill-transactional]
#[test]
fn changes_at_persists_diff_records() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "1\n");
    let c1 = f.commit("c1", "c1");
    f.write("a.ts", "2\n");
    let c2 = f.commit("c2", "c2");

    let cache_path = db_path(f.path());
    let model = RepographModel::open(f.path(), &cache_path).unwrap();
    let (_parent, changes) = model.changes_at(&c2).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "a.ts");

    let cr = model.cache_reader();
    assert!(cr
        .materialization_flag(&hex_to_bytes(&c2), MaterializationKind::Diff)
        .unwrap());
    let rows = cr
        .diff_rows(Some(&hex_to_bytes(&c1)), &hex_to_bytes(&c2))
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "a.ts");
}

// r[verify cache.lazy.coalescing]
#[test]
fn lazy_fill_coalesces_repeated_facts_requests() {
    let mut f = FixtureRepo::new();
    f.write("src/x.ts", "export const x = 1;\n");
    f.commit("c1", "c1");
    let model = RepographModel::open_with_memory_cache(f.path()).unwrap();
    let sha = model.head_sha().unwrap();
    let snap = model.snapshot(&sha).unwrap();
    let row = &snap.files[0];

    let first = model.facts_for(&row.path, &row.blob_sha).unwrap();
    let second = model.facts_for(&row.path, &row.blob_sha).unwrap();
    // Same Arc instance on the second call — the in-process memo hit — confirms that
    // repeated requests don't redo the parse.
    assert!(std::sync::Arc::ptr_eq(&first, &second));
}

// r[verify cache.open.warm-optional]
#[test]
fn warm_head_is_optional_and_idempotent() {
    let mut f = FixtureRepo::new();
    f.write("src/x.ts", "export const x = 1;\n");
    let sha = f.commit("c1", "c1");

    let cache_path = db_path(f.path());
    let model = RepographModel::open(f.path(), &cache_path).unwrap();
    let stats = model.warm(&WarmScope::Head, |_| {}).unwrap();
    assert_eq!(stats.commits_visited, 1);
    assert_eq!(stats.commits_indexed, 1);
    assert!(stats.blobs_parsed >= 1);

    // A second warm is a no-op: blob coverage flag is already set.
    let stats2 = model.warm(&WarmScope::Head, |_| {}).unwrap();
    assert_eq!(stats2.commits_visited, 1);
    assert_eq!(stats2.commits_indexed, 0);

    // The materialization flags are set for the HEAD commit.
    let cr = model.cache_reader();
    assert!(cr
        .materialization_flag(&hex_to_bytes(&sha), MaterializationKind::Tree)
        .unwrap());
    assert!(cr
        .materialization_flag(&hex_to_bytes(&sha), MaterializationKind::BlobCoverage)
        .unwrap());
}
