//! Cache layer verification tests.

use repograph::cache::{
    AnalyzerIdentity, Cache, CacheError, FACTS_FORMAT_VERSION, ParsedBlob,
    decode_facts, encode_facts,
};
use serde::{Deserialize, Serialize};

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
            "file_changes".into(),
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
fn parsed_blobs_are_content_addressed_and_idempotent() {
    let cache = Cache::open_in_memory().unwrap();
    let analyzer_id = cache.register_analyzer(&analyzer()).unwrap();

    let blob = [1u8; 20];
    cache
        .put_parsed_blob(&blob, analyzer_id, b"first", None)
        .unwrap();
    // Idempotent re-insert — the original facts win (INSERT OR IGNORE).
    cache
        .put_parsed_blob(&blob, analyzer_id, b"second", None)
        .unwrap();

    let hit: ParsedBlob = cache.get_parsed_blob(&blob, analyzer_id).unwrap().unwrap();
    assert_eq!(hit.facts, b"first");
    assert!(hit.parse_error.is_none());

    // Different analyzer_id is a distinct row.
    let analyzer_b = AnalyzerIdentity {
        parser_version: "0.0.other".into(),
        ..analyzer()
    };
    let id_b = cache.register_analyzer(&analyzer_b).unwrap();
    assert_ne!(id_b, analyzer_id);
    cache
        .put_parsed_blob(&blob, id_b, b"for-b", None)
        .unwrap();
    let hit_b = cache.get_parsed_blob(&blob, id_b).unwrap().unwrap();
    assert_eq!(hit_b.facts, b"for-b");
}

// r[verify cache.parsed-blobs.idempotent]
#[test]
fn get_or_compute_invokes_closure_once() {
    let cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();

    let calls = std::cell::Cell::new(0u32);
    let blob = [7u8; 20];
    let first = cache
        .get_or_compute(&blob, aid, || {
            calls.set(calls.get() + 1);
            Ok((b"computed".to_vec(), None))
        })
        .unwrap();
    assert_eq!(first.facts, b"computed");
    assert_eq!(calls.get(), 1);

    let again = cache
        .get_or_compute(&blob, aid, || {
            calls.set(calls.get() + 1);
            Ok((b"should not run".to_vec(), None))
        })
        .unwrap();
    assert_eq!(again.facts, b"computed");
    assert_eq!(calls.get(), 1, "closure must not run on cache hit");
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
    let mut cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();
    let sha = [0x42u8; 20];
    let blob = [0x11u8; 20];

    {
        let tx = cache.begin_batch().unwrap();
        tx.put_parsed_blob(&blob, aid, b"partial", None).unwrap();
        tx.mark_commit_indexed(&sha).unwrap();
        tx.rollback().unwrap();
    }

    assert!(!cache.is_commit_indexed(&sha).unwrap());
    assert!(cache.get_parsed_blob(&blob, aid).unwrap().is_none());

    // A committed batch, by contrast, persists both.
    {
        let tx = cache.begin_batch().unwrap();
        tx.put_parsed_blob(&blob, aid, b"ok", None).unwrap();
        tx.mark_commit_indexed(&sha).unwrap();
        tx.commit().unwrap();
    }
    assert!(cache.is_commit_indexed(&sha).unwrap());
    assert_eq!(
        cache.get_parsed_blob(&blob, aid).unwrap().unwrap().facts,
        b"ok"
    );
}

// r[verify cache.resumable.no-partial-rows]
#[test]
fn drop_without_commit_rolls_back_batch() {
    // Simulate "process crashed mid-batch": drop the tx without committing and observe
    // that none of its writes persist.
    let mut cache = Cache::open_in_memory().unwrap();
    let aid = cache.register_analyzer(&analyzer()).unwrap();
    let sha = [0x33u8; 20];
    let blob = [0x55u8; 20];
    {
        let tx = cache.begin_batch().unwrap();
        tx.put_parsed_blob(&blob, aid, b"crash", None).unwrap();
        tx.mark_commit_indexed(&sha).unwrap();
        // tx dropped without commit — rusqlite rolls it back.
    }
    assert!(!cache.is_commit_indexed(&sha).unwrap());
    assert!(cache.get_parsed_blob(&blob, aid).unwrap().is_none());
}

// r[verify cache.parsed-blobs.facts-format]
#[test]
fn bincode_roundtrip_is_lossless() {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Facts {
        names: Vec<String>,
        total_lines: u32,
    }
    let facts = Facts {
        names: vec!["a".into(), "b".into()],
        total_lines: 42,
    };
    let bytes = encode_facts(&facts).unwrap();
    let decoded: Facts = decode_facts(&bytes).unwrap();
    assert_eq!(decoded, facts);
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
        let mut cache = Cache::open(&path).unwrap();
        let aid = cache.register_analyzer(&analyzer()).unwrap();
        let tx = cache.begin_batch().unwrap();
        tx.put_parsed_blob(&[0xaau8; 20], aid, b"ok", None).unwrap();
        tx.mark_commit_indexed(&done).unwrap();
        tx.commit().unwrap();
        // Pretend the process dies before processing `pending`.
    }

    let cache2 = Cache::open(&path).unwrap();
    assert!(cache2.is_commit_indexed(&done).unwrap());
    assert!(!cache2.is_commit_indexed(&pending).unwrap());
}
