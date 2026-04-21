# Lazy vs Batch Indexing

**Status:** Agreed. Informs Phase Pre-A in [`../plan-amendments.md`](../plan-amendments.md).
**Context:** This pivot happened after the cloud Claude instance finished the original plan, which implemented a batch-indexing model. The implementation needs to be reshaped before Phase A (DuckDB migration).

## Three models we considered

**Batch (original plan).** `repograph index <repo>` walks all history, parses everything, populates cache. Queries require the index to be complete (or deliberately partial).
- Pro: predictable query performance, simple mental model, analytical completeness.
- Con: heavyweight startup (~30–90 min on ghg), awkward first-run UX, can't query a repo you haven't indexed.

**Fully lazy.** No explicit index phase. Queries pull what they need from git live, populating the cache as a side effect.
- Pro: immediate interactivity, pay-per-query.
- Con: first-query latency can be huge without the user knowing why; reader/writer mixing complicates cache semantics; analytical queries over "all history" still need everything.

**Hybrid (chosen).** Eager on open = cheap data only; lazy on query = expensive data; optional warm primitive for users who want the batch-experience for analytics.

## What goes where in the hybrid

Cost asymmetry makes the right split obvious: commit DAG is ~100× cheaper than diff records, which is ~100× cheaper than parse facts. Treating them as a single "index phase" overcharges the cheap stuff.

| Data | Cost (ghg-scale) | When |
|---|---|---|
| Commit DAG (sha, parents, author, ts) | seconds | Eager on `Cache::open` |
| Tree listings per commit | cheap per commit, expensive across all | Lazy, per-query |
| Diff records with rename detection | minutes across full history | Lazy, per-query |
| Parse facts per blob | hours cold across full history | Lazy, per-blob |

Eager commit-DAG hydration lets queries choose revisions without parsing anything. That's the minimal state a sensible query planner needs.

`repograph warm [--revisions=all|last-year|head]` stays available as an opt-in prefetch for analytical workloads. It drives the same lazy-fill paths queries would — no duplicate code path.

## Why batch was the wrong default

Every mature code-understanding tool built around this shape is lazy: rust-analyzer (builds crate graph eagerly, defers symbol resolution), Sourcegraph (lazy blob fetch + precomputed symbol indexes), the TypeScript language server (tsconfig-driven but lazy per-file type resolution), even `git log --follow` itself (walks only what's needed).

Batch-indexing is a database-ism. Treating the DuckDB layer as a **cache** (where git is source of truth) rather than an **index** (where the DB is authoritative and must be complete) is the correct model.

## What gets harder

1. **Reader/writer coordination mid-query.** Query A triggers a parse; query B hits the same blob before A finishes. Solution: fill coalescing — a `DashMap<FillKey, Shared<Future>>` so N concurrent requests for the same blob trigger exactly one parse. Plus DuckDB's MVCC at the storage layer. Codified in `r[cache.lazy.coalescing]`.

2. **Query cost becomes harder to predict from outside.** "Give me callers of foo" might take 5 ms or 5 min depending on cache state. Mitigation: progress events on `QuerySession` (`BlobsParsed`, `RevisionsWalked`) so callers can display what's happening. Ties into existing `r[observe.progress-reporting]`.

3. **Transactional consistency against a moving git repo.** If HEAD advances mid-query, which state does the query see? A `QuerySession` captures ref state on creation and stays pinned. Straightforward but needs to be explicit in the API.

4. **Analytical queries can hide work.** `SELECT percentile(loc) FROM function_decls` looks cheap but could trigger "parse the entire repo" if the cache is cold. Mitigation discussed below.

## SQL surface honesty — the one load-bearing trade-off

The dual-surface architecture (Trustfall for graph walks, SQL for analytics) collides with lazy filling. Two options:

**Option 1 (chosen): SQL surface is strictly read-only against cache state.** Missing data = missing rows. Users who want complete aggregates run `warm` first.
- Pro: SQL behavior is fully deterministic; no hidden query cost.
- Con: "why is my p90 weird?" because half the commits aren't parsed yet.

**Option 2 (rejected): SQL surface optionally triggers fills.** `Cache::query(sql, fill_policy)`.
- Pro: analytical queries can be self-contained.
- Con: opens the door to surprising query latency on the surface where people least expect it.

Pick Option 1. Maps to how every analytical tool sane about caching works (BigQuery / Snowflake / DuckDB-over-Parquet — none of them transparently pull data mid-query). Trustfall queries, by contrast, can opt into "fill as you traverse" because the caller already knows they're walking the graph.

## What stays the same

- DuckDB + normalized facts (Phase A). Unchanged.
- Schema (`schema.graphql`). Unchanged.
- Trustfall adapter batching discipline (Phase B). Unchanged — resolvers now occasionally trigger a fill before reading, but the batching contract holds.
- Call graph resolver (Phase C). Unchanged — still stateless, still query-scoped memoization.
- Existing in-process memoization (`facts_memo`, `blob_memo`, `snapshots` on `RepographModel`). Unchanged — these stay as the in-process hot cache; the persistent DuckDB cache sits behind them.

## Signals we got this right

- `r[cache.resumable.*]` requirements collapse into `r[cache.lazy.*]` — smaller, clearer, same correctness claim (no torn writes).
- `indexed_commits` table refactors into `commit_materialization` with per-kind granularity (`has_tree`, `has_diff`, `has_blob_coverage`). More honest about what's cached vs. what isn't.
- The CLI's `index` command becomes `warm` with zero semantic change for users who still want to type it.
- The library is usable against a fresh repo immediately — no `cargo run --bin repograph-index ghg && sleep 90m` ritual.

## References

- Conversation that produced this decision: the session after `plan-amendments.md` was originally written.
- rust-analyzer's crate graph loading: eagerly loads Cargo.toml graph, lazily indexes symbols per crate as queries touch them.
- Sourcegraph blobstore + symbol index architecture: blob pulls are lazy, symbol indexes are precomputed but partial coverage is explicitly surfaced in the UI.
