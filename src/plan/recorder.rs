//! Recording sinks for [`AccessEvent`]s.
//!
//! The query planner drives all instrumentation through the [`AccessRecorder`] trait.
//! Three concrete implementations cover the common cases:
//! * [`NoopRecorder`] — installed by default on [`crate::model::RepographModel`]; turns
//!   every record call into a non-virtual no-op so query mode pays zero cost for
//!   instrumentation when the planner is off.
//! * [`VecRecorder`] — used by `plan` mode; collects every event into a
//!   `Mutex<Vec<AccessEvent>>` for the renderer to consume after the query finishes.
//! * [`StreamingRecorder`] — fires a closure on every event so callers (e.g. a future
//!   live progress UI) can observe accesses as they happen.
//!
//! Concurrency: Trustfall pulls rows single-threaded; the cache uses `Mutex<Connection>`
//! which serialises writes. Recording sites therefore call `record()` on an already-
//! serialised path and the inner `Mutex<Vec<_>>` is uncontended in practice.
//!
//! r[impl plan.recorder.mode-enum]
//! r[impl plan.recorder.source-agnostic]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::event::{AccessEvent, AccessOp};

/// What the recorder does when an instrumented site issues a write.
///
/// An enum rather than a boolean to match the project-wide preference. New variants
/// (e.g. a `RecordOnly` that suppresses *every* access for trace-only profiling) can
/// be added without breaking existing callers.
// r[impl plan.recorder.mode-enum]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecorderMode {
    /// Record the access *and* delegate to the underlying data source. The default —
    /// what `repograph plan` uses unless `--suppress-writes` is passed.
    ExecuteAndRecord,
    /// Record the access and emit a [`AccessOp::CacheWrite { suppressed: true, .. }`]
    /// event without persisting the row. Reads always pass through (the data is
    /// needed to keep the query traversing). Useful for "what would a fresh run write"
    /// answers without filling an in-memory cache.
    DryRunRecord,
}

impl RecorderMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RecorderMode::ExecuteAndRecord => "execute_and_record",
            RecorderMode::DryRunRecord => "dry_run_record",
        }
    }

    pub fn suppress_writes(self) -> bool {
        matches!(self, RecorderMode::DryRunRecord)
    }
}

/// Sink for [`AccessEvent`]s. Implementations must be cheap when the planner is off
/// — see [`NoopRecorder`].
pub trait AccessRecorder: Send + Sync + std::fmt::Debug {
    /// Record one operation. Implementations are responsible for assigning the seq
    /// number, the `Instant`, and the elapsed duration. The instrumented site provides
    /// only the `AccessOp` and timing.
    fn record(&self, op: AccessOp, started: Instant, elapsed: Duration);

    /// Whether this recorder discards events. The decorator wrappers in
    /// [`crate::plan::recording_cache`] short-circuit timing measurement when this is
    /// true so the no-op fast path stays branchless-cheap.
    fn is_noop(&self) -> bool {
        false
    }

    /// Recorder mode — instrumentation sites consult this to decide whether to
    /// suppress an underlying write.
    fn mode(&self) -> RecorderMode {
        RecorderMode::ExecuteAndRecord
    }

    /// Cumulative event count. Used by tests and the renderer; not on the hot path.
    fn len(&self) -> usize {
        0
    }

    /// True iff no events have been recorded.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The recorder installed on every [`crate::model::RepographModel`] by default.
///
/// Every method is a non-virtual no-op so non-plan queries pay no measurable cost.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRecorder;

impl AccessRecorder for NoopRecorder {
    #[inline]
    fn record(&self, _op: AccessOp, _started: Instant, _elapsed: Duration) {}

    #[inline]
    fn is_noop(&self) -> bool {
        true
    }
}

/// Collects every event into a `Vec` for post-hoc consumption by the renderer.
#[derive(Debug)]
pub struct VecRecorder {
    events: Mutex<Vec<AccessEvent>>,
    next_seq: AtomicU64,
    mode: RecorderMode,
}

impl VecRecorder {
    pub fn new(mode: RecorderMode) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            next_seq: AtomicU64::new(0),
            mode,
        }
    }

    /// Drain the recorded events. Leaves the recorder empty for re-use.
    pub fn take(&self) -> Vec<AccessEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    /// Snapshot the recorded events without consuming them.
    pub fn snapshot(&self) -> Vec<AccessEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl AccessRecorder for VecRecorder {
    fn record(&self, op: AccessOp, started: Instant, elapsed: Duration) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let event = AccessEvent {
            seq,
            source: op.source(),
            op,
            started,
            elapsed,
        };
        self.events.lock().unwrap().push(event);
    }

    fn mode(&self) -> RecorderMode {
        self.mode
    }

    fn len(&self) -> usize {
        self.events.lock().unwrap().len()
    }
}

/// Streaming sink — fires `on_event` synchronously per access. Useful for plumbing
/// into a live UI.
pub struct StreamingRecorder<F>
where
    F: Fn(AccessEvent) + Send + Sync,
{
    next_seq: AtomicU64,
    on_event: F,
    mode: RecorderMode,
}

impl<F> std::fmt::Debug for StreamingRecorder<F>
where
    F: Fn(AccessEvent) + Send + Sync,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingRecorder")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl<F> StreamingRecorder<F>
where
    F: Fn(AccessEvent) + Send + Sync,
{
    pub fn new(mode: RecorderMode, on_event: F) -> Self {
        Self {
            next_seq: AtomicU64::new(0),
            on_event,
            mode,
        }
    }
}

impl<F> AccessRecorder for StreamingRecorder<F>
where
    F: Fn(AccessEvent) + Send + Sync,
{
    fn record(&self, op: AccessOp, started: Instant, elapsed: Duration) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        (self.on_event)(AccessEvent {
            seq,
            source: op.source(),
            op,
            started,
            elapsed,
        });
    }

    fn mode(&self) -> RecorderMode {
        self.mode
    }
}
