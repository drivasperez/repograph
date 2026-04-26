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
    AnalyzerIdentity, Cache, CacheReader, CacheWriter, CachedDiffRecord, CachedFacts,
    CachedTreeEntry, CommitHeader, FACTS_FORMAT_VERSION, MaterializationKind,
};
use crate::fill_coalesce::{FillCoordinator, FillKey};
use crate::git::{ChangeKind, FileChange, FileMode, GitError, Repository, Revision, TreeEntry, WalkMode};
use crate::plan::event::{AccessOp, ParseOutcomeTag};
use crate::plan::recorder::{AccessRecorder, NoopRecorder};
use crate::plan::recording_cache::{RecordingCacheReader, begin_batch_recording};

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
pub struct RepographModel {
    pub(crate) repo: Arc<Repository>,
    /// Concrete handle on the cache. Interior mutability lives inside `Cache`.
    cache: Arc<Cache>,
    /// Reader-only view on the same cache, trait-dispatched for forward compatibility
    /// with alternate backends (see the Phase A DuckDB swap). When the model is opened
    /// in plan mode this points at a [`RecordingCacheReader`] that wraps the underlying
    /// cache and reports each read to the installed recorder.
    cache_reader: Arc<dyn CacheReader + Send + Sync>,
    analyzer: OxcAnalyzer,
    analyzer_id: i64,
    snapshots: Mutex<BTreeMap<String, Arc<RevisionSnapshot>>>,
    facts_memo: Mutex<BTreeMap<ObjectId, Arc<Option<Facts>>>>,
    blob_memo: Mutex<BTreeMap<ObjectId, Arc<Vec<u8>>>>,
    /// Coalesces concurrent lazy fills to one executor per key.
    // r[impl cache.lazy.coalescing]
    fill_coord: FillCoordinator,
    /// Access recorder. Defaults to [`NoopRecorder`] so non-plan queries pay no cost;
    /// `open_for_plan` swaps in a real recorder.
    // r[impl plan.recorder.source-agnostic]
    recorder: Arc<dyn AccessRecorder>,
}

impl std::fmt::Debug for RepographModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepographModel")
            .field("repo", &self.repo)
            .field("analyzer_id", &self.analyzer_id)
            .finish_non_exhaustive()
    }
}

/// Events emitted during [`RepographModel::open_with_progress`]. The CLI renders a
/// spinner off these; library consumers can plug in their own.
#[derive(Debug, Clone)]
pub enum OpenEvent {
    /// The commit-DAG walk has started; `tip_count` is the number of refs being walked.
    CommitDagStarted { tip_count: usize },
    /// Emitted periodically during the walk. `seen` is the count of commits visited so
    /// far (some of which may already have been cached, i.e. no-ops).
    CommitDagProgress { seen: usize },
    /// The walk is complete; `total` is the total commit count now in the cache.
    CommitDagFinished { total: usize },
}

/// Where the planner should keep its cache. An enum rather than a boolean per the
/// project-wide preference; new policies (e.g. a copy-on-write fork of the persistent
/// cache) can land here without breaking callers.
// r[impl plan.cold-cache.in-memory]
#[derive(Debug, Clone)]
pub enum CachePolicy {
    /// Open (or create) `.repograph/index.duckdb` at `path`. Standard non-plan opens.
    Persistent(std::path::PathBuf),
    /// Use `Cache::open_in_memory()` so the plan run never touches the persistent
    /// index. The cold-cache simulation primitive.
    InMemory,
}

impl RepographModel {
    /// Open the repo at `repo_path` and the SQLite cache at `cache_path`.
    pub fn open(repo_path: &Path, cache_path: &Path) -> Result<Self, ModelError> {
        let repo = Repository::open(repo_path)?;
        let cache = Cache::open(cache_path)?;
        Self::finish(repo, cache, Arc::new(NoopRecorder))
    }

    /// Open the repo at `repo_path` with an in-memory cache — used by tests.
    pub fn open_with_memory_cache(repo_path: &Path) -> Result<Self, ModelError> {
        let repo = Repository::open(repo_path)?;
        let cache = Cache::open_in_memory()?;
        Self::finish(repo, cache, Arc::new(NoopRecorder))
    }

    /// Open a model wired up for the query planner: an [`AccessRecorder`] is installed
    /// so every cache read, cache write, gix walk, and oxc parse during the upcoming
    /// query produces an [`AccessOp`] event.
    ///
    /// `cache_policy` chooses between the persistent on-disk DuckDB and a fresh
    /// in-memory one (the cold-cache simulation).
    // r[impl plan.dry-run.execution-model]
    // r[impl plan.cold-cache.in-memory]
    pub fn open_for_plan(
        repo_path: &Path,
        cache_policy: CachePolicy,
        recorder: Arc<dyn AccessRecorder>,
    ) -> Result<Self, ModelError> {
        let repo = Repository::open(repo_path)?;
        let cache = match cache_policy {
            CachePolicy::Persistent(path) => Cache::open(&path)?,
            CachePolicy::InMemory => Cache::open_in_memory()?,
        };
        Self::finish(repo, cache, recorder)
    }

    fn finish(
        repo: Repository,
        cache: Cache,
        recorder: Arc<dyn AccessRecorder>,
    ) -> Result<Self, ModelError> {
        let analyzer = OxcAnalyzer::new();
        let desc = analyzer.descriptor();
        let analyzer_id = cache.register_analyzer(&AnalyzerIdentity {
            language: desc.language.into(),
            parser_name: desc.parser_name.into(),
            parser_version: desc.parser_version.into(),
            facts_format_version: FACTS_FORMAT_VERSION,
        })?;
        let cache = Arc::new(cache);
        let raw_reader: Arc<dyn CacheReader + Send + Sync> = cache.clone();
        let cache_reader: Arc<dyn CacheReader + Send + Sync> = if recorder.is_noop() {
            raw_reader
        } else {
            Arc::new(RecordingCacheReader::new(raw_reader, recorder.clone()))
        };
        let model = Self {
            repo: Arc::new(repo),
            cache,
            cache_reader,
            analyzer,
            analyzer_id,
            snapshots: Mutex::new(BTreeMap::new()),
            facts_memo: Mutex::new(BTreeMap::new()),
            blob_memo: Mutex::new(BTreeMap::new()),
            fill_coord: FillCoordinator::new(),
            recorder,
        };
        // Intentionally no eager commit-DAG walk here. Every call-site that needs a
        // commit header falls through `commit_meta()`, which hydrates on demand from
        // gix and upserts. Users who want the DAG pre-warmed for analytical history
        // queries can run `warm --scope branch:<name>` or similar; baking it into
        // `open` made every HEAD-only query pay for it.
        // r[impl cache.open.lazy-commit-dag]
        Ok(model)
    }

    /// The currently-installed [`AccessRecorder`]. Always returns a recorder; the
    /// default is [`NoopRecorder`].
    pub fn recorder(&self) -> &Arc<dyn AccessRecorder> {
        &self.recorder
    }


    /// Trait-dispatched read access to the cache. Downstream layers prefer this over the
    /// concrete [`Cache`] so they stay decoupled from the current backend.
    pub fn cache_reader(&self) -> &Arc<dyn CacheReader + Send + Sync> {
        &self.cache_reader
    }

    /// Prefetch analysis facts for a set of blobs in one round-trip per fact-kind table
    /// and populate the in-process memo with the result. Subsequent `facts_for` calls
    /// for any of these blobs hit the memo without touching the cache. This is the
    /// primitive that the Trustfall adapter uses to satisfy
    /// `r[api.adapter.batching]` for file code-decl edges.
    // r[impl api.adapter.batching]
    pub fn prefetch_facts_for_blobs(&self, blobs: &[ObjectId]) -> Result<(), ModelError> {
        if blobs.is_empty() {
            return Ok(());
        }
        // Filter out blobs already in memo; batch only the rest.
        let mut missing: Vec<&[u8]> = Vec::new();
        {
            let memo = self.facts_memo.lock().unwrap();
            for b in blobs {
                if !memo.contains_key(b) {
                    missing.push(b.as_slice());
                }
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let batch = self
            .cache_reader
            .read_facts_batch(&missing, self.analyzer_id)?;
        // Populate memo. Blobs absent from the batch result are treated as cache misses;
        // future `facts_for` calls will parse + store them on demand.
        let mut memo = self.facts_memo.lock().unwrap();
        for b in blobs {
            if memo.contains_key(b) {
                continue;
            }
            match batch.get(b.as_slice()) {
                Some(CachedFacts::Parsed(f)) => {
                    memo.insert(*b, Arc::new(Some(f.clone())));
                }
                Some(CachedFacts::Failed { .. }) => {
                    memo.insert(*b, Arc::new(None));
                }
                None => {} // leave to facts_for
            }
        }
        Ok(())
    }

    pub fn repo(&self) -> &Repository {
        &self.repo
    }

    pub fn head_sha(&self) -> Result<String, ModelError> {
        Ok(self.repo.head()?.sha())
    }

    /// Commit parents of `sha`, in the order git records them. Empty for the initial
    /// commit. Reads from the cached DAG when possible.
    // r[impl schema.revision.fields]
    // r[impl cache.open.eager-commit-dag]
    pub fn parents_of(&self, sha: &str) -> Result<Vec<String>, ModelError> {
        let sha_bytes = hex_to_bytes(sha);
        let cached = self.cache_reader.commit_parents(&sha_bytes)?;
        if !cached.is_empty() || self.cache_reader.commit_header(&sha_bytes)?.is_some() {
            return Ok(cached.into_iter().map(|p| hex_from_bytes(&p)).collect());
        }
        // Commit not seen by eager-populate; fall back to gix and cache the result.
        let rev = self
            .repo
            .revision(sha)
            .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?;
        let _ = self.commit_meta(sha, &sha_bytes)?;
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
    /// initial commit, every tree entry appears as an `Added` change. Persists results
    /// into `diff_records` on miss.
    // r[impl cache.lazy.fill-transactional]
    pub fn changes_at(
        &self,
        sha: &str,
    ) -> Result<(Option<String>, Vec<FileChange>), ModelError> {
        let parents = self.parents_of(sha)?;
        let to_bytes = hex_to_bytes(sha);
        let parent_sha = parents.first().cloned();
        let from_bytes = parent_sha.as_ref().map(|p| hex_to_bytes(p));

        if self
            .cache_reader
            .materialization_flag(&to_bytes, MaterializationKind::Diff)?
        {
            let rows = self
                .cache_reader
                .diff_rows(from_bytes.as_deref(), &to_bytes)?;
            return Ok((parent_sha, rows.into_iter().map(diff_row_to_change).collect()));
        }

        self.fill_diff_records(sha, parent_sha.as_deref(), &to_bytes, from_bytes.as_deref())?;
        let rows = self
            .cache_reader
            .diff_rows(from_bytes.as_deref(), &to_bytes)?;
        Ok((parent_sha, rows.into_iter().map(diff_row_to_change).collect()))
    }

    fn fill_diff_records(
        &self,
        sha: &str,
        parent_sha: Option<&str>,
        to_bytes: &[u8],
        from_bytes: Option<&[u8]>,
    ) -> Result<(), ModelError> {
        let key = FillKey::DiffFrom {
            from: from_bytes.map(|b| b.to_vec()),
            to: to_bytes.to_vec(),
        };
        let err_slot: Arc<Mutex<Option<ModelError>>> = Arc::new(Mutex::new(None));
        let cache = self.cache.clone();
        let repo = self.repo.clone();
        let recorder = self.recorder.clone();
        let sha_owned = sha.to_string();
        let parent_owned = parent_sha.map(|s| s.to_string());
        let to_bytes_owned = to_bytes.to_vec();
        let from_bytes_owned = from_bytes.map(|b| b.to_vec());
        let err_slot_for_closure = err_slot.clone();
        self.fill_coord.coalesce(key, move || {
            let res = (|| -> Result<(), ModelError> {
                let rev = repo
                    .revision(&sha_owned)
                    .map_err(|_| ModelError::RevisionNotFound(sha_owned.clone()))?;
                let walk_started = std::time::Instant::now();
                let records: Vec<FileChange> = match parent_owned {
                    None => {
                        let entries = repo.list_tree(&rev)?;
                        let mut out = Vec::with_capacity(entries.len());
                        for entry in entries {
                            let object = repo
                                .gix()
                                .find_object(entry.blob_sha)
                                .map_err(|e| GitError::Object(e.to_string()))?;
                            let bytes = object.data.clone();
                            let is_binary = crate::git::is_binary_bytes(&bytes);
                            let (added, removed) = if is_binary {
                                (None, None)
                            } else {
                                (Some(count_lines_bytes(&bytes)), Some(0))
                            };
                            out.push(FileChange {
                                kind: ChangeKind::Added,
                                path: entry.path,
                                old_path: None,
                                added_lines: added,
                                removed_lines: removed,
                                blob_sha: Some(entry.blob_sha),
                                is_binary,
                            });
                        }
                        out
                    }
                    Some(parent_sha) => {
                        let parent_rev = repo
                            .revision(&parent_sha)
                            .map_err(|_| ModelError::RevisionNotFound(parent_sha.clone()))?;
                        repo.diff(&parent_rev, &rev, 0.5)?
                    }
                };
                if !recorder.is_noop() {
                    recorder.record(
                        AccessOp::GitDiff {
                            from: from_bytes_owned.as_deref().map(hex_from_bytes),
                            to: hex_from_bytes(&to_bytes_owned),
                            records: records.len(),
                        },
                        walk_started,
                        walk_started.elapsed(),
                    );
                }
                let tx = begin_batch_recording(&cache, &recorder)?;
                for change in &records {
                    tx.upsert_diff_record(
                        from_bytes_owned.as_deref(),
                        &to_bytes_owned,
                        &CachedDiffRecord {
                            path: change.path.clone(),
                            old_path: change.old_path.clone(),
                            kind: change_kind_to_code(change.kind),
                            added_lines: change.added_lines.map(|n| n as i64),
                            removed_lines: change.removed_lines.map(|n| n as i64),
                            blob_sha: change.blob_sha.map(|b| b.as_slice().to_vec()),
                            is_binary: change.is_binary,
                        },
                    )?;
                }
                tx.set_materialization_flag(&to_bytes_owned, MaterializationKind::Diff)?;
                tx.commit()?;
                Ok(())
            })();
            if let Err(e) = res {
                *err_slot_for_closure.lock().unwrap() = Some(e);
            }
        });
        if let Some(e) = err_slot.lock().unwrap().take() {
            return Err(e);
        }
        Ok(())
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
    // r[impl cache.lazy.commit-materialization-log]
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
                .materialization_flag(&hex_to_bytes(sha), MaterializationKind::BlobCoverage)?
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
            let tx = begin_batch_recording(&self.cache, &self.recorder)?;
            tx.set_materialization_flag(
                &hex_to_bytes(sha),
                MaterializationKind::BlobCoverage,
            )?;
            tx.commit()?;
            stats.commits_indexed += 1;
            tracing::info!(%sha, "commit indexed");
            progress(IndexEvent::CommitFinished { sha: sha.clone() });
        }
        Ok(stats)
    }

    /// Optional prefetch primitive. Walks the given [`WarmScope`] and forces every lazy
    /// fill path a query would touch. Safe to call on a partially warmed cache; already
    /// materialized commits are skipped.
    // r[impl cache.open.warm-optional]
    pub fn warm(
        &self,
        scope: &WarmScope,
        mut progress: impl FnMut(IndexEvent),
    ) -> Result<IndexStats, ModelError> {
        let shas = match scope {
            WarmScope::Head => vec![self.head_sha()?],
            WarmScope::Branch(name) => self.revisions_on_branch(name, WalkMode::FullDag)?,
            WarmScope::RevisionsInRange { from, to } => {
                self.revisions_in_range(from.as_deref(), to, WalkMode::FullDag)?
            }
            WarmScope::All => self.all_known_commit_shas()?,
        };
        let mut stats = IndexStats::default();
        let total = shas.len();
        for (i, sha) in shas.iter().enumerate() {
            stats.commits_visited += 1;
            progress(IndexEvent::CommitStarted {
                sha: sha.clone(),
                index: i,
                total,
            });
            // snapshot() forces tree_listings fill; facts_for() forces blob parsing;
            // changes_at() forces diff_records fill.
            let snap = self.snapshot(sha)?;
            let _ = self.changes_at(sha)?;
            if self
                .cache_reader
                .materialization_flag(&hex_to_bytes(sha), MaterializationKind::BlobCoverage)?
            {
                progress(IndexEvent::CommitSkipped { sha: sha.clone() });
                continue;
            }
            for row in &snap.files {
                if !self.analyzer.supports_extension(extension_of(&row.path)) {
                    continue;
                }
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
            let tx = begin_batch_recording(&self.cache, &self.recorder)?;
            tx.set_materialization_flag(
                &hex_to_bytes(sha),
                MaterializationKind::BlobCoverage,
            )?;
            tx.commit()?;
            stats.commits_indexed += 1;
            progress(IndexEvent::CommitFinished { sha: sha.clone() });
        }
        Ok(stats)
    }

    fn all_known_commit_shas(&self) -> Result<Vec<String>, ModelError> {
        // Read every recorded commit from the cache; this mirrors the eager-populate call
        // site in `finish`, so "all" means "everything reachable from refs at open time".
        let gix = self.repo.gix();
        let mut out: Vec<String> = Vec::new();
        let platform = gix
            .references()
            .map_err(|e| GitError::Walk(e.to_string()))?;
        let mut iter = platform
            .all()
            .map_err(|e| GitError::Walk(e.to_string()))?;
        let mut tips: Vec<Revision> = Vec::new();
        while let Some(rref) = iter.next() {
            let Ok(mut rref) = rref else { continue };
            if let Ok(id) = rref.peel_to_id_in_place() {
                tips.push(Revision::new(id.detach()));
            }
        }
        if tips.is_empty() {
            return Ok(out);
        }
        use std::collections::HashSet;
        let mut seen: HashSet<String> = HashSet::new();
        for tip in tips {
            let revs = self.repo.revisions_in_range(None, &tip, WalkMode::FullDag)?;
            for r in revs {
                let sha = r.sha();
                if seen.insert(sha.clone()) {
                    out.push(sha);
                }
            }
        }
        Ok(out)
    }

    /// Resolve and memo-cache a revision snapshot by full SHA. Consults the persistent
    /// tree-listings table before falling back to gix, and writes the result back on a
    /// miss so later queries read straight from SQLite.
    // r[impl cache.lazy.tree-listings-table]
    pub fn snapshot(&self, sha: &str) -> Result<Arc<RevisionSnapshot>, ModelError> {
        if let Some(hit) = self.snapshots.lock().unwrap().get(sha) {
            return Ok(hit.clone());
        }
        let sha_bytes = hex_to_bytes(sha);

        // Meta comes from the eager commit DAG when present; otherwise fall back to gix
        // and upsert so subsequent opens read from cache.
        let meta = self.commit_meta(sha, &sha_bytes)?;

        // Tree listing: read cache if materialized, else fill-coalesce via gix.
        let files: Vec<FileRow> = if self
            .cache_reader
            .materialization_flag(&sha_bytes, MaterializationKind::Tree)?
        {
            self.cache_reader
                .tree_rows(&sha_bytes)?
                .into_iter()
                .map(|row| FileRow {
                    path: row.path,
                    blob_sha: ObjectId::try_from(row.blob_sha.as_slice())
                        .expect("blob sha column is always 20 bytes"),
                    mode: file_mode_from_code(row.mode),
                })
                .collect()
        } else {
            self.fill_tree_listing(sha, &sha_bytes)?
        };

        let mut files = files;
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

    fn commit_meta(&self, sha: &str, sha_bytes: &[u8]) -> Result<RevisionMeta, ModelError> {
        if let Some(h) = self.cache_reader.commit_header(sha_bytes)? {
            return Ok(RevisionMeta {
                sha: sha.to_string(),
                author_name: h.author_name,
                author_email: h.author_email,
                authored_ts: h.authored_ts,
                committer_ts: h.committer_ts,
                message: String::from_utf8_lossy(&h.message_raw).into_owned(),
            });
        }
        // Commit didn't land in the eager DAG pass (e.g. a commit discovered later via a
        // parent walk). Fall back to gix, then upsert.
        let rev = self
            .repo
            .revision(sha)
            .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?;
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
        let message_raw = commit
            .message_raw()
            .map_err(|e| ModelError::Git(GitError::Object(e.to_string())))?
            .to_vec();
        let header = CommitHeader {
            sha: sha_bytes.to_vec(),
            author_name: author.name.to_string(),
            author_email: author.email.to_string(),
            authored_ts,
            committer_ts,
            message_raw: message_raw.clone(),
        };
        let parents: Vec<Vec<u8>> = commit
            .parent_ids()
            .map(|p| p.detach().as_slice().to_vec())
            .collect();
        let write_started = std::time::Instant::now();
        if !self.recorder.mode().suppress_writes() {
            self.cache.upsert_commit(&header, &parents)?;
        }
        if !self.recorder.is_noop() {
            self.recorder.record(
                AccessOp::CacheWrite {
                    table: "commits",
                    key: crate::plan::event::KeyRepr::String(hex_from_bytes(&header.sha)),
                    rows: 1 + parents.len(),
                    suppressed: self.recorder.mode().suppress_writes(),
                },
                write_started,
                write_started.elapsed(),
            );
        }
        Ok(RevisionMeta {
            sha: sha.to_string(),
            author_name: header.author_name,
            author_email: header.author_email,
            authored_ts,
            committer_ts,
            message: String::from_utf8_lossy(&message_raw).into_owned(),
        })
    }

    fn fill_tree_listing(
        &self,
        sha: &str,
        sha_bytes: &[u8],
    ) -> Result<Vec<FileRow>, ModelError> {
        // Coalesce concurrent fills; waiters re-read cache after the owner completes.
        let key = FillKey::TreeAt(sha_bytes.to_vec());
        let err_slot: Arc<Mutex<Option<ModelError>>> = Arc::new(Mutex::new(None));
        let cache = self.cache.clone();
        let repo = self.repo.clone();
        let recorder = self.recorder.clone();
        let sha_owned = sha.to_string();
        let sha_bytes_owned = sha_bytes.to_vec();
        let err_slot_for_closure = err_slot.clone();
        self.fill_coord.coalesce(key, move || {
            let res = (|| -> Result<(), ModelError> {
                let rev = repo
                    .revision(&sha_owned)
                    .map_err(|_| ModelError::RevisionNotFound(sha_owned.clone()))?;
                let walk_started = std::time::Instant::now();
                let entries = repo.list_tree(&rev)?;
                if !recorder.is_noop() {
                    recorder.record(
                        AccessOp::GitTreeWalk {
                            commit: sha_owned.clone(),
                            entries: entries.len(),
                        },
                        walk_started,
                        walk_started.elapsed(),
                    );
                }
                let cached: Vec<CachedTreeEntry> = entries
                    .iter()
                    .map(|e| CachedTreeEntry {
                        path: e.path.clone(),
                        blob_sha: e.blob_sha.as_slice().to_vec(),
                        mode: file_mode_to_code(e.mode),
                    })
                    .collect();
                let tx = begin_batch_recording(&cache, &recorder)?;
                tx.upsert_tree_entries_bulk(&sha_bytes_owned, &cached)?;
                tx.set_materialization_flag(&sha_bytes_owned, MaterializationKind::Tree)?;
                tx.commit()?;
                Ok(())
            })();
            if let Err(e) = res {
                *err_slot_for_closure.lock().unwrap() = Some(e);
            }
        });
        if let Some(e) = err_slot.lock().unwrap().take() {
            return Err(e);
        }
        // Read straight from gix into FileRows. We've just persisted the same data, so
        // re-reading from the cache is redundant (and slow — 27 k rows through a
        // SELECT is another several seconds). A concurrent waiter will pick up what we
        // wrote on its next cache_reader::tree_rows call.
        let rev = self
            .repo
            .revision(sha)
            .map_err(|_| ModelError::RevisionNotFound(sha.to_string()))?;
        let entries = self.repo.list_tree(&rev)?;
        Ok(entries
            .into_iter()
            .map(|e| FileRow {
                path: e.path,
                blob_sha: e.blob_sha,
                mode: e.mode,
            })
            .collect())
    }

    /// Read a blob's raw bytes, memoizing to survive repeated Trustfall neighbor resolution.
    pub fn blob_bytes(&self, blob: &ObjectId) -> Result<Arc<Vec<u8>>, ModelError> {
        if let Some(hit) = self.blob_memo.lock().unwrap().get(blob) {
            return Ok(hit.clone());
        }
        let started = std::time::Instant::now();
        let bytes = self.repo.read_blob(blob)?;
        if !self.recorder.is_noop() {
            self.recorder.record(
                AccessOp::GitBlobRead {
                    blob: blob.to_hex().to_string(),
                    bytes: bytes.len(),
                },
                started,
                started.elapsed(),
            );
        }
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
    // r[impl cache.lazy.coalescing]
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

        // Cache miss: coalesce the parse, then re-read.
        let key = FillKey::BlobFacts {
            blob: blob.as_slice().to_vec(),
            analyzer_id: self.analyzer_id,
        };
        let err_slot: Arc<Mutex<Option<ModelError>>> = Arc::new(Mutex::new(None));
        let err_slot_for_closure = err_slot.clone();
        let bytes = self.blob_bytes(blob)?;
        let cache = self.cache.clone();
        let recorder = self.recorder.clone();
        let analyzer_id = self.analyzer_id;
        let path_owned = path.to_string();
        let blob_owned = *blob;
        // Move the analyzer behaviour in as a closure; `OxcAnalyzer` is cheap to
        // reconstruct per fill and is not easily cloneable.
        let bytes_for_closure = bytes.clone();
        self.fill_coord.coalesce(key, move || {
            let res = (|| -> Result<(), ModelError> {
                // Re-check: a racing thread may already have written.
                if cache
                    .read_facts(blob_owned.as_slice(), analyzer_id)?
                    .is_some()
                {
                    return Ok(());
                }
                let analyzer = OxcAnalyzer::new();
                let parse_started = std::time::Instant::now();
                let outcome = analyzer.analyze(&path_owned, &bytes_for_closure);
                let parse_elapsed = parse_started.elapsed();
                let outcome_tag = match &outcome {
                    ParseOutcome::Ok(_) => ParseOutcomeTag::Ok,
                    ParseOutcome::Failed { .. } => ParseOutcomeTag::Failed,
                    ParseOutcome::NotUtf8 => ParseOutcomeTag::NotUtf8,
                };
                if !recorder.is_noop() {
                    recorder.record(
                        AccessOp::Parse {
                            blob: blob_owned.to_hex().to_string(),
                            path: path_owned.clone(),
                            bytes: bytes_for_closure.len(),
                            outcome: outcome_tag,
                        },
                        parse_started,
                        parse_elapsed,
                    );
                }
                let suppress = recorder.mode().suppress_writes();
                let write_started = std::time::Instant::now();
                let row_count: usize;
                match outcome {
                    ParseOutcome::Ok(facts) => {
                        row_count = 1 + count_fact_rows_local(&facts);
                        if !suppress {
                            cache.write_facts(
                                blob_owned.as_slice(),
                                analyzer_id,
                                &facts,
                                None,
                            )?;
                        }
                    }
                    ParseOutcome::Failed { diagnostics } => {
                        row_count = 1;
                        if !suppress {
                            cache.write_facts(
                                blob_owned.as_slice(),
                                analyzer_id,
                                &Facts::default(),
                                Some(&diagnostics),
                            )?;
                        }
                    }
                    ParseOutcome::NotUtf8 => {
                        row_count = 1;
                        if !suppress {
                            cache.write_facts(
                                blob_owned.as_slice(),
                                analyzer_id,
                                &Facts::default(),
                                Some("source is not valid utf-8"),
                            )?;
                        }
                    }
                }
                if !recorder.is_noop() {
                    recorder.record(
                        AccessOp::CacheWrite {
                            table: "blob_analyses+facts",
                            key: crate::plan::event::KeyRepr::Composite(vec![
                                blob_owned.to_hex().to_string(),
                                analyzer_id.to_string(),
                            ]),
                            rows: row_count,
                            suppressed: suppress,
                        },
                        write_started,
                        write_started.elapsed(),
                    );
                }
                Ok(())
            })();
            if let Err(e) = res {
                *err_slot_for_closure.lock().unwrap() = Some(e);
            }
        });
        if let Some(e) = err_slot.lock().unwrap().take() {
            return Err(e);
        }

        // Read the cached result now that the fill has committed.
        let facts = match self
            .cache_reader
            .read_facts(blob.as_slice(), self.analyzer_id)?
        {
            Some(CachedFacts::Parsed(f)) => Some(f),
            Some(CachedFacts::Failed { .. }) | None => None,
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

/// Scope passed to [`RepographModel::warm`]. An enum rather than a pair of booleans so
/// new scopes can be added without breaking existing callers.
// r[impl cache.open.warm-optional]
#[derive(Debug, Clone)]
pub enum WarmScope {
    /// Only the current HEAD revision.
    Head,
    /// Every commit reachable from `name`.
    Branch(String),
    /// Every commit in the range `(from, to]` (full DAG walk).
    RevisionsInRange { from: Option<String>, to: String },
    /// Every commit reachable from any ref in the repository.
    All,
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

fn hex_from_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn file_mode_to_code(mode: FileMode) -> i64 {
    match mode {
        FileMode::Blob => 0,
        FileMode::BlobExecutable => 1,
        FileMode::Symlink => 2,
        FileMode::Tree => 3,
        FileMode::Commit => 4,
    }
}

fn file_mode_from_code(code: i64) -> FileMode {
    match code {
        1 => FileMode::BlobExecutable,
        2 => FileMode::Symlink,
        3 => FileMode::Tree,
        4 => FileMode::Commit,
        _ => FileMode::Blob,
    }
}

fn change_kind_to_code(kind: ChangeKind) -> i64 {
    match kind {
        ChangeKind::Added => 0,
        ChangeKind::Modified => 1,
        ChangeKind::Removed => 2,
        ChangeKind::Renamed => 3,
        ChangeKind::Copied => 4,
    }
}

fn change_kind_from_code(code: i64) -> ChangeKind {
    match code {
        1 => ChangeKind::Modified,
        2 => ChangeKind::Removed,
        3 => ChangeKind::Renamed,
        4 => ChangeKind::Copied,
        _ => ChangeKind::Added,
    }
}

fn diff_row_to_change(row: CachedDiffRecord) -> FileChange {
    FileChange {
        kind: change_kind_from_code(row.kind),
        path: row.path,
        old_path: row.old_path,
        added_lines: row.added_lines.map(|n| n as u32),
        removed_lines: row.removed_lines.map(|n| n as u32),
        blob_sha: row
            .blob_sha
            .and_then(|b| ObjectId::try_from(b.as_slice()).ok()),
        is_binary: row.is_binary,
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

fn count_fact_rows_local(facts: &Facts) -> usize {
    let class_methods: usize = facts.class_decls.iter().map(|c| c.methods.len()).sum();
    let call_args: usize = facts.call_sites.iter().map(|c| c.args.len()).sum();
    facts.imports.len()
        + facts.exports.len()
        + facts.function_decls.len()
        + facts.arrow_functions.len()
        + facts.class_decls.len()
        + facts.interface_decls.len()
        + facts.type_alias_decls.len()
        + facts.enum_decls.len()
        + facts.call_sites.len()
        + class_methods
        + call_args
}
