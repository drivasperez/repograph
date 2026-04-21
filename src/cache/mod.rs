//! Persistent parse cache.
//!
//! The public API of this layer is two traits — [`CacheReader`] and [`CacheWriter`] —
//! that hide the physical storage format. The v1 implementation is backed by SQLite with
//! bincode-encoded fact blobs; callers never see bytes.
//!
//! The cache stores three kinds of data today:
//!
//! - Content-addressed parse facts keyed by `(blob_sha, analyzer_id)`.
//! - A commit-completion marker table used by the indexer to skip already-indexed commits.
//! - The `analyzers` table that versions entries so stale facts from older parsers are
//!   invisible once the analyzer identity changes.
//!
//! Requirements covered: `arch.layers.cache`, `cache.backend.sqlite`, `cache.sqlite.pragmas`,
//! `cache.schema.*`, `cache.parsed-blobs.*`, `cache.resumable.*`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::Connection;

use crate::analysis::Facts;

mod sqlite;

/// Schema version this build of the library knows how to open. Incremented by any
/// migration that isn't backward-compatible with earlier releases.
// r[impl cache.schema.version-table]
pub const CURRENT_SCHEMA_VERSION: i64 = 1;

/// Binary-format version of a `Facts` entry. Bumping this forces cached rows to be
/// re-parsed because the analyzer row's `facts_format_version` will no longer match.
pub const FACTS_FORMAT_VERSION: i64 = 1;

/// Errors emitted by the cache layer.
// r[impl arch.errors.typed]
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("cache path error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("bincode encode error: {0}")]
    Encode(#[from] bincode::error::EncodeError),
    #[error("bincode decode error: {0}")]
    Decode(#[from] bincode::error::DecodeError),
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

    // r[impl cache.resumable.commit-status]
    fn is_commit_indexed(&self, sha: &[u8]) -> Result<bool, CacheError>;

    // r[impl cache.schema.version-table]
    fn schema_version(&self) -> Result<i64, CacheError>;
}

/// Write-side of the parse cache.
pub trait CacheWriter: Send + Sync + std::fmt::Debug {
    /// Store an analysis outcome for `(blob_sha, analyzer_id)`. Idempotent: the first
    /// write wins.
    // r[impl cache.parsed-blobs.idempotent]
    // r[impl cache.parsed-blobs.facts-format]
    fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError>;

    // r[impl cache.resumable.commit-status]
    fn mark_commit_indexed(&self, sha: &[u8]) -> Result<(), CacheError>;
}

/// Opened handle on a `.repograph/index.db` SQLite database.
///
/// `Cache` implements both [`CacheReader`] and [`CacheWriter`]. Interior mutability lets
/// a single `Arc<Cache>` be shared by reads, writes, and future background fill tasks.
// r[impl arch.layers.cache]
// r[impl cache.backend.sqlite]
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
        sqlite::apply_pragmas(&conn, false)?;
        sqlite::apply_migrations(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        })
    }

    /// Open an in-memory cache. Used by tests only.
    pub fn open_in_memory() -> Result<Self, CacheError> {
        let conn = Connection::open_in_memory()?;
        sqlite::apply_pragmas(&conn, true)?;
        sqlite::apply_migrations(&conn)?;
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
        sqlite::register_analyzer_row(&conn, identity)
    }

    /// Enumerate every table in the database (tests/debugging).
    pub fn list_tables(&self) -> Result<Vec<String>, CacheError> {
        let conn = self.conn.lock().unwrap();
        sqlite::list_tables_row(&conn)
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
        sqlite::set_schema_version_row(&conn, v)
    }
}

impl CacheReader for Cache {
    fn read_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
    ) -> Result<Option<CachedFacts>, CacheError> {
        let conn = self.conn.lock().unwrap();
        sqlite::read_facts_row(&conn, blob_sha, analyzer_id)
    }

    fn is_commit_indexed(&self, sha: &[u8]) -> Result<bool, CacheError> {
        let conn = self.conn.lock().unwrap();
        sqlite::is_commit_indexed_row(&conn, sha)
    }

    fn schema_version(&self) -> Result<i64, CacheError> {
        let conn = self.conn.lock().unwrap();
        sqlite::schema_version_row(&conn)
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
        let conn = self.conn.lock().unwrap();
        sqlite::write_facts_row(&conn, blob_sha, analyzer_id, facts, parse_error)
    }

    fn mark_commit_indexed(&self, sha: &[u8]) -> Result<(), CacheError> {
        let conn = self.conn.lock().unwrap();
        sqlite::mark_commit_indexed_row(&conn, sha)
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
        sqlite::write_facts_row(&self.guard, blob_sha, analyzer_id, facts, parse_error)
    }

    pub fn mark_commit_indexed(&self, sha: &[u8]) -> Result<(), CacheError> {
        sqlite::mark_commit_indexed_row(&self.guard, sha)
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
