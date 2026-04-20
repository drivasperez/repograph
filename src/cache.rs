//! Persistent SQLite index.
//!
//! The cache stores three kinds of data:
//!
//! - Content-addressed parse facts (`parsed_blobs`, keyed by `(blob_sha, analyzer_id)`).
//! - Per-commit indexing checkpoints (`indexed_commits`) for resumable indexing.
//! - The `analyzers` table maps an `analyzer_id` to the analyzer's identity
//!   (language, version, facts_format_version) so cached parse entries are self-describing.
//!
//! Schema migrations live here and are applied automatically on open. Opening a database
//! newer than the library version is an error; repograph never silently downgrades.
//!
//! Requirements covered: `arch.layers.cache`, `cache.backend.sqlite`, `cache.sqlite.pragmas`,
//! `cache.schema.*`, `cache.parsed-blobs.*`, `cache.resumable.*`.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

/// Schema version the library knows how to open. Opening a db with a higher version is
/// an error (see [`cache.schema.migrations-on-open`]).
// r[impl cache.schema.version-table]
pub const CURRENT_SCHEMA_VERSION: i64 = 1;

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
/// row in `analyzers` and a fresh set of `parsed_blobs` entries.
// r[impl cache.parsed-blobs.facts-format]
// r[impl analysis.parser.version-recorded]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalyzerIdentity {
    pub language: String,
    pub parser_name: String,
    pub parser_version: String,
    pub facts_format_version: i64,
}

/// Opened handle on a `.repograph/index.db` SQLite database.
// r[impl arch.layers.cache]
// r[impl cache.backend.sqlite]
#[derive(Debug)]
pub struct Cache {
    conn: Connection,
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
        Self::apply_pragmas(&conn, false)?;
        Self::apply_migrations(&conn)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// Open an in-memory cache. Used by tests only.
    pub fn open_in_memory() -> Result<Self, CacheError> {
        let conn = Connection::open_in_memory()?;
        Self::apply_pragmas(&conn, true)?;
        Self::apply_migrations(&conn)?;
        Ok(Self {
            conn,
            path: PathBuf::from(":memory:"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    // r[impl cache.sqlite.pragmas]
    fn apply_pragmas(conn: &Connection, is_memory: bool) -> Result<(), CacheError> {
        // WAL is not meaningful for :memory: databases.
        if !is_memory {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Default mmap size: 64 MiB. Real indexing runs should tune per db size; see
        // the note on `r[cache.sqlite.pragmas]` for the measured sweet spot on `ghg`.
        conn.pragma_update(None, "mmap_size", 64 * 1024 * 1024i64)?;
        Ok(())
    }

    // r[impl cache.schema.migrations-idempotent]
    // r[impl cache.schema.migrations-on-open]
    fn apply_migrations(conn: &Connection) -> Result<(), CacheError> {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS _schema_version (
                version INTEGER NOT NULL
            );
            "#,
        )?;

        let current: Option<i64> = tx
            .query_row("SELECT version FROM _schema_version LIMIT 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?;

        let current = match current {
            Some(v) => v,
            None => {
                tx.execute("INSERT INTO _schema_version (version) VALUES (0)", [])?;
                0
            }
        };

        if current > CURRENT_SCHEMA_VERSION {
            return Err(CacheError::SchemaTooNew {
                found: current,
                supported: CURRENT_SCHEMA_VERSION,
            });
        }

        for step in current..CURRENT_SCHEMA_VERSION {
            match step {
                0 => migration_0001_initial(&tx)?,
                other => unreachable!("no migration to reach version {other}"),
            }
            tx.execute("UPDATE _schema_version SET version = ?1", [step + 1])?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Reserve (or fetch) the `analyzer_id` for a given analyzer identity. This is the
    /// foreign key that `parsed_blobs.analyzer_id` references.
    pub fn register_analyzer(&self, identity: &AnalyzerIdentity) -> Result<i64, CacheError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO analyzers (language, parser_name, parser_version, facts_format_version) VALUES (?1, ?2, ?3, ?4)",
            params![
                identity.language,
                identity.parser_name,
                identity.parser_version,
                identity.facts_format_version
            ],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM analyzers WHERE language = ?1 AND parser_name = ?2 AND parser_version = ?3 AND facts_format_version = ?4",
            params![
                identity.language,
                identity.parser_name,
                identity.parser_version,
                identity.facts_format_version
            ],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Write a parse result for `(blob_sha, analyzer_id)`. Subsequent writes with the same
    /// key are no-ops.
    // r[impl cache.parsed-blobs.idempotent]
    // r[impl cache.parsed-blobs.facts-format]
    pub fn put_parsed_blob(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &[u8],
        parse_error: Option<&str>,
    ) -> Result<(), CacheError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO parsed_blobs (blob_sha, analyzer_id, facts, parse_error) VALUES (?1, ?2, ?3, ?4)",
            params![blob_sha, analyzer_id, facts, parse_error],
        )?;
        Ok(())
    }

    /// Fetch a cached parse result if present.
    // r[impl cache.parsed-blobs.table]
    pub fn get_parsed_blob(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
    ) -> Result<Option<ParsedBlob>, CacheError> {
        let row = self
            .conn
            .query_row(
                "SELECT facts, parse_error FROM parsed_blobs WHERE blob_sha = ?1 AND analyzer_id = ?2",
                params![blob_sha, analyzer_id],
                |r| {
                    let facts: Vec<u8> = r.get(0)?;
                    let parse_error: Option<String> = r.get(1)?;
                    Ok(ParsedBlob { facts, parse_error })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Return a cached parse result if present; otherwise call `compute` and cache the
    /// result. The closure is only invoked on cache miss.
    // r[impl cache.parsed-blobs.idempotent]
    pub fn get_or_compute<F>(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        compute: F,
    ) -> Result<ParsedBlob, CacheError>
    where
        F: FnOnce() -> Result<(Vec<u8>, Option<String>), CacheError>,
    {
        if let Some(hit) = self.get_parsed_blob(blob_sha, analyzer_id)? {
            return Ok(hit);
        }
        let (facts, parse_error) = compute()?;
        self.put_parsed_blob(blob_sha, analyzer_id, &facts, parse_error.as_deref())?;
        Ok(ParsedBlob {
            facts,
            parse_error,
        })
    }

    /// Mark a commit as fully indexed. Callers on a real indexing run should use
    /// [`Self::begin_batch`] so the mark lands in the same transaction as the blob writes.
    // r[impl cache.resumable.commit-status]
    pub fn mark_commit_indexed(&self, sha: &[u8]) -> Result<(), CacheError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO indexed_commits (sha, indexed_at) VALUES (?1, strftime('%s','now'))",
            params![sha],
        )?;
        Ok(())
    }

    pub fn is_commit_indexed(&self, sha: &[u8]) -> Result<bool, CacheError> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM indexed_commits WHERE sha = ?1",
                params![sha],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    /// Begin a batch transaction. Callers MUST write parse rows and then call
    /// `mark_commit_indexed` inside the same transaction to preserve the
    /// "no-partial-rows" invariant.
    // r[impl cache.resumable.checkpoints]
    // r[impl cache.resumable.no-partial-rows]
    pub fn begin_batch(&mut self) -> Result<IndexTransaction<'_>, CacheError> {
        let tx = self.conn.transaction()?;
        Ok(IndexTransaction { tx })
    }

    #[cfg(test)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Currently-installed schema version. Exposed so integration tests and tooling can
    /// introspect the db without reaching into the rusqlite `Connection` directly.
    // r[impl cache.schema.version-table]
    pub fn schema_version(&self) -> Result<i64, CacheError> {
        let v: i64 = self
            .conn
            .query_row("SELECT version FROM _schema_version LIMIT 1", [], |r| {
                r.get(0)
            })?;
        Ok(v)
    }

    /// Enumerate every table in the database (for tests/debugging).
    pub fn list_tables(&self) -> Result<Vec<String>, CacheError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        Ok(names)
    }

    /// Force the recorded schema version to `v`. Test-only: used to simulate a
    /// "future schema" database opened by an older library.
    #[doc(hidden)]
    pub fn __set_schema_version(&self, v: i64) -> Result<(), CacheError> {
        self.conn
            .execute("UPDATE _schema_version SET version = ?1", [v])?;
        Ok(())
    }
}

/// A parse-cache hit. `facts` is the binary-encoded fact set; `parse_error` is `Some` iff
/// the analyzer reported a parse failure for this blob.
#[derive(Debug, Clone)]
pub struct ParsedBlob {
    pub facts: Vec<u8>,
    pub parse_error: Option<String>,
}

/// Scope the blob writes and `mark_commit_indexed` call for one commit inside a
/// transaction — SQLite's atomicity then enforces the "no partial rows" invariant.
// r[impl cache.resumable.checkpoints]
// r[impl cache.resumable.no-partial-rows]
pub struct IndexTransaction<'c> {
    tx: rusqlite::Transaction<'c>,
}

impl IndexTransaction<'_> {
    pub fn put_parsed_blob(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &[u8],
        parse_error: Option<&str>,
    ) -> Result<(), CacheError> {
        self.tx.execute(
            "INSERT OR IGNORE INTO parsed_blobs (blob_sha, analyzer_id, facts, parse_error) VALUES (?1, ?2, ?3, ?4)",
            params![blob_sha, analyzer_id, facts, parse_error],
        )?;
        Ok(())
    }

    pub fn mark_commit_indexed(&self, sha: &[u8]) -> Result<(), CacheError> {
        self.tx.execute(
            "INSERT OR REPLACE INTO indexed_commits (sha, indexed_at) VALUES (?1, strftime('%s','now'))",
            params![sha],
        )?;
        Ok(())
    }

    pub fn commit(self) -> Result<(), CacheError> {
        self.tx.commit()?;
        Ok(())
    }

    pub fn rollback(self) -> Result<(), CacheError> {
        self.tx.rollback()?;
        Ok(())
    }
}

/// Binary-format version of a `Facts` blob. Bump when the encoded layout changes in a
/// way old cache entries can no longer be read as new facts. Paired with `parser_version`
/// in the analyzer row.
pub const FACTS_FORMAT_VERSION: i64 = 1;

/// Encode any `serde::Serialize` with the repograph-standard binary format (bincode).
// r[impl cache.parsed-blobs.facts-format]
pub fn encode_facts<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, CacheError> {
    let config = bincode::config::standard();
    Ok(bincode::serde::encode_to_vec(value, config)?)
}

/// Decode a binary-format fact blob produced by [`encode_facts`].
pub fn decode_facts<T: for<'de> serde::Deserialize<'de>>(bytes: &[u8]) -> Result<T, CacheError> {
    let config = bincode::config::standard();
    let (value, _len) = bincode::serde::decode_from_slice(bytes, config)?;
    Ok(value)
}

fn migration_0001_initial(tx: &rusqlite::Transaction<'_>) -> Result<(), CacheError> {
    tx.execute_batch(
        r#"
        CREATE TABLE analyzers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            language TEXT NOT NULL,
            parser_name TEXT NOT NULL,
            parser_version TEXT NOT NULL,
            facts_format_version INTEGER NOT NULL,
            UNIQUE(language, parser_name, parser_version, facts_format_version)
        );

        CREATE TABLE parsed_blobs (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL REFERENCES analyzers(id),
            facts BLOB NOT NULL,
            parse_error TEXT,
            PRIMARY KEY (blob_sha, analyzer_id)
        );

        CREATE TABLE indexed_commits (
            sha BLOB PRIMARY KEY,
            indexed_at INTEGER NOT NULL
        );

        CREATE TABLE file_changes (
            from_sha BLOB NOT NULL,
            to_sha BLOB NOT NULL,
            kind TEXT NOT NULL,
            path TEXT NOT NULL,
            old_path TEXT,
            added_lines INTEGER,
            removed_lines INTEGER,
            blob_sha BLOB,
            is_binary INTEGER NOT NULL,
            PRIMARY KEY (from_sha, to_sha, path)
        );
        "#,
    )?;
    Ok(())
}
