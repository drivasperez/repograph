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

pub(super) fn mark_commit_indexed_row(
    conn: &Connection,
    sha: &[u8],
) -> Result<(), CacheError> {
    conn.execute(
        "INSERT OR REPLACE INTO indexed_commits (sha, indexed_at) VALUES (?1, strftime('%s','now'))",
        params![sha],
    )?;
    Ok(())
}

pub(super) fn is_commit_indexed_row(conn: &Connection, sha: &[u8]) -> Result<bool, CacheError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM indexed_commits WHERE sha = ?1",
            params![sha],
            |r| r.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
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
