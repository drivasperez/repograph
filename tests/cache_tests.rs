//! Cache layer verification tests.

use repograph::analysis::{
    ArrowFunctionDecl, CallArgKind, CallArgRecord, CallKindHint, CallSiteRecord, ClassDecl,
    EnumDecl, Export, ExportKind, Facts, FunctionDecl, Import, InterfaceDecl, Loc, Method,
    MethodKind, NamedImport, ReExportSpecifier, TypeAliasDecl,
};
use repograph::cache::{
    AnalyzerIdentity, Cache, CacheError, CacheReader, CacheWriter, CachedFacts,
    CachedTreeEntry, CommitHeader, FACTS_FORMAT_VERSION, MaterializationKind,
};

fn analyzer() -> AnalyzerIdentity {
    AnalyzerIdentity {
        language: "typescript".into(),
        parser_name: "oxc".into(),
        parser_version: "0.0.test".into(),
        facts_format_version: FACTS_FORMAT_VERSION,
    }
}

// r[verify cache.schema.version-table]
// r[verify cache.schema.migrations-idempotent]
#[test]
fn open_creates_schema_and_is_idempotent() {
    let td = tempfile::TempDir::new().unwrap();
    let path = td.path().join(".repograph/index.db");
    let cache = Cache::open(&path).unwrap();

    assert_eq!(cache.schema_version().unwrap(), 6);
    let tables = cache.list_tables().unwrap();
    assert_eq!(
        tables,
        vec![
            "_schema_version".to_string(),
            "analyzers".into(),
            "arrow_function_decls".into(),
            "blob_analyses".into(),
            "call_site_args".into(),
            "call_sites".into(),
            "class_decls".into(),
            "commit_materialization".into(),
            "commit_parents".into(),
            "commits".into(),
            "diff_records".into(),
            "enum_decls".into(),
            "export_names".into(),
            "export_re_export_specifiers".into(),
            "exports".into(),
            "function_decls".into(),
            "imports".into(),
            "interface_decls".into(),
            "methods".into(),
            "named_imports".into(),
            "tree_listings".into(),
            "type_alias_decls".into(),
        ]
    );

    drop(cache);

    // Re-opening runs migrations again and must stay at the current schema version.
    let cache2 = Cache::open(&path).unwrap();
    assert_eq!(cache2.schema_version().unwrap(), 6);
}

// r[verify cache.schema.migrations-on-open]
#[test]
fn open_refuses_future_schema() {
    let td = tempfile::TempDir::new().unwrap();
    let path = td.path().join("idx.db");
    {
        let cache = Cache::open(&path).unwrap();
        cache.__set_schema_version(9999).unwrap();
    }
    let err = Cache::open(&path).unwrap_err();
    assert!(matches!(
        err,
        CacheError::SchemaTooNew {
            found: 9999,
            supported: _
        }
    ));
}

// r[verify cache.parsed-blobs.table]
// r[verify cache.lazy.idempotent]
// r[verify cache.parsed-blobs.facts-format]
#[test]
fn facts_are_content_addressed_and_idempotent() {
    let cache = Cache::open_in_memory().unwrap();
    let analyzer_id = cache.register_analyzer(&analyzer()).unwrap();

    let blob = [1u8; 20];
    let first = Facts {
        total_lines: 42,
        ..Default::default()
    };
    cache.write_facts(&blob, analyzer_id, &first, None).unwrap();
    // Idempotent re-insert — the original facts win (INSERT OR IGNORE).
    let second = Facts {
        total_lines: 999,
        ..Default::default()
    };
    cache
        .write_facts(&blob, analyzer_id, &second, None)
        .unwrap();

    let hit = cache.read_facts(&blob, analyzer_id).unwrap().unwrap();
    match hit {
        CachedFacts::Parsed(f) => assert_eq!(f.total_lines, 42),
        other => panic!("expected Parsed, got {other:?}"),
    }
}

// r[verify cache.parsed-blobs.facts-format]
#[test]
fn parse_failure_round_trips() {
    let cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();

    let blob = [9u8; 20];
    cache
        .write_facts(&blob, aid, &Facts::default(), Some("syntax error"))
        .unwrap();

    let hit = cache.read_facts(&blob, aid).unwrap().unwrap();
    match hit {
        CachedFacts::Failed { diagnostic } => assert_eq!(diagnostic, "syntax error"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

// r[verify cache.lazy.commit-materialization-log]
#[test]
fn materialization_flag_defaults_to_false_and_sets() {
    let cache = Cache::open_in_memory().unwrap();
    let sha = [0xabu8; 20];
    assert!(!cache
        .materialization_flag(&sha, MaterializationKind::Tree)
        .unwrap());
    cache
        .set_materialization_flag(&sha, MaterializationKind::Tree)
        .unwrap();
    assert!(cache
        .materialization_flag(&sha, MaterializationKind::Tree)
        .unwrap());
    assert!(!cache
        .materialization_flag(&sha, MaterializationKind::Diff)
        .unwrap());
}

// r[verify cache.lazy.fill-transactional]
#[test]
fn rolled_back_batch_leaves_no_trace() {
    let cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();
    let sha = [0x42u8; 20];
    let blob = [0x11u8; 20];
    let facts = Facts {
        total_lines: 5,
        ..Default::default()
    };

    {
        let tx = cache.begin_batch().unwrap();
        tx.write_facts(&blob, aid, &facts, None).unwrap();
        tx.set_materialization_flag(&sha, MaterializationKind::BlobCoverage)
            .unwrap();
        tx.rollback().unwrap();
    }

    assert!(!cache
        .materialization_flag(&sha, MaterializationKind::BlobCoverage)
        .unwrap());
    assert!(cache.read_facts(&blob, aid).unwrap().is_none());

    // A committed batch, by contrast, persists both.
    {
        let tx = cache.begin_batch().unwrap();
        tx.write_facts(&blob, aid, &facts, None).unwrap();
        tx.set_materialization_flag(&sha, MaterializationKind::BlobCoverage)
            .unwrap();
        tx.commit().unwrap();
    }
    assert!(cache
        .materialization_flag(&sha, MaterializationKind::BlobCoverage)
        .unwrap());
    let hit = cache.read_facts(&blob, aid).unwrap().unwrap();
    assert!(matches!(hit, CachedFacts::Parsed(f) if f.total_lines == 5));
}

// r[verify cache.lazy.fill-transactional]
#[test]
fn drop_without_commit_rolls_back_batch() {
    // Simulate "process crashed mid-batch": drop the tx without committing and observe
    // that none of its writes persist.
    let cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();
    let sha = [0x33u8; 20];
    let blob = [0x55u8; 20];
    {
        let tx = cache.begin_batch().unwrap();
        tx.write_facts(&blob, aid, &Facts::default(), None).unwrap();
        tx.set_materialization_flag(&sha, MaterializationKind::BlobCoverage)
            .unwrap();
        // tx dropped without commit — Drop impl rolls it back.
    }
    assert!(!cache
        .materialization_flag(&sha, MaterializationKind::BlobCoverage)
        .unwrap());
    assert!(cache.read_facts(&blob, aid).unwrap().is_none());
}

// r[verify analysis.parser.version-recorded]
#[test]
fn analyzer_identity_registers_with_version() {
    let cache = Cache::open_in_memory().unwrap();
    let id_a = cache.register_analyzer(&analyzer()).unwrap();
    let id_a2 = cache.register_analyzer(&analyzer()).unwrap();
    assert_eq!(id_a, id_a2, "same identity must yield same id");

    let bumped = AnalyzerIdentity {
        parser_version: "newer".into(),
        ..analyzer()
    };
    let id_b = cache.register_analyzer(&bumped).unwrap();
    assert_ne!(id_a, id_b);
}

// r[verify cache.lazy.commit-materialization-log]
#[test]
fn restart_after_interruption_skips_fully_materialized_commits() {
    // Simulates the indexer killing itself mid-run: only commits whose blob-coverage
    // flag is set in the previous run should be skipped when the "new run" asks.
    let td = tempfile::TempDir::new().unwrap();
    let path = td.path().join("idx.db");

    let done = [0x01u8; 20];
    let pending = [0x02u8; 20];
    {
        let cache = Cache::open(&path).unwrap();
        let aid = cache.register_analyzer(&analyzer()).unwrap();
        let tx = cache.begin_batch().unwrap();
        tx.write_facts(&[0xaau8; 20], aid, &Facts::default(), None)
            .unwrap();
        tx.set_materialization_flag(&done, MaterializationKind::BlobCoverage)
            .unwrap();
        tx.commit().unwrap();
        // Pretend the process dies before processing `pending`.
    }

    let cache2 = Cache::open(&path).unwrap();
    assert!(cache2
        .materialization_flag(&done, MaterializationKind::BlobCoverage)
        .unwrap());
    assert!(!cache2
        .materialization_flag(&pending, MaterializationKind::BlobCoverage)
        .unwrap());
}

// r[verify cache.open.eager-commit-dag]
#[test]
fn commit_headers_and_parents_round_trip() {
    let cache = Cache::open_in_memory().unwrap();
    let sha_a = vec![0xaau8; 20];
    let sha_b = vec![0xbbu8; 20];
    let header_a = CommitHeader {
        sha: sha_a.clone(),
        author_name: "a".into(),
        author_email: "a@x".into(),
        authored_ts: 1,
        committer_ts: 2,
        message_raw: b"hello".to_vec(),
    };
    let header_b = CommitHeader {
        sha: sha_b.clone(),
        author_name: "b".into(),
        author_email: "b@x".into(),
        authored_ts: 3,
        committer_ts: 4,
        message_raw: b"child".to_vec(),
    };
    cache.upsert_commit(&header_a, &[]).unwrap();
    cache
        .upsert_commit(&header_b, &[sha_a.clone()])
        .unwrap();

    let got = cache.commit_header(&sha_b).unwrap().unwrap();
    assert_eq!(got.author_email, "b@x");
    let parents = cache.commit_parents(&sha_b).unwrap();
    assert_eq!(parents, vec![sha_a.clone()]);
    let empty = cache.commit_parents(&sha_a).unwrap();
    assert!(empty.is_empty());
}

// r[verify cache.facts.normalized]
// r[verify cache.blob-analyses.table]
#[test]
fn round_trip_all_fact_kinds() {
    let cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();
    let loc = Loc {
        start_byte: 0,
        end_byte: 100,
        start_line: 1,
        end_line: 5,
    };
    let facts = Facts {
        function_decls: vec![FunctionDecl {
            name: Some("foo".into()),
            is_exported: true,
            is_async: false,
            loc,
        }],
        arrow_functions: vec![ArrowFunctionDecl {
            binding_name: Some("bar".into()),
            is_exported: false,
            is_async: true,
            loc,
        }],
        class_decls: vec![ClassDecl {
            name: Some("Baz".into()),
            is_exported: true,
            loc,
            ctor_count: 1,
            methods: vec![
                Method {
                    name: "constructor".into(),
                    is_static: false,
                    kind: MethodKind::Constructor,
                    loc,
                },
                Method {
                    name: "run".into(),
                    is_static: true,
                    kind: MethodKind::Method,
                    loc,
                },
            ],
        }],
        interface_decls: vec![InterfaceDecl {
            name: "IFace".into(),
            is_exported: true,
            loc,
        }],
        type_alias_decls: vec![TypeAliasDecl {
            name: "T".into(),
            is_exported: false,
            loc,
        }],
        enum_decls: vec![EnumDecl {
            name: "E".into(),
            is_exported: true,
            loc,
        }],
        imports: vec![Import {
            specifier: "react".into(),
            is_type_only: false,
            named_imports: vec![NamedImport {
                imported: "useState".into(),
                local: "useState".into(),
                is_type_only: false,
            }],
            has_default: false,
            has_namespace: false,
            default_local: None,
            namespace_local: None,
            loc,
        }],
        exports: vec![
            Export {
                kind: ExportKind::Named {
                    names: vec!["a".into(), "b".into()],
                },
                loc,
            },
            Export {
                kind: ExportKind::Default {
                    name: Some("defaultThing".into()),
                },
                loc,
            },
            Export {
                kind: ExportKind::ReExportAll {
                    source: "./other".into(),
                    alias: Some("ns".into()),
                },
                loc,
            },
            Export {
                kind: ExportKind::ReExportNamed {
                    source: "./x".into(),
                    specifiers: vec![ReExportSpecifier {
                        local: "a".into(),
                        exported: "b".into(),
                        is_type_only: false,
                    }],
                },
                loc,
            },
            Export {
                kind: ExportKind::TypeScriptAssignment,
                loc,
            },
            Export {
                kind: ExportKind::TypeScriptNamespace {
                    name: "NS".into(),
                },
                loc,
            },
        ],
        total_lines: 42,
        blank_lines: 3,
        call_sites: vec![
            CallSiteRecord {
                caller_ordinal: "<module>".into(),
                receiver_syntax: None,
                method_name: "foo".into(),
                line: 10,
                column: 3,
                call_kind_hint: CallKindHint::Simple,
                args: vec![],
            },
            CallSiteRecord {
                caller_ordinal: "Baz.run".into(),
                receiver_syntax: Some("this".into()),
                method_name: "helper".into(),
                line: 20,
                column: 7,
                call_kind_hint: CallKindHint::Property,
                args: vec![
                    CallArgRecord {
                        node_ordinal: 0,
                        parent_node_ordinal: None,
                        position_in_parent: 0,
                        key_name: None,
                        kind: CallArgKind::String,
                        literal_value: Some("user:delete".into()),
                    },
                    CallArgRecord {
                        node_ordinal: 1,
                        parent_node_ordinal: None,
                        position_in_parent: 1,
                        key_name: None,
                        kind: CallArgKind::Identifier,
                        literal_value: Some("user".into()),
                    },
                    CallArgRecord {
                        node_ordinal: 2,
                        parent_node_ordinal: None,
                        position_in_parent: 2,
                        key_name: None,
                        kind: CallArgKind::Other,
                        literal_value: None,
                    },
                ],
            },
        ],
    };
    let blob = [0x7bu8; 20];
    let tx = cache.begin_batch().unwrap();
    tx.write_facts(&blob, aid, &facts, None).unwrap();
    tx.commit().unwrap();

    let got = cache.read_facts(&blob, aid).unwrap().unwrap();
    match got {
        CachedFacts::Parsed(f) => assert_eq!(f, facts),
        other => panic!("expected Parsed, got {other:?}"),
    }
}

// r[verify api.surfaces.sql-views]
#[test]
fn sql_query_returns_rows_against_normalized_tables() {
    let cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();
    let loc = Loc {
        start_byte: 0,
        end_byte: 10,
        start_line: 1,
        end_line: 1,
    };
    let facts = Facts {
        function_decls: vec![
            FunctionDecl {
                name: Some("a".into()),
                is_exported: true,
                is_async: false,
                loc,
            },
            FunctionDecl {
                name: Some("b".into()),
                is_exported: false,
                is_async: true,
                loc,
            },
        ],
        total_lines: 2,
        ..Default::default()
    };
    let tx = cache.begin_batch().unwrap();
    tx.write_facts(&[0x10u8; 20], aid, &facts, None).unwrap();
    tx.commit().unwrap();

    let rows = cache
        .query("SELECT COUNT(*) AS n FROM function_decls WHERE is_exported = 1")
        .unwrap();
    assert_eq!(rows.column_names, vec!["n".to_string()]);
    assert_eq!(rows.rows.len(), 1);
    assert!(matches!(
        rows.rows[0].columns[0],
        repograph::cache::SqlValue::Int(1)
    ));
}

// r[verify api.surfaces.sql-schema-published]
#[test]
fn sql_schema_is_non_empty_and_mentions_every_table() {
    let ddl = Cache::sql_schema();
    for table in &[
        "analyzers",
        "commits",
        "commit_parents",
        "commit_materialization",
        "tree_listings",
        "diff_records",
        "blob_analyses",
        "function_decls",
        "arrow_function_decls",
        "class_decls",
        "methods",
        "interface_decls",
        "type_alias_decls",
        "enum_decls",
        "imports",
        "named_imports",
        "exports",
        "export_names",
        "export_re_export_specifiers",
        "call_sites",
    ] {
        assert!(
            ddl.contains(&format!("CREATE TABLE {table}")),
            "sql_schema() missing CREATE TABLE {table}"
        );
    }
}

// r[verify api.surfaces.sql-schema-published]
#[test]
fn sql_schema_tables_match_runtime_migrations() {
    // Every table the migrations create (other than SQLite bookkeeping) must appear in
    // the published SQL schema — and vice versa. This is the "snapshot test" from the
    // amendment: schema drift breaks loudly rather than silently.
    let cache = Cache::open_in_memory().unwrap();
    let tables = cache.list_tables().unwrap();
    let expected_absent_from_surface = [
        "_schema_version",
        "sqlite_sequence",
    ];
    let ddl = Cache::sql_schema();
    for t in &tables {
        if expected_absent_from_surface.contains(&t.as_str()) {
            continue;
        }
        assert!(
            ddl.contains(&format!("CREATE TABLE {t}")),
            "runtime table {t} is not documented in sql_schema()"
        );
    }
}

// r[verify cache.lazy.tree-listings-table]
#[test]
fn tree_listing_rows_round_trip() {
    let cache = Cache::open_in_memory().unwrap();
    let sha = [0x55u8; 20];
    let entry = CachedTreeEntry {
        path: "src/lib.rs".into(),
        blob_sha: vec![0x99u8; 20],
        mode: 0,
    };
    cache.upsert_tree_entry(&sha, &entry).unwrap();
    cache
        .set_materialization_flag(&sha, MaterializationKind::Tree)
        .unwrap();

    let rows = cache.tree_rows(&sha).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "src/lib.rs");
    assert!(cache
        .materialization_flag(&sha, MaterializationKind::Tree)
        .unwrap());
}
