-- Public SQL surface for the repograph cache.
--
-- Generated from the migration DDL in `src/cache/sqlite.rs`. The library guarantees
-- that a freshly-opened cache exposes exactly these tables and columns on its
-- read-only SQL surface; a snapshot test pins this file to what the migrations create.

CREATE SEQUENCE analyzers_id_seq START 1;

CREATE TABLE analyzers (
    id INTEGER PRIMARY KEY DEFAULT nextval('analyzers_id_seq'),
    language TEXT NOT NULL,
    parser_name TEXT NOT NULL,
    parser_version TEXT NOT NULL,
    facts_format_version INTEGER NOT NULL,
    UNIQUE(language, parser_name, parser_version, facts_format_version)
);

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

CREATE TABLE commit_materialization (
    sha BLOB PRIMARY KEY,
    has_tree INTEGER NOT NULL,
    has_diff INTEGER NOT NULL,
    has_blob_coverage INTEGER NOT NULL,
    materialized_at INTEGER NOT NULL
);

CREATE TABLE tree_listings (
    commit_sha BLOB NOT NULL,
    path TEXT NOT NULL,
    blob_sha BLOB NOT NULL,
    mode INTEGER NOT NULL,
    PRIMARY KEY (commit_sha, path)
);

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

CREATE TABLE blob_analyses (
    blob_sha BLOB NOT NULL,
    analyzer_id INTEGER NOT NULL,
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
    default_local TEXT,
    namespace_local TEXT,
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
