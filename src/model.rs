//! Revision-scoped vertex types and the glue that joins git data with analysis facts.
//!
//! Every vertex here exists in the context of a specific revision. The model layer
//! assembles `Directory`, `File`, `FunctionDecl`, etc. values on demand from the git
//! layer (for tree structure and history) and the cache (for analysis facts).
//!
//! Requirements covered: `arch.layers.model`, `schema.revision-scoped` (model side),
//! `schema.invariant.blob-identity` (enforced here).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use gix::ObjectId;

use crate::analysis::{Facts, LanguageAnalyzer, OxcAnalyzer, ParseOutcome};
use crate::cache::{
    AnalyzerIdentity, Cache, CacheReader, CacheWriter, CachedFacts, FACTS_FORMAT_VERSION,
};
use crate::git::{FileChange, GitError, Repository, Revision, TreeEntry, WalkMode};

/// Errors emitted by the model layer.
// r[impl arch.errors.typed]
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("git error: {0}")]
    Git(#[from] GitError),
    #[error("cache error: {0}")]
    Cache(#[from] crate::cache::CacheError),
    #[error("revision not found: {0}")]
    RevisionNotFound(String),
}

/// Identity + message of a commit, separated from git's lazy `Commit` handle so the
/// model can be cheaply cloned and stored in vertices.
// r[impl schema.revision.fields]
#[derive(Debug, Clone)]
pub struct RevisionMeta {
    pub sha: String,
    pub author_name: String,
    pub author_email: String,
    pub authored_ts: i64,
    pub committer_ts: i64,
    pub message: String,
}

impl RevisionMeta {
    pub fn short_sha(&self) -> String {
        self.sha.chars().take(7).collect()
    }

    pub fn short_message(&self) -> String {
        self.message.lines().next().unwrap_or("").to_string()
    }
}

/// A precomputed snapshot of one revision's tree: full list of files plus lookups
/// indexed by path.
#[derive(Debug)]
pub struct RevisionSnapshot {
    pub meta: RevisionMeta,
    pub files: Vec<FileRow>,
    pub files_by_path: BTreeMap<String, usize>,
    pub directories: Vec<String>,
}

/// Bookkeeping for a single file in a revision snapshot.
// r[impl schema.file.fields]
#[derive(Debug, Clone)]
pub struct FileRow {
    pub path: String,
    pub blob_sha: ObjectId,
    pub mode: crate::git::FileMode,
}

impl FileRow {
    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    pub fn directory_path(&self) -> &str {
        match self.path.rfind('/') {
            Some(i) => &self.path[..i],
            None => "",
        }
    }
}

/// Top-level handle tying the three leaf layers together. Hold one of these for the life
/// of a session — `Repository` is not cheap to open, and `Cache` owns a SQLite connection.
// r[impl arch.layers.model]
#[derive(Debug)]
pub struct RepographModel {
    pub(crate) repo: Arc<Repository>,
    /// Concrete handle on the cache. Interior mutability lives inside `Cache`.
    cache: Arc<Cache>,
    /// Reader-only view on the same cache, trait-dispatched for forward compatibility
    /// with alternate backends (see the Phase A DuckDB swap).
    cache_reader: Arc<dyn CacheReader + Send + Sync>,
    analyzer: OxcAnalyzer,
    analyzer_id: i64,
    snapshots: Mutex<BTreeMap<String, Arc<RevisionSnapshot>>>,
    facts_memo: Mutex<BTreeMap<ObjectId, Arc<Option<Facts>>>>,
    blob_memo: Mutex<BTreeMap<ObjectId, Arc<Vec<u8>>>>,
}

impl RepographModel {
    /// Open the repo at `repo_path` and the SQLite cache at `cache_path`.
    pub fn open(repo_path: &Path, cache_path: &Path) -> Result<Self, ModelError> {
        let repo = Repository::open(repo_path)?;
        let cache = Cache::open(cache_path)?;
        Self::finish(repo, cache)
    }

    /// Open the repo at `repo_path` with an in-memory cache — used by tests.
    pub fn open_with_memory_cache(repo_path: &Path) -> Result<Self, ModelError> {
        let repo = Repository::open(repo_path)?;
        let cache = Cache::open_in_memory()?;
        Self::finish(repo, cache)
    }

    fn finish(repo: Repository, cache: Cache) -> Result<Self, ModelError> {
        let analyzer = OxcAnalyzer::new();
        let desc = analyzer.descriptor();
        let analyzer_id = cache.register_analyzer(&AnalyzerIdentity {
            language: desc.language.into(),
            parser_name: desc.parser_name.into(),
            parser_version: desc.parser_version.into(),
            facts_format_version: FACTS_FORMAT_VERSION,
        })?;
        let cache = Arc::new(cache);
        let cache_reader: Arc<dyn CacheReader + Send + Sync> = cache.clone();
        Ok(Self {
            repo: Arc::new(repo),
            cache,
            cache_reader,
            analyzer,
            analyzer_id,
            snapshots: Mutex::new(BTreeMap::new()),
            facts_memo: Mutex::new(BTreeMap::new()),
            blob_memo: Mutex::new(BTreeMap::new()),
        })
    }

    /// Trait-dispatched read access to the cache. Downstream layers prefer this over the
    /// concrete [`Cache`] so they stay decoupled from the current SQLite backend.
    pub fn cache_reader(&self) -> &Arc<dyn CacheReader + Send + Sync> {
        &self.cache_reader
    }

    pub fn repo(&self) -> &Repository {
        &self.repo
    }

    pub fn head_sha(&self) -> Result<String, ModelError> {
        Ok(self.repo.head()?.sha())
    }

    /// Commit parents of `sha`, in the order git records them. Empty for the initial commit.
    // r[impl schema.revision.fields]
    pub fn parents_of(&self, sha: &str) -> Result<Vec<String>, ModelError> {
        let rev = self
            .repo
            .revision(sha)
            .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?;
        let commit = self
            .repo
            .gix()
            .find_commit(rev.id())
            .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?;
        let mut parents = Vec::new();
        for p in commit.parent_ids() {
            parents.push(p.detach().to_hex().to_string());
        }
        Ok(parents)
    }

    /// Compute the file changes introduced by `sha` compared to its first parent. For the
    /// initial commit, every tree entry appears as an `Added` change.
    pub fn changes_at(
        &self,
        sha: &str,
    ) -> Result<(Option<String>, Vec<FileChange>), ModelError> {
        let rev = self
            .repo
            .revision(sha)
            .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?;
        let parents = self.parents_of(sha)?;
        if parents.is_empty() {
            // Initial commit: every file is "added".
            let entries = self.repo.list_tree(&rev)?;
            let mut out = Vec::new();
            for entry in entries {
                let bytes = self.blob_bytes(&entry.blob_sha)?;
                let is_binary = crate::git::is_binary_bytes(&bytes);
                let (added, removed) = if is_binary {
                    (None, None)
                } else {
                    let lines = count_lines_bytes(&bytes);
                    (Some(lines), Some(0))
                };
                out.push(FileChange {
                    kind: crate::git::ChangeKind::Added,
                    path: entry.path,
                    old_path: None,
                    added_lines: added,
                    removed_lines: removed,
                    blob_sha: Some(entry.blob_sha),
                    is_binary,
                });
            }
            out.sort_by(|a, b| a.path.cmp(&b.path));
            return Ok((None, out));
        }
        let parent_rev = Revision::new(
            self.repo
                .revision(&parents[0])
                .map_err(|_| ModelError::RevisionNotFound(parents[0].clone()))?
                .id(),
        );
        let changes = self.repo.diff(&parent_rev, &rev, 0.5)?;
        Ok((Some(parents[0].clone()), changes))
    }

    /// The ordered (newest-first) list of revisions on a branch, with the given walk mode.
    pub fn revisions_on_branch(
        &self,
        branch: &str,
        mode: WalkMode,
    ) -> Result<Vec<String>, ModelError> {
        let revs = self.repo.revisions_on_branch(branch, mode)?;
        Ok(revs.into_iter().map(|r| r.sha()).collect())
    }

    /// Revisions in the range `(from, to]`.
    pub fn revisions_in_range(
        &self,
        from: Option<&str>,
        to: &str,
        mode: WalkMode,
    ) -> Result<Vec<String>, ModelError> {
        let to_rev = self
            .repo
            .revision(to)
            .map_err(|_| ModelError::RevisionNotFound(to.to_string()))?;
        let from_rev = if let Some(sha) = from {
            Some(
                self.repo
                    .revision(sha)
                    .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?,
            )
        } else {
            None
        };
        let revs = self
            .repo
            .revisions_in_range(from_rev.as_ref(), &to_rev, mode)?;
        Ok(revs.into_iter().map(|r| r.sha()).collect())
    }

    /// Lookup the `FileRow` for `path` at `sha`. If `path` was renamed, callers must
    /// resolve the rename by following `FileChange::old_path` themselves — this function
    /// returns `None` if the exact path isn't in the tree.
    pub fn file_at(&self, sha: &str, path: &str) -> Result<Option<FileRow>, ModelError> {
        let snap = self.snapshot(sha)?;
        Ok(snap
            .files_by_path
            .get(path)
            .map(|&idx| snap.files[idx].clone()))
    }

    /// Walk every commit on `branch` and index each commit's tree: parse every supported
    /// file's blob (through the content-addressed cache) and mark the commit complete.
    ///
    /// Commits already marked complete are skipped, so this is safe to restart after an
    /// interruption.
    // r[impl cache.resumable.commit-status]
    // r[impl observe.structured-logging]
    pub fn index_branch(
        &self,
        branch: &str,
        mode: WalkMode,
        mut progress: impl FnMut(IndexEvent),
    ) -> Result<IndexStats, ModelError> {
        let shas = self.revisions_on_branch(branch, mode)?;
        let mut stats = IndexStats {
            commits_visited: 0,
            commits_indexed: 0,
            blobs_parsed: 0,
            blobs_cached: 0,
        };
        let total = shas.len();
        for (i, sha) in shas.iter().enumerate() {
            stats.commits_visited += 1;
            tracing::info!(%sha, i, total, "indexing commit");
            progress(IndexEvent::CommitStarted {
                sha: sha.clone(),
                index: i,
                total,
            });

            if self
                .cache_reader
                .is_commit_indexed(&hex_to_bytes(sha))?
            {
                progress(IndexEvent::CommitSkipped { sha: sha.clone() });
                continue;
            }

            let snap = self.snapshot(sha)?;
            for row in &snap.files {
                if !self
                    .analyzer
                    .supports_extension(extension_of(&row.path))
                {
                    continue;
                }
                // Populate the cache; we track a "parsed or cache-hit" counter.
                let existing = self
                    .cache_reader
                    .read_facts(row.blob_sha.as_slice(), self.analyzer_id)?;
                if existing.is_some() {
                    stats.blobs_cached += 1;
                    continue;
                }
                let _ = self.facts_for(&row.path, &row.blob_sha)?;
                stats.blobs_parsed += 1;
                progress(IndexEvent::BlobParsed {
                    sha: row.blob_sha.to_hex().to_string(),
                });
            }
            let tx = self.cache.begin_batch()?;
            tx.mark_commit_indexed(&hex_to_bytes(sha))?;
            tx.commit()?;
            stats.commits_indexed += 1;
            tracing::info!(%sha, "commit indexed");
            progress(IndexEvent::CommitFinished { sha: sha.clone() });
        }
        Ok(stats)
    }

    /// Resolve and memo-cache a revision snapshot by full SHA.
    pub fn snapshot(&self, sha: &str) -> Result<Arc<RevisionSnapshot>, ModelError> {
        if let Some(hit) = self.snapshots.lock().unwrap().get(sha) {
            return Ok(hit.clone());
        }
        let rev = self
            .repo
            .revision(sha)
            .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?;
        let meta = {
            let inner = self.repo.gix();
            let commit = inner
                .find_commit(rev.id())
                .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?;
            let author = commit
                .author()
                .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?;
            let committer = commit
                .committer()
                .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?;
            let authored_ts = author
                .time()
                .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?
                .seconds;
            let committer_ts = committer
                .time()
                .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?
                .seconds;
            let message = commit
                .message_raw()
                .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?
                .to_string();
            RevisionMeta {
                sha: rev.sha(),
                author_name: author.name.to_string(),
                author_email: author.email.to_string(),
                authored_ts,
                committer_ts,
                message,
            }
        };
        let entries = self.repo.list_tree(&rev)?;
        let mut files: Vec<FileRow> = Vec::with_capacity(entries.len());
        for TreeEntry {
            path,
            blob_sha,
            mode,
        } in entries
        {
            files.push(FileRow {
                path,
                blob_sha,
                mode,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let files_by_path: BTreeMap<String, usize> = files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.clone(), i))
            .collect();
        let directories = collect_directory_paths(&files);

        let snap = Arc::new(RevisionSnapshot {
            meta,
            files,
            files_by_path,
            directories,
        });
        self.snapshots
            .lock()
            .unwrap()
            .insert(sha.to_string(), snap.clone());
        Ok(snap)
    }

    /// Read a blob's raw bytes, memoizing to survive repeated Trustfall neighbor resolution.
    pub fn blob_bytes(&self, blob: &ObjectId) -> Result<Arc<Vec<u8>>, ModelError> {
        if let Some(hit) = self.blob_memo.lock().unwrap().get(blob) {
            return Ok(hit.clone());
        }
        let bytes = self.repo.read_blob(blob)?;
        let arc = Arc::new(bytes);
        self.blob_memo.lock().unwrap().insert(*blob, arc.clone());
        Ok(arc)
    }

    /// Get analysis facts for a file, going through the persistent parse cache.
    ///
    /// Only TS/JS files are parsed — anything else yields `Ok(None)`. Parse failures also
    /// yield `Ok(None)` here; the raw error is persisted in the cache's `parse_error`
    /// column so callers that care (e.g. failure telemetry) can pull it out.
    // r[impl schema.invariant.blob-identity]
    pub fn facts_for(
        &self,
        path: &str,
        blob: &ObjectId,
    ) -> Result<Arc<Option<Facts>>, ModelError> {
        if let Some(hit) = self.facts_memo.lock().unwrap().get(blob) {
            return Ok(hit.clone());
        }
        let ext = extension_of(path);
        if !self.analyzer.supports_extension(ext) {
            let arc = Arc::new(None);
            self.facts_memo.lock().unwrap().insert(*blob, arc.clone());
            return Ok(arc);
        }

        // Cache hit: short-circuit without parsing.
        if let Some(cached) = self
            .cache_reader
            .read_facts(blob.as_slice(), self.analyzer_id)?
        {
            let facts = match cached {
                CachedFacts::Parsed(f) => Some(f),
                CachedFacts::Failed { .. } => None,
            };
            let arc = Arc::new(facts);
            self.facts_memo.lock().unwrap().insert(*blob, arc.clone());
            return Ok(arc);
        }

        // Cache miss: parse, persist, memoize.
        let bytes = self.blob_bytes(blob)?;
        let outcome = self.analyzer.analyze(path, &bytes);
        let facts = match outcome {
            ParseOutcome::Ok(facts) => {
                self.cache
                    .write_facts(blob.as_slice(), self.analyzer_id, &facts, None)?;
                Some(facts)
            }
            ParseOutcome::Failed { diagnostics } => {
                self.cache.write_facts(
                    blob.as_slice(),
                    self.analyzer_id,
                    &Facts::default(),
                    Some(&diagnostics),
                )?;
                None
            }
            ParseOutcome::NotUtf8 => {
                self.cache.write_facts(
                    blob.as_slice(),
                    self.analyzer_id,
                    &Facts::default(),
                    Some("source is not valid utf-8"),
                )?;
                None
            }
        };
        let arc = Arc::new(facts);
        self.facts_memo.lock().unwrap().insert(*blob, arc.clone());
        Ok(arc)
    }
}

/// Summary of an `index_branch` run.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexStats {
    pub commits_visited: usize,
    pub commits_indexed: usize,
    pub blobs_parsed: usize,
    pub blobs_cached: usize,
}

/// Progress event emitted by [`RepographModel::index_branch`].
// r[impl observe.progress-reporting]
#[derive(Debug, Clone)]
pub enum IndexEvent {
    CommitStarted { sha: String, index: usize, total: usize },
    CommitSkipped { sha: String },
    BlobParsed { sha: String },
    CommitFinished { sha: String },
}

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

fn count_lines_bytes(bytes: &[u8]) -> u32 {
    if bytes.is_empty() {
        return 0;
    }
    let nl = bytes.iter().filter(|b| **b == b'\n').count() as u32;
    if bytes.ends_with(b"\n") {
        nl
    } else {
        nl + 1
    }
}

fn extension_of(path: &str) -> &str {
    if let Some(idx) = path.rfind('.') {
        &path[idx + 1..]
    } else {
        ""
    }
}

fn collect_directory_paths(files: &[FileRow]) -> Vec<String> {
    // Include the root "" so navigation doesn't special-case it.
    let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    set.insert(String::new());
    for f in files {
        let comps: Vec<&str> = f.path.split('/').collect();
        if comps.len() <= 1 {
            continue;
        }
        let mut cur = String::new();
        for component in &comps[..comps.len() - 1] {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(component);
            set.insert(cur.clone());
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

/// Direct children (files + subdirectories) of `dir_path` in a snapshot.
// r[impl schema.directory.fields]
pub fn children_of<'a>(
    snap: &'a RevisionSnapshot,
    dir_path: &str,
) -> (Vec<&'a FileRow>, Vec<String>) {
    let mut files: Vec<&FileRow> = Vec::new();
    let mut subdirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let prefix_len = if dir_path.is_empty() {
        0
    } else {
        dir_path.len() + 1
    };

    for f in &snap.files {
        if !path_in_directory(&f.path, dir_path) {
            continue;
        }
        let rel = &f.path[prefix_len..];
        if let Some(slash) = rel.find('/') {
            let sub = &rel[..slash];
            let full = if dir_path.is_empty() {
                sub.to_string()
            } else {
                format!("{dir_path}/{sub}")
            };
            subdirs.insert(full);
        } else {
            files.push(f);
        }
    }
    let mut subdirs: Vec<String> = subdirs.into_iter().collect();
    subdirs.sort();
    (files, subdirs)
}

/// All files recursively under `dir_path` — the transitive closure used by
/// `Directory.allFiles`.
// r[impl schema.invariant.subfiles]
pub fn files_under<'a>(snap: &'a RevisionSnapshot, dir_path: &str) -> Vec<&'a FileRow> {
    snap.files
        .iter()
        .filter(|f| path_in_directory(&f.path, dir_path))
        .collect()
}

fn path_in_directory(path: &str, dir: &str) -> bool {
    if dir.is_empty() {
        return true;
    }
    path.starts_with(dir) && path.as_bytes().get(dir.len()) == Some(&b'/')
}
