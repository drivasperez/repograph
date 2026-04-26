//! Query planner: an `EXPLAIN ANALYZE` for repograph's Trustfall surface.
//!
//! The planner runs a Trustfall query as normal but discards result rows; instead it
//! emits a structured report of every data-source access (DuckDB read/write, gix
//! tree/diff/blob walk, oxc parse) the query caused. The aggregate report flags N+1
//! reads and row-by-row writes — the patterns behind queries that should be fast but
//! take minutes.
//!
//! ## What "plan" means
//!
//! `r[impl plan.dry-run.execution-model]` — plan mode executes the underlying query.
//! A pure zero-execution dry-run is impossible because access patterns depend on
//! intermediate fetched values (the set of files under `Directory.allFiles` only
//! exists once the tree is materialized). The recorder captures every access during
//! execution; the renderer post-processes the event log.
//!
//! ## Cold vs. warm
//!
//! `r[impl plan.cold-cache.in-memory]` — `--cold-cache` opens an in-memory DuckDB so
//! the report reflects a fresh-run access pattern without touching the persistent
//! `.repograph/index.duckdb` on disk.
//!
//! ## Suppressing writes
//!
//! [`RecorderMode::DryRunRecord`] (CLI: `--suppress-writes`) records what *would* be
//! written without actually persisting. Useful with `--cold-cache` for "just tell me
//! the access shape" scenarios without filling memory with cache rows.

pub mod event;
pub mod query_plan;
pub mod recorder;
pub mod recording_cache;

pub use event::{AccessEvent, AccessOp, DataSourceKind, KeyRepr, ParseOutcomeTag, ReadStatus};
pub use query_plan::{
    PLAN_OUTPUT_JSON_VERSION, PlanAggregates, PlanError, PlanSmell, QueryMeta, QueryPlan,
    SmellThresholds, SourceCounts, TableCounts,
};
pub use recorder::{AccessRecorder, NoopRecorder, RecorderMode, StreamingRecorder, VecRecorder};
pub use recording_cache::{RecordingCacheReader, RecordingTx, begin_batch_recording};

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use trustfall::FieldValue;

use crate::model::{CachePolicy, RepographModel};
use crate::trustfall_adapter::{RepographAdapter, schema};

/// Knobs the CLI and library callers pass to [`plan_query`].
#[derive(Debug, Clone)]
pub struct PlanOptions {
    pub limit: Option<usize>,
    pub cache_policy: CachePolicy,
    pub mode: RecorderMode,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            limit: None,
            cache_policy: CachePolicy::InMemory,
            mode: RecorderMode::ExecuteAndRecord,
        }
    }
}

/// Run a Trustfall query in plan mode and return a [`QueryPlan`].
///
/// Internals:
/// 1. Open a [`RepographModel`] with the requested cache policy and a fresh
///    [`VecRecorder`].
/// 2. Build a [`RepographAdapter`] over it.
/// 3. Drive `trustfall::execute_query`, draining (and discarding) every row up to
///    `options.limit`.
/// 4. Snapshot the recorder's events and fold them into a [`QueryPlan`].
///
/// r[impl plan.dry-run.execution-model]
pub fn plan_query(
    repo_path: &Path,
    query: &str,
    variables: BTreeMap<String, FieldValue>,
    options: PlanOptions,
) -> Result<QueryPlan, PlanError> {
    let recorder: Arc<VecRecorder> = Arc::new(VecRecorder::new(options.mode));
    let recorder_dyn: Arc<dyn AccessRecorder> = recorder.clone();
    let cold = matches!(options.cache_policy, CachePolicy::InMemory);
    let model = RepographModel::open_for_plan(repo_path, options.cache_policy.clone(), recorder_dyn)
        .map_err(PlanError::Model)?;
    let model = Arc::new(model);

    let adapter = Arc::new(RepographAdapter::new(model.clone()));
    let started = Instant::now();
    let rows = trustfall::execute_query(schema(), adapter, query, variables.clone())
        .map_err(|e| PlanError::Trustfall(format!("{e:#}")))?;

    let mut rows_drained: usize = 0;
    for _row in rows {
        if let Some(cap) = options.limit
            && rows_drained >= cap
        {
            break;
        }
        rows_drained += 1;
    }
    let total_elapsed = started.elapsed();

    let events = recorder.take();
    let mut variables_text: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in variables {
        variables_text.insert(k, format!("{v:?}"));
    }
    let meta = QueryMeta {
        query: query.to_string(),
        variables: variables_text,
        limit: options.limit,
        mode: options.mode,
        cold_cache: cold,
        rows_drained,
        total_elapsed,
    };
    Ok(QueryPlan::from_events(events, meta))
}
