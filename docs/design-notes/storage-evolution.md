# Storage backend evolution: SQLite → DuckDB + dual surface

**Status:** Phase A + B of [`../plan-amendments.md`](../plan-amendments.md).
**Context:** Cloud Claude landed SQLite + bincode'd facts blobs. The switch is a design upgrade, not a scaling fire-drill.

## Sizing on ghg — we're nowhere near SQLite's ceiling

Target repo: ghg ≈ 100k files × 50k commits. Projected table sizes:

| Table | Rows | Size (est.) |
|---|---|---|
| `parsed_blobs` (current SQLite blob-per-file) | 1–5M unique blobs | 5–25 GB |
| `indexed_commits` → `commit_materialization` | 50k | few MB |
| `file_changes` | ~500k | few hundred MB |
| ~~`resolved_call_sites`~~ (decided NOT to persist) | — | 0 |

**Total: ~5–25 GB.** SQLite's practical sweet spot runs to ~500 GB; we're at 1–5%. Not close to wrong on capacity.

So why switch? It's about **query shape**, not size.

## Why the interesting queries are columnar

The queries that justify repograph's existence are almost all analytical:

- Hotspot: `percentile(complexity) × percentile(churn)` across all files.
- Bus factor per subsystem: `GROUP BY directory, author SUM(added_lines)`.
- Trend analysis: window functions over time series.
- Varves-style reports: p90 / p99 / Gini / Pareto / changepoint / Simpson's-paradox checks.
- API stability: scan all exports at HEAD, join against history per export.

All of these are set-oriented aggregations over many rows, few columns. That's the textbook case for columnar execution. DuckDB vectorized execution is 10–100× faster than row-oriented SQLite on the same data for these shapes.

Point-lookup queries (adapter resolving `(blob_sha, analyzer_id) → facts`) are a minority, and DuckDB handles them fine with `PRIMARY KEY` indexes — not with SQLite's elegance on that specific shape, but still sub-millisecond.

## The real design change: stop storing facts as BLOBs

The current `parsed_blobs.facts BLOB` (bincode-encoded `Facts`) makes aggregation impossible without deserializing every blob. Switching to DuckDB without this change buys very little.

Normalize into per-kind typed tables:

```sql
function_decls(blob_sha, ordinal, name, is_exported, is_async, loc, start_line, end_line)
arrow_function_decls(blob_sha, ordinal, binding_name, is_exported, loc)
class_decls(blob_sha, ordinal, name, is_exported, loc, ctor_count)
methods(blob_sha, class_ordinal, ordinal, name, is_static, kind)
interfaces(blob_sha, ordinal, name, is_exported, loc)
type_aliases(...)
enum_decls(...)
imports(blob_sha, ordinal, specifier, is_type_only, has_default, has_namespace)
named_imports(blob_sha, import_ordinal, ordinal, local_name, imported_name)
exports(blob_sha, ordinal, kind, name, source_specifier)
call_sites(blob_sha, ordinal, caller_ordinal, receiver_syntax, method_name, line, col)
```

Now:
- `SELECT COUNT(*) FROM function_decls WHERE is_exported AND is_async` is a vectorized scan over two boolean columns. Milliseconds on tens of millions of rows.
- Columnar compression crushes boolean flags and repeated string values (`"react"`, `"lodash"` appear in thousands of imports) so the normalized layout ends up **smaller** than the blob layout despite having more rows.
- Trustfall property/edge resolvers become SQL selects, not blob deserializations.

## Dual API surface: Trustfall for graphs, SQL for analytics

Trustfall is a graph-traversal language. It cannot efficiently express:

- Percentile-based filters (`top 10%`)
- GROUP BY TOP-N-per-group
- Window functions
- Time-series rollups

Forcing these through Trustfall either bakes analytics into the schema (coupling, accretion) or forces app-code aggregation (loses the columnar speedup that's the whole point). The right answer is a **peer SQL read surface over the same DuckDB cache**:

```
┌─────────────────────┐   ┌───────────────────────┐
│ Trustfall adapter   │   │ SQL views / analytics │
│ (graph traversal)   │   │ (aggregations, stats) │
└──────────┬──────────┘   └──────────┬────────────┘
           └───────────┬─────────────┘
                       │
              ┌────────▼─────────┐
              │ repograph::cache │
              │    (DuckDB)      │
              └──────────────────┘
```

Both surfaces read from the same normalized tables. Neither is derived from the other; they're peers. This is how Sourcegraph is architected (Zoekt + symbol index for code-structural queries, Postgres for analytics).

## Adapter batching discipline — the Trustfall story only works if we enforce it

Every `resolve_neighbors` / `resolve_property` call MUST coalesce its batch of N parent vertices into **one** parameterized SQL query. `WHERE parent_id IN (…)`. Never per-vertex.

CI test: count SQL round trips per fixture Trustfall query, assert it's bounded by query **depth**, not vertex count. Without this test, the whole architecture's perf story breaks and nobody notices until ghg performance collapses.

Codified in spec `r[api.adapter.*]` (landing in Phase B).

## Escape hatches we haven't needed yet

Genuinely plausible future pressure points:

1. **Analytics workload stresses DuckDB beyond expected.** Export to Parquet (`COPY (SELECT …) TO 'out.parquet'`). Downstream tools consume Parquet directly. DuckDB keeps the live write-path.
2. **Graph traversal at extreme scale.** Load the call graph into in-memory `petgraph::Graph` on first query, serve subsequent queries against that. Same storage, different query path. rust-analyzer does this.
3. **(Out of scope for this tool)** Multi-repo unified queries. Would need Postgres + partitioning, or Parquet-per-repo + DuckDB federation. User has explicitly said single-repo only.

## Concrete trigger criteria

If any of these fire, the storage choice needs revisiting. None are close.

- Single-repo DB file exceeds ~200 GB.
- 95th-percentile analytical query exceeds ~2 seconds on warm cache with correct indexes.
- Concurrent indexers writing to one DB (which our architecture explicitly avoids).
- Recursive CTEs at > 10-level depth routinely required by the adapter.
- Cross-repo unified queries become a product requirement. (Explicitly not planned.)

## DuckDB Rust binding caveat

`duckdb-rs` is good but newer than `rusqlite`. Error-handling ergonomics and edge-case coverage are slightly rougher. Phase A calls for a **half-day spike** before committing — batched-insert throughput, point-lookup latency, ergonomics check — so we find out about binding issues before rewriting the cache layer.

Target throughputs to clear in the spike:
- Batched inserts ≥ 50k rows/sec sustained.
- Point lookup p99 ≤ 1 ms warm.
- No ergonomic surprises that would force a large rewrite.

If any of these miss by >2×, stop and reconsider. DuckDB 1.x on our workload should clear all three.

## What stays

- Single embedded DB file, no server. Same operational footprint as SQLite.
- Migrations (idempotent, applied-on-open, version-gated).
- Single-writer constraint (DuckDB same as SQLite; matches our indexer).
- `CacheReader` trait keeping SQL types out of downstream layers.
