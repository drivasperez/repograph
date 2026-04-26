//! Decorator wrappers that record every cache access through an [`AccessRecorder`].
//!
//! Two wrappers cover the cache surface:
//! * [`RecordingCacheReader`] wraps `Arc<dyn CacheReader>` so every read becomes one
//!   [`AccessOp::CacheRead`] event with timing and hit/miss status.
//! * [`RecordingTx`] wraps an [`IndexTransaction`] so every batched write becomes one
//!   [`AccessOp::CacheWrite`] event. In [`RecorderMode::DryRunRecord`] writes record
//!   `suppressed: true` and skip the underlying delegate; the recorder still gets the
//!   row count.
//!
//! [`begin_batch_recording`] is the helper the model layer calls in place of
//! `Cache::begin_batch`. It picks the right wrapper based on the recorder's
//! `is_noop()` answer, so non-plan queries pay zero allocation cost.
//!
//! r[impl plan.dry-run.execution-model]
//! r[impl plan.recorder.source-agnostic]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use crate::analysis::Facts;
use crate::cache::{
    BatchWriter, Cache, CacheError, CacheReader, CachedDiffRecord, CachedFacts, CachedTreeEntry,
    CommitHeader, IndexTransaction, MaterializationKind,
};

use super::event::{AccessOp, KeyRepr, ReadStatus};
use super::recorder::{AccessRecorder, RecorderMode};

fn hex(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(TABLE[(b >> 4) as usize] as char);
        out.push(TABLE[(b & 0x0f) as usize] as char);
    }
    out
}

/// Read-only decorator emitting one [`AccessOp::CacheRead`] event per delegated call.
#[derive(Debug)]
pub struct RecordingCacheReader {
    inner: Arc<dyn CacheReader + Send + Sync>,
    recorder: Arc<dyn AccessRecorder>,
}

impl RecordingCacheReader {
    pub fn new(
        inner: Arc<dyn CacheReader + Send + Sync>,
        recorder: Arc<dyn AccessRecorder>,
    ) -> Self {
        Self { inner, recorder }
    }

    fn record_read(
        &self,
        table: &'static str,
        key: KeyRepr,
        status: ReadStatus,
        rows: usize,
        started: Instant,
    ) {
        let elapsed = started.elapsed();
        self.recorder.record(
            AccessOp::CacheRead {
                table,
                key,
                status,
                rows,
            },
            started,
            elapsed,
        );
    }
}

impl CacheReader for RecordingCacheReader {
    fn read_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
    ) -> Result<Option<CachedFacts>, CacheError> {
        let started = Instant::now();
        let result = self.inner.read_facts(blob_sha, analyzer_id);
        if let Ok(opt) = &result {
            let (status, rows) = match opt {
                Some(_) => (ReadStatus::Hit, 1),
                None => (ReadStatus::Miss, 0),
            };
            self.record_read(
                "blob_analyses",
                KeyRepr::Composite(vec![hex(blob_sha), analyzer_id.to_string()]),
                status,
                rows,
                started,
            );
        }
        result
    }

    fn read_facts_batch(
        &self,
        blob_shas: &[&[u8]],
        analyzer_id: i64,
    ) -> Result<HashMap<Vec<u8>, CachedFacts>, CacheError> {
        let started = Instant::now();
        let result = self.inner.read_facts_batch(blob_shas, analyzer_id);
        if let Ok(map) = &result {
            // Batch reads count as one access — they're the cure for N+1, not the disease.
            let rows = map.len();
            let status = if rows == blob_shas.len() {
                ReadStatus::Hit
            } else if rows == 0 {
                ReadStatus::Miss
            } else {
                ReadStatus::Hit
            };
            self.record_read(
                "blob_analyses",
                KeyRepr::Batch { n: blob_shas.len() },
                status,
                rows,
                started,
            );
        }
        result
    }

    fn schema_version(&self) -> Result<i64, CacheError> {
        let started = Instant::now();
        let result = self.inner.schema_version();
        self.record_read(
            "_schema_version",
            KeyRepr::String("singleton".into()),
            ReadStatus::Hit,
            1,
            started,
        );
        result
    }

    fn commit_header(&self, sha: &[u8]) -> Result<Option<CommitHeader>, CacheError> {
        let started = Instant::now();
        let result = self.inner.commit_header(sha);
        if let Ok(opt) = &result {
            let (status, rows) = match opt {
                Some(_) => (ReadStatus::Hit, 1),
                None => (ReadStatus::Miss, 0),
            };
            self.record_read("commits", KeyRepr::String(hex(sha)), status, rows, started);
        }
        result
    }

    fn commit_parents(&self, sha: &[u8]) -> Result<Vec<Vec<u8>>, CacheError> {
        let started = Instant::now();
        let result = self.inner.commit_parents(sha);
        if let Ok(rows) = &result {
            let status = if rows.is_empty() {
                ReadStatus::Empty
            } else {
                ReadStatus::Hit
            };
            self.record_read(
                "commit_parents",
                KeyRepr::String(hex(sha)),
                status,
                rows.len(),
                started,
            );
        }
        result
    }

    fn materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<bool, CacheError> {
        let started = Instant::now();
        let result = self.inner.materialization_flag(sha, kind);
        if let Ok(flag) = &result {
            self.record_read(
                "commit_materialization",
                KeyRepr::Composite(vec![hex(sha), format!("{kind:?}")]),
                if *flag { ReadStatus::Hit } else { ReadStatus::Miss },
                if *flag { 1 } else { 0 },
                started,
            );
        }
        result
    }

    fn tree_rows(&self, commit_sha: &[u8]) -> Result<Vec<CachedTreeEntry>, CacheError> {
        let started = Instant::now();
        let result = self.inner.tree_rows(commit_sha);
        if let Ok(rows) = &result {
            let status = if rows.is_empty() {
                ReadStatus::Empty
            } else {
                ReadStatus::Hit
            };
            self.record_read(
                "tree_listings",
                KeyRepr::String(hex(commit_sha)),
                status,
                rows.len(),
                started,
            );
        }
        result
    }

    fn diff_rows(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
    ) -> Result<Vec<CachedDiffRecord>, CacheError> {
        let started = Instant::now();
        let result = self.inner.diff_rows(from_sha, to_sha);
        if let Ok(rows) = &result {
            let status = if rows.is_empty() {
                ReadStatus::Empty
            } else {
                ReadStatus::Hit
            };
            let key = match from_sha {
                Some(f) => KeyRepr::Composite(vec![hex(f), hex(to_sha)]),
                None => KeyRepr::Composite(vec!["root".into(), hex(to_sha)]),
            };
            self.record_read("diff_records", key, status, rows.len(), started);
        }
        result
    }
}

/// Write-side decorator wrapping an [`IndexTransaction`].
///
/// Holds an [`Option<IndexTransaction<'c>>`] internally so we can take ownership
/// inside `commit`/`rollback` (which receive `Box<Self>`, not `Self`). The option is
/// always `Some` outside of those terminal calls.
pub struct RecordingTx<'c> {
    inner: Option<IndexTransaction<'c>>,
    recorder: Arc<dyn AccessRecorder>,
    mode: RecorderMode,
}

impl<'c> std::fmt::Debug for RecordingTx<'c> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingTx")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl<'c> RecordingTx<'c> {
    pub fn new(
        inner: IndexTransaction<'c>,
        recorder: Arc<dyn AccessRecorder>,
        mode: RecorderMode,
    ) -> Self {
        Self {
            inner: Some(inner),
            recorder,
            mode,
        }
    }

    fn record_write(
        &self,
        table: &'static str,
        key: KeyRepr,
        rows: usize,
        suppressed: bool,
        started: Instant,
    ) {
        let elapsed = started.elapsed();
        self.recorder.record(
            AccessOp::CacheWrite {
                table,
                key,
                rows,
                suppressed,
            },
            started,
            elapsed,
        );
    }

    fn inner(&self) -> &IndexTransaction<'c> {
        self.inner.as_ref().expect("transaction already consumed")
    }
}

impl<'c> BatchWriter<'c> for RecordingTx<'c> {
    fn write_facts(
        &self,
        blob_sha: &[u8],
        analyzer_id: i64,
        facts: &Facts,
        parse_error: Option<&str>,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let suppress = self.mode.suppress_writes();
        let result = if suppress {
            Ok(())
        } else {
            self.inner().write_facts(blob_sha, analyzer_id, facts, parse_error)
        };
        if result.is_ok() {
            // One write_facts call fans out into INSERTs against blob_analyses + the
            // per-fact-kind tables. Capture the fan-out count so the aggregator can
            // tell "1 blob × 8 fact-kind tables" apart from "8 blobs × 1 table".
            let row_count = 1 + count_fact_rows(facts);
            self.record_write(
                "blob_analyses+facts",
                KeyRepr::Composite(vec![hex(blob_sha), analyzer_id.to_string()]),
                row_count,
                suppress,
                started,
            );
        }
        result
    }

    fn set_materialization_flag(
        &self,
        sha: &[u8],
        kind: MaterializationKind,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let suppress = self.mode.suppress_writes();
        let result = if suppress {
            Ok(())
        } else {
            self.inner().set_materialization_flag(sha, kind)
        };
        if result.is_ok() {
            self.record_write(
                "commit_materialization",
                KeyRepr::Composite(vec![hex(sha), format!("{kind:?}")]),
                1,
                suppress,
                started,
            );
        }
        result
    }

    fn upsert_tree_entry(
        &self,
        commit_sha: &[u8],
        entry: &CachedTreeEntry,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let suppress = self.mode.suppress_writes();
        let result = if suppress {
            Ok(())
        } else {
            self.inner().upsert_tree_entry(commit_sha, entry)
        };
        if result.is_ok() {
            self.record_write(
                "tree_listings",
                KeyRepr::Composite(vec![hex(commit_sha), entry.path.clone()]),
                1,
                suppress,
                started,
            );
        }
        result
    }

    fn upsert_tree_entries_bulk(
        &self,
        commit_sha: &[u8],
        entries: &[CachedTreeEntry],
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let suppress = self.mode.suppress_writes();
        let result = if suppress {
            Ok(())
        } else {
            self.inner().upsert_tree_entries_bulk(commit_sha, entries)
        };
        if result.is_ok() {
            self.record_write(
                "tree_listings",
                KeyRepr::String(hex(commit_sha)),
                entries.len(),
                suppress,
                started,
            );
        }
        result
    }

    fn upsert_diff_record(
        &self,
        from_sha: Option<&[u8]>,
        to_sha: &[u8],
        record: &CachedDiffRecord,
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let suppress = self.mode.suppress_writes();
        let result = if suppress {
            Ok(())
        } else {
            self.inner().upsert_diff_record(from_sha, to_sha, record)
        };
        if result.is_ok() {
            let key = match from_sha {
                Some(f) => KeyRepr::Composite(vec![hex(f), hex(to_sha), record.path.clone()]),
                None => KeyRepr::Composite(vec!["root".into(), hex(to_sha), record.path.clone()]),
            };
            self.record_write("diff_records", key, 1, suppress, started);
        }
        result
    }

    fn upsert_commit(
        &self,
        header: &CommitHeader,
        parents: &[Vec<u8>],
    ) -> Result<(), CacheError> {
        let started = Instant::now();
        let suppress = self.mode.suppress_writes();
        let result = if suppress {
            Ok(())
        } else {
            self.inner().upsert_commit(header, parents)
        };
        if result.is_ok() {
            self.record_write(
                "commits",
                KeyRepr::String(hex(&header.sha)),
                1 + parents.len(),
                suppress,
                started,
            );
        }
        result
    }

    fn commit(mut self: Box<Self>) -> Result<(), CacheError> {
        if let Some(tx) = self.inner.take() {
            if self.mode.suppress_writes() {
                tx.rollback()
            } else {
                tx.commit()
            }
        } else {
            Ok(())
        }
    }

    fn rollback(mut self: Box<Self>) -> Result<(), CacheError> {
        if let Some(tx) = self.inner.take() {
            tx.rollback()
        } else {
            Ok(())
        }
    }
}

/// Build a [`BatchWriter`] for the supplied cache, picking between a bare
/// [`IndexTransaction`] (no recorder, zero overhead) and a [`RecordingTx`] decorator.
pub fn begin_batch_recording<'c>(
    cache: &'c Cache,
    recorder: &Arc<dyn AccessRecorder>,
) -> Result<Box<dyn BatchWriter<'c> + 'c>, CacheError> {
    let tx = cache.begin_batch()?;
    if recorder.is_noop() {
        Ok(Box::new(tx))
    } else {
        let mode = recorder.mode();
        Ok(Box::new(RecordingTx::new(tx, recorder.clone(), mode)))
    }
}

fn count_fact_rows(facts: &Facts) -> usize {
    let class_methods: usize = facts.class_decls.iter().map(|c| c.methods.len()).sum();
    let call_args: usize = facts.call_sites.iter().map(|c| c.args.len()).sum();
    facts.imports.len()
        + facts.exports.len()
        + facts.function_decls.len()
        + facts.arrow_functions.len()
        + facts.class_decls.len()
        + facts.interface_decls.len()
        + facts.type_alias_decls.len()
        + facts.enum_decls.len()
        + facts.call_sites.len()
        + class_methods
        + call_args
}
