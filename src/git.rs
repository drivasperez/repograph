//! Git backend.
//!
//! A thin, read-only wrapper over `gix` (gitoxide) exposing revisions, trees, blobs, and
//! diffs. This layer has no dependency on any other repograph module — analyzers and the
//! cache receive data from here but do not call back into it.
//!
//! Requirements covered: `arch.layers.git`, `git.backend.gitoxide`, `git.backend.read-only`,
//! `git.revision.*`, `git.tree.*`, `git.blob.*`, `git.diff.*`.

use std::path::{Path, PathBuf};

use gix::ObjectId;

/// Walk mode for revision graph traversals.
///
/// Boolean flags at call sites are banned by [`git.revision.walks.api`]; walk semantics are
/// expressed as an enum instead.
// r[impl git.revision.walks.api]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkMode {
    /// Follow only the first parent of each commit (linearized "what shipped" history).
    FirstParent,
    /// Follow all parents; every ancestor commit is visited exactly once.
    FullDag,
}

/// File-mode reported by a tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    Blob,
    BlobExecutable,
    Symlink,
    Tree,
    Commit,
}

impl FileMode {
    fn from_gix(mode: gix::objs::tree::EntryMode) -> Self {
        use gix::objs::tree::EntryKind;
        match mode.kind() {
            EntryKind::Blob => FileMode::Blob,
            EntryKind::BlobExecutable => FileMode::BlobExecutable,
            EntryKind::Link => FileMode::Symlink,
            EntryKind::Tree => FileMode::Tree,
            EntryKind::Commit => FileMode::Commit,
        }
    }
}

/// Kinds of change a two-point diff can report.
// r[impl git.diff.two-point]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Removed,
    Renamed,
    Copied,
}

/// A single file change between two revisions.
// r[impl git.diff.two-point]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub kind: ChangeKind,
    /// Post-change path (same as `old_path` for modifications and removals).
    pub path: String,
    /// Pre-change path; `Some` only for renames and copies.
    // r[impl git.diff.rename-explicit]
    pub old_path: Option<String>,
    /// Lines added. `None` for binary files, never `0`.
    // r[impl git.diff.binary-flag]
    pub added_lines: Option<u32>,
    /// Lines removed. `None` for binary files, never `0`.
    // r[impl git.diff.binary-flag]
    pub removed_lines: Option<u32>,
    /// Post-change blob sha; `None` only for deletions.
    pub blob_sha: Option<ObjectId>,
    /// True if either side of the change is binary.
    // r[impl git.diff.binary-flag]
    pub is_binary: bool,
}

/// A single entry yielded by tree enumeration.
// r[impl git.tree.enumeration]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub blob_sha: ObjectId,
    pub mode: FileMode,
}

/// A revision handle — conceptually a commit plus enough context to navigate from it.
/// Two `Revision`s are equal iff they point at the same commit.
// r[impl git.revision.identity]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Revision {
    id: ObjectId,
}

impl Revision {
    pub fn new(id: ObjectId) -> Self {
        Self { id }
    }

    /// Full 20-byte object id of the commit.
    pub fn id(&self) -> ObjectId {
        self.id
    }

    /// Full hex sha. Short SHAs are a display concern, not an identity concern.
    // r[impl git.revision.identity]
    pub fn sha(&self) -> String {
        self.id.to_hex().to_string()
    }
}

/// Errors emitted by the git layer.
// r[impl arch.errors.typed]
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("path is not a git repository: {0}")]
    NotARepo(PathBuf),
    #[error("revision not found: {0}")]
    RevisionNotFound(String),
    #[error("branch not found: {0}")]
    BranchNotFound(String),
    #[error("invalid object id: {0}")]
    InvalidObjectId(String),
    #[error("tree not found at revision {0}")]
    TreeNotFound(String),
    #[error("blob not found: {0}")]
    BlobNotFound(String),
    #[error("gix open error: {0}")]
    Open(#[from] Box<gix::open::Error>),
    #[error("gix walk error: {0}")]
    Walk(String),
    #[error("gix object error: {0}")]
    Object(String),
    #[error("gix diff error: {0}")]
    Diff(String),
}

/// A read-only handle on a git repository backed by gix.
///
/// Write access is forbidden by [`git.backend.read-only`]; this type only exposes read APIs.
// r[impl git.backend.gitoxide]
// r[impl git.backend.read-only]
// r[impl arch.layers.git]
#[derive(Debug)]
pub struct Repository {
    inner: gix::Repository,
}

impl Repository {
    /// Open an existing git repository. Returns `NotARepo` if no repository is found.
    // r[impl scope.git-repo-required]
    pub fn open(path: &Path) -> Result<Self, GitError> {
        let repo = match gix::open(path) {
            Ok(r) => r,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("not a")
                    || msg.contains("could not find")
                    || msg.contains("No such")
                {
                    return Err(GitError::NotARepo(path.to_path_buf()));
                }
                return Err(GitError::Open(Box::new(e)));
            }
        };
        Ok(Self { inner: repo })
    }

    /// Access the underlying gix repository. Other layers should prefer the wrapper
    /// methods so gix does not leak into their public APIs.
    #[allow(dead_code)]
    pub(crate) fn gix(&self) -> &gix::Repository {
        &self.inner
    }

    /// The commit pointed to by `HEAD`.
    pub fn head(&self) -> Result<Revision, GitError> {
        let id = self
            .inner
            .head_commit()
            .map_err(|e| GitError::Walk(e.to_string()))?
            .id;
        Ok(Revision::new(id))
    }

    /// Resolve a revision by full or short sha.
    // r[impl git.revision.identity]
    pub fn revision(&self, sha: &str) -> Result<Revision, GitError> {
        let id = self
            .inner
            .rev_parse_single(sha)
            .map_err(|_| GitError::RevisionNotFound(sha.to_string()))?
            .detach();
        let object = self
            .inner
            .find_object(id)
            .map_err(|e| GitError::Object(e.to_string()))?;
        let commit_id = object
            .peel_to_kind(gix::object::Kind::Commit)
            .map_err(|e| GitError::Object(e.to_string()))?
            .id;
        Ok(Revision::new(commit_id))
    }

    /// Resolve the tip of a branch. Accepts short names like `main` or full ref names.
    pub fn branch(&self, name: &str) -> Result<Revision, GitError> {
        for candidate in [
            format!("refs/heads/{name}"),
            name.to_string(),
            format!("refs/{name}"),
        ] {
            if let Ok(mut r) = self.inner.find_reference(&candidate) {
                let id = r
                    .peel_to_id()
                    .map_err(|e| GitError::Object(e.to_string()))?
                    .detach();
                let object = self
                    .inner
                    .find_object(id)
                    .map_err(|e| GitError::Object(e.to_string()))?;
                let commit_id = object
                    .peel_to_kind(gix::object::Kind::Commit)
                    .map_err(|e| GitError::Object(e.to_string()))?
                    .id;
                return Ok(Revision::new(commit_id));
            }
        }
        Err(GitError::BranchNotFound(name.to_string()))
    }

    /// Committer timestamp (seconds since the epoch) for a revision.
    pub fn committer_time(&self, rev: &Revision) -> Result<i64, GitError> {
        let commit = self
            .inner
            .find_commit(rev.id)
            .map_err(|e| GitError::Object(e.to_string()))?;
        Ok(commit
            .committer()
            .map_err(|e| GitError::Object(e.to_string()))?
            .time()
            .map_err(|e| GitError::Object(e.to_string()))?
            .seconds)
    }

    /// Walk every revision reachable from the tip of `branch`, newest-first.
    // r[impl git.revision.walks]
    pub fn revisions_on_branch(
        &self,
        branch: &str,
        mode: WalkMode,
    ) -> Result<Vec<Revision>, GitError> {
        let tip = self.branch(branch)?;
        self.revisions_in_range(None, &tip, mode)
    }

    /// Walk revisions from `to` down to (but not including) `from`. `from = None` means
    /// "include every ancestor of `to`". Results are committer-time-desc with topo tiebreak.
    // r[impl git.revision.walks]
    // r[impl git.revision.range]
    pub fn revisions_in_range(
        &self,
        from: Option<&Revision>,
        to: &Revision,
        mode: WalkMode,
    ) -> Result<Vec<Revision>, GitError> {
        let mut walk = self
            .inner
            .rev_walk([to.id])
            .sorting(gix::revision::walk::Sorting::ByCommitTime(
                gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
            ))
            .use_commit_graph(false);
        walk = match mode {
            WalkMode::FirstParent => walk.first_parent_only(),
            WalkMode::FullDag => walk,
        };

        let iter = walk.all().map_err(|e| GitError::Walk(e.to_string()))?;

        let mut out = Vec::new();
        let stop_at = from.map(|r| r.id);
        for info in iter {
            let info = info.map_err(|e| GitError::Walk(e.to_string()))?;
            if Some(info.id) == stop_at {
                break;
            }
            out.push(Revision::new(info.id));
        }
        Ok(out)
    }

    /// Enumerate every non-directory entry in the tree at the given revision.
    /// Symlinks and submodules are reported but not followed.
    // r[impl git.tree.enumeration]
    pub fn list_tree(&self, rev: &Revision) -> Result<Vec<TreeEntry>, GitError> {
        let commit = self
            .inner
            .find_commit(rev.id)
            .map_err(|e| GitError::Object(e.to_string()))?;
        let tree = commit
            .tree()
            .map_err(|_| GitError::TreeNotFound(rev.sha()))?;

        let mut out = Vec::new();
        let mut stack: Vec<(String, gix::Tree)> = vec![(String::new(), tree)];
        while let Some((prefix, tree)) = stack.pop() {
            for entry_res in tree.iter() {
                let entry = entry_res.map_err(|e| GitError::Object(e.to_string()))?;
                let name_bstr = entry.filename();
                let name = name_bstr.to_string();
                let full_path = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                let mode = entry.mode();
                let kind_is_tree = matches!(mode.kind(), gix::objs::tree::EntryKind::Tree);
                if kind_is_tree {
                    let child_id = entry.id().detach();
                    let child = self
                        .inner
                        .find_object(child_id)
                        .map_err(|e| GitError::Object(e.to_string()))?
                        .try_into_tree()
                        .map_err(|e| GitError::Object(e.to_string()))?;
                    stack.push((full_path, child));
                } else {
                    out.push(TreeEntry {
                        path: full_path,
                        blob_sha: entry.id().detach(),
                        mode: FileMode::from_gix(mode),
                    });
                }
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Read the raw bytes of a blob. No charset conversion is performed.
    // r[impl git.blob.read]
    pub fn read_blob(&self, blob: &ObjectId) -> Result<Vec<u8>, GitError> {
        let object = self
            .inner
            .find_object(*blob)
            .map_err(|_| GitError::BlobNotFound(blob.to_hex().to_string()))?;
        if object.kind != gix::object::Kind::Blob {
            return Err(GitError::BlobNotFound(blob.to_hex().to_string()));
        }
        Ok(object.data.clone())
    }

    /// Compute the set of file changes between two revisions, with rename and copy
    /// detection. `similarity` is the minimum similarity ratio; pass `0.5` for the default.
    // r[impl git.diff.two-point]
    // r[impl git.diff.rename-detection]
    pub fn diff(
        &self,
        from: &Revision,
        to: &Revision,
        similarity: f32,
    ) -> Result<Vec<FileChange>, GitError> {
        use gix::diff::Rewrites;
        use gix::diff::rewrites::{CopySource, Copies};

        let from_tree = self
            .inner
            .find_commit(from.id)
            .map_err(|e| GitError::Object(e.to_string()))?
            .tree()
            .map_err(|e| GitError::Object(e.to_string()))?;
        let to_tree = self
            .inner
            .find_commit(to.id)
            .map_err(|e| GitError::Object(e.to_string()))?
            .tree()
            .map_err(|e| GitError::Object(e.to_string()))?;

        let rewrites = Rewrites {
            copies: Some(Copies {
                source: CopySource::FromSetOfModifiedFiles,
                percentage: Some(similarity),
            }),
            percentage: Some(similarity),
            limit: 1000,
            track_empty: false,
        };

        let mut out: Vec<FileChange> = Vec::new();

        let mut platform = from_tree
            .changes()
            .map_err(|e| GitError::Diff(e.to_string()))?;
        platform.options(|opts| {
            opts.track_path();
            opts.track_rewrites(Some(rewrites));
        });

        let inner_ref = &self.inner;
        platform
            .for_each_to_obtain_tree(&to_tree, |change| -> Result<
                gix::object::tree::diff::Action,
                Box<dyn std::error::Error + Send + Sync + 'static>,
            > {
                use gix::object::tree::diff::Change;
                match change {
                    Change::Addition {
                        location,
                        entry_mode,
                        id,
                        ..
                    } => {
                        if matches!(entry_mode.kind(), gix::objs::tree::EntryKind::Tree) {
                            return Ok(std::ops::ControlFlow::Continue(()));
                        }
                        let (added, removed, is_binary) =
                            count_lines_for_blobs(inner_ref, None, Some(id.detach()))?;
                        out.push(FileChange {
                            kind: ChangeKind::Added,
                            path: location.to_string(),
                            old_path: None,
                            added_lines: added,
                            removed_lines: removed,
                            blob_sha: Some(id.detach()),
                            is_binary,
                        });
                    }
                    Change::Deletion {
                        location,
                        entry_mode,
                        id,
                        ..
                    } => {
                        if matches!(entry_mode.kind(), gix::objs::tree::EntryKind::Tree) {
                            return Ok(std::ops::ControlFlow::Continue(()));
                        }
                        let (added, removed, is_binary) =
                            count_lines_for_blobs(inner_ref, Some(id.detach()), None)?;
                        out.push(FileChange {
                            kind: ChangeKind::Removed,
                            path: location.to_string(),
                            old_path: None,
                            added_lines: added,
                            removed_lines: removed,
                            blob_sha: None,
                            is_binary,
                        });
                    }
                    Change::Modification {
                        location,
                        previous_id,
                        id,
                        entry_mode,
                        ..
                    } => {
                        if matches!(entry_mode.kind(), gix::objs::tree::EntryKind::Tree) {
                            return Ok(std::ops::ControlFlow::Continue(()));
                        }
                        let (added, removed, is_binary) = count_lines_for_blobs(
                            inner_ref,
                            Some(previous_id.detach()),
                            Some(id.detach()),
                        )?;
                        out.push(FileChange {
                            kind: ChangeKind::Modified,
                            path: location.to_string(),
                            old_path: None,
                            added_lines: added,
                            removed_lines: removed,
                            blob_sha: Some(id.detach()),
                            is_binary,
                        });
                    }
                    Change::Rewrite {
                        location,
                        source_location,
                        source_id,
                        id,
                        copy,
                        ..
                    } => {
                        let (added, removed, is_binary) = count_lines_for_blobs(
                            inner_ref,
                            Some(source_id.detach()),
                            Some(id.detach()),
                        )?;
                        out.push(FileChange {
                            kind: if copy {
                                ChangeKind::Copied
                            } else {
                                ChangeKind::Renamed
                            },
                            path: location.to_string(),
                            old_path: Some(source_location.to_string()),
                            added_lines: added,
                            removed_lines: removed,
                            blob_sha: Some(id.detach()),
                            is_binary,
                        });
                    }
                }
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .map_err(|e| GitError::Diff(e.to_string()))?;

        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }
}

/// Return `(added, removed, is_binary)` line counts between two optional blobs.
fn count_lines_for_blobs(
    repo: &gix::Repository,
    before: Option<ObjectId>,
    after: Option<ObjectId>,
) -> Result<(Option<u32>, Option<u32>, bool), GitError> {
    let read = |id: Option<ObjectId>| -> Result<Option<Vec<u8>>, GitError> {
        let Some(id) = id else {
            return Ok(None);
        };
        let object = repo
            .find_object(id)
            .map_err(|e| GitError::Object(e.to_string()))?;
        if object.kind != gix::object::Kind::Blob {
            return Ok(None);
        }
        Ok(Some(object.data.clone()))
    };

    let b = read(before)?;
    let a = read(after)?;
    let is_binary = b.as_deref().is_some_and(is_binary_bytes)
        || a.as_deref().is_some_and(is_binary_bytes);
    if is_binary {
        // r[impl git.diff.binary-flag]
        return Ok((None, None, true));
    }

    let b_lines: Vec<&[u8]> = b.as_deref().map(split_lines).unwrap_or_default();
    let a_lines: Vec<&[u8]> = a.as_deref().map(split_lines).unwrap_or_default();

    let (added, removed) = line_diff(&b_lines, &a_lines);
    Ok((Some(added), Some(removed), false))
}

/// A file is considered binary if a NUL byte appears in the first 8KB — the same rule
/// `git` uses.
pub(crate) fn is_binary_bytes(bytes: &[u8]) -> bool {
    let window = &bytes[..bytes.len().min(8000)];
    window.contains(&0u8)
}

fn split_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            out.push(&bytes[start..i]);
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.push(&bytes[start..]);
    }
    out
}

fn line_diff(before: &[&[u8]], after: &[&[u8]]) -> (u32, u32) {
    if before.is_empty() {
        return (after.len() as u32, 0);
    }
    if after.is_empty() {
        return (0, before.len() as u32);
    }
    let n = before.len();
    let m = after.len();
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in 0..n {
        for j in 0..m {
            dp[i + 1][j + 1] = if before[i] == after[j] {
                dp[i][j] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let lcs = dp[n][m];
    let added = m as u32 - lcs;
    let removed = n as u32 - lcs;
    (added, removed)
}
