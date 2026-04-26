//! Persistent parse cache.
//!
//! The public API of this layer is two traits — [`CacheReader`] and [`CacheWriter`] —
//! that hide the physical storage format. The v1 implementation is backed by DuckDB
//! with normalized per-kind fact tables; callers never see bytes or DuckDB types.
//!
//! Requirements covered: `arch.layers.cache`, `cache.backend.duckdb`,
//! `cache.duckdb.settings`, `cache.schema.*`, `cache.blob-analyses.*`,
//! `cache.facts.*`, `cache.lazy.*`, `cache.open.*`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use duckdb::Connection;

use crate::analysis::Facts;

mod backend;

/// Schema version this build of the library knows how to open. Incremented by any
/// migration that isn't backward-compatible with earlier releases.
// r[impl cache.schema.version-table]
pub const CURRENT_SCHEMA_VERSION: i64 = 6;

/// Binary-format version of a `Facts` entry. Bumping this forces cached rows to be
/// re-parsed because the analyzer row's `facts_format_version` will no longer match.
/// v2 adds `imports.default_local` / `imports.namespace_local`.
/// v3 replaces the flat `call_site_args` layout with a tree (parent pointer +
/// `key_name` + extended `kind` vocabulary).
pub const FACTS_FORMAT_VERSION: i64 = 3;

/// Errors emitted by the cache layer.
// r[impl arch.errors.typed]
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("duckdb error: {0}")]
    DuckDb(#[from] duckdb::Error),
    #[error("cache path error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
}

/// Identity of an analyzer as persisted in the cache. Changing any field forces a fresh
/// row in `analyzers` and a fresh set of facts entries.
// r[impl cache.parsed-blobs.facts-format]
// r[impl analysis.parser.version-recorded]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzerIdentity {
    pub language: String,
    pub parser_name: String,
    pub parser_version: String,
    pub facts_format_version: i64,
}

/// Outcome stored against `(blob_sha, analyzer_id)` in the cache.
///
/// `Parsed` holds the reconstructed [`Facts`]; `Failed` holds the diagnostic text the
/// analyzer produced, so parse failures are sticky — opening the same blob again returns
/// `Failed` without re-parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachedFacts {
    Parsed(Facts),
    Failed { diagnostic: String },
}

/// Per-commit header written eagerly on model open.
// r[impl cache.open.eager-commit-dag]
#[derive(Debug, Clone)]
pub struct CommitHeader {
    pub sha: Vec<u8>,
    pub author_name: String,
    pub author_email: String,
    pub authored_ts: i64,
    pub committer_ts: i64,
    pub message_raw: Vec<u8>,
}

/// One of the three lazy-fill kinds tracked per commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializationKind {
    Tree,
    Diff,
    BlobCoverage,
}

/// Cached tree-listing entry for a single (commit, path) pair.
// r[impl cache.lazy.tree-listings-table]
#[derive(Debug, Clone)]
pub struct CachedTreeEntry {
    pub path: String,
    pub blob_sha: Vec<u8>,
    pub mode: i64,
}

/// Cached diff record between a (from_sha, to_sha) pair. `from_sha == None` means the
/// "to" side is an initial commit.
#[derive(Debug, Clone)]
pub struct CachedDiffRecord {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: i64,
    pub added_lines: Option<i64>,
    pub removed_lines: Option<i64>,
    pub blob_sha: Option<Vec<u8>>,
    pub is_binary: bool,
}

/// A single column value returned by [`Cache::query`].
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// A single row from the SQL surface. Columns in the same order as the query's
/// `SELECT` list.
#[derive(Debug, Clone)]
pub struct SqlRow {
    pub columns: Vec<SqlValue>,
}

/// Result set returned by [`Cache::query`].
#[derive(Debug, Clone)]
pub struct RowSet {
    pub column_names: Vec<String>,
    pub rows: Vec<SqlRow>,
}

impl CachedFacts {
    /// Convenience: `Some(&Facts)` on parse success, `None` on parse failure.
    pub fn facts(&self) -> Option<&Facts> {
        match self {
            Self::Parsed(f) => Some(f),
            Self::Failed { .. } => None,
        }
    }
}

/// Read-only handle on the parse cache.
///
/// Reads are trait-dispatched so the model layer can be swapped onto a different backend
/// (DuckDB with normalized columns is planned) without rewriting its query paths.
pub trait CacheReader: Send + Sync + std::fmt::Debug {
    /// Look up the cached analysis for `(blob_sha, analyzer_id)`. `Ok(None)` means
    /// "nothing has been stored yet"; `Ok(Some(CachedFacts::Failed { … }))` means the
    /// parser has seen the blob and produced a parse error.
    // r[impl cache.parsed-blobs.table]
    fn read_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
    ) -> Result<Option<CachedFacts>, CacheError>;

    /// Batched version of [`Self::read_facts`]. Issues one query per fact-kind table
    /// with a `WHERE blob_sha IN (…)` clause, then demuxes results by blob. This is the
    /// primitive that lets the Trustfall adapter satisfy `r[api.adapter.batching]`:
    /// N vertices flowing into a code-decl edge produce a bounded (per-fact-kind) number
    /// of SQL round trips, not one per vertex.
    // r[impl api.adapter.batching]
    fn read_facts_batch(
        &self,
        blob_shas: &[&[u8]],
        analyzer_id: i64,
    ) -> Result<std::collections::HashMap<Vec<u8>, CachedFacts>, CacheError>;

    // r[impl cache.schema.version-table]
    fn schema_version(&self) -> Result<i64, CacheError>;

    // r[impl cache.open.eager-commit-dag]
    fn commit_header(&self, sha: &[u8]) -> Result<Option<CommitHeader>, CacheError>;

    // r[impl cache.open.eager-commit-dag]
    fn commit_parents(&self, sha: &[u8]) -> Result<Vec<Vec<u8>>, CacheError>;

    // r[impl cache.lazy.commit-materialization-log]
    fn materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<bool, CacheError>;

    // r[impl cache.lazy.tree-listings-table]
    fn tree_rows(&self, commit_sha: &[u8]) -> Result<Vec<CachedTreeEntry>, CacheError>;

    fn diff_rows(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
    ) -> Result<Vec<CachedDiffRecord>, CacheError>;
}

/// Write-side of the parse cache.
pub trait CacheWriter: Send + Sync + std::fmt::Debug {
    /// Store an analysis outcome for `(blob_sha, analyzer_id)`. Idempotent: the first
    /// write wins.
    // r[impl cache.lazy.idempotent]
    // r[impl cache.parsed-blobs.facts-format]
    fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError>;

    // r[impl cache.lazy.commit-materialization-log]
    fn set_materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<(), CacheError>;

    // r[impl cache.open.eager-commit-dag]
    fn upsert_commit(
        &self,
        header: &CommitHeader,
        parents: &[Vec<u8>],
    ) -> Result<(), CacheError>;

    // r[impl cache.lazy.tree-listings-table]
    fn upsert_tree_entry(
        &self,
        commit_sha: &[u8],
        entry: &CachedTreeEntry,
    ) -> Result<(), CacheError>;

    fn upsert_diff_record(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
        record: &CachedDiffRecord,
    ) -> Result<(), CacheError>;
}

/// Opened handle on a `.repograph/index.duckdb` DuckDB database.
///
/// `Cache` implements both [`CacheReader`] and [`CacheWriter`]. Interior mutability lets
/// a single `Arc<Cache>` be shared by reads, writes, and future background fill tasks.
// r[impl arch.layers.cache]
// r[impl cache.backend.duckdb]
#[derive(Debug)]
pub struct Cache {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl Cache {
    /// Open (or create) a cache at `path`, applying migrations.
    pub fn open(path: &Path) -> Result<Self, CacheError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        backend::apply_pragmas(&conn, false)?;
        backend::apply_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    /// Open an in-memory cache. Used by tests only.
    pub fn open_in_memory() -> Result<Self, CacheError> {
        let conn = Connection::open_in_memory()?;
        backend::apply_pragmas(&conn, true)?;
        backend::apply_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: PathBuf::from(":memory:"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reserve (or fetch) the `analyzer_id` for a given analyzer identity. This is the
    /// foreign key that `parsed_blobs.analyzer_id` references.
    pub fn register_analyzer(&self, identity: &AnalyzerIdentity) -> Result<i64, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::register_analyzer_row(&conn, identity)
    }

    /// Enumerate every table in the database (tests/debugging).
    pub fn list_tables(&self) -> Result<Vec<String>, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::list_tables_row(&conn)
    }

    /// Begin a batch transaction. Parse rows written through the returned
    /// [`IndexTransaction`] and a final `mark_commit_indexed` land atomically, preserving
    /// the "no partial rows" invariant.
    // r[impl cache.resumable.checkpoints]
    // r[impl cache.resumable.no-partial-rows]
    pub fn begin_batch(&self) -> Result<IndexTransaction<'_>, CacheError> {
        let guard = self.conn.lock().unwrap();
        IndexTransaction::begin(guard)
    }

    /// Force the recorded schema version to `v`. Test-only: simulates a "future schema"
    /// database opened by an older library.
    #[doc(hidden)]
    pub fn __set_schema_version(&self, v: i64) -> Result<(), CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::set_schema_version_row(&conn, v)
    }

    /// Run a read-only SQL query against the cache's normalized tables.
    ///
    /// This is the **SQL surface** specified by [`r[api.surfaces.sql-views]`]: downstream
    /// analytical workloads (percentiles, aggregations, time-series rollups) that don't
    /// fit the Trustfall graph-traversal model go through here. The caller supplies raw
    /// SQL; rows come back as [`SqlRow`] values.
    ///
    /// **Backend note:** on the current SQLite build the statement executes on the same
    /// connection as writes but inside a deferred transaction, so concurrent writers
    /// block. When Phase A's DuckDB swap lands this method will switch to a dedicated
    /// `access_mode = 'read_only'` connection.
    // r[impl api.surfaces.sql-views]
    pub fn query(&self, sql: &str) -> Result<RowSet, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::query_row_set(&conn, sql)
    }

    /// The DDL (CREATE TABLE statements) that describes the SQL-visible schema.
    ///
    /// Snapshot-tested in [`tests/cache_tests.rs`] so any schema change lands
    /// deliberately (the test fails loudly rather than silently drifting).
    // r[impl api.surfaces.sql-schema-published]
    pub fn sql_schema() -> &'static str {
        include_str!("sql_schema.sql")
    }
}

impl CacheReader for Cache {
    fn read_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
    ) -> Result<Option<CachedFacts>, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::read_facts_row(&conn, blob_sha, analyzer_id)
    }

    fn read_facts_batch(
        &self,
        blob_shas: &[&[u8]],
        analyzer_id: i64,
    ) -> Result<std::collections::HashMap<Vec<u8>, CachedFacts>, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::read_facts_batch(&conn, blob_shas, analyzer_id)
    }

    fn schema_version(&self) -> Result<i64, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::schema_version_row(&conn)
    }

    fn commit_header(&self, sha: &[u8]) -> Result<Option<CommitHeader>, CacheError> {
        let conn = self.conn.lock().unwrap();
        let row = backend::commit_row(&conn, sha)?;
        Ok(row.map(|r| CommitHeader {
            sha: r.sha,
            author_name: r.author_name,
            author_email: r.author_email,
            authored_ts: r.authored_ts,
            committer_ts: r.committer_ts,
            message_raw: r.message_raw,
        }))
    }

    fn commit_parents(&self, sha: &[u8]) -> Result<Vec<Vec<u8>>, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::commit_parents_row(&conn, sha)
    }

    fn materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<bool, CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::materialization_flag(&conn, sha, kind.into())
    }

    fn tree_rows(&self, commit_sha: &[u8]) -> Result<Vec<CachedTreeEntry>, CacheError> {
        let conn = self.conn.lock().unwrap();
        let rows = backend::tree_rows(&conn, commit_sha)?;
        Ok(rows
            .into_iter()
            .map(|r| CachedTreeEntry {
                path: r.path,
                blob_sha: r.blob_sha,
                mode: r.mode,
            })
            .collect())
    }

    fn diff_rows(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
    ) -> Result<Vec<CachedDiffRecord>, CacheError> {
        let conn = self.conn.lock().unwrap();
        let rows = backend::diff_rows(&conn, from_sha, to_sha)?;
        Ok(rows
            .into_iter()
            .map(|r| CachedDiffRecord {
                path: r.path,
                old_path: r.old_path,
                kind: r.kind,
                added_lines: r.added_lines,
                removed_lines: r.removed_lines,
                blob_sha: r.blob_sha,
                is_binary: r.is_binary,
            })
            .collect())
    }
}

impl CacheWriter for Cache {
    fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError> {
        // Fan-out INSERTs are batched into a single transaction — without this DuckDB
        // auto-commits each row, producing 10-100 WAL entries per blob and dominating
        // write traffic during a fresh query.
        let conn = self.conn.lock().unwrap();
        conn.execute("BEGIN", [])?;
        match backend::write_facts_row(&conn, blob_sha, analyzer_id, facts, parse_error) {
            Ok(()) => {
                conn.execute("COMMIT", [])?;
                Ok(())
            }
            Err(e) => {
                let _ = conn.execute("ROLLBACK", []);
                Err(e)
            }
        }
    }

    fn set_materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::set_materialization_flag(&conn, sha, kind.into())
    }

    fn upsert_commit(
        &self,
        header: &CommitHeader,
        parents: &[Vec<u8>],
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::upsert_commit_row(
            &conn,
            &backend::CommitRow {
                sha: header.sha.clone(),
                author_name: header.author_name.clone(),
                author_email: header.author_email.clone(),
                authored_ts: header.authored_ts,
                committer_ts: header.committer_ts,
                message_raw: header.message_raw.clone(),
            },
            parents,
        )
    }

    fn upsert_tree_entry(
        &self,
        commit_sha: &[u8],
        entry: &CachedTreeEntry,
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::upsert_tree_row(
            &conn,
            commit_sha,
            &backend::TreeListingRow {
                path: entry.path.clone(),
                blob_sha: entry.blob_sha.clone(),
                mode: entry.mode,
            },
        )
    }

    fn upsert_diff_record(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
        record: &CachedDiffRecord,
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().unwrap();
        backend::upsert_diff_row(
            &conn,
            from_sha,
            to_sha,
            &backend::DiffRecordRow {
                path: record.path.clone(),
                old_path: record.old_path.clone(),
                kind: record.kind,
                added_lines: record.added_lines,
                removed_lines: record.removed_lines,
                blob_sha: record.blob_sha.clone(),
                is_binary: record.is_binary,
            },
        )
    }
}

impl From<MaterializationKind> for backend::MaterializationKind {
    fn from(k: MaterializationKind) -> Self {
        match k {
            MaterializationKind::Tree => Self::Tree,
            MaterializationKind::Diff => Self::Diff,
            MaterializationKind::BlobCoverage => Self::BlobCoverage,
        }
    }
}

/// Transactional write handle returned by [`Cache::begin_batch`].
///
/// Holds the cache's connection mutex for its lifetime, so two batches cannot run in
/// parallel against the same `Cache` — matches SQLite's single-writer model without
/// leaning on rusqlite's `&mut Connection` requirement (which would prevent us from
/// sharing `Arc<Cache>`).
// r[impl cache.resumable.checkpoints]
// r[impl cache.resumable.no-partial-rows]
pub struct IndexTransaction<'c> {
    guard: std::sync::MutexGuard<'c, Connection>,
    finished: bool,
}

impl<'c> IndexTransaction<'c> {
    fn begin(guard: std::sync::MutexGuard<'c, Connection>) -> Result<Self, CacheError> {
        guard.execute("BEGIN", [])?;
        Ok(Self {
            guard,
            finished: false,
        })
    }

    pub fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError> {
        backend::write_facts_row(&self.guard, blob_sha, analyzer_id, facts, parse_error)
    }

    // r[impl cache.lazy.commit-materialization-log]
    pub fn set_materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<(), CacheError> {
        backend::set_materialization_flag(&self.guard, sha, kind.into())
    }

    // r[impl cache.lazy.tree-listings-table]
    pub fn upsert_tree_entry(
        &self,
        commit_sha: &[u8],
        entry: &CachedTreeEntry,
    ) -> Result<(), CacheError> {
        backend::upsert_tree_row(
            &self.guard,
            commit_sha,
            &backend::TreeListingRow {
                path: entry.path.clone(),
                blob_sha: entry.blob_sha.clone(),
                mode: entry.mode,
            },
        )
    }

    /// Bulk variant — prepare once, execute many. Use this when you have a batch of
    /// entries (e.g. persisting an entire tree listing for a commit); per-call
    /// `upsert_tree_entry` re-parses the statement each time.
    // r[impl cache.lazy.tree-listings-table]
    pub fn upsert_tree_entries_bulk(
        &self,
        commit_sha: &[u8],
        entries: &[CachedTreeEntry],
    ) -> Result<(), CacheError> {
        let rows: Vec<backend::TreeListingRow> = entries
            .iter()
            .map(|e| backend::TreeListingRow {
                path: e.path.clone(),
                blob_sha: e.blob_sha.clone(),
                mode: e.mode,
            })
            .collect();
        backend::upsert_tree_rows_bulk(&self.guard, commit_sha, &rows)
    }

    pub fn upsert_diff_record(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
        record: &CachedDiffRecord,
    ) -> Result<(), CacheError> {
        backend::upsert_diff_row(
            &self.guard,
            from_sha,
            to_sha,
            &backend::DiffRecordRow {
                path: record.path.clone(),
                old_path: record.old_path.clone(),
                kind: record.kind,
                added_lines: record.added_lines,
                removed_lines: record.removed_lines,
                blob_sha: record.blob_sha.clone(),
                is_binary: record.is_binary,
            },
        )
    }

    // r[impl cache.open.eager-commit-dag]
    pub fn upsert_commit(
        &self,
        header: &CommitHeader,
        parents: &[Vec<u8>],
    ) -> Result<(), CacheError> {
        backend::upsert_commit_row(
            &self.guard,
            &backend::CommitRow {
                sha: header.sha.clone(),
                author_name: header.author_name.clone(),
                author_email: header.author_email.clone(),
                authored_ts: header.authored_ts,
                committer_ts: header.committer_ts,
                message_raw: header.message_raw.clone(),
            },
            parents,
        )
    }

    pub fn commit(mut self) -> Result<(), CacheError> {
        self.guard.execute("COMMIT", [])?;
        self.finished = true;
        Ok(())
    }

    pub fn rollback(mut self) -> Result<(), CacheError> {
        self.guard.execute("ROLLBACK", [])?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for IndexTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.guard.execute("ROLLBACK", []);
        }
    }
}

/// Object-safe trait covering every method [`IndexTransaction`] exposes to the model
/// layer. Lets the query planner swap in a [`crate::plan::recording_cache::RecordingTx`]
/// at the fill sites without touching the underlying SQL paths.
///
/// `commit` and `rollback` consume the writer; on a trait object they take
/// `Box<Self>` so the inner DuckDB transaction is dropped at the right point.
pub trait BatchWriter<'c>: 'c {
    fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError>;

    fn set_materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<(), CacheError>;

    fn upsert_tree_entry(
        &self,
        commit_sha: &[u8],
        entry: &CachedTreeEntry,
    ) -> Result<(), CacheError>;

    fn upsert_tree_entries_bulk(
        &self,
        commit_sha: &[u8],
        entries: &[CachedTreeEntry],
    ) -> Result<(), CacheError>;

    fn upsert_diff_record(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
        record: &CachedDiffRecord,
    ) -> Result<(), CacheError>;

    fn upsert_commit(
        &self,
        header: &CommitHeader,
        parents: &[Vec<u8>],
    ) -> Result<(), CacheError>;

    fn commit(self: Box<Self>) -> Result<(), CacheError>;
    fn rollback(self: Box<Self>) -> Result<(), CacheError>;
}

impl<'c> BatchWriter<'c> for IndexTransaction<'c> {
    fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError> {
        IndexTransaction::write_facts(self, blob_sha, analyzer_id, facts, parse_error)
    }

    fn set_materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<(), CacheError> {
        IndexTransaction::set_materialization_flag(self, sha, kind)
    }

    fn upsert_tree_entry(
        &self,
        commit_sha: &[u8],
        entry: &CachedTreeEntry,
    ) -> Result<(), CacheError> {
        IndexTransaction::upsert_tree_entry(self, commit_sha, entry)
    }

    fn upsert_tree_entries_bulk(
        &self,
        commit_sha: &[u8],
        entries: &[CachedTreeEntry],
    ) -> Result<(), CacheError> {
        IndexTransaction::upsert_tree_entries_bulk(self, commit_sha, entries)
    }

    fn upsert_diff_record(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
        record: &CachedDiffRecord,
    ) -> Result<(), CacheError> {
        IndexTransaction::upsert_diff_record(self, from_sha, to_sha, record)
    }

    fn upsert_commit(
        &self,
        header: &CommitHeader,
        parents: &[Vec<u8>],
    ) -> Result<(), CacheError> {
        IndexTransaction::upsert_commit(self, header, parents)
    }

    fn commit(self: Box<Self>) -> Result<(), CacheError> {
        IndexTransaction::commit(*self)
    }

    fn rollback(self: Box<Self>) -> Result<(), CacheError> {
        IndexTransaction::rollback(*self)
    }
}
