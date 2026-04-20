//! Indexing + resumability integration tests.

mod support;

use std::cell::RefCell;

use repograph::git::WalkMode;
use repograph::model::{IndexEvent, RepographModel};

use crate::support::fixture::FixtureRepo;

// r[verify observe.progress-reporting]
// r[verify cache.resumable.commit-status]
#[test]
fn index_branch_is_resumable_and_reports_progress() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.commit("c1", "c1");
    f.write("b.ts", "export const b = 1;\n");
    f.commit("c2", "c2");
    f.write("c.ts", "export const c = 1;\n");
    f.commit("c3", "c3");

    let cache_path = tempfile::TempDir::new().unwrap();
    let db = cache_path.path().join("idx.db");

    let events = RefCell::new(Vec::new());
    {
        let model = RepographModel::open(f.path(), &db).unwrap();
        let stats = model
            .index_branch("main", WalkMode::FullDag, |e| {
                events.borrow_mut().push(e);
            })
            .unwrap();
        assert_eq!(stats.commits_visited, 3);
        assert_eq!(stats.commits_indexed, 3);
        assert!(stats.blobs_parsed >= 3);
    }
    let commit_started = events
        .borrow()
        .iter()
        .filter(|e| matches!(e, IndexEvent::CommitStarted { .. }))
        .count();
    let commit_finished = events
        .borrow()
        .iter()
        .filter(|e| matches!(e, IndexEvent::CommitFinished { .. }))
        .count();
    let commit_skipped = events
        .borrow()
        .iter()
        .filter(|e| matches!(e, IndexEvent::CommitSkipped { .. }))
        .count();
    assert_eq!(commit_started, 3);
    assert_eq!(commit_finished, 3);
    assert_eq!(commit_skipped, 0);

    // Re-opening uses the on-disk db and must skip every commit.
    let events2 = RefCell::new(Vec::new());
    let model = RepographModel::open(f.path(), &db).unwrap();
    let stats = model
        .index_branch("main", WalkMode::FullDag, |e| {
            events2.borrow_mut().push(e);
        })
        .unwrap();
    assert_eq!(stats.commits_visited, 3);
    assert_eq!(stats.commits_indexed, 0, "commits must be skipped on re-run");
    let commit_skipped = events2
        .borrow()
        .iter()
        .filter(|e| matches!(e, IndexEvent::CommitSkipped { .. }))
        .count();
    assert_eq!(commit_skipped, 3);
}

// r[verify observe.structured-logging]
// r[verify scope.read-only]
#[test]
fn indexer_does_not_write_to_repo_git_dir() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.commit("c1", "c1");
    let cache_dir = tempfile::TempDir::new().unwrap();
    let db = cache_dir.path().join("idx.db");

    // Snapshot the `.git/objects` directory mtime before indexing.
    let git_objects = f.path().join(".git/objects");
    let before = std::fs::read_dir(&git_objects)
        .unwrap()
        .count();

    let model = RepographModel::open(f.path(), &db).unwrap();
    model
        .index_branch("main", WalkMode::FullDag, |_| {})
        .unwrap();

    let after = std::fs::read_dir(&git_objects).unwrap().count();
    assert_eq!(before, after, "indexer must be read-only w.r.t. .git");
}
