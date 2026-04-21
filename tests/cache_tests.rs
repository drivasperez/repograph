//! Cache layer verification tests.

use repograph::analysis::Facts;
use repograph::cache::{
    AnalyzerIdentity, Cache, CacheError, CacheReader, CacheWriter, CachedFacts,
    FACTS_FORMAT_VERSION,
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

    assert_eq!(cache.schema_version().unwrap(), 1);
    let tables = cache.list_tables().unwrap();
    assert_eq!(
        tables,
        vec![
            "_schema_version".to_string(),
            "analyzers".into(),
            "indexed_commits".into(),
            "parsed_blobs".into(),
            // sqlite_sequence is auto-created because analyzers uses AUTOINCREMENT.
            "sqlite_sequence".into(),
        ]
    );

    drop(cache);

    // Re-opening runs migrations again and must stay at version 1.
    let cache2 = Cache::open(&path).unwrap();
    assert_eq!(cache2.schema_version().unwrap(), 1);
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
// r[verify cache.parsed-blobs.idempotent]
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

    // Different analyzer_id is a distinct row.
    let analyzer_b = AnalyzerIdentity {
        parser_version: "0.0.other".into(),
        ..analyzer()
    };
    let id_b = cache.register_analyzer(&analyzer_b).unwrap();
    assert_ne!(id_b, analyzer_id);
    let other_facts = Facts {
        total_lines: 7,
        ..Default::default()
    };
    cache
        .write_facts(&blob, id_b, &other_facts, None)
        .unwrap();
    let hit_b = cache.read_facts(&blob, id_b).unwrap().unwrap();
    assert!(matches!(hit_b, CachedFacts::Parsed(f) if f.total_lines == 7));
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

// r[verify cache.resumable.commit-status]
#[test]
fn indexed_commits_roundtrip() {
    let cache = Cache::open_in_memory().unwrap();
    let sha = [0xabu8; 20];
    assert!(!cache.is_commit_indexed(&sha).unwrap());
    cache.mark_commit_indexed(&sha).unwrap();
    assert!(cache.is_commit_indexed(&sha).unwrap());
}

// r[verify cache.resumable.checkpoints]
// r[verify cache.resumable.no-partial-rows]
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
        tx.mark_commit_indexed(&sha).unwrap();
        tx.rollback().unwrap();
    }

    assert!(!cache.is_commit_indexed(&sha).unwrap());
    assert!(cache.read_facts(&blob, aid).unwrap().is_none());

    // A committed batch, by contrast, persists both.
    {
        let tx = cache.begin_batch().unwrap();
        tx.write_facts(&blob, aid, &facts, None).unwrap();
        tx.mark_commit_indexed(&sha).unwrap();
        tx.commit().unwrap();
    }
    assert!(cache.is_commit_indexed(&sha).unwrap());
    let hit = cache.read_facts(&blob, aid).unwrap().unwrap();
    assert!(matches!(hit, CachedFacts::Parsed(f) if f.total_lines == 5));
}

// r[verify cache.resumable.no-partial-rows]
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
        tx.mark_commit_indexed(&sha).unwrap();
        // tx dropped without commit — Drop impl rolls it back.
    }
    assert!(!cache.is_commit_indexed(&sha).unwrap());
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

// r[verify cache.resumable.commit-status]
#[test]
fn restart_after_interruption_skips_indexed_commits() {
    // Simulates the indexer killing itself mid-run: only commits marked indexed in the
    // previous run should be skipped when the "new run" asks.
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
        tx.mark_commit_indexed(&done).unwrap();
        tx.commit().unwrap();
        // Pretend the process dies before processing `pending`.
    }

    let cache2 = Cache::open(&path).unwrap();
    assert!(cache2.is_commit_indexed(&done).unwrap());
    assert!(!cache2.is_commit_indexed(&pending).unwrap());
}
