//! SQLite-specific cache internals.
//!
//! Bincode encoding of `Facts` and the raw SQL statements that read/write the persistent
//! tables live here. Callers should never have to know whether the backend is SQLite,
//! DuckDB, or something else — the public cache API (the [`CacheReader`] /
//! [`CacheWriter`] traits in [`super`]) exposes only typed values.
//!
//! [`CacheReader`]: super::CacheReader
//! [`CacheWriter`]: super::CacheWriter

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::analysis::Facts;

use super::{AnalyzerIdentity, CURRENT_SCHEMA_VERSION, CacheError, CachedFacts};

/// Encode `Facts` to bytes using the repograph-standard binary format (bincode).
///
/// Deliberately not `pub` — the trait surface talks in `Facts`, so the byte layout is an
/// implementation detail that may change with the backend.
pub(super) fn encode_facts(value: &Facts) -> Result<Vec<u8>, CacheError> {
    let config = bincode::config::standard();
    Ok(bincode::serde::encode_to_vec(value, config)?)
}

/// Decode a `Facts` from bytes produced by [`encode_facts`].
pub(super) fn decode_facts(bytes: &[u8]) -> Result<Facts, CacheError> {
    let config = bincode::config::standard();
    let (value, _len) = bincode::serde::decode_from_slice(bytes, config)?;
    Ok(value)
}

// r[impl cache.sqlite.pragmas]
pub(super) fn apply_pragmas(conn: &Connection, is_memory: bool) -> Result<(), CacheError> {
    if !is_memory {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "mmap_size", 64 * 1024 * 1024i64)?;
    Ok(())
}

// r[impl cache.schema.migrations-idempotent]
// r[impl cache.schema.migrations-on-open]
pub(super) fn apply_migrations(conn: &Connection) -> Result<(), CacheError> {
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
            1 => migration_0002_lazy_cache(&tx)?,
            other => unreachable!("no migration to reach version {other}"),
        }
        tx.execute("UPDATE _schema_version SET version = ?1", [step + 1])?;
    }

    tx.commit()?;
    Ok(())
}

fn migration_0001_initial(tx: &Transaction<'_>) -> Result<(), CacheError> {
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
        "#,
    )?;
    Ok(())
}

// r[impl cache.lazy.tree-listings-table]
// r[impl cache.lazy.commit-materialization-log]
// r[impl cache.open.eager-commit-dag]
fn migration_0002_lazy_cache(tx: &Transaction<'_>) -> Result<(), CacheError> {
    tx.execute_batch(
        r#"
        -- Eager commit DAG, populated the first time a repository is opened.
        CREATE TABLE commits (
            sha BLOB PRIMARY KEY,
            author_name TEXT NOT NULL,
            author_email TEXT NOT NULL,
            authored_ts INTEGER NOT NULL,
            committer_ts INTEGER NOT NULL,
            message_raw BLOB NOT NULL
        );

        CREATE TABLE commit_parents (
            sha BLOB NOT NULL,
            parent_sha BLOB NOT NULL,
            ordinal INTEGER NOT NULL,
            PRIMARY KEY (sha, parent_sha, ordinal)
        );

        CREATE INDEX idx_commit_parents_sha ON commit_parents(sha);

        -- Per-kind materialization tracker. Supersedes the coarse indexed_commits flag.
        CREATE TABLE commit_materialization (
            sha BLOB PRIMARY KEY,
            has_tree INTEGER NOT NULL DEFAULT 0,
            has_diff INTEGER NOT NULL DEFAULT 0,
            has_blob_coverage INTEGER NOT NULL DEFAULT 0,
            materialized_at INTEGER NOT NULL
        );

        -- Persisted tree listings. Keyed by (commit_sha, path); completeness is tracked
        -- separately via commit_materialization.has_tree.
        CREATE TABLE tree_listings (
            commit_sha BLOB NOT NULL,
            path TEXT NOT NULL,
            blob_sha BLOB NOT NULL,
            mode INTEGER NOT NULL,
            PRIMARY KEY (commit_sha, path)
        );

        -- Persisted per-commit diff records (against first parent, or "added" for roots).
        CREATE TABLE diff_records (
            from_sha BLOB NOT NULL,
            to_sha BLOB NOT NULL,
            path TEXT NOT NULL,
            old_path TEXT,
            kind INTEGER NOT NULL,
            added_lines INTEGER,
            removed_lines INTEGER,
            blob_sha BLOB,
            is_binary INTEGER NOT NULL,
            PRIMARY KEY (from_sha, to_sha, path)
        );

        CREATE INDEX idx_diff_records_to_sha ON diff_records(to_sha);

        -- indexed_commits is superseded by commit_materialization.has_blob_coverage.
        DROP TABLE indexed_commits;
        "#,
    )?;
    Ok(())
}

/// Row-level write helper shared by loose writes and batched writes.
pub(super) fn write_facts_row(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
    facts: &Facts,
    parse_error: Option<&str>,
) -> Result<(), CacheError> {
    let bytes = if parse_error.is_some() {
        Vec::new()
    } else {
        encode_facts(facts)?
    };
    conn.execute(
        "INSERT OR IGNORE INTO parsed_blobs (blob_sha, analyzer_id, facts, parse_error) VALUES (?1, ?2, ?3, ?4)",
        params![blob_sha, analyzer_id, bytes, parse_error],
    )?;
    Ok(())
}

pub(super) fn read_facts_row(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Option<CachedFacts>, CacheError> {
    let row = conn
        .query_row(
            "SELECT facts, parse_error FROM parsed_blobs WHERE blob_sha = ?1 AND analyzer_id = ?2",
            params![blob_sha, analyzer_id],
            |r| {
                let facts: Vec<u8> = r.get(0)?;
                let parse_error: Option<String> = r.get(1)?;
                Ok((facts, parse_error))
            },
        )
        .optional()?;
    let Some((bytes, parse_error)) = row else {
        return Ok(None);
    };
    if let Some(err) = parse_error {
        return Ok(Some(CachedFacts::Failed { diagnostic: err }));
    }
    let facts = decode_facts(&bytes)?;
    Ok(Some(CachedFacts::Parsed(facts)))
}

pub(super) fn register_analyzer_row(
    conn: &Connection,
    identity: &AnalyzerIdentity,
) -> Result<i64, CacheError> {
    conn.execute(
        "INSERT OR IGNORE INTO analyzers (language, parser_name, parser_version, facts_format_version) VALUES (?1, ?2, ?3, ?4)",
        params![
            identity.language,
            identity.parser_name,
            identity.parser_version,
            identity.facts_format_version
        ],
    )?;
    let id: i64 = conn.query_row(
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

pub(super) fn schema_version_row(conn: &Connection) -> Result<i64, CacheError> {
    let v: i64 = conn.query_row("SELECT version FROM _schema_version LIMIT 1", [], |r| {
        r.get(0)
    })?;
    Ok(v)
}

pub(super) fn list_tables_row(conn: &Connection) -> Result<Vec<String>, CacheError> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(names)
}

pub(super) fn set_schema_version_row(conn: &Connection, v: i64) -> Result<(), CacheError> {
    conn.execute("UPDATE _schema_version SET version = ?1", [v])?;
    Ok(())
}

// -- Commit DAG -------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct CommitRow {
    pub sha: Vec<u8>,
    pub author_name: String,
    pub author_email: String,
    pub authored_ts: i64,
    pub committer_ts: i64,
    pub message_raw: Vec<u8>,
}

// r[impl cache.open.eager-commit-dag]
pub(super) fn upsert_commit_row(
    conn: &Connection,
    row: &CommitRow,
    parents: &[Vec<u8>],
) -> Result<(), CacheError> {
    conn.execute(
        "INSERT OR IGNORE INTO commits (sha, author_name, author_email, authored_ts, committer_ts, message_raw) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            row.sha,
            row.author_name,
            row.author_email,
            row.authored_ts,
            row.committer_ts,
            row.message_raw,
        ],
    )?;
    for (i, parent) in parents.iter().enumerate() {
        conn.execute(
            "INSERT OR IGNORE INTO commit_parents (sha, parent_sha, ordinal) VALUES (?1, ?2, ?3)",
            params![row.sha, parent, i as i64],
        )?;
    }
    Ok(())
}

pub(super) fn commit_row(conn: &Connection, sha: &[u8]) -> Result<Option<CommitRow>, CacheError> {
    let row = conn
        .query_row(
            "SELECT sha, author_name, author_email, authored_ts, committer_ts, message_raw FROM commits WHERE sha = ?1",
            params![sha],
            |r| {
                Ok(CommitRow {
                    sha: r.get(0)?,
                    author_name: r.get(1)?,
                    author_email: r.get(2)?,
                    authored_ts: r.get(3)?,
                    committer_ts: r.get(4)?,
                    message_raw: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

pub(super) fn commit_parents_row(
    conn: &Connection,
    sha: &[u8],
) -> Result<Vec<Vec<u8>>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT parent_sha FROM commit_parents WHERE sha = ?1 ORDER BY ordinal",
    )?;
    let parents: Vec<Vec<u8>> = stmt
        .query_map(params![sha], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<Result<_, _>>()?;
    Ok(parents)
}

// -- Commit materialization log --------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MaterializationKind {
    Tree,
    Diff,
    BlobCoverage,
}

// r[impl cache.lazy.commit-materialization-log]
pub(super) fn set_materialization_flag(
    conn: &Connection,
    sha: &[u8],
    kind: MaterializationKind,
) -> Result<(), CacheError> {
    conn.execute(
        "INSERT INTO commit_materialization (sha, has_tree, has_diff, has_blob_coverage, materialized_at) VALUES (?1, 0, 0, 0, strftime('%s','now')) ON CONFLICT(sha) DO NOTHING",
        params![sha],
    )?;
    let col = match kind {
        MaterializationKind::Tree => "has_tree",
        MaterializationKind::Diff => "has_diff",
        MaterializationKind::BlobCoverage => "has_blob_coverage",
    };
    let sql = format!(
        "UPDATE commit_materialization SET {col} = 1, materialized_at = strftime('%s','now') WHERE sha = ?1"
    );
    conn.execute(&sql, params![sha])?;
    Ok(())
}

pub(super) fn materialization_flag(
    conn: &Connection,
    sha: &[u8],
    kind: MaterializationKind,
) -> Result<bool, CacheError> {
    let col = match kind {
        MaterializationKind::Tree => "has_tree",
        MaterializationKind::Diff => "has_diff",
        MaterializationKind::BlobCoverage => "has_blob_coverage",
    };
    let sql = format!("SELECT {col} FROM commit_materialization WHERE sha = ?1");
    let v: Option<i64> = conn
        .query_row(&sql, params![sha], |r| r.get(0))
        .optional()?;
    Ok(v.unwrap_or(0) != 0)
}

// -- Tree listings ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct TreeListingRow {
    pub path: String,
    pub blob_sha: Vec<u8>,
    pub mode: i64,
}

// r[impl cache.lazy.tree-listings-table]
pub(super) fn upsert_tree_row(
    conn: &Connection,
    commit_sha: &[u8],
    row: &TreeListingRow,
) -> Result<(), CacheError> {
    conn.execute(
        "INSERT OR IGNORE INTO tree_listings (commit_sha, path, blob_sha, mode) VALUES (?1, ?2, ?3, ?4)",
        params![commit_sha, row.path, row.blob_sha, row.mode],
    )?;
    Ok(())
}

pub(super) fn tree_rows(
    conn: &Connection,
    commit_sha: &[u8],
) -> Result<Vec<TreeListingRow>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT path, blob_sha, mode FROM tree_listings WHERE commit_sha = ?1 ORDER BY path",
    )?;
    let rows: Vec<TreeListingRow> = stmt
        .query_map(params![commit_sha], |r| {
            Ok(TreeListingRow {
                path: r.get(0)?,
                blob_sha: r.get(1)?,
                mode: r.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

// -- Diff records -----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct DiffRecordRow {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: i64,
    pub added_lines: Option<i64>,
    pub removed_lines: Option<i64>,
    pub blob_sha: Option<Vec<u8>>,
    pub is_binary: bool,
}

pub(super) fn upsert_diff_row(
    conn: &Connection,
    from_sha: Option<&[u8]>,
    to_sha: &[u8],
    row: &DiffRecordRow,
) -> Result<(), CacheError> {
    // The `from_sha` column is NOT NULL in the DDL; use an empty blob as a sentinel for
    // "no parent" (initial commit). Reads translate back.
    let empty = [0u8; 0];
    let from_bytes: &[u8] = from_sha.unwrap_or(&empty);
    conn.execute(
        "INSERT OR IGNORE INTO diff_records (from_sha, to_sha, path, old_path, kind, added_lines, removed_lines, blob_sha, is_binary) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            from_bytes,
            to_sha,
            row.path,
            row.old_path,
            row.kind,
            row.added_lines,
            row.removed_lines,
            row.blob_sha,
            row.is_binary as i64,
        ],
    )?;
    Ok(())
}

pub(super) fn diff_rows(
    conn: &Connection,
    from_sha: Option<&[u8]>,
    to_sha: &[u8],
) -> Result<Vec<DiffRecordRow>, CacheError> {
    let empty = [0u8; 0];
    let from_bytes: &[u8] = from_sha.unwrap_or(&empty);
    let mut stmt = conn.prepare(
        "SELECT path, old_path, kind, added_lines, removed_lines, blob_sha, is_binary FROM diff_records WHERE from_sha = ?1 AND to_sha = ?2 ORDER BY path",
    )?;
    let rows: Vec<DiffRecordRow> = stmt
        .query_map(params![from_bytes, to_sha], |r| {
            Ok(DiffRecordRow {
                path: r.get(0)?,
                old_path: r.get(1)?,
                kind: r.get(2)?,
                added_lines: r.get(3)?,
                removed_lines: r.get(4)?,
                blob_sha: r.get(5)?,
                is_binary: r.get::<_, i64>(6)? != 0,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}
