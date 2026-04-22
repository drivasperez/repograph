//! DuckDB-specific cache internals.
//!
//! The raw SQL statements that read/write the persistent tables live here. Callers
//! should never have to know whether the backend is DuckDB, SQLite, or something else —
//! the public cache API (the [`CacheReader`] / [`CacheWriter`] traits in [`super`])
//! exposes only typed values.
//!
//! [`CacheReader`]: super::CacheReader
//! [`CacheWriter`]: super::CacheWriter

use std::collections::HashMap;

use duckdb::{Connection, OptionalExt, Transaction, params, params_from_iter};

use crate::analysis::{
    ArrowFunctionDecl, CallArgKind, CallArgRecord, CallKindHint, CallSiteRecord, ClassDecl,
    EnumDecl, Export, ExportKind, Facts, FunctionDecl, Import, InterfaceDecl, Loc, Method,
    MethodKind, NamedImport, ReExportSpecifier, TypeAliasDecl,
};

use super::{
    AnalyzerIdentity, CURRENT_SCHEMA_VERSION, CacheError, CachedFacts, RowSet, SqlRow, SqlValue,
};

// r[impl cache.duckdb.settings]
pub(super) fn apply_pragmas(conn: &Connection, _is_memory: bool) -> Result<(), CacheError> {
    // DuckDB's defaults are reasonable for our single-process analytical workload; we
    // set `threads` relative to the host so concurrent queries see real parallelism.
    let threads = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(4);
    conn.execute_batch(&format!("SET threads TO {threads}"))?;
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
            2 => migration_0003_normalized_facts(&tx)?,
            3 => migration_0004_call_site_arg_literal(&tx)?,
            4 => migration_0005_import_default_namespace_locals(&tx)?,
            5 => migration_0006_call_arg_tree(&tx)?,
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
        CREATE SEQUENCE analyzers_id_seq START 1;

        CREATE TABLE analyzers (
            id INTEGER PRIMARY KEY DEFAULT nextval('analyzers_id_seq'),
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

// r[impl cache.facts.normalized]
// r[impl cache.blob-analyses.table]
// r[impl cache.facts.function-decls-table]
// r[impl cache.facts.arrow-functions-table]
// r[impl cache.facts.class-decls-table]
// r[impl cache.facts.methods-table]
// r[impl cache.facts.interfaces-table]
// r[impl cache.facts.type-aliases-table]
// r[impl cache.facts.enums-table]
// r[impl cache.facts.imports-table]
// r[impl cache.facts.named-imports-table]
// r[impl cache.facts.exports-table]
// r[impl cache.facts.call-sites-table]
fn migration_0003_normalized_facts(tx: &Transaction<'_>) -> Result<(), CacheError> {
    tx.execute_batch(
        r#"
        -- Header row per analyzed blob.
        CREATE TABLE blob_analyses (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL REFERENCES analyzers(id),
            parse_status TEXT NOT NULL,
            language TEXT,
            total_lines INTEGER NOT NULL,
            blank_lines INTEGER NOT NULL,
            parse_error TEXT,
            analyzed_at INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id)
        );

        CREATE TABLE function_decls (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT,
            is_exported INTEGER NOT NULL,
            is_async INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE arrow_function_decls (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            binding_name TEXT,
            is_exported INTEGER NOT NULL,
            is_async INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE class_decls (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT,
            is_exported INTEGER NOT NULL,
            ctor_count INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE methods (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            class_ordinal INTEGER NOT NULL,
            method_ordinal INTEGER NOT NULL,
            name TEXT NOT NULL,
            is_static INTEGER NOT NULL,
            kind INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, class_ordinal, method_ordinal)
        );

        CREATE TABLE interface_decls (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT NOT NULL,
            is_exported INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE type_alias_decls (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT NOT NULL,
            is_exported INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE enum_decls (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT NOT NULL,
            is_exported INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE imports (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            specifier TEXT NOT NULL,
            is_type_only INTEGER NOT NULL,
            has_default INTEGER NOT NULL,
            has_namespace INTEGER NOT NULL,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        CREATE TABLE named_imports (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            import_ordinal INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            local_name TEXT NOT NULL,
            imported_name TEXT NOT NULL,
            is_type_only INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, import_ordinal, ordinal)
        );

        CREATE TABLE exports (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            kind_code INTEGER NOT NULL,
            primary_name TEXT,
            source_specifier TEXT,
            alias TEXT,
            loc_start_byte INTEGER NOT NULL,
            loc_end_byte INTEGER NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        -- Child rows for ExportKind::Named.names and ReExportNamed.specifiers.
        CREATE TABLE export_names (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            export_ordinal INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            name TEXT NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, export_ordinal, ordinal)
        );

        CREATE TABLE export_re_export_specifiers (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            export_ordinal INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            local TEXT NOT NULL,
            exported TEXT NOT NULL,
            is_type_only INTEGER NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, export_ordinal, ordinal)
        );

        -- Call-site table reserved now; population is Phase C work.
        CREATE TABLE call_sites (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            caller_ordinal TEXT,
            receiver_syntax TEXT,
            method_name TEXT NOT NULL,
            line INTEGER NOT NULL,
            col INTEGER NOT NULL,
            call_kind_hint TEXT NOT NULL,
            PRIMARY KEY (blob_sha, analyzer_id, ordinal)
        );

        -- Drop the blob-encoded parsed_blobs table now that facts live in typed tables.
        DROP TABLE parsed_blobs;
        "#,
    )?;
    Ok(())
}

// r[impl analysis.facts.call-sites]
//
// Adds a per-argument child table `call_site_args`. One row per positional argument
// on every call-site, carrying a kind discriminator + the literal value when the arg
// is a simple literal or identifier. Unblocks keyed-call queries (permissions, feature
// flags, logger tags) and multi-arg patterns (`permissions.check(user, "delete")`)
// without a second parser pass.
fn migration_0004_call_site_arg_literal(tx: &Transaction<'_>) -> Result<(), CacheError> {
    tx.execute_batch(
        r#"
        CREATE TABLE call_site_args (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            call_site_ordinal INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            kind TEXT NOT NULL,
            literal_value TEXT,
            PRIMARY KEY (blob_sha, analyzer_id, call_site_ordinal, ordinal)
        );
        "#,
    )?;
    Ok(())
}

// r[impl callgraph.resolver.cross-file]
//
// Extends the `imports` table with the local-binding columns the default / namespace
// resolver paths need. Paired with `FACTS_FORMAT_VERSION = 2`, so any cached row from
// a v1 analyzer is re-parsed into v2 rows — no in-place migration of blob facts.
fn migration_0005_import_default_namespace_locals(
    tx: &Transaction<'_>,
) -> Result<(), CacheError> {
    tx.execute_batch(
        r#"
        ALTER TABLE imports ADD COLUMN default_local TEXT;
        ALTER TABLE imports ADD COLUMN namespace_local TEXT;
        "#,
    )?;
    Ok(())
}

// r[impl analysis.facts.call-sites]
//
// Replaces the flat `call_site_args` layout with a parent-pointer tree so nested
// object / array arguments are recoverable. Paired with `FACTS_FORMAT_VERSION = 3`
// — old v2 rows belong to a stale analyzer id and will never be consulted; dropping
// the table is cheaper than ALTER + backfill.
fn migration_0006_call_arg_tree(tx: &Transaction<'_>) -> Result<(), CacheError> {
    tx.execute_batch(
        r#"
        DROP TABLE IF EXISTS call_site_args;
        CREATE TABLE call_site_args (
            blob_sha BLOB NOT NULL,
            analyzer_id INTEGER NOT NULL,
            call_site_ordinal INTEGER NOT NULL,
            node_ordinal INTEGER NOT NULL,
            parent_node_ordinal INTEGER,
            position_in_parent INTEGER NOT NULL,
            key_name TEXT,
            kind TEXT NOT NULL,
            literal_value TEXT,
            PRIMARY KEY (blob_sha, analyzer_id, call_site_ordinal, node_ordinal)
        );
        "#,
    )?;
    Ok(())
}

/// Write `facts` (or just the parse-error stamp) fanned out across every normalized fact
/// table. Caller must hold a transaction around this call so the rows land atomically.
// r[impl cache.facts.normalized]
// r[impl cache.lazy.idempotent]
pub(super) fn write_facts_row(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
    facts: &Facts,
    parse_error: Option<&str>,
) -> Result<(), CacheError> {
    let parse_status = if parse_error.is_some() { "failed" } else { "ok" };
    let already: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM blob_analyses WHERE blob_sha = ?1 AND analyzer_id = ?2",
            params![blob_sha, analyzer_id],
            |r| r.get(0),
        )
        .optional()?;
    if already.is_some() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO blob_analyses (blob_sha, analyzer_id, parse_status, language, total_lines, blank_lines, parse_error, analyzed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, CAST(epoch(current_timestamp) AS BIGINT))",
        params![
            blob_sha,
            analyzer_id,
            parse_status,
            Option::<&str>::None,
            facts.total_lines as i64,
            facts.blank_lines as i64,
            parse_error,
        ],
    )?;
    if parse_error.is_some() {
        return Ok(());
    }
    for (i, decl) in facts.function_decls.iter().enumerate() {
        conn.execute(
            "INSERT INTO function_decls (blob_sha, analyzer_id, ordinal, name, is_exported, is_async, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                blob_sha,
                analyzer_id,
                i as i64,
                decl.name,
                decl.is_exported as i64,
                decl.is_async as i64,
                decl.loc.start_byte as i64,
                decl.loc.end_byte as i64,
                decl.loc.start_line as i64,
                decl.loc.end_line as i64,
            ],
        )?;
    }
    for (i, decl) in facts.arrow_functions.iter().enumerate() {
        conn.execute(
            "INSERT INTO arrow_function_decls (blob_sha, analyzer_id, ordinal, binding_name, is_exported, is_async, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                blob_sha,
                analyzer_id,
                i as i64,
                decl.binding_name,
                decl.is_exported as i64,
                decl.is_async as i64,
                decl.loc.start_byte as i64,
                decl.loc.end_byte as i64,
                decl.loc.start_line as i64,
                decl.loc.end_line as i64,
            ],
        )?;
    }
    for (ci, cls) in facts.class_decls.iter().enumerate() {
        conn.execute(
            "INSERT INTO class_decls (blob_sha, analyzer_id, ordinal, name, is_exported, ctor_count, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                blob_sha,
                analyzer_id,
                ci as i64,
                cls.name,
                cls.is_exported as i64,
                cls.ctor_count as i64,
                cls.loc.start_byte as i64,
                cls.loc.end_byte as i64,
                cls.loc.start_line as i64,
                cls.loc.end_line as i64,
            ],
        )?;
        for (mi, m) in cls.methods.iter().enumerate() {
            conn.execute(
                "INSERT INTO methods (blob_sha, analyzer_id, class_ordinal, method_ordinal, name, is_static, kind, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    blob_sha,
                    analyzer_id,
                    ci as i64,
                    mi as i64,
                    m.name,
                    m.is_static as i64,
                    method_kind_to_code(m.kind) as i64,
                    m.loc.start_byte as i64,
                    m.loc.end_byte as i64,
                    m.loc.start_line as i64,
                    m.loc.end_line as i64,
                ],
            )?;
        }
    }
    for (i, decl) in facts.interface_decls.iter().enumerate() {
        conn.execute(
            "INSERT INTO interface_decls (blob_sha, analyzer_id, ordinal, name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                blob_sha,
                analyzer_id,
                i as i64,
                decl.name,
                decl.is_exported as i64,
                decl.loc.start_byte as i64,
                decl.loc.end_byte as i64,
                decl.loc.start_line as i64,
                decl.loc.end_line as i64,
            ],
        )?;
    }
    for (i, decl) in facts.type_alias_decls.iter().enumerate() {
        conn.execute(
            "INSERT INTO type_alias_decls (blob_sha, analyzer_id, ordinal, name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                blob_sha,
                analyzer_id,
                i as i64,
                decl.name,
                decl.is_exported as i64,
                decl.loc.start_byte as i64,
                decl.loc.end_byte as i64,
                decl.loc.start_line as i64,
                decl.loc.end_line as i64,
            ],
        )?;
    }
    for (i, decl) in facts.enum_decls.iter().enumerate() {
        conn.execute(
            "INSERT INTO enum_decls (blob_sha, analyzer_id, ordinal, name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                blob_sha,
                analyzer_id,
                i as i64,
                decl.name,
                decl.is_exported as i64,
                decl.loc.start_byte as i64,
                decl.loc.end_byte as i64,
                decl.loc.start_line as i64,
                decl.loc.end_line as i64,
            ],
        )?;
    }
    for (ii, decl) in facts.imports.iter().enumerate() {
        conn.execute(
            "INSERT INTO imports (blob_sha, analyzer_id, ordinal, specifier, is_type_only, has_default, has_namespace, default_local, namespace_local, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                blob_sha,
                analyzer_id,
                ii as i64,
                decl.specifier,
                decl.is_type_only as i64,
                decl.has_default as i64,
                decl.has_namespace as i64,
                decl.default_local,
                decl.namespace_local,
                decl.loc.start_byte as i64,
                decl.loc.end_byte as i64,
                decl.loc.start_line as i64,
                decl.loc.end_line as i64,
            ],
        )?;
        for (ni, ni_item) in decl.named_imports.iter().enumerate() {
            conn.execute(
                "INSERT INTO named_imports (blob_sha, analyzer_id, import_ordinal, ordinal, local_name, imported_name, is_type_only) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    blob_sha,
                    analyzer_id,
                    ii as i64,
                    ni as i64,
                    ni_item.local,
                    ni_item.imported,
                    ni_item.is_type_only as i64,
                ],
            )?;
        }
    }
    for (ei, ex) in facts.exports.iter().enumerate() {
        let (kind_code, primary_name, source_specifier, alias) = export_kind_flatten(&ex.kind);
        conn.execute(
            "INSERT INTO exports (blob_sha, analyzer_id, ordinal, kind_code, primary_name, source_specifier, alias, loc_start_byte, loc_end_byte, start_line, end_line) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                blob_sha,
                analyzer_id,
                ei as i64,
                kind_code,
                primary_name,
                source_specifier,
                alias,
                ex.loc.start_byte as i64,
                ex.loc.end_byte as i64,
                ex.loc.start_line as i64,
                ex.loc.end_line as i64,
            ],
        )?;
        match &ex.kind {
            ExportKind::Named { names } => {
                for (i, n) in names.iter().enumerate() {
                    conn.execute(
                        "INSERT INTO export_names (blob_sha, analyzer_id, export_ordinal, ordinal, name) VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![blob_sha, analyzer_id, ei as i64, i as i64, n],
                    )?;
                }
            }
            ExportKind::ReExportNamed { specifiers, .. } => {
                for (i, s) in specifiers.iter().enumerate() {
                    conn.execute(
                        "INSERT INTO export_re_export_specifiers (blob_sha, analyzer_id, export_ordinal, ordinal, local, exported, is_type_only) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            blob_sha,
                            analyzer_id,
                            ei as i64,
                            i as i64,
                            s.local,
                            s.exported,
                            s.is_type_only as i64,
                        ],
                    )?;
                }
            }
            _ => {}
        }
    }
    for (i, call) in facts.call_sites.iter().enumerate() {
        conn.execute(
            "INSERT INTO call_sites (blob_sha, analyzer_id, ordinal, caller_ordinal, receiver_syntax, method_name, line, col, call_kind_hint) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                blob_sha,
                analyzer_id,
                i as i64,
                call.caller_ordinal,
                call.receiver_syntax,
                call.method_name,
                call.line as i64,
                call.column as i64,
                call_kind_hint_to_text(call.call_kind_hint),
            ],
        )?;
        for arg in &call.args {
            conn.execute(
                "INSERT INTO call_site_args (blob_sha, analyzer_id, call_site_ordinal, node_ordinal, parent_node_ordinal, position_in_parent, key_name, kind, literal_value) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    blob_sha,
                    analyzer_id,
                    i as i64,
                    arg.node_ordinal as i64,
                    arg.parent_node_ordinal.map(|v| v as i64),
                    arg.position_in_parent as i64,
                    arg.key_name,
                    call_arg_kind_to_text(arg.kind),
                    arg.literal_value,
                ],
            )?;
        }
    }
    Ok(())
}

// r[impl cache.facts.normalized]
pub(super) fn read_facts_row(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Option<CachedFacts>, CacheError> {
    let header = conn
        .query_row(
            "SELECT parse_status, total_lines, blank_lines, parse_error FROM blob_analyses WHERE blob_sha = ?1 AND analyzer_id = ?2",
            params![blob_sha, analyzer_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((status, total_lines, blank_lines, error)) = header else {
        return Ok(None);
    };
    if status != "ok" {
        return Ok(Some(CachedFacts::Failed {
            diagnostic: error.unwrap_or_default(),
        }));
    }
    let mut facts = Facts {
        total_lines: total_lines as u32,
        blank_lines: blank_lines as u32,
        ..Default::default()
    };
    facts.function_decls = read_function_decls(conn, blob_sha, analyzer_id)?;
    facts.arrow_functions = read_arrow_functions(conn, blob_sha, analyzer_id)?;
    facts.class_decls = read_class_decls(conn, blob_sha, analyzer_id)?;
    facts.interface_decls = read_interface_decls(conn, blob_sha, analyzer_id)?;
    facts.type_alias_decls = read_type_alias_decls(conn, blob_sha, analyzer_id)?;
    facts.enum_decls = read_enum_decls(conn, blob_sha, analyzer_id)?;
    facts.imports = read_imports(conn, blob_sha, analyzer_id)?;
    facts.exports = read_exports(conn, blob_sha, analyzer_id)?;
    facts.call_sites = read_call_sites(conn, blob_sha, analyzer_id)?;
    Ok(Some(CachedFacts::Parsed(facts)))
}

/// Batched `read_facts` — issues one SQL query per fact-kind table with
/// `WHERE blob_sha IN (?, ?, …) AND analyzer_id = ?`, demuxes into per-blob `Facts`.
/// Returns a map keyed by `blob_sha.to_vec()`; blobs with no `blob_analyses` row are
/// absent from the result.
// r[impl api.adapter.batching]
pub(super) fn read_facts_batch(
    conn: &Connection,
    blob_shas: &[&[u8]],
    analyzer_id: i64,
) -> Result<HashMap<Vec<u8>, CachedFacts>, CacheError> {
    if blob_shas.is_empty() {
        return Ok(HashMap::new());
    }
    // Headers.
    let sql_headers = format!(
        "SELECT blob_sha, parse_status, total_lines, blank_lines, parse_error FROM blob_analyses WHERE analyzer_id = ? AND blob_sha IN ({})",
        placeholders(blob_shas.len())
    );
    let mut stmt = conn.prepare(&sql_headers)?;
    let mut iter_params: Vec<duckdb::types::Value> = Vec::with_capacity(blob_shas.len() + 1);
    iter_params.push(duckdb::types::Value::BigInt(analyzer_id));
    for b in blob_shas {
        iter_params.push(duckdb::types::Value::Blob(b.to_vec()));
    }
    let mut headers: HashMap<Vec<u8>, (String, i64, i64, Option<String>)> = HashMap::new();
    {
        let mut rows = stmt.query(params_from_iter(iter_params))?;
        while let Some(row) = rows.next()? {
            headers.insert(
                row.get::<_, Vec<u8>>(0)?,
                (
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ),
            );
        }
    }
    if headers.is_empty() {
        return Ok(HashMap::new());
    }
    // Bucket the blobs: "ok" blobs need fact rows; failed blobs can go straight to the
    // result map.
    let mut out: HashMap<Vec<u8>, CachedFacts> = HashMap::with_capacity(headers.len());
    let mut ok_blobs: Vec<Vec<u8>> = Vec::new();
    let mut scaffolding: HashMap<Vec<u8>, Facts> = HashMap::new();
    for (blob, (status, total_lines, blank_lines, error)) in headers {
        if status != "ok" {
            out.insert(
                blob,
                CachedFacts::Failed {
                    diagnostic: error.unwrap_or_default(),
                },
            );
        } else {
            ok_blobs.push(blob.clone());
            scaffolding.insert(
                blob,
                Facts {
                    total_lines: total_lines as u32,
                    blank_lines: blank_lines as u32,
                    ..Default::default()
                },
            );
        }
    }
    if !ok_blobs.is_empty() {
        fill_function_decls(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_arrow_functions(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_class_decls_and_methods(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_interface_decls(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_type_alias_decls(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_enum_decls(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_imports_and_named(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_exports_and_children(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
        fill_call_sites(conn, &ok_blobs, analyzer_id, &mut scaffolding)?;
    }
    for (blob, facts) in scaffolding {
        out.insert(blob, CachedFacts::Parsed(facts));
    }
    Ok(out)
}

fn placeholders(n: usize) -> String {
    (0..n).map(|_| "?").collect::<Vec<_>>().join(",")
}

fn bind_for_batch(
    analyzer_id: i64,
    blobs: &[Vec<u8>],
) -> Vec<duckdb::types::Value> {
    let mut v: Vec<duckdb::types::Value> = Vec::with_capacity(blobs.len() + 1);
    v.push(duckdb::types::Value::BigInt(analyzer_id));
    for b in blobs {
        v.push(duckdb::types::Value::Blob(b.clone()));
    }
    v
}

fn fill_function_decls(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, name, is_exported, is_async, loc_start_byte, loc_end_byte, start_line, end_line FROM function_decls WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        if let Some(facts) = out.get_mut(&blob) {
            facts.function_decls.push(FunctionDecl {
                name: row.get::<_, Option<String>>(1)?,
                is_exported: row.get::<_, i64>(2)? != 0,
                is_async: row.get::<_, i64>(3)? != 0,
                loc: loc_from_row(row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?),
            });
        }
    }
    Ok(())
}

fn fill_arrow_functions(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, binding_name, is_exported, is_async, loc_start_byte, loc_end_byte, start_line, end_line FROM arrow_function_decls WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        if let Some(facts) = out.get_mut(&blob) {
            facts.arrow_functions.push(ArrowFunctionDecl {
                binding_name: row.get::<_, Option<String>>(1)?,
                is_exported: row.get::<_, i64>(2)? != 0,
                is_async: row.get::<_, i64>(3)? != 0,
                loc: loc_from_row(row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?),
            });
        }
    }
    Ok(())
}

fn fill_class_decls_and_methods(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    // Classes.
    let sql = format!(
        "SELECT blob_sha, ordinal, name, is_exported, ctor_count, loc_start_byte, loc_end_byte, start_line, end_line FROM class_decls WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    {
        let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            if let Some(facts) = out.get_mut(&blob) {
                facts.class_decls.push(ClassDecl {
                    name: row.get::<_, Option<String>>(2)?,
                    is_exported: row.get::<_, i64>(3)? != 0,
                    ctor_count: row.get::<_, i64>(4)? as u32,
                    loc: loc_from_row(row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?),
                    methods: Vec::new(),
                });
            }
        }
    }
    // Methods: one more query.
    let sql = format!(
        "SELECT blob_sha, class_ordinal, name, is_static, kind, loc_start_byte, loc_end_byte, start_line, end_line FROM methods WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, class_ordinal, method_ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        let class_ord = row.get::<_, i64>(1)? as usize;
        if let Some(facts) = out.get_mut(&blob)
            && let Some(cls) = facts.class_decls.get_mut(class_ord)
        {
            cls.methods.push(Method {
                name: row.get::<_, String>(2)?,
                is_static: row.get::<_, i64>(3)? != 0,
                kind: method_kind_from_code(row.get::<_, i64>(4)?),
                loc: loc_from_row(row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?),
            });
        }
    }
    Ok(())
}

fn fill_interface_decls(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line FROM interface_decls WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        if let Some(facts) = out.get_mut(&blob) {
            facts.interface_decls.push(InterfaceDecl {
                name: row.get::<_, String>(1)?,
                is_exported: row.get::<_, i64>(2)? != 0,
                loc: loc_from_row(row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?),
            });
        }
    }
    Ok(())
}

fn fill_type_alias_decls(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line FROM type_alias_decls WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        if let Some(facts) = out.get_mut(&blob) {
            facts.type_alias_decls.push(TypeAliasDecl {
                name: row.get::<_, String>(1)?,
                is_exported: row.get::<_, i64>(2)? != 0,
                loc: loc_from_row(row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?),
            });
        }
    }
    Ok(())
}

fn fill_enum_decls(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line FROM enum_decls WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        if let Some(facts) = out.get_mut(&blob) {
            facts.enum_decls.push(EnumDecl {
                name: row.get::<_, String>(1)?,
                is_exported: row.get::<_, i64>(2)? != 0,
                loc: loc_from_row(row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?),
            });
        }
    }
    Ok(())
}

fn fill_imports_and_named(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, ordinal, specifier, is_type_only, has_default, has_namespace, default_local, namespace_local, loc_start_byte, loc_end_byte, start_line, end_line FROM imports WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    {
        let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            if let Some(facts) = out.get_mut(&blob) {
                facts.imports.push(Import {
                    specifier: row.get::<_, String>(2)?,
                    is_type_only: row.get::<_, i64>(3)? != 0,
                    named_imports: Vec::new(),
                    has_default: row.get::<_, i64>(4)? != 0,
                    has_namespace: row.get::<_, i64>(5)? != 0,
                    default_local: row.get::<_, Option<String>>(6)?,
                    namespace_local: row.get::<_, Option<String>>(7)?,
                    loc: loc_from_row(row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?),
                });
            }
        }
    }
    let sql = format!(
        "SELECT blob_sha, import_ordinal, local_name, imported_name, is_type_only FROM named_imports WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, import_ordinal, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        let import_ord = row.get::<_, i64>(1)? as usize;
        if let Some(facts) = out.get_mut(&blob)
            && let Some(imp) = facts.imports.get_mut(import_ord)
        {
            imp.named_imports.push(NamedImport {
                local: row.get::<_, String>(2)?,
                imported: row.get::<_, String>(3)?,
                is_type_only: row.get::<_, i64>(4)? != 0,
            });
        }
    }
    Ok(())
}

fn fill_exports_and_children(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    // Exports.
    let sql = format!(
        "SELECT blob_sha, ordinal, kind_code, primary_name, source_specifier, alias, loc_start_byte, loc_end_byte, start_line, end_line FROM exports WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    // We need to track per-blob ordinal → export index so children can hydrate.
    let mut export_index: HashMap<(Vec<u8>, i64), (usize, i64)> = HashMap::new();
    {
        let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            let ordinal: i64 = row.get(1)?;
            let kind_code: i64 = row.get(2)?;
            let primary_name: Option<String> = row.get(3)?;
            let source_specifier: Option<String> = row.get(4)?;
            let alias: Option<String> = row.get(5)?;
            let loc = loc_from_row(row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?);
            if let Some(facts) = out.get_mut(&blob) {
                let kind = match kind_code {
                    1 => ExportKind::Default { name: primary_name },
                    2 => ExportKind::ReExportAll {
                        source: source_specifier.unwrap_or_default(),
                        alias,
                    },
                    3 => ExportKind::ReExportNamed {
                        source: source_specifier.unwrap_or_default(),
                        specifiers: Vec::new(),
                    },
                    4 => ExportKind::TypeScriptAssignment,
                    5 => ExportKind::TypeScriptNamespace {
                        name: primary_name.unwrap_or_default(),
                    },
                    _ => ExportKind::Named { names: Vec::new() },
                };
                let idx = facts.exports.len();
                facts.exports.push(Export { kind, loc });
                export_index.insert((blob, ordinal), (idx, kind_code));
            }
        }
    }
    // Named children.
    let sql = format!(
        "SELECT blob_sha, export_ordinal, name FROM export_names WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, export_ordinal, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    {
        let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            let export_ord: i64 = row.get(1)?;
            let name: String = row.get(2)?;
            if let Some((idx, _kind)) = export_index.get(&(blob.clone(), export_ord))
                && let Some(facts) = out.get_mut(&blob)
                && let Some(ExportKind::Named { names }) =
                    facts.exports.get_mut(*idx).map(|e| &mut e.kind)
            {
                names.push(name);
            }
        }
    }
    // Re-export specifiers.
    let sql = format!(
        "SELECT blob_sha, export_ordinal, local, exported, is_type_only FROM export_re_export_specifiers WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, export_ordinal, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        let export_ord: i64 = row.get(1)?;
        let local: String = row.get(2)?;
        let exported: String = row.get(3)?;
        let is_type_only = row.get::<_, i64>(4)? != 0;
        if let Some((idx, _kind)) = export_index.get(&(blob.clone(), export_ord))
            && let Some(facts) = out.get_mut(&blob)
            && let Some(ExportKind::ReExportNamed { specifiers, .. }) =
                facts.exports.get_mut(*idx).map(|e| &mut e.kind)
        {
            specifiers.push(ReExportSpecifier {
                local,
                exported,
                is_type_only,
            });
        }
    }
    Ok(())
}

fn fill_call_sites(
    conn: &Connection,
    blobs: &[Vec<u8>],
    analyzer_id: i64,
    out: &mut HashMap<Vec<u8>, Facts>,
) -> Result<(), CacheError> {
    let sql = format!(
        "SELECT blob_sha, ordinal, caller_ordinal, receiver_syntax, method_name, line, col, call_kind_hint FROM call_sites WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    {
        let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            if let Some(facts) = out.get_mut(&blob) {
                facts.call_sites.push(CallSiteRecord {
                    caller_ordinal: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    receiver_syntax: row.get::<_, Option<String>>(3)?,
                    method_name: row.get::<_, String>(4)?,
                    line: row.get::<_, i64>(5)? as u32,
                    column: row.get::<_, i64>(6)? as u32,
                    call_kind_hint: call_kind_hint_from_text(row.get::<_, String>(7)?.as_str()),
                    args: Vec::new(),
                });
            }
        }
    }
    // Second query: hydrate args into the call sites we just created. The
    // (blob_sha, call_site_ordinal, node_ordinal) triple orders us back to the
    // right parent in DFS-insertion order, which is what `walk_argument`
    // produces.
    let sql = format!(
        "SELECT blob_sha, call_site_ordinal, node_ordinal, parent_node_ordinal, position_in_parent, key_name, kind, literal_value FROM call_site_args WHERE analyzer_id = ? AND blob_sha IN ({}) ORDER BY blob_sha, call_site_ordinal, node_ordinal",
        placeholders(blobs.len())
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(bind_for_batch(analyzer_id, blobs)))?;
    while let Some(row) = rows.next()? {
        let blob: Vec<u8> = row.get(0)?;
        let cs_ord = row.get::<_, i64>(1)? as usize;
        if let Some(facts) = out.get_mut(&blob)
            && let Some(cs) = facts.call_sites.get_mut(cs_ord)
        {
            cs.args.push(CallArgRecord {
                node_ordinal: row.get::<_, i64>(2)? as u32,
                parent_node_ordinal: row
                    .get::<_, Option<i64>>(3)?
                    .map(|v| v as u32),
                position_in_parent: row.get::<_, i64>(4)? as u32,
                key_name: row.get::<_, Option<String>>(5)?,
                kind: call_arg_kind_from_text(row.get::<_, String>(6)?.as_str()),
                literal_value: row.get::<_, Option<String>>(7)?,
            });
        }
    }
    Ok(())
}

fn read_call_sites(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<CallSiteRecord>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT ordinal, caller_ordinal, receiver_syntax, method_name, line, col, call_kind_hint FROM call_sites WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let base: Vec<(i64, CallSiteRecord)> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                CallSiteRecord {
                    caller_ordinal: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    receiver_syntax: r.get::<_, Option<String>>(2)?,
                    method_name: r.get::<_, String>(3)?,
                    line: r.get::<_, i64>(4)? as u32,
                    column: r.get::<_, i64>(5)? as u32,
                    call_kind_hint: call_kind_hint_from_text(r.get::<_, String>(6)?.as_str()),
                    args: Vec::new(),
                },
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut out: Vec<CallSiteRecord> = Vec::with_capacity(base.len());
    for (cs_ord, mut cs) in base {
        let mut astmt = conn.prepare(
            "SELECT node_ordinal, parent_node_ordinal, position_in_parent, key_name, kind, literal_value FROM call_site_args WHERE blob_sha = ?1 AND analyzer_id = ?2 AND call_site_ordinal = ?3 ORDER BY node_ordinal",
        )?;
        let args: Vec<CallArgRecord> = astmt
            .query_map(params![blob_sha, analyzer_id, cs_ord], |r| {
                Ok(CallArgRecord {
                    node_ordinal: r.get::<_, i64>(0)? as u32,
                    parent_node_ordinal: r.get::<_, Option<i64>>(1)?.map(|v| v as u32),
                    position_in_parent: r.get::<_, i64>(2)? as u32,
                    key_name: r.get::<_, Option<String>>(3)?,
                    kind: call_arg_kind_from_text(r.get::<_, String>(4)?.as_str()),
                    literal_value: r.get::<_, Option<String>>(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        cs.args = args;
        out.push(cs);
    }
    Ok(out)
}

fn call_arg_kind_to_text(kind: CallArgKind) -> &'static str {
    match kind {
        CallArgKind::String => "string",
        CallArgKind::Number => "number",
        CallArgKind::Boolean => "boolean",
        CallArgKind::Null => "null",
        CallArgKind::Identifier => "identifier",
        CallArgKind::Member => "member",
        CallArgKind::Object => "object",
        CallArgKind::Array => "array",
        CallArgKind::Spread => "spread",
        CallArgKind::Other => "other",
    }
}

fn call_arg_kind_from_text(s: &str) -> CallArgKind {
    match s {
        "string" => CallArgKind::String,
        "number" => CallArgKind::Number,
        "boolean" => CallArgKind::Boolean,
        "null" => CallArgKind::Null,
        "identifier" => CallArgKind::Identifier,
        "member" => CallArgKind::Member,
        "object" => CallArgKind::Object,
        "array" => CallArgKind::Array,
        "spread" => CallArgKind::Spread,
        _ => CallArgKind::Other,
    }
}

fn call_kind_hint_to_text(hint: CallKindHint) -> &'static str {
    match hint {
        CallKindHint::Simple => "simple",
        CallKindHint::Property => "property",
        CallKindHint::New => "new",
        CallKindHint::Super => "super",
    }
}

fn call_kind_hint_from_text(s: &str) -> CallKindHint {
    match s {
        "property" => CallKindHint::Property,
        "new" => CallKindHint::New,
        "super" => CallKindHint::Super,
        _ => CallKindHint::Simple,
    }
}

fn loc_from_row(start_byte: i64, end_byte: i64, start_line: i64, end_line: i64) -> Loc {
    Loc {
        start_byte: start_byte as u32,
        end_byte: end_byte as u32,
        start_line: start_line as u32,
        end_line: end_line as u32,
    }
}

fn read_function_decls(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<FunctionDecl>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT name, is_exported, is_async, loc_start_byte, loc_end_byte, start_line, end_line FROM function_decls WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let rows: Vec<FunctionDecl> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok(FunctionDecl {
                name: r.get::<_, Option<String>>(0)?,
                is_exported: r.get::<_, i64>(1)? != 0,
                is_async: r.get::<_, i64>(2)? != 0,
                loc: loc_from_row(r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn read_arrow_functions(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<ArrowFunctionDecl>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT binding_name, is_exported, is_async, loc_start_byte, loc_end_byte, start_line, end_line FROM arrow_function_decls WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let rows: Vec<ArrowFunctionDecl> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok(ArrowFunctionDecl {
                binding_name: r.get::<_, Option<String>>(0)?,
                is_exported: r.get::<_, i64>(1)? != 0,
                is_async: r.get::<_, i64>(2)? != 0,
                loc: loc_from_row(r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn read_class_decls(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<ClassDecl>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT ordinal, name, is_exported, ctor_count, loc_start_byte, loc_end_byte, start_line, end_line FROM class_decls WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let base: Vec<(i64, ClassDecl)> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                ClassDecl {
                    name: r.get::<_, Option<String>>(1)?,
                    is_exported: r.get::<_, i64>(2)? != 0,
                    ctor_count: r.get::<_, i64>(3)? as u32,
                    loc: loc_from_row(r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?),
                    methods: Vec::new(),
                },
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut out: Vec<ClassDecl> = Vec::with_capacity(base.len());
    for (class_ordinal, mut cls) in base {
        let mut mstmt = conn.prepare(
            "SELECT name, is_static, kind, loc_start_byte, loc_end_byte, start_line, end_line FROM methods WHERE blob_sha = ?1 AND analyzer_id = ?2 AND class_ordinal = ?3 ORDER BY method_ordinal",
        )?;
        let methods: Vec<Method> = mstmt
            .query_map(params![blob_sha, analyzer_id, class_ordinal], |r| {
                Ok(Method {
                    name: r.get::<_, String>(0)?,
                    is_static: r.get::<_, i64>(1)? != 0,
                    kind: method_kind_from_code(r.get::<_, i64>(2)?),
                    loc: loc_from_row(r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?),
                })
            })?
            .collect::<Result<_, _>>()?;
        cls.methods = methods;
        out.push(cls);
    }
    Ok(out)
}

fn read_interface_decls(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<InterfaceDecl>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line FROM interface_decls WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let rows: Vec<InterfaceDecl> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok(InterfaceDecl {
                name: r.get::<_, String>(0)?,
                is_exported: r.get::<_, i64>(1)? != 0,
                loc: loc_from_row(r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn read_type_alias_decls(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<TypeAliasDecl>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line FROM type_alias_decls WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let rows: Vec<TypeAliasDecl> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok(TypeAliasDecl {
                name: r.get::<_, String>(0)?,
                is_exported: r.get::<_, i64>(1)? != 0,
                loc: loc_from_row(r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn read_enum_decls(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<EnumDecl>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT name, is_exported, loc_start_byte, loc_end_byte, start_line, end_line FROM enum_decls WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let rows: Vec<EnumDecl> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok(EnumDecl {
                name: r.get::<_, String>(0)?,
                is_exported: r.get::<_, i64>(1)? != 0,
                loc: loc_from_row(r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn read_imports(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<Import>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT ordinal, specifier, is_type_only, has_default, has_namespace, default_local, namespace_local, loc_start_byte, loc_end_byte, start_line, end_line FROM imports WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let base: Vec<(i64, Import)> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Import {
                    specifier: r.get::<_, String>(1)?,
                    is_type_only: r.get::<_, i64>(2)? != 0,
                    named_imports: Vec::new(),
                    has_default: r.get::<_, i64>(3)? != 0,
                    has_namespace: r.get::<_, i64>(4)? != 0,
                    default_local: r.get::<_, Option<String>>(5)?,
                    namespace_local: r.get::<_, Option<String>>(6)?,
                    loc: loc_from_row(r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?),
                },
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut out: Vec<Import> = Vec::with_capacity(base.len());
    for (import_ordinal, mut imp) in base {
        let mut nstmt = conn.prepare(
            "SELECT local_name, imported_name, is_type_only FROM named_imports WHERE blob_sha = ?1 AND analyzer_id = ?2 AND import_ordinal = ?3 ORDER BY ordinal",
        )?;
        let names: Vec<NamedImport> = nstmt
            .query_map(params![blob_sha, analyzer_id, import_ordinal], |r| {
                Ok(NamedImport {
                    local: r.get::<_, String>(0)?,
                    imported: r.get::<_, String>(1)?,
                    is_type_only: r.get::<_, i64>(2)? != 0,
                })
            })?
            .collect::<Result<_, _>>()?;
        imp.named_imports = names;
        out.push(imp);
    }
    Ok(out)
}

fn read_exports(
    conn: &Connection,
    blob_sha: &[u8],
    analyzer_id: i64,
) -> Result<Vec<Export>, CacheError> {
    let mut stmt = conn.prepare(
        "SELECT ordinal, kind_code, primary_name, source_specifier, alias, loc_start_byte, loc_end_byte, start_line, end_line FROM exports WHERE blob_sha = ?1 AND analyzer_id = ?2 ORDER BY ordinal",
    )?;
    let base: Vec<(i64, i64, Option<String>, Option<String>, Option<String>, Loc)> = stmt
        .query_map(params![blob_sha, analyzer_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                loc_from_row(r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?),
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut out: Vec<Export> = Vec::with_capacity(base.len());
    for (ordinal, kind_code, primary_name, source_specifier, alias, loc) in base {
        let kind = match kind_code {
            0 => {
                // Named.
                let mut nstmt = conn.prepare(
                    "SELECT name FROM export_names WHERE blob_sha = ?1 AND analyzer_id = ?2 AND export_ordinal = ?3 ORDER BY ordinal",
                )?;
                let names: Vec<String> = nstmt
                    .query_map(params![blob_sha, analyzer_id, ordinal], |r| {
                        r.get::<_, String>(0)
                    })?
                    .collect::<Result<_, _>>()?;
                ExportKind::Named { names }
            }
            1 => ExportKind::Default { name: primary_name },
            2 => ExportKind::ReExportAll {
                source: source_specifier.unwrap_or_default(),
                alias,
            },
            3 => {
                let mut sstmt = conn.prepare(
                    "SELECT local, exported, is_type_only FROM export_re_export_specifiers WHERE blob_sha = ?1 AND analyzer_id = ?2 AND export_ordinal = ?3 ORDER BY ordinal",
                )?;
                let specifiers: Vec<ReExportSpecifier> = sstmt
                    .query_map(params![blob_sha, analyzer_id, ordinal], |r| {
                        Ok(ReExportSpecifier {
                            local: r.get::<_, String>(0)?,
                            exported: r.get::<_, String>(1)?,
                            is_type_only: r.get::<_, i64>(2)? != 0,
                        })
                    })?
                    .collect::<Result<_, _>>()?;
                ExportKind::ReExportNamed {
                    source: source_specifier.unwrap_or_default(),
                    specifiers,
                }
            }
            4 => ExportKind::TypeScriptAssignment,
            5 => ExportKind::TypeScriptNamespace {
                name: primary_name.unwrap_or_default(),
            },
            _ => ExportKind::Named { names: vec![] },
        };
        out.push(Export { kind, loc });
    }
    Ok(out)
}

fn method_kind_to_code(kind: MethodKind) -> i64 {
    match kind {
        MethodKind::Method => 0,
        MethodKind::Constructor => 1,
        MethodKind::Get => 2,
        MethodKind::Set => 3,
    }
}

fn method_kind_from_code(code: i64) -> MethodKind {
    match code {
        1 => MethodKind::Constructor,
        2 => MethodKind::Get,
        3 => MethodKind::Set,
        _ => MethodKind::Method,
    }
}

fn export_kind_flatten(
    kind: &ExportKind,
) -> (i64, Option<String>, Option<String>, Option<String>) {
    match kind {
        ExportKind::Named { .. } => (0, None, None, None),
        ExportKind::Default { name } => (1, name.clone(), None, None),
        ExportKind::ReExportAll { source, alias } => {
            (2, None, Some(source.clone()), alias.clone())
        }
        ExportKind::ReExportNamed { source, .. } => (3, None, Some(source.clone()), None),
        ExportKind::TypeScriptAssignment => (4, None, None, None),
        ExportKind::TypeScriptNamespace { name } => (5, Some(name.clone()), None, None),
    }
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

// r[impl api.surfaces.sql-views]
pub(super) fn query_row_set(conn: &Connection, sql: &str) -> Result<RowSet, CacheError> {
    let mut stmt = conn.prepare(sql)?;
    let mut collected: Vec<SqlRow> = Vec::new();
    let col_count;
    {
        // Rows borrows stmt mutably; execute first, then pull column names after
        // dropping the Rows iterator.
        let mut rows = stmt.query([])?;
        col_count = rows
            .as_ref()
            .map(|r| r.column_count())
            .unwrap_or(0);
        while let Some(row) = rows.next()? {
            let mut cols = Vec::with_capacity(col_count);
            for i in 0..col_count {
                let value: duckdb::types::Value = row.get(i)?;
                cols.push(duckdb_value_to_sql_value(value));
            }
            collected.push(SqlRow { columns: cols });
        }
    }
    let column_names: Vec<String> = stmt
        .column_names()
        .into_iter()
        .map(|s| s.to_string())
        .collect();
    Ok(RowSet {
        column_names,
        rows: collected,
    })
}

fn duckdb_value_to_sql_value(value: duckdb::types::Value) -> SqlValue {
    use duckdb::types::Value;
    match value {
        Value::Null => SqlValue::Null,
        Value::Boolean(b) => SqlValue::Int(if b { 1 } else { 0 }),
        Value::TinyInt(v) => SqlValue::Int(v as i64),
        Value::SmallInt(v) => SqlValue::Int(v as i64),
        Value::Int(v) => SqlValue::Int(v as i64),
        Value::BigInt(v) => SqlValue::Int(v),
        Value::HugeInt(v) => SqlValue::Int(v as i64),
        Value::UTinyInt(v) => SqlValue::Int(v as i64),
        Value::USmallInt(v) => SqlValue::Int(v as i64),
        Value::UInt(v) => SqlValue::Int(v as i64),
        Value::UBigInt(v) => SqlValue::Int(v as i64),
        Value::Float(v) => SqlValue::Real(v as f64),
        Value::Double(v) => SqlValue::Real(v),
        Value::Text(v) => SqlValue::Text(v),
        Value::Blob(v) => SqlValue::Blob(v),
        // Everything else stringifies — callers who want rich typing should stick to
        // well-defined query shapes; this is a defensive fallback, not an invitation to
        // query Interval / Struct / List columns through the surface.
        other => SqlValue::Text(format!("{other:?}")),
    }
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
        "INSERT INTO commit_materialization (sha, has_tree, has_diff, has_blob_coverage, materialized_at) VALUES (?1, 0, 0, 0, CAST(epoch(current_timestamp) AS BIGINT)) ON CONFLICT(sha) DO NOTHING",
        params![sha],
    )?;
    let col = match kind {
        MaterializationKind::Tree => "has_tree",
        MaterializationKind::Diff => "has_diff",
        MaterializationKind::BlobCoverage => "has_blob_coverage",
    };
    let sql = format!(
        "UPDATE commit_materialization SET {col} = 1, materialized_at = CAST(epoch(current_timestamp) AS BIGINT) WHERE sha = ?1"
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

/// Bulk-insert variant: uses DuckDB's native Appender, which bypasses SQL parsing /
/// planning entirely and bulk-appends to the columnar storage. Measured ~700x faster
/// than per-row `INSERT` on ghg's HEAD (27 k tree entries: 27 s → <50 ms).
///
/// Caller MUST ensure no existing rows conflict on the `(commit_sha, path)` primary
/// key — Appender doesn't honour `INSERT OR IGNORE`. The materialization-flag gate in
/// `snapshot()` + `FillCoordinator` coalescing guarantees this for tree fills.
// r[impl cache.lazy.tree-listings-table]
pub(super) fn upsert_tree_rows_bulk(
    conn: &Connection,
    commit_sha: &[u8],
    rows: &[TreeListingRow],
) -> Result<(), CacheError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut appender = conn.appender("tree_listings")?;
    for row in rows {
        appender.append_row(params![
            commit_sha,
            row.path.as_str(),
            row.blob_sha.as_slice(),
            row.mode,
        ])?;
    }
    appender.flush()?;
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
