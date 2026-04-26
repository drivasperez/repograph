//! Source-agnostic access events emitted by the query planner.
//!
//! An [`AccessEvent`] is the unit of "something was fetched or persisted while a query
//! ran". The shape is intentionally generic so a future HTTP-backed source (or a
//! language-server source, or a remote API) can emit the same recorder calls without
//! the recorder, the aggregator, or the rendering layer needing to learn about them.
//!
//! The event log is the source of truth; aggregates and N+1 detection live in
//! [`crate::plan::query_plan`] and read off the log.

use std::time::{Duration, Instant};

/// One observed data-source access during a planned query.
///
/// `seq` is monotonic in the order the recorder saw the event, so downstream consumers
/// can re-order safely if they fan out into parallel sinks. `started` carries the
/// `Instant` the access began (relative to the recorder's birth) and `elapsed` is the
/// wall-clock time the call took. `Instant` isn't directly serialisable; the JSON
/// renderer turns `elapsed` into microseconds.
#[derive(Debug, Clone)]
pub struct AccessEvent {
    pub seq: u64,
    pub source: DataSourceKind,
    pub op: AccessOp,
    pub started: Instant,
    pub elapsed: Duration,
}

/// Coarse-grained tag for the data source an event came from.
///
/// New variants land here as we add sources (HTTP, LSP, …). Marked `#[non_exhaustive]`
/// so adding a variant isn't a breaking change for downstream library consumers.
// r[impl plan.recorder.source-agnostic]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum DataSourceKind {
    /// DuckDB-backed parse cache.
    Cache,
    /// gix repository — tree walks, blob reads, diffs.
    Git,
    /// Language analyzer (oxc) parses producing facts.
    Analyzer,
    /// Reserved for future HTTP-backed sources.
    Http,
}

impl DataSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DataSourceKind::Cache => "Cache",
            DataSourceKind::Git => "Git",
            DataSourceKind::Analyzer => "Analyzer",
            DataSourceKind::Http => "Http",
        }
    }
}

/// One access operation. The variant set is the planner's public surface — the JSON
/// renderer's stability contract (`r[plan.output.json-stable]`) covers it.
// r[impl plan.recorder.source-agnostic]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum AccessOp {
    /// A `SELECT` against a normalized fact table or commit/tree/diff bookkeeping table.
    /// `rows` is how many rows the read returned (0 on a miss).
    CacheRead {
        table: &'static str,
        key: KeyRepr,
        status: ReadStatus,
        rows: usize,
    },
    /// An `INSERT`/`UPSERT` against a fact or bookkeeping table. `suppressed` is true
    /// when the recorder was running in [`crate::plan::RecorderMode::DryRunRecord`] —
    /// the event is logged but the row was never persisted.
    CacheWrite {
        table: &'static str,
        key: KeyRepr,
        rows: usize,
        suppressed: bool,
    },
    /// A gix tree walk for a single commit. `entries` is the total number of (path,
    /// blob) pairs the walk produced.
    GitTreeWalk { commit: String, entries: usize },
    /// A gix diff between two commits. `from = None` for an initial commit. `records`
    /// is how many `FileChange` rows were produced.
    GitDiff {
        from: Option<String>,
        to: String,
        records: usize,
    },
    /// A gix blob read.
    GitBlobRead { blob: String, bytes: usize },
    /// An analyzer parse over a single blob.
    Parse {
        blob: String,
        path: String,
        bytes: usize,
        outcome: ParseOutcomeTag,
    },
}

impl AccessOp {
    /// The data-source category for aggregation purposes. Aligns with [`DataSourceKind`].
    pub fn source(&self) -> DataSourceKind {
        match self {
            AccessOp::CacheRead { .. } | AccessOp::CacheWrite { .. } => DataSourceKind::Cache,
            AccessOp::GitTreeWalk { .. }
            | AccessOp::GitDiff { .. }
            | AccessOp::GitBlobRead { .. } => DataSourceKind::Git,
            AccessOp::Parse { .. } => DataSourceKind::Analyzer,
        }
    }

    /// Tag string used in the JSON renderer and the text output.
    pub fn tag(&self) -> &'static str {
        match self {
            AccessOp::CacheRead { .. } => "CacheRead",
            AccessOp::CacheWrite { .. } => "CacheWrite",
            AccessOp::GitTreeWalk { .. } => "GitTreeWalk",
            AccessOp::GitDiff { .. } => "GitDiff",
            AccessOp::GitBlobRead { .. } => "GitBlobRead",
            AccessOp::Parse { .. } => "Parse",
        }
    }
}

/// How a key was looked up. `Composite` covers multi-column keys (e.g. `(blob_sha,
/// analyzer_id)`); `Batch` records the cardinality of an `IN (…)` clause without
/// materialising every key.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum KeyRepr {
    /// Single-column key, hex- or string-encoded. Two distinct `String` reads on the
    /// same table in a row are the canonical N+1 signal.
    String(String),
    /// Multi-column key in column order.
    Composite(Vec<String>),
    /// `WHERE x IN (...)` of `n` keys; the planner treats this as a single batched
    /// access for N+1-detection purposes (it's the cure, not the disease).
    Batch { n: usize },
}

impl KeyRepr {
    pub fn is_single(&self) -> bool {
        matches!(self, KeyRepr::String(_))
    }
}

/// Read outcome — drives the cache-hit-rate aggregate and the smell detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStatus {
    Hit,
    Miss,
    /// Read returned zero rows but no row was expected (e.g. a `materialization_flag`
    /// SELECT before a fill). Counted separately from `Miss` so cache-hit-rate is
    /// honest.
    Empty,
}

impl ReadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadStatus::Hit => "hit",
            ReadStatus::Miss => "miss",
            ReadStatus::Empty => "empty",
        }
    }
}

/// Tag for an analyzer parse outcome. The full diagnostic is not captured here —
/// it's still in the cache row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseOutcomeTag {
    Ok,
    Failed,
    NotUtf8,
}

impl ParseOutcomeTag {
    pub fn as_str(self) -> &'static str {
        match self {
            ParseOutcomeTag::Ok => "ok",
            ParseOutcomeTag::Failed => "failed",
            ParseOutcomeTag::NotUtf8 => "not_utf8",
        }
    }
}
