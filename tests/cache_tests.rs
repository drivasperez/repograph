//! Cache layer verification tests.

use repograph::analysis::Facts;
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

    assert_eq!(cache.schema_version().unwrap(), 2);
    let tables = cache.list_tables().unwrap();
    assert_eq!(
        tables,
        vec![
            "_schema_version".to_string(),
            "analyzers".into(),
            "commit_materialization".into(),
            "commit_parents".into(),
            "commits".into(),
            "diff_records".into(),
            "parsed_blobs".into(),
            // sqlite_sequence is auto-created because analyzers uses AUTOINCREMENT.
            "sqlite_sequence".into(),
            "tree_listings".into(),
        ]
    );

    drop(cache);

    // Re-opening runs migrations again and must stay at version 2.
    let cache2 = Cache::open(&path).unwrap();
    assert_eq!(cache2.schema_version().unwrap(), 2);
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
