//! [`QueryPlan`] — the aggregated, post-execution result the planner returns to the
//! CLI (and to library consumers).
//!
//! The event log is the source of truth; everything else here folds over it:
//! * [`PlanAggregates`] — per-source and per-table totals plus a wall-clock budget.
//! * [`PlanSmell`] — anti-pattern flags (N+1 reads, row-by-row writes, blob re-reads).
//! * [`render_text`] — the default human-readable output.
//! * [`to_json_v1`] — the stable JSON envelope (`r[impl plan.output.json-stable]`).
//!
//! r[impl plan.dry-run.execution-model]
//! r[impl plan.output.json-stable]

use std::collections::BTreeMap;
use std::time::Duration;

use super::event::{AccessEvent, AccessOp, DataSourceKind, KeyRepr, ParseOutcomeTag, ReadStatus};
use super::recorder::RecorderMode;

/// Stable JSON envelope version. Bump when the shape of any existing field changes;
/// adding a new field or [`AccessOp`] variant is additive and stays at the current
/// version.
pub const PLAN_OUTPUT_JSON_VERSION: u32 = 1;

/// What the user asked for. Echoed back into the JSON envelope so a captured plan is
/// self-contained.
#[derive(Debug, Clone)]
pub struct QueryMeta {
    pub query: String,
    pub variables: BTreeMap<String, String>,
    pub limit: Option<usize>,
    pub mode: RecorderMode,
    pub cold_cache: bool,
    pub rows_drained: usize,
    pub total_elapsed: Duration,
}

/// Errors produced by the planner.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("model error: {0}")]
    Model(#[from] crate::model::ModelError),
    #[error("cache error: {0}")]
    Cache(#[from] crate::cache::CacheError),
    #[error("trustfall error: {0}")]
    Trustfall(String),
}

/// Per-source roll-up.
#[derive(Debug, Clone, Default)]
pub struct SourceCounts {
    pub events: usize,
    pub reads: usize,
    pub writes: usize,
    pub rows: usize,
    pub elapsed: Duration,
}

/// Per-table roll-up. Cache writes are split into "real" and "suppressed" so a
/// `--suppress-writes` plan stays honest about what would land.
#[derive(Debug, Clone, Default)]
pub struct TableCounts {
    pub reads: usize,
    pub read_hits: usize,
    pub read_misses: usize,
    pub read_rows: usize,
    pub writes: usize,
    pub writes_suppressed: usize,
    pub write_rows: usize,
    pub elapsed: Duration,
}

/// All aggregates the renderer cares about.
#[derive(Debug, Clone, Default)]
pub struct PlanAggregates {
    pub by_source: BTreeMap<DataSourceKind, SourceCounts>,
    pub by_table: BTreeMap<String, TableCounts>,
    pub total_events: usize,
    pub total_parse_bytes: u64,
    pub total_blob_bytes: u64,
    pub parses_ok: usize,
    pub parses_failed: usize,
    pub parses_not_utf8: usize,
}

/// One detected anti-pattern. The renderer prints these prominently — they're the
/// reason this feature exists.
#[derive(Debug, Clone)]
pub enum PlanSmell {
    /// `count` consecutive single-key reads on `table` with `distinct_keys` distinct
    /// keys. Almost always means the caller forgot to use `read_facts_batch` (or its
    /// equivalent).
    RepeatedSingleKeyReads {
        table: String,
        count: usize,
        distinct_keys: usize,
    },
    /// `count` consecutive `rows == 1` writes on `table`. Means the caller is
    /// inserting one row at a time inside a transaction; switching to a bulk upsert
    /// is usually a one-line change.
    RowByRowWrites { table: String, count: usize },
    /// Same blob fetched from gix more than once during a single query.
    BlobReReads { blob: String, count: usize },
}

impl PlanSmell {
    pub fn tag(&self) -> &'static str {
        match self {
            PlanSmell::RepeatedSingleKeyReads { .. } => "repeated_single_key_reads",
            PlanSmell::RowByRowWrites { .. } => "row_by_row_writes",
            PlanSmell::BlobReReads { .. } => "blob_re_reads",
        }
    }
}

/// Tunables for the smell detector.
#[derive(Debug, Clone, Copy)]
pub struct SmellThresholds {
    pub n_plus_one_min: usize,
    pub row_by_row_min: usize,
    pub blob_reread_min: usize,
}

impl Default for SmellThresholds {
    fn default() -> Self {
        Self {
            n_plus_one_min: 8,
            row_by_row_min: 8,
            blob_reread_min: 2,
        }
    }
}

/// The full plan: events, aggregates, smells, and the query metadata.
#[derive(Debug, Clone)]
pub struct QueryPlan {
    pub events: Vec<AccessEvent>,
    pub aggregates: PlanAggregates,
    pub smells: Vec<PlanSmell>,
    pub meta: QueryMeta,
}

impl QueryPlan {
    pub fn from_events(events: Vec<AccessEvent>, meta: QueryMeta) -> Self {
        let aggregates = aggregate(&events);
        let smells = detect_smells(&events, SmellThresholds::default());
        Self {
            events,
            aggregates,
            smells,
            meta,
        }
    }

    pub fn render_text(&self, verbose: bool) -> String {
        render_text(self, verbose)
    }

    pub fn to_json_v1(&self) -> String {
        to_json_v1(self)
    }
}

fn aggregate(events: &[AccessEvent]) -> PlanAggregates {
    let mut agg = PlanAggregates {
        total_events: events.len(),
        ..Default::default()
    };
    for e in events {
        let src = agg.by_source.entry(e.source).or_default();
        src.events += 1;
        src.elapsed += e.elapsed;
        match &e.op {
            AccessOp::CacheRead {
                table, status, rows, ..
            } => {
                src.reads += 1;
                src.rows += rows;
                let t = agg.by_table.entry((*table).to_string()).or_default();
                t.reads += 1;
                t.read_rows += rows;
                t.elapsed += e.elapsed;
                match status {
                    ReadStatus::Hit => t.read_hits += 1,
                    ReadStatus::Miss => t.read_misses += 1,
                    ReadStatus::Empty => t.read_misses += 1,
                }
            }
            AccessOp::CacheWrite {
                table,
                rows,
                suppressed,
                ..
            } => {
                src.writes += 1;
                src.rows += rows;
                let t = agg.by_table.entry((*table).to_string()).or_default();
                t.writes += 1;
                t.write_rows += rows;
                t.elapsed += e.elapsed;
                if *suppressed {
                    t.writes_suppressed += 1;
                }
            }
            AccessOp::GitTreeWalk { entries, .. } => {
                src.events += 0;
                src.rows += entries;
            }
            AccessOp::GitDiff { records, .. } => {
                src.rows += records;
            }
            AccessOp::GitBlobRead { bytes, .. } => {
                agg.total_blob_bytes += *bytes as u64;
            }
            AccessOp::Parse {
                bytes, outcome, ..
            } => {
                agg.total_parse_bytes += *bytes as u64;
                match outcome {
                    ParseOutcomeTag::Ok => agg.parses_ok += 1,
                    ParseOutcomeTag::Failed => agg.parses_failed += 1,
                    ParseOutcomeTag::NotUtf8 => agg.parses_not_utf8 += 1,
                }
            }
        }
    }
    agg
}

fn detect_smells(events: &[AccessEvent], thresholds: SmellThresholds) -> Vec<PlanSmell> {
    let mut out = Vec::new();

    // Pattern 1: ≥ n_plus_one_min consecutive single-key reads on the same table.
    let mut run_table: Option<&'static str> = None;
    let mut run_keys: Vec<String> = Vec::new();
    for e in events {
        match &e.op {
            AccessOp::CacheRead { table, key, .. } if key.is_single() => {
                if Some(*table) != run_table {
                    flush_n_plus_one(&mut out, run_table, &run_keys, thresholds.n_plus_one_min);
                    run_table = Some(*table);
                    run_keys.clear();
                }
                if let KeyRepr::String(s) = key {
                    run_keys.push(s.clone());
                }
            }
            _ => {
                flush_n_plus_one(&mut out, run_table, &run_keys, thresholds.n_plus_one_min);
                run_table = None;
                run_keys.clear();
            }
        }
    }
    flush_n_plus_one(&mut out, run_table, &run_keys, thresholds.n_plus_one_min);

    // Pattern 2: ≥ row_by_row_min consecutive rows==1 writes on the same table.
    let mut wrun_table: Option<&'static str> = None;
    let mut wrun_count: usize = 0;
    for e in events {
        match &e.op {
            AccessOp::CacheWrite { table, rows, .. } if *rows == 1 => {
                if Some(*table) != wrun_table {
                    flush_row_by_row(&mut out, wrun_table, wrun_count, thresholds.row_by_row_min);
                    wrun_table = Some(*table);
                    wrun_count = 0;
                }
                wrun_count += 1;
            }
            _ => {
                flush_row_by_row(&mut out, wrun_table, wrun_count, thresholds.row_by_row_min);
                wrun_table = None;
                wrun_count = 0;
            }
        }
    }
    flush_row_by_row(&mut out, wrun_table, wrun_count, thresholds.row_by_row_min);

    // Pattern 3: same blob fetched ≥ blob_reread_min times via gix.
    let mut blob_counts: BTreeMap<String, usize> = BTreeMap::new();
    for e in events {
        if let AccessOp::GitBlobRead { blob, .. } = &e.op {
            *blob_counts.entry(blob.clone()).or_insert(0) += 1;
        }
    }
    for (blob, count) in blob_counts {
        if count >= thresholds.blob_reread_min {
            out.push(PlanSmell::BlobReReads { blob, count });
        }
    }

    out
}

fn flush_n_plus_one(
    out: &mut Vec<PlanSmell>,
    table: Option<&'static str>,
    keys: &[String],
    min: usize,
) {
    let Some(table) = table else { return };
    if keys.len() >= min {
        let distinct = {
            let mut s: std::collections::BTreeSet<&String> = std::collections::BTreeSet::new();
            for k in keys {
                s.insert(k);
            }
            s.len()
        };
        out.push(PlanSmell::RepeatedSingleKeyReads {
            table: table.to_string(),
            count: keys.len(),
            distinct_keys: distinct,
        });
    }
}

fn flush_row_by_row(
    out: &mut Vec<PlanSmell>,
    table: Option<&'static str>,
    count: usize,
    min: usize,
) {
    let Some(table) = table else { return };
    if count >= min {
        out.push(PlanSmell::RowByRowWrites {
            table: table.to_string(),
            count,
        });
    }
}

fn render_text(plan: &QueryPlan, verbose: bool) -> String {
    let mut s = String::new();
    let cache_label = if plan.meta.cold_cache {
        "cold (in-memory)"
    } else {
        "persistent"
    };
    s.push_str(&format!(
        "query plan: rows_drained={}, mode={}, cache={}\n",
        plan.meta.rows_drained,
        plan.meta.mode.as_str(),
        cache_label,
    ));
    s.push_str(&format!(
        "elapsed: {:.3}s ({} events)\n\n",
        plan.meta.total_elapsed.as_secs_f64(),
        plan.aggregates.total_events,
    ));

    if !plan.aggregates.by_source.is_empty() {
        s.push_str("by source:\n");
        for (source, counts) in &plan.aggregates.by_source {
            s.push_str(&format!(
                "  {:<10} reads={:<6} writes={:<6} rows={:<8} elapsed={:.3}s\n",
                source.as_str(),
                counts.reads,
                counts.writes,
                counts.rows,
                counts.elapsed.as_secs_f64(),
            ));
        }
        s.push('\n');
    }

    if !plan.aggregates.by_table.is_empty() {
        s.push_str("by table:\n");
        for (table, t) in &plan.aggregates.by_table {
            s.push_str(&format!(
                "  {:<28} reads={:<5} (hit={:<4} miss={:<4}) writes={:<5} ({}suppressed) rows={:<6} elapsed={:.3}s\n",
                table,
                t.reads,
                t.read_hits,
                t.read_misses,
                t.writes,
                t.writes_suppressed,
                t.write_rows,
                t.elapsed.as_secs_f64(),
            ));
        }
        s.push('\n');
    }

    if plan.aggregates.parses_ok
        + plan.aggregates.parses_failed
        + plan.aggregates.parses_not_utf8
        > 0
    {
        s.push_str(&format!(
            "parses: ok={} failed={} not_utf8={} bytes={}\n\n",
            plan.aggregates.parses_ok,
            plan.aggregates.parses_failed,
            plan.aggregates.parses_not_utf8,
            plan.aggregates.total_parse_bytes,
        ));
    }

    if plan.smells.is_empty() {
        s.push_str("smells: none detected\n");
    } else {
        s.push_str("smells:\n");
        for smell in &plan.smells {
            match smell {
                PlanSmell::RepeatedSingleKeyReads {
                    table,
                    count,
                    distinct_keys,
                } => {
                    s.push_str(&format!(
                        "  repeated_single_key_reads  {} count={} distinct_keys={}\n",
                        table, count, distinct_keys,
                    ));
                    s.push_str("    -> looks like an N+1; consider a batched read\n");
                }
                PlanSmell::RowByRowWrites { table, count } => {
                    s.push_str(&format!(
                        "  row_by_row_writes          {} count={}\n",
                        table, count,
                    ));
                    s.push_str("    -> consider a bulk upsert path\n");
                }
                PlanSmell::BlobReReads { blob, count } => {
                    s.push_str(&format!(
                        "  blob_re_reads              {} count={}\n",
                        short_sha(blob),
                        count,
                    ));
                    s.push_str("    -> the blob memo missed; check session reuse\n");
                }
            }
        }
        s.push('\n');
    }

    if verbose && !plan.events.is_empty() {
        s.push_str("events:\n");
        for e in &plan.events {
            s.push_str(&format!(
                "  [{:>4}] {:<8} {} ({:.3}ms)\n",
                e.seq,
                e.source.as_str(),
                render_op(&e.op),
                e.elapsed.as_secs_f64() * 1000.0,
            ));
        }
    }

    s
}

fn render_op(op: &AccessOp) -> String {
    match op {
        AccessOp::CacheRead {
            table,
            key,
            status,
            rows,
        } => format!(
            "{} {} {} key={} rows={}",
            op.tag(),
            table,
            status.as_str(),
            render_key(key),
            rows,
        ),
        AccessOp::CacheWrite {
            table,
            key,
            rows,
            suppressed,
        } => format!(
            "{} {} key={} rows={}{}",
            op.tag(),
            table,
            render_key(key),
            rows,
            if *suppressed { " suppressed" } else { "" },
        ),
        AccessOp::GitTreeWalk { commit, entries } => {
            format!("{} commit={} entries={}", op.tag(), short_sha(commit), entries)
        }
        AccessOp::GitDiff { from, to, records } => format!(
            "{} {}->{} records={}",
            op.tag(),
            from.as_deref().map(short_sha).unwrap_or_else(|| "root".into()),
            short_sha(to),
            records,
        ),
        AccessOp::GitBlobRead { blob, bytes } => {
            format!("{} blob={} bytes={}", op.tag(), short_sha(blob), bytes)
        }
        AccessOp::Parse {
            blob,
            path,
            bytes,
            outcome,
        } => format!(
            "{} blob={} path={} bytes={} outcome={}",
            op.tag(),
            short_sha(blob),
            path,
            bytes,
            outcome.as_str(),
        ),
    }
}

fn render_key(key: &KeyRepr) -> String {
    match key {
        KeyRepr::String(s) => short_sha(s),
        KeyRepr::Composite(parts) => {
            let parts: Vec<String> = parts.iter().map(|p| short_sha(p)).collect();
            format!("({})", parts.join(","))
        }
        KeyRepr::Batch { n } => format!("batch({n})"),
    }
}

fn short_sha(s: &str) -> String {
    if s.len() <= 12 {
        s.to_string()
    } else if s.chars().all(|c| c.is_ascii_hexdigit()) {
        s.chars().take(12).collect()
    } else {
        s.to_string()
    }
}

// ---- JSON ------------------------------------------------------------------

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn to_json_v1(plan: &QueryPlan) -> String {
    let mut s = String::new();
    s.push('{');
    s.push_str(&format!("\"version\":{}", PLAN_OUTPUT_JSON_VERSION));
    s.push_str(",\"query\":");
    s.push_str(&render_query_meta(&plan.meta));
    s.push_str(",\"aggregates\":");
    s.push_str(&render_aggregates(&plan.aggregates));
    s.push_str(",\"smells\":");
    s.push_str(&render_smells(&plan.smells));
    s.push_str(",\"events\":");
    s.push_str(&render_events(&plan.events));
    s.push('}');
    s
}

fn render_query_meta(meta: &QueryMeta) -> String {
    let mut s = String::new();
    s.push('{');
    s.push_str(&format!("\"graphql\":{}", json_escape(&meta.query)));
    s.push_str(",\"variables\":{");
    let mut first = true;
    for (k, v) in &meta.variables {
        if !first {
            s.push(',');
        }
        first = false;
        s.push_str(&format!("{}:{}", json_escape(k), json_escape(v)));
    }
    s.push('}');
    s.push_str(&format!(
        ",\"limit\":{}",
        meta.limit
            .map(|n| n.to_string())
            .unwrap_or_else(|| "null".into())
    ));
    s.push_str(&format!(
        ",\"mode\":{}",
        json_escape(meta.mode.as_str())
    ));
    s.push_str(&format!(",\"cold_cache\":{}", meta.cold_cache));
    s.push_str(&format!(",\"rows_drained\":{}", meta.rows_drained));
    s.push_str(&format!(
        ",\"total_elapsed_micros\":{}",
        meta.total_elapsed.as_micros()
    ));
    s.push('}');
    s
}

fn render_aggregates(agg: &PlanAggregates) -> String {
    let mut s = String::new();
    s.push('{');
    s.push_str(&format!("\"total_events\":{}", agg.total_events));
    s.push_str(&format!(",\"total_parse_bytes\":{}", agg.total_parse_bytes));
    s.push_str(&format!(",\"total_blob_bytes\":{}", agg.total_blob_bytes));
    s.push_str(&format!(",\"parses_ok\":{}", agg.parses_ok));
    s.push_str(&format!(",\"parses_failed\":{}", agg.parses_failed));
    s.push_str(&format!(",\"parses_not_utf8\":{}", agg.parses_not_utf8));
    s.push_str(",\"by_source\":{");
    let mut first = true;
    for (source, counts) in &agg.by_source {
        if !first {
            s.push(',');
        }
        first = false;
        s.push_str(&format!(
            "{}:{{\"events\":{},\"reads\":{},\"writes\":{},\"rows\":{},\"elapsed_micros\":{}}}",
            json_escape(source.as_str()),
            counts.events,
            counts.reads,
            counts.writes,
            counts.rows,
            counts.elapsed.as_micros(),
        ));
    }
    s.push('}');
    s.push_str(",\"by_table\":{");
    first = true;
    for (table, t) in &agg.by_table {
        if !first {
            s.push(',');
        }
        first = false;
        s.push_str(&format!(
            "{}:{{\"reads\":{},\"read_hits\":{},\"read_misses\":{},\"read_rows\":{},\"writes\":{},\"writes_suppressed\":{},\"write_rows\":{},\"elapsed_micros\":{}}}",
            json_escape(table),
            t.reads,
            t.read_hits,
            t.read_misses,
            t.read_rows,
            t.writes,
            t.writes_suppressed,
            t.write_rows,
            t.elapsed.as_micros(),
        ));
    }
    s.push('}');
    s.push('}');
    s
}

fn render_smells(smells: &[PlanSmell]) -> String {
    let mut s = String::new();
    s.push('[');
    for (i, smell) in smells.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push('{');
        s.push_str(&format!("\"kind\":{}", json_escape(smell.tag())));
        match smell {
            PlanSmell::RepeatedSingleKeyReads {
                table,
                count,
                distinct_keys,
            } => {
                s.push_str(&format!(",\"table\":{}", json_escape(table)));
                s.push_str(&format!(",\"count\":{}", count));
                s.push_str(&format!(",\"distinct_keys\":{}", distinct_keys));
            }
            PlanSmell::RowByRowWrites { table, count } => {
                s.push_str(&format!(",\"table\":{}", json_escape(table)));
                s.push_str(&format!(",\"count\":{}", count));
            }
            PlanSmell::BlobReReads { blob, count } => {
                s.push_str(&format!(",\"blob\":{}", json_escape(blob)));
                s.push_str(&format!(",\"count\":{}", count));
            }
        }
        s.push('}');
    }
    s.push(']');
    s
}

fn render_events(events: &[AccessEvent]) -> String {
    let mut s = String::new();
    s.push('[');
    for (i, e) in events.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push('{');
        s.push_str(&format!("\"seq\":{}", e.seq));
        s.push_str(&format!(",\"source\":{}", json_escape(e.source.as_str())));
        s.push_str(&format!(",\"op\":{}", json_escape(e.op.tag())));
        s.push_str(&format!(",\"elapsed_micros\":{}", e.elapsed.as_micros()));
        match &e.op {
            AccessOp::CacheRead {
                table,
                key,
                status,
                rows,
            } => {
                s.push_str(&format!(",\"table\":{}", json_escape(table)));
                s.push_str(&format!(",\"key\":{}", render_key_json(key)));
                s.push_str(&format!(",\"status\":{}", json_escape(status.as_str())));
                s.push_str(&format!(",\"rows\":{}", rows));
            }
            AccessOp::CacheWrite {
                table,
                key,
                rows,
                suppressed,
            } => {
                s.push_str(&format!(",\"table\":{}", json_escape(table)));
                s.push_str(&format!(",\"key\":{}", render_key_json(key)));
                s.push_str(&format!(",\"rows\":{}", rows));
                s.push_str(&format!(",\"suppressed\":{}", suppressed));
            }
            AccessOp::GitTreeWalk { commit, entries } => {
                s.push_str(&format!(",\"commit\":{}", json_escape(commit)));
                s.push_str(&format!(",\"entries\":{}", entries));
            }
            AccessOp::GitDiff { from, to, records } => {
                s.push_str(&format!(
                    ",\"from\":{}",
                    from.as_ref()
                        .map(|f| json_escape(f))
                        .unwrap_or_else(|| "null".into())
                ));
                s.push_str(&format!(",\"to\":{}", json_escape(to)));
                s.push_str(&format!(",\"records\":{}", records));
            }
            AccessOp::GitBlobRead { blob, bytes } => {
                s.push_str(&format!(",\"blob\":{}", json_escape(blob)));
                s.push_str(&format!(",\"bytes\":{}", bytes));
            }
            AccessOp::Parse {
                blob,
                path,
                bytes,
                outcome,
            } => {
                s.push_str(&format!(",\"blob\":{}", json_escape(blob)));
                s.push_str(&format!(",\"path\":{}", json_escape(path)));
                s.push_str(&format!(",\"bytes\":{}", bytes));
                s.push_str(&format!(",\"outcome\":{}", json_escape(outcome.as_str())));
            }
        }
        s.push('}');
    }
    s.push(']');
    s
}

fn render_key_json(key: &KeyRepr) -> String {
    match key {
        KeyRepr::String(s) => format!("{{\"kind\":\"string\",\"value\":{}}}", json_escape(s)),
        KeyRepr::Composite(parts) => {
            let mut s = String::from("{\"kind\":\"composite\",\"parts\":[");
            for (i, p) in parts.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&json_escape(p));
            }
            s.push_str("]}");
            s
        }
        KeyRepr::Batch { n } => format!("{{\"kind\":\"batch\",\"n\":{}}}", n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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
            elapsed: Duration::from_micros(100),
        }
    }

    #[test]
    fn smell_detector_flags_n_plus_one() {
        let events: Vec<AccessEvent> = (0..10)
            .map(|i| read_event(i, "blob_analyses", &format!("k{i}")))
            .collect();
        let smells = detect_smells(&events, SmellThresholds::default());
        assert!(matches!(
            smells.as_slice(),
            [PlanSmell::RepeatedSingleKeyReads { .. }]
        ));
    }

    #[test]
    fn smell_detector_quiet_below_threshold() {
        let events: Vec<AccessEvent> = (0..3)
            .map(|i| read_event(i, "blob_analyses", &format!("k{i}")))
            .collect();
        let smells = detect_smells(&events, SmellThresholds::default());
        assert!(smells.is_empty());
    }
}
