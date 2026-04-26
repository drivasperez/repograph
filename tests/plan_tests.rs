//! Query-planner integration tests.
//!
//! Exercises the cold→warm fixture pattern from `indexing_tests.rs` against the
//! `repograph::plan_query` library entry point. The CLI path is tested via the
//! same library path; the wrappers in `src/bin/repograph.rs` add only flag
//! parsing and stdout formatting on top.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use repograph::model::{CachePolicy, RepographModel};
use repograph::plan::query_plan::{PlanSmell, QueryPlan, SmellThresholds};
use repograph::plan::{
    AccessEvent, AccessOp, DataSourceKind, KeyRepr, NoopRecorder, PlanOptions, ReadStatus,
    RecorderMode, VecRecorder, plan_query,
};

use crate::support::fixture::FixtureRepo;

const HEAD_FILES_QUERY: &str = "
{
    Head {
        files {
            path: relativePath @output
        }
    }
}
";

const HEAD_FUNCTIONS_QUERY: &str = "
{
    Head {
        files {
            functionDecls {
                name @output
            }
        }
    }
}
";

// r[verify plan.dry-run.execution-model]
// r[verify plan.cold-cache.in-memory]
// r[verify plan.recorder.source-agnostic]
#[test]
fn cold_cache_plan_records_parses_and_writes() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.write("b.ts", "export const b = 2;\n");
    f.commit("c1", "c1");

    let plan = plan_query(
        f.path(),
        HEAD_FUNCTIONS_QUERY,
        BTreeMap::new(),
        PlanOptions {
            limit: None,
            cache_policy: CachePolicy::InMemory,
            mode: RecorderMode::ExecuteAndRecord,
        },
    )
    .unwrap();

    let parses: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::Parse { .. }))
        .collect();
    assert!(
        parses.len() >= 2,
        "expected ≥2 parse events for two .ts files, got {}: {:#?}",
        parses.len(),
        plan.events
    );

    let writes: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::CacheWrite { suppressed: false, .. }))
        .collect();
    assert!(
        !writes.is_empty(),
        "expected non-empty cache-write events on a cold-cache run"
    );

    let cache_src = plan
        .aggregates
        .by_source
        .get(&DataSourceKind::Cache)
        .expect("cache source rolled up");
    assert!(cache_src.writes >= 2);

    let analyzer_src = plan
        .aggregates
        .by_source
        .get(&DataSourceKind::Analyzer)
        .expect("analyzer source rolled up");
    assert!(analyzer_src.events >= 2);
}

// r[verify plan.recorder.source-agnostic]
#[test]
fn warm_cache_plan_records_only_reads() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.write("b.ts", "export const b = 2;\n");
    f.commit("c1", "c1");

    let cache_dir = tempfile::TempDir::new().unwrap();
    let cache_path = cache_dir.path().join("idx.duckdb");

    // Warm step: do a real `RepographModel::open` + `warm` so the cache is fully
    // populated for the head commit.
    {
        let model = RepographModel::open(f.path(), &cache_path).unwrap();
        model
            .warm(&repograph::model::WarmScope::Head, |_| {})
            .unwrap();
    }

    let plan = plan_query(
        f.path(),
        HEAD_FUNCTIONS_QUERY,
        BTreeMap::new(),
        PlanOptions {
            limit: None,
            cache_policy: CachePolicy::Persistent(cache_path.clone()),
            mode: RecorderMode::ExecuteAndRecord,
        },
    )
    .unwrap();

    let parses: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::Parse { .. }))
        .collect();
    assert!(
        parses.is_empty(),
        "warm-cache plan should not parse anything; got {} parses",
        parses.len()
    );

    let real_writes: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::CacheWrite { suppressed: false, .. }))
        .collect();
    assert!(
        real_writes.is_empty(),
        "warm-cache plan should not write to cache; got {} writes",
        real_writes.len()
    );

    let read_events: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::CacheRead { .. }))
        .collect();
    assert!(
        !read_events.is_empty(),
        "warm-cache plan should still issue reads"
    );
}

// r[verify plan.cold-cache.in-memory]
#[test]
fn cold_cache_plan_does_not_touch_persistent_index() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.commit("c1", "c1");

    // Pre-warm a persistent cache so the file actually exists with a stable mtime.
    let cache_path = f.path().join(".repograph/index.duckdb");
    {
        let model = RepographModel::open(f.path(), &cache_path).unwrap();
        model
            .warm(&repograph::model::WarmScope::Head, |_| {})
            .unwrap();
    }
    let mtime_before = std::fs::metadata(&cache_path).unwrap().modified().unwrap();

    // Sleep just enough that any modification to the file would produce a different
    // mtime on a low-resolution filesystem.
    std::thread::sleep(std::time::Duration::from_millis(20));

    let _ = plan_query(
        f.path(),
        HEAD_FILES_QUERY,
        BTreeMap::new(),
        PlanOptions {
            limit: None,
            cache_policy: CachePolicy::InMemory,
            mode: RecorderMode::ExecuteAndRecord,
        },
    )
    .unwrap();

    let mtime_after = std::fs::metadata(&cache_path).unwrap().modified().unwrap();
    assert_eq!(
        mtime_before, mtime_after,
        "cold-cache plan must not touch the persistent .repograph/ index"
    );
}

// r[verify plan.output.json-stable]
#[test]
fn json_output_carries_version_and_keys() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.commit("c1", "c1");

    let plan = plan_query(
        f.path(),
        HEAD_FILES_QUERY,
        BTreeMap::new(),
        PlanOptions::default(),
    )
    .unwrap();

    let json = plan.to_json_v1();
    let value: serde_json::Value =
        serde_json::from_str(&json).expect("plan JSON must parse as valid JSON");
    assert_eq!(value["version"], 1);
    assert!(value["aggregates"].is_object());
    assert!(value["aggregates"]["by_source"].is_object());
    assert!(value["aggregates"]["by_table"].is_object());
    assert!(value["events"].is_array());
    assert!(value["smells"].is_array());
    assert!(value["query"]["graphql"].is_string());
    assert_eq!(value["query"]["mode"], "execute_and_record");
    assert_eq!(value["query"]["cold_cache"], true);
}

// r[verify plan.output.smell-detection]
#[test]
fn smell_detector_flags_n_plus_one_synth() {
    fn read_event(seq: u64, table: &'static str, key: &str) -> AccessEvent {
        AccessEvent {
            seq,
            source: DataSourceKind::Cache,
            op: AccessOp::CacheRead {
                table,
                key: KeyRepr::String(key.into()),
                status: ReadStatus::Hit,
                rows: 1,
            },
            started: Instant::now(),
            elapsed: Duration::from_micros(50),
        }
    }

    let events: Vec<AccessEvent> = (0..10)
        .map(|i| read_event(i, "blob_analyses", &format!("k{i}")))
        .collect();
    let plan = QueryPlan::from_events(
        events,
        repograph::plan::QueryMeta {
            query: String::new(),
            variables: Default::default(),
            limit: None,
            mode: RecorderMode::ExecuteAndRecord,
            cold_cache: false,
            rows_drained: 0,
            total_elapsed: Duration::from_secs(0),
        },
    );
    assert!(
        plan.smells.iter().any(|s| matches!(
            s,
            PlanSmell::RepeatedSingleKeyReads { table, .. } if table == "blob_analyses"
        )),
        "expected an N+1 smell for 10 single-key reads on blob_analyses; got {:?}",
        plan.smells
    );
}

// r[verify plan.recorder.mode-enum]
#[test]
fn dry_run_record_does_not_persist_facts_to_in_memory_cache() {
    let mut f = FixtureRepo::new();
    f.write("a.ts", "export const a = 1;\n");
    f.commit("c1", "c1");

    let plan = plan_query(
        f.path(),
        HEAD_FUNCTIONS_QUERY,
        BTreeMap::new(),
        PlanOptions {
            limit: None,
            cache_policy: CachePolicy::InMemory,
            mode: RecorderMode::DryRunRecord,
        },
    )
    .unwrap();

    let suppressed: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::CacheWrite { suppressed: true, .. }))
        .collect();
    assert!(
        !suppressed.is_empty(),
        "dry-run mode must record at least one suppressed write"
    );
    let real_writes: Vec<_> = plan
        .events
        .iter()
        .filter(|e| matches!(e.op, AccessOp::CacheWrite { suppressed: false, .. }))
        .collect();
    assert!(
        real_writes.is_empty(),
        "dry-run mode must not produce any non-suppressed writes; got {}",
        real_writes.len()
    );
}

// Confirm the noop recorder really is noop — non-plan opens must not
// accumulate events anywhere.
#[test]
fn noop_recorder_records_nothing() {
    let recorder: Arc<dyn repograph::plan::AccessRecorder> = Arc::new(NoopRecorder);
    recorder.record(
        AccessOp::GitBlobRead {
            blob: "deadbeef".into(),
            bytes: 42,
        },
        Instant::now(),
        Duration::from_micros(1),
    );
    assert_eq!(recorder.len(), 0);
}

// VecRecorder sanity: record + take returns events in seq order with seq starting at 0.
#[test]
fn vec_recorder_assigns_monotonic_seq() {
    let recorder: Arc<VecRecorder> = Arc::new(VecRecorder::new(RecorderMode::ExecuteAndRecord));
    let r: Arc<dyn repograph::plan::AccessRecorder> = recorder.clone();
    for i in 0..5u64 {
        r.record(
            AccessOp::GitBlobRead {
                blob: format!("blob{i}"),
                bytes: i as usize,
            },
            Instant::now(),
            Duration::from_micros(i),
        );
    }
    let events = recorder.take();
    assert_eq!(events.len(), 5);
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e.seq, i as u64);
    }
}

// Threshold-respecting smell detection: 3 reads is below the default min and must not fire.
#[test]
fn smell_detector_quiet_below_threshold() {
    let _t = SmellThresholds::default();
    let events: Vec<AccessEvent> = (0..3)
        .map(|i| AccessEvent {
            seq: i,
            source: DataSourceKind::Cache,
            op: AccessOp::CacheRead {
                table: "blob_analyses",
                key: KeyRepr::String(format!("k{i}")),
                status: ReadStatus::Hit,
                rows: 1,
            },
            started: Instant::now(),
            elapsed: Duration::from_micros(10),
        })
        .collect();
    let plan = QueryPlan::from_events(
        events,
        repograph::plan::QueryMeta {
            query: String::new(),
            variables: Default::default(),
            limit: None,
            mode: RecorderMode::ExecuteAndRecord,
            cold_cache: false,
            rows_drained: 0,
            total_elapsed: Duration::from_secs(0),
        },
    );
    assert!(plan.smells.is_empty());
}
