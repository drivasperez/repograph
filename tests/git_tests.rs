//! Git-layer verification tests. Each test is annotated with the spec requirement(s)
//! it verifies.

mod support;

use std::collections::BTreeSet;

use repograph::git::{ChangeKind, FileMode, Repository, WalkMode};

use crate::support::fixture::FixtureRepo;

// r[verify scope.git-repo-required]
// r[verify arch.layers.git]
#[test]
fn open_rejects_non_git_directory() {
    let td = tempfile::TempDir::new().unwrap();
    let err = Repository::open(td.path()).unwrap_err();
    assert!(matches!(
        err,
        repograph::git::GitError::NotARepo(_) | repograph::git::GitError::Open(_)
    ));
}

// r[verify git.revision.identity]
// r[verify git.revision.walks]
// r[verify git.revision.walks.api]
#[test]
fn head_and_walks_walk_all_commits_newest_first() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    let c1 = f.commit("c1", "first");
    f.write("b.ts", "export const b = 2;\n");
    let c2 = f.commit("c2", "second");
    f.write("b.ts", "export const b = 3;\n");
    let c3 = f.commit("c3", "third");

    let repo = Repository::open(f.path()).unwrap();
    let head = repo.head().unwrap();
    assert_eq!(head.sha(), c3);

    let revs = repo
        .revisions_on_branch("main", WalkMode::FullDag)
        .unwrap();
    assert_eq!(revs.len(), 3);
    // newest-first ordering:
    assert_eq!(revs[0].sha(), c3);
    assert_eq!(revs[1].sha(), c2);
    assert_eq!(revs[2].sha(), c1);

    // FirstParent on a linear history is identical.
    let revs_fp = repo
        .revisions_on_branch("main", WalkMode::FirstParent)
        .unwrap();
    assert_eq!(
        revs_fp.iter().map(|r| r.sha()).collect::<Vec<_>>(),
        vec![c3.clone(), c2.clone(), c1.clone()]
    );
}

// r[verify git.revision.range]
#[test]
fn revisions_in_range_is_half_open() {
    let mut f = FixtureRepo::new();
    f.write("a", "1\n");
    let c1 = f.commit("c1", "1");
    f.write("a", "2\n");
    let c2 = f.commit("c2", "2");
    f.write("a", "3\n");
    let c3 = f.commit("c3", "3");

    let repo = Repository::open(f.path()).unwrap();
    let from = repo.revision(&c1).unwrap();
    let to = repo.revision(&c3).unwrap();

    // (c1, c3] — c1 excluded, c3 included.
    let rs = repo
        .revisions_in_range(Some(&from), &to, WalkMode::FullDag)
        .unwrap();
    let shas: Vec<String> = rs.iter().map(|r| r.sha()).collect();
    assert_eq!(shas, vec![c3, c2]);
}

// r[verify git.revision.walks]
#[test]
fn first_parent_skips_merged_side_branch() {
    let mut f = FixtureRepo::new();
    f.write("main.ts", "0\n");
    f.commit("root", "root");

    // Side branch with its own commits.
    f.branch("feature");
    f.write("feature.ts", "f1\n");
    f.commit("f1", "feat f1");
    f.write("feature.ts", "f2\n");
    f.commit("f2", "feat f2");

    // Back to main, land one commit, then merge.
    f.checkout("main");
    f.write("main.ts", "1\n");
    f.commit("m1", "main m1");
    let merge = f.merge("merge", "merge feature", "feature");

    let repo = Repository::open(f.path()).unwrap();
    let first_parent = repo
        .revisions_on_branch("main", WalkMode::FirstParent)
        .unwrap();
    // First-parent walk excludes f1 and f2 — only root, m1, merge are first-parent ancestors.
    let first_parent_shas: Vec<String> = first_parent.iter().map(|r| r.sha()).collect();
    assert_eq!(
        first_parent_shas,
        vec![
            merge,
            f.sha("m1").to_string(),
            f.sha("root").to_string()
        ]
    );

    // Full DAG walk sees everything.
    let full = repo
        .revisions_on_branch("main", WalkMode::FullDag)
        .unwrap();
    let full_set: BTreeSet<String> = full.iter().map(|r| r.sha()).collect();
    let expected: BTreeSet<String> = [
        f.sha("root"),
        f.sha("f1"),
        f.sha("f2"),
        f.sha("m1"),
        f.sha("merge"),
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(full_set, expected);
}

// r[verify git.tree.enumeration]
#[test]
fn list_tree_returns_every_non_directory_entry_sorted() {
    let mut f = FixtureRepo::new();
    f.write("src/a.ts", "export const a = 1;\n");
    f.write("src/nested/b.ts", "export const b = 2;\n");
    f.write("README.md", "hi\n");
    let _ = f.commit("c1", "c1");

    let repo = Repository::open(f.path()).unwrap();
    let head = repo.head().unwrap();
    let entries = repo.list_tree(&head).unwrap();
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, vec!["README.md", "src/a.ts", "src/nested/b.ts"]);
    assert!(entries.iter().all(|e| e.mode == FileMode::Blob));
}

// r[verify git.blob.read]
#[test]
fn read_blob_returns_exact_bytes() {
    let mut f = FixtureRepo::new();
    let raw = b"hello world\n";
    f.write("a", raw);
    let _ = f.commit("c1", "c1");

    let repo = Repository::open(f.path()).unwrap();
    let head = repo.head().unwrap();
    let entry = repo
        .list_tree(&head)
        .unwrap()
        .into_iter()
        .find(|e| e.path == "a")
        .unwrap();
    let bytes = repo.read_blob(&entry.blob_sha).unwrap();
    assert_eq!(bytes, raw);
}

// r[verify git.diff.two-point]
// r[verify git.diff.rename-explicit]
#[test]
fn diff_classifies_add_modify_remove() {
    let mut f = FixtureRepo::new();
    f.write("keep.ts", "export const k = 1;\n");
    f.write("remove.ts", "export const r = 1;\n");
    let c1 = f.commit("c1", "c1");

    f.write("keep.ts", "export const k = 2;\n");
    f.remove("remove.ts");
    f.write("new.ts", "export const n = 1;\n");
    let c2 = f.commit("c2", "c2");

    let repo = Repository::open(f.path()).unwrap();
    let from = repo.revision(&c1).unwrap();
    let to = repo.revision(&c2).unwrap();
    let changes = repo.diff(&from, &to, 0.5).unwrap();

    let kinds: Vec<(&str, ChangeKind)> = changes
        .iter()
        .map(|c| (c.path.as_str(), c.kind))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("keep.ts", ChangeKind::Modified),
            ("new.ts", ChangeKind::Added),
            ("remove.ts", ChangeKind::Removed),
        ]
    );

    for c in &changes {
        if c.kind == ChangeKind::Renamed || c.kind == ChangeKind::Copied {
            assert!(c.old_path.is_some(), "rename/copy requires old_path");
        } else {
            assert!(c.old_path.is_none(), "{:?} must not carry old_path", c.kind);
        }
    }

    // Modified file: one line changed.
    let keep = changes.iter().find(|c| c.path == "keep.ts").unwrap();
    assert_eq!(keep.added_lines, Some(1));
    assert_eq!(keep.removed_lines, Some(1));
    assert!(!keep.is_binary);
}

// r[verify git.diff.rename-detection]
// r[verify git.diff.rename-explicit]
#[test]
fn diff_detects_rename_above_threshold() {
    let mut f = FixtureRepo::new();
    let content = "export function computeTotal(xs: number[]): number {\n    \
                   let total = 0;\n    for (const x of xs) total += x;\n    return total;\n}\n";
    f.write("src/a.ts", content);
    let c1 = f.commit("c1", "c1");

    f.rename("src/a.ts", "src/b.ts");
    let c2 = f.commit("c2", "c2");

    let repo = Repository::open(f.path()).unwrap();
    let from = repo.revision(&c1).unwrap();
    let to = repo.revision(&c2).unwrap();
    let changes = repo.diff(&from, &to, 0.5).unwrap();

    assert_eq!(changes.len(), 1, "expected exactly one rename entry");
    let rename = &changes[0];
    assert_eq!(rename.kind, ChangeKind::Renamed);
    assert_eq!(rename.path, "src/b.ts");
    assert_eq!(rename.old_path.as_deref(), Some("src/a.ts"));
    assert_eq!(rename.added_lines, Some(0));
    assert_eq!(rename.removed_lines, Some(0));
}

// r[verify git.diff.binary-flag]
#[test]
fn diff_flags_binary_files() {
    let mut f = FixtureRepo::new();
    f.write("logo.png", b"\x89PNG\x00\x01\x02\x03\x00\x00");
    let c1 = f.commit("c1", "c1");
    f.write("logo.png", b"\x89PNG\x00\x01\x02\x03\xff\xff");
    let c2 = f.commit("c2", "c2");

    let repo = Repository::open(f.path()).unwrap();
    let from = repo.revision(&c1).unwrap();
    let to = repo.revision(&c2).unwrap();
    let changes = repo.diff(&from, &to, 0.5).unwrap();
    let bin = changes.iter().find(|c| c.path == "logo.png").unwrap();
    assert!(bin.is_binary);
    assert_eq!(bin.added_lines, None);
    assert_eq!(bin.removed_lines, None);
}

// r[verify correctness.differential.git-ground-truth]
#[test]
fn list_tree_matches_git_ls_tree() {
    let mut f = FixtureRepo::new();
    f.write("a/b/c.ts", "export const c = 1;\n");
    f.write("a/d.ts", "export const d = 1;\n");
    f.write("e.ts", "export const e = 1;\n");
    let _ = f.commit("c1", "c1");

    // Ground truth via git.
    let out = std::process::Command::new("git")
        .args(["ls-tree", "-r", "--name-only", "HEAD"])
        .current_dir(f.path())
        .output()
        .unwrap();
    let expected: BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();

    let repo = Repository::open(f.path()).unwrap();
    let head = repo.head().unwrap();
    let actual: BTreeSet<String> = repo
        .list_tree(&head)
        .unwrap()
        .into_iter()
        .map(|e| e.path)
        .collect();
    assert_eq!(actual, expected);
}
