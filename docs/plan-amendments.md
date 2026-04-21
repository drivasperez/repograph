# Plan Amendments — Post-Handoff Work

This file is **not** for the cloud Claude instance running the original plan. It documents changes to apply **after** that instance finishes implementing [`plan.md`](plan.md) + [`spec/repograph.md`](spec/repograph.md). A local Claude (most likely me) will execute these amendments, reconciling them with whatever actually landed.

Four amendments, in order of how load-bearing they are:

1. **Phase Pre-A** — restructure the cache as lazy/on-demand rather than "explicit index phase, then query." Eager commit-DAG metadata at open; tree listings, diff records, and parse facts fill lazily as queries touch them. `repograph warm` becomes an optional prefetch, not a prerequisite. Rationale in [`design-notes/lazy-indexing.md`](design-notes/lazy-indexing.md).
2. **Phase A** — switch the cache backend from SQLite to DuckDB and normalize parse facts from opaque BLOBs into per-kind typed tables.
3. **Phase B** — add a second API surface (read-only SQL views) alongside the Trustfall adapter, plus codify adapter batching discipline in the spec.
4. **Phase C** — add call-graph extraction, resolution, and schema — lifting callslice's resolver logic.

**Why not in the original plan?** All four were decided after the original plan was handed off. The original plan stays stable so the cloud instance has an unmoving target. Phase Pre-A in particular was decided in the session *after* the spike-level amendments — cloud Claude's SQLite + batch-indexing implementation is what we're pivoting from, and the pivot was not foreseen when the original plan was frozen.

## Prerequisites (check before starting)

After cloud Claude finishes, confirm the state before applying amendments:

```bash
cargo check                         # library builds
cargo test                          # tests pass
tracey status                       # coverage reflects Phase 0–6 completion
```

Read `docs/plan.md` §3 "Current state" expecting it to now say Phases 0–6 are complete. Read the actual `src/cache.rs`, `src/analysis.rs`, `src/model.rs` to see what shape they took — cloud Claude may have made minor design choices differently from what's anticipated below. Reconcile before editing.

In particular, verify:
- The cache API is behind a trait (`CacheReader` or similar) — if not, refactor to introduce one before Phase A. Design rationale in `plan.md` §"Design now, to avoid regretting SQLite later".
- The analysis layer's `Facts` type is clearly separable from its storage representation — Phase A collapses the storage blob into typed columns, so an in-memory struct that currently round-trips through bincode/rkyv is fine as long as it doesn't mix storage concerns with extraction.
- Whether the current code has an explicit `Cache::index(...)` / CLI `index` command that is a precondition of queries. Phase Pre-A removes this as a precondition; it may remain as an optional warming primitive.

---

## Phase Pre-A — Lazy cache, no mandatory index phase

### Rationale

The original plan's implicit contract is "run `repograph index`, then query." That's a legacy of thinking of the DuckDB/SQLite layer as an index; it's better modeled as a **cache**, with git as the source of truth. Every mature code-understanding tool I can think of (rust-analyzer, Sourcegraph, the TS language server) is lazy at the edges.

The problem with batch-only:
- Heavyweight for exploratory use — you pay 30–90 minutes at ghg scale before your first query can return.
- Analytical queries (`"whole-repo percentile of complexity"`) still need everything parsed, but exploratory queries (`"what's at HEAD"`, `"history of one file"`) need almost nothing.
- Queries that didn't touch historical blobs shouldn't have to pay for parsing them.

The hybrid model:

| Data | When populated |
|---|---|
| Commit DAG (sha, parents, author, committer ts) | Eager, on `Cache::open` (seconds for 50k commits on ghg) |
| Tree listings per commit (path → blob_sha) | Lazy, first time a query touches that commit |
| Diff records with rename detection | Lazy, first time a query touches those two commits |
| Parse facts per blob | Lazy, first time a query needs facts for that blob |

An explicit `repograph warm [--revisions=all|last-year|head]` primitive remains available for users who know they're about to run a whole-history aggregation.

See [`design-notes/lazy-indexing.md`](design-notes/lazy-indexing.md) for the full rationale, the concurrency/determinism implications, and the SQL-surface honesty trade-off.

### Spec diffs to apply

Target file: `docs/spec/repograph.md`.

#### Rewrite §4.4 "Resumability" → §4.4 "Lazy Fill"

The existing `cache.resumable.*` requirements conflate two separate things: (a) the cache remaining consistent across indexer interruptions, (b) the need for an explicit indexing phase that could be interrupted in the first place. Under the lazy model (b) goes away; (a) reduces to "transactional writes per fill," which is much smaller.

Old:
```
r[cache.resumable.checkpoints]
The indexer MUST commit SQLite transactions at checkpoint boundaries, so that an interrupted
indexing run loses at most the most recent uncommitted batch.

r[cache.resumable.commit-status]
The `indexed_commits` table MUST record, for each commit that the indexer has visited,
whether its tree and diff have been fully processed. Restarting an indexing run MUST skip
commits already marked complete.

r[cache.resumable.no-partial-rows]
It MUST NOT be possible for an interrupted run to leave a commit marked "complete" while
some of its blobs are unparsed. This invariant MUST be enforced by the ordering of writes
within a transaction.
```

New:
```
r[cache.lazy.fill-transactional]
Each lazy fill (tree listing, diff record set, blob parse result) MUST be written to the
cache inside a single transaction. An interrupted fill MUST leave the cache in a state
consistent with "this data has not yet been populated"; partial results are forbidden.

r[cache.lazy.idempotent]
Fills MUST be idempotent on `(commit_sha, path)` for tree entries, `(commit_sha,
parent_sha, path)` for diff records, and `(blob_sha, analyzer_id)` for parse results.
Multiple queries that race to populate the same cell MUST converge on the same state
without error.

r[cache.lazy.coalescing]
The library MUST coalesce concurrent in-process fills of the same key so that N concurrent
queries asking for the same blob's parse facts trigger at most ONE underlying parse. This
prevents thundering-herd parsing under concurrent query load.
```

#### Rewrite `cache.resumable.no-partial-rows`'s semantic cousin — the invariant that "indexed_commits" represents — into a table-shape requirement:

```
r[cache.lazy.tree-listings-table]
The `tree_listings` table (or equivalent materialization) MUST be keyed by
`(commit_sha, path)`. The presence of any row for a given `commit_sha` MUST NOT be
interpreted as "this commit's tree is fully cached"; completeness is tracked separately.

r[cache.lazy.commit-materialization-log]
A `commit_materialization` table MUST record, per commit, whether each materialized data
kind (tree | diff-vs-parent | blob-parse-coverage) has been fully populated. Queries MUST
consult this table before trusting aggregation results that depend on a commit being
complete. Partially-materialized commits MUST be completable by a later fill without
rework of already-present rows.
```

#### Add new subsection "Open semantics"

Immediately after §4.1:

```
### 4.1a Open Semantics

r[cache.open.eager-commit-dag]
`Cache::open` MUST populate the commit DAG (one row per commit: sha, author, committer_ts,
parent shas) eagerly before returning. This is the only eager materialization; everything
else fills lazily on query.

r[cache.open.no-index-phase]
`Cache::open` MUST NOT require a prior `repograph index` invocation. A freshly-opened cache
against an unseen repository MUST be queryable immediately; missing data fills lazily.

r[cache.open.warm-optional]
The library MAY expose a `Cache::warm(scope)` primitive that proactively triggers the same
lazy-fill paths that queries would. `warm` MUST NOT be a precondition of any query; it's a
latency optimization only.
```

### Plan diffs to apply

Target file: `docs/plan.md`.

- §5 Phase 2 ("Parse cache") — delete the `Deliverables` point about "Interruption tests: start indexing, kill mid-transaction..." and replace with "Lazy-fill tests: open a cache against a non-trivial repo, issue concurrent queries that race to populate the same blob, assert coalescing invariant and per-row idempotency."
- §5 Phase 6 — the CLI's `repograph index` command becomes `repograph warm` (or stays as an alias that delegates to warm). No behavior change for users who type it.
- §3 "Current state" — when this file is eventually folded back in, note that the "indexed_commits" concept is replaced by "commit_materialization" with per-kind granularity.

### Implementation steps

1. **Add a materialization tracker.** New table `commit_materialization(commit_sha, has_tree, has_diff, has_blob_coverage, materialized_at)`. Written as part of each lazy fill's transaction.
2. **Teach the model layer to fill-then-read.** Every `RepographModel::snapshot(sha)`, `changes_at(sha)`, blob-fetch, and `analyze_blob(blob_sha)` call site becomes "check cache, fill on miss, read." The existing structure (looking at `src/model.rs`) has memoization maps already — good; those stay, they just fill the cache-backed store in addition to the in-process one.
3. **Introduce fill coalescing.** A `DashMap<FillKey, Shared<OwnedFuture>>` on the model (or cache) deduplicates concurrent fills. Requires picking between sync+Mutex (good enough given existing Mutex-based memoization) or async (larger rework). **Prefer sync** — matches the current code shape and avoids dragging in a runtime.
4. **Expose `warm(scope: WarmScope)`.** Scopes: `Head`, `Branch(name)`, `RevisionsInRange { from, to }`, `All`. Implementation is a loop over the relevant commit SHAs calling the same per-revision fill paths a query would.
5. **Rename the CLI `index` command** to `warm`, or keep both and have `index` delegate.
6. **Add `repograph::observe` progress channels to the fill paths.** Queries can be slow when cold; callers need to see why. This aligns with the existing `r[observe.progress-reporting]` requirement.

### Tests to add

- `cache::tests::open_without_index` — open a cache against a fresh repo; immediately query Head.file("README.md").lines; assert it returns correctly without any prior `warm` call.
- `cache::tests::lazy_fill_coalescing` — two threads call `analyze_blob` on the same blob; instrument the underlying parser-call count; assert it ran exactly once.
- `cache::tests::warm_optional` — open → query once (populates partially) → run a completely different query (populates more) → `warm(All)` completes without re-running previously populated fills. Uses counters on the parse path to confirm no duplicate work.
- `cache::tests::materialization_log_consistency` — after an interrupted fill (simulated via panic in the fill closure), verify `commit_materialization.has_tree` is not set to true, so a retry re-fills.

### Exit criterion

All `cache.open.*`, `cache.lazy.*` requirements covered in tracey. A repro of "open ghg, run `Head.files[0].lines`, return in <5 seconds end-to-end" (measured; this is an experiment, not a contract).

---

## Phase A — SQLite → DuckDB with normalized fact tables

### Rationale

The original plan picked SQLite with `(blob_sha, analyzer_id) → facts BLOB`. For our single-repo analytical workload this is leaving performance on the table:

- The interesting queries are analytical (hotspots, bus factor, trends, varves-style reports). Columnar execution speeds these up 10–100× on the same data.
- Opaque blob storage means every aggregation deserializes. Normalized columns let DuckDB scan without touching the raw facts.
- Single-repo scope removes SQLite's only differentiator (embedded multi-tenant footprint). DuckDB is embedded too.
- The organization is already pro-DuckDB — operational familiarity is a given.

Decision discussed in the conversation preceding this file; see that thread for the longer reasoning and a concrete `~10–50 GB final DB size, well within DuckDB's sweet spot` sizing argument.

### Spike first (half day, before touching anything else)

Before rewriting the cache layer, validate the `duckdb` Rust crate for our workload:

1. Add `duckdb = "<pinned version>"` to a scratch crate (not repograph yet).
2. Create `blob_analyses` + `function_decls` tables with PRIMARY KEY.
3. Batched insert: 100k blobs × ~20 function_decls/blob. Measure throughput.
4. Point lookup: `SELECT * FROM blob_analyses WHERE blob_sha = ?` × 10k iterations. Measure p50 / p99.
5. Aggregation: `SELECT COUNT(*) FROM function_decls WHERE is_exported AND is_async`. Measure.
6. Concurrent read while writer holds a transaction.

Exit criteria for the spike:
- Batched insert throughput ≥ 50k rows/sec sustained (typical rusqlite-WAL baseline).
- Point lookup p99 ≤ 1ms on warm cache.
- No ergonomics surprises in the `duckdb` crate that would force a large rewrite — error types, connection lifecycle, parameter binding should feel like `rusqlite`.

If any of these fail by more than 2×, stop and reconsider. DuckDB 1.x on our single-node workload should clear all three comfortably; if it doesn't, there's something wrong we need to understand before committing.

### Spec diffs to apply

Target file: `docs/spec/repograph.md`, §4 "Parse Cache (SQLite)".

#### Rename §4

```
## 4. Parse Cache (SQLite)        →        ## 4. Parse Cache (DuckDB)
```

#### Replace `cache.backend.sqlite`

Old:
```
r[cache.backend.sqlite]
The persistent index MUST be a single SQLite database file (default `.repograph/index.db`). Alternative backends (sled, redb, JSON) are explicitly rejected for v1.
```

New:
```
r[cache.backend.duckdb]
The persistent index MUST be a single DuckDB database file (default `.repograph/index.duckdb`). The backend is chosen because our workload is analytical-heavy (aggregations, percentiles, time-series rollups) on a single-repo scope, where columnar execution pays off. Alternative backends (SQLite, sled, Postgres, Parquet-only) are explicitly rejected for v1.
```

#### Replace `cache.sqlite.pragmas`

Old:
```
r[cache.sqlite.pragmas]
On open, the database MUST be configured with `journal_mode=WAL`, `synchronous=NORMAL`, `foreign_keys=ON`, and a non-trivial `mmap_size`. These are chosen for durability-vs-throughput at indexing scale.
```

New:
```
r[cache.duckdb.settings]
On open, the database MUST be configured with an explicit `memory_limit`, a `threads` value matched to the host core count, and `access_mode = 'read_write'` for indexer connections / `'read_only'` for query-only connections. The indexer MUST NOT open the database in auto-commit mode; it MUST explicitly manage transactions around batched inserts.
```

#### Delete `cache.parsed-blobs.facts-format`

Remove the requirement outright — facts are no longer a binary blob. Record-level format is governed by the per-fact-table schemas below.

#### Revise `cache.parsed-blobs.table`

Old:
```
r[cache.parsed-blobs.table]
The `parsed_blobs` table MUST use `(blob_sha, analyzer_id)` as its primary key, where `analyzer_id` references the `analyzers` table. This makes parse results content-addressed and versioned.
```

New:
```
r[cache.blob-analyses.table]
The `blob_analyses` table MUST record, for each parsed blob, its primary key `(blob_sha, analyzer_id)`, its `parse_status` (`ok` | `failed` | `not_utf8`), language, total line count, blank line count, and the timestamp the analysis was produced. This is the metadata record; the detailed facts live in the normalized per-fact-kind tables below.
```

#### Revise `cache.parsed-blobs.idempotent`

Rename to `cache.blob-analyses.idempotent` and update references to the renamed table; semantic unchanged (INSERT OR IGNORE on conflict).

#### Add new subsection: Normalized Fact Tables

Add after the existing "Content-Addressed Parse Cache" subsection and before "Resumability":

```
### 4.4 Normalized Fact Tables

r[cache.facts.normalized]
Parse facts MUST be stored in per-kind normalized tables, not as opaque serialized blobs. Column-oriented storage over these tables is what makes analytical queries (aggregations, percentiles, time-series rollups) fast enough to be useful.

r[cache.facts.function-decls-table]
The `function_decls` table MUST be keyed by `(blob_sha, ordinal)` where `ordinal` is the 0-based index of the declaration within the blob. Columns: `name` (VARCHAR NULL), `is_exported` (BOOLEAN), `is_async` (BOOLEAN), `loc` (INTEGER), `start_line` (INTEGER), `end_line` (INTEGER).

r[cache.facts.arrow-functions-table]
The `arrow_function_decls` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `binding_name` (VARCHAR NULL), `is_exported` (BOOLEAN), `loc` (INTEGER).

r[cache.facts.class-decls-table]
The `class_decls` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `name` (VARCHAR NULL), `is_exported` (BOOLEAN), `loc` (INTEGER), `ctor_count` (INTEGER), `start_line` (INTEGER), `end_line` (INTEGER).

r[cache.facts.methods-table]
The `methods` table MUST be keyed by `(blob_sha, class_ordinal, method_ordinal)`. Columns: `name` (VARCHAR), `is_static` (BOOLEAN), `kind` (VARCHAR: `method` | `get` | `set` | `constructor`).

r[cache.facts.interfaces-table]
The `interface_decls` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `name` (VARCHAR), `is_exported` (BOOLEAN), `loc` (INTEGER).

r[cache.facts.type-aliases-table]
The `type_alias_decls` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `name` (VARCHAR), `is_exported` (BOOLEAN), `loc` (INTEGER).

r[cache.facts.enums-table]
The `enum_decls` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `name` (VARCHAR), `is_exported` (BOOLEAN), `loc` (INTEGER).

r[cache.facts.imports-table]
The `imports` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `specifier` (VARCHAR), `is_type_only` (BOOLEAN), `has_default` (BOOLEAN), `has_namespace` (BOOLEAN). Named imports live in a separate child table.

r[cache.facts.named-imports-table]
The `named_imports` table MUST be keyed by `(blob_sha, import_ordinal, ordinal)` and reference a parent row in `imports`. Columns: `local_name` (VARCHAR), `imported_name` (VARCHAR).

r[cache.facts.exports-table]
The `exports` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `kind` (VARCHAR: `named` | `default` | `star` | `from`), `name` (VARCHAR NULL), `source_specifier` (VARCHAR NULL).
```

(Note: the `call_sites` table is specified separately in Phase C below.)

### Implementation steps

1. Add `duckdb` to `Cargo.toml`, remove `rusqlite` (or whatever SQLite crate landed).
2. Rewrite migrations to DuckDB DDL for the new normalized schema.
3. Rewrite `repograph::cache` public API to match:
   - `Cache::open(path)` — unchanged signature, DuckDB internals.
   - Writer API moves from `insert_blob(blob_sha, facts_blob)` to per-kind insert helpers (or one `insert_analysis(blob_sha, analysis_id, facts: Facts)` that fans out to the normalized tables under one transaction). Prefer the latter — callers shouldn't need to know the table decomposition.
   - Reader API: `get_blob_analysis(blob_sha, analyzer_id) -> Option<Facts>` reconstructs the `Facts` struct from normalized rows via a multi-table SELECT (one query, multiple result sets or LEFT JOINs on ordinal).
4. Update `repograph::analysis` — the `Facts` type stays as the in-memory representation; only its storage shape changes.
5. Update `repograph::model` — Trustfall adapter's property/edge resolvers can now read directly from typed columns where they used to deserialize. This is where the adapter batching discipline in Phase B applies. Until Phase B, keep behavior-preserving.
6. Update tests. Every test that asserted on stored blob format needs retargeting to the new table schema.

### Tests to add

- `cache::tests::round_trip_all_fact_kinds` — write one blob with every kind of declaration, read it back, assert exact equality of the `Facts` struct.
- `cache::tests::aggregation_shape` — given 100 blobs of known content, assert aggregation queries return correct counts. (Smoke test that normalized storage actually enables aggregation.)
- `cache::tests::schema_migration` — simulate opening a V1 (SQLite-era) DB, assert a clean error. Simulate opening a DuckDB of the current version, assert success. No attempt to migrate data across backends — assumption is the old DB is thrown away.
- `cache::bench::batched_insert` (not required to pass in CI, but recorded) — confirm throughput matches the spike measurement.

### Exit criterion

All `cache.*` requirements covered in tracey. `cargo test` green. A hand-run aggregation query against a non-trivial fixture (say, a few thousand blobs) completes in < 100ms.

---

## Phase B — Dual API surface + adapter batching discipline

### Rationale

Trustfall is a graph-traversal language. It cannot efficiently express:
- Percentile-based filters (`top 10% by complexity`)
- GROUP BY TOP-N-per-group
- Window functions (rolling averages, cumulative counts)
- Time-series rollups

Forcing these through Trustfall either bakes analytics into the schema (coupling) or forces app-code aggregation (losing columnar speedup). The correct answer is a second, peer API surface: read-only SQL over the same cache. Both surfaces read from the same normalized DuckDB tables.

Additionally: the Trustfall adapter must enforce per-edge batching discipline so that naïve-looking GraphQL queries don't devolve into N+1 SQL round trips. Without this, the whole architecture's performance story breaks.

### Spec diffs to apply

Target file: `docs/spec/repograph.md`.

#### Add new section §10 "API Surfaces"

Insert between the current §9 "Public API Stability" and end of file:

```
## 10. API Surfaces

Repograph exposes two query surfaces over the same DuckDB cache: a Trustfall-based graph-traversal API for shape-based queries, and a read-only SQL view layer for analytical queries. Neither is derived from the other; they are peers.

### 10.1 Trustfall Surface Scope

r[api.surfaces.trustfall-scope]
The Trustfall schema MUST expose properties and edges that naturally traverse the repository graph. It MUST NOT expose properties whose resolution requires non-trivial aggregation (percentiles, window functions, GROUP BY TOP-N). Such queries belong on the SQL surface.

r[api.surfaces.trustfall-materialization]
Summary properties (e.g. `Directory.fileCount`, `File.lineCount`) MAY appear on the Trustfall surface only if they are materialized by the indexer as columns, or resolvable via a single aggregation query with bounded cost. Dynamic-cost properties are forbidden.

### 10.2 SQL View Surface

r[api.surfaces.sql-views]
The library MUST expose a read-only SQL query API (`Cache::query(sql: &str) -> Result<RowSet>`) for analytical workloads. This API MUST use a dedicated read-only connection (`access_mode = 'read_only'`) and MUST NOT allow writes, DDL, or schema mutation.

r[api.surfaces.sql-schema-public]
The set and schema of tables exposed to the SQL surface is part of the public API and MUST be versioned under the same SemVer contract as the Trustfall schema. Removing a column or changing its type is a breaking change.

r[api.surfaces.sql-schema-published]
The library MUST expose `Cache::sql_schema() -> &'static str` returning the full DDL (CREATE TABLE statements) for the SQL-visible tables. CI MUST enforce that this DDL matches what the cache actually creates.

### 10.3 Adapter Batching Discipline

r[api.adapter.batching]
Every `Adapter::resolve_property` and `Adapter::resolve_neighbors` implementation MUST issue at most ONE SQL query per call (not per input vertex). The adapter MUST coalesce the input batch of vertices into a single IN-list query, then distribute results back to their originating vertices.

r[api.adapter.prepared-statements]
Prepared statement handles MUST be cached per-adapter-session. Repeated edge traversals within a single Trustfall query MUST reuse prepared statements, not re-parse them.

r[api.adapter.filter-pushdown]
When a `@filter` directive maps to a SQL predicate expressible on an edge-resolution query (e.g. `is_exported = true`), the adapter MUST push the filter into the SQL WHERE clause rather than fetching all candidates and filtering in Rust.

r[api.adapter.roundtrip-bound]
For every supported Trustfall query shape, the number of SQL round trips MUST be bounded by the depth of the query, not by the total vertex count. A CI test MUST enforce this on a representative fixture-repo suite.
```

### Implementation steps

1. `repograph::cache` gets a `fn query(&self, sql: &str) -> Result<RowSet>` method backed by a read-only DuckDB connection. `RowSet` is iterator-shaped, returning Arrow `RecordBatch` or `Vec<Row>` (decide based on `duckdb` crate ergonomics; Arrow is the better long-term choice for downstream consumers).
2. `fn sql_schema() -> &'static str` — generated at compile time from the migration DDL. Snapshot-tested.
3. Trustfall adapter refactor for batching:
   - Audit every `resolve_property` / `resolve_neighbors` impl. Confirm none do per-vertex queries.
   - Add a `BatchedResolver` helper macro or trait that takes `Vec<(VertexId, Vertex)>` and a SQL builder closure, coalesces, issues one query, demuxes back. Prefer a typed helper over a macro.
   - Cache `PreparedStatement` handles on the adapter.
4. Roundtrip-bound CI test:
   - Wrap the DuckDB connection in a counter. For each fixture Trustfall query, assert `query_count ≤ depth(query) + small_constant`.
   - Add 5–10 representative query shapes covering: tree walk, file history, call graph neighborhood, filtered decl scan, multi-hop traversal.

### Tests to add

- `api::tests::sql_schema_snapshot` — DDL from `Cache::sql_schema()` matches the checked-in snapshot. Breaks intentionally on schema changes so they land deliberately.
- `api::tests::sql_surface_read_only` — attempt to INSERT/UPDATE/CREATE via `Cache::query`, assert error.
- `adapter::tests::batching_bound` — per the CI test above.
- `adapter::tests::filter_pushdown` — instrument the SQL log for specific queries; assert the WHERE clause contains the pushed-down predicate.

### Exit criterion

All `api.*` requirements covered in tracey. The batching CI test passes for every query shape we've documented. `Cache::sql_schema()` returns non-empty, migration-matching DDL, snapshot-tested.

---

## Phase C — Call graph (callsite extraction + resolution)

### Rationale

Varves can't do call-graph analysis at all. Exploratorium can't do it. The callslice prototype at `/Users/drpz/dev/callslice` builds a best-effort call graph with a ~600 LOC resolver on top of oxc — we can lift most of that logic.

The revision-scoped model makes this genuinely more powerful than callslice's single-snapshot graph: queries like "when did function X first call Y" or "how has this function's call neighborhood evolved" become single Trustfall queries.

Call-graph resolution runs **on demand**, not at index time. Resolved call sites are NOT persisted — the per-commit cross-product would be huge and resolution is cheap given cached parse facts. This decision is load-bearing; see the conversation preceding this file.

### Spec diffs to apply

Target file: `docs/spec/repograph.md`.

#### Add to §5 "Analysis Layer"

After the existing fact requirements, before §5.3 "Failure Modes":

```
r[analysis.facts.call-sites]
The analyzer MUST extract call-site records from each source blob with fields: `caller_ordinal` (VARCHAR — the qualified name of the enclosing function/method, or `<module>` for module-level calls), `receiver_syntax` (VARCHAR NULL — the surface text of any receiver expression, e.g. `foo.bar` or `this`), `method_name` (VARCHAR — the name being called, or the method name for member-access calls), `line` (INTEGER), `column` (INTEGER), `call_kind_hint` (VARCHAR: `simple` | `property` | `new` | `super`). Resolution happens later and does NOT persist; the raw call sites are the stored fact.
```

Add this requirement to Phase A's normalized tables section:

```
r[cache.facts.call-sites-table]
The `call_sites` table MUST be keyed by `(blob_sha, ordinal)`. Columns: `caller_ordinal` (VARCHAR), `receiver_syntax` (VARCHAR NULL), `method_name` (VARCHAR), `line` (INTEGER), `column` (INTEGER), `call_kind_hint` (VARCHAR).
```

#### Add new section §11 "Call Graph"

Insert before the new §10 "API Surfaces" (renumber if needed — keep API Surfaces as the final stability-related section, Call Graph as analysis-related):

```
## 11. Call Graph

Call-graph extraction is a higher-level analysis that layers on top of parse facts. Call-site extraction is per-blob and cached; resolution (turning a call site into a concrete target function) is on-demand and NOT persisted.

### 11.1 Layering

r[callgraph.layer]
Call-graph resolution MUST live in a dedicated module `repograph::resolver`. This module depends on `git` (for tree enumeration) and `cache` (for parse facts), but NOT on `analysis` (call sites come pre-extracted via the cache) or `model` (model depends on resolver, not the other way round).

r[callgraph.resolver.stateless]
The resolver MUST be a pure function of `(revision_tree, parse_facts_fetcher)` → resolved call graph. It MUST NOT persist anything. Repeated resolution within a query session MUST reuse a caller-supplied memoization map.

r[callgraph.resolver.query-scoped-memoization]
The library MUST expose a `QuerySession` abstraction whose lifetime scopes the memoization map. Within one session, repeated resolutions of the same file's call sites MUST hit the memoization map. Across sessions, nothing is reused.

### 11.2 Resolution Strategy

r[callgraph.strategy.best-effort]
Call resolution is explicitly best-effort. Sound / complete resolution is out of scope for v1. The resolver MUST correctly classify every call site into one of: `Resolved` (mapped to a concrete target function), `External` (target is an npm package), `Unresolved` (target cannot be determined with the available information).

r[callgraph.strategy.name-in-scope]
The resolver MUST resolve simple calls (`foo()`) by looking up `foo` in the caller's file's local declarations, imports, and DI defaults (in that order).

r[callgraph.strategy.import-following]
The resolver MUST follow `import` declarations to their source module using the `oxc_resolver` crate with tsconfig support. Resolution targets under `node_modules/` MUST be classified `External`, not followed.

r[callgraph.strategy.re-export-chains]
The resolver MUST follow re-export chains (`export * from`, `export { x } from`) to locate the original declaration. Cycles in re-export chains MUST be detected and short-circuited without infinite loops.

r[callgraph.strategy.instance-bindings]
For property calls (`x.method()`), the resolver MUST track simple instance bindings of the form `const x = new Class()` and resolve `x.method` to the corresponding `Class.method`.

r[callgraph.strategy.this-method-calls]
Inside a class method, `this.method()` MUST resolve to a method of the enclosing class when a matching method exists.

r[callgraph.strategy.di-defaults]
The resolver MUST recognize the dependency-injection pattern `function foo(deps = { bar, baz })` and resolve `deps.bar()` to the `bar` binding from the call site's scope.

r[callgraph.strategy.unresolvable]
The following call shapes are NOT required to resolve and MUST be classified `Unresolved` without error: computed property access (`obj[name]()`), calls through higher-order return values, dynamic imports (`import('./…')()`), calls through destructured bindings not tracked by instance-binding logic.

### 11.3 Schema Additions

r[callgraph.schema.callsite-vertex]
The Trustfall schema MUST expose a `CallSite` vertex with fields: `revision: Revision!`, `file: File!`, `caller: FunctionDecl` (nullable for module-level calls), `callerMethod: Method` (nullable), `line: Int!`, `column: Int!`, `kind: CallKind!`, `resolutionStatus: CallResolutionStatus!`, `resolvedTo: FunctionDecl` (nullable), `resolvedToMethod: Method` (nullable), `externalModule: String` (set iff `kind = External`), `rawReceiver: String` (preserves surface syntax for debugging).

r[callgraph.schema.callsite-enums]
`CallKind` MUST be: `Direct | StaticMethod | InstanceMethod | DiDefault | External`. `CallResolutionStatus` MUST be: `Resolved | ExternalModule | Unresolved | Ambiguous`.

r[callgraph.schema.caller-edges]
`FunctionDecl` and `Method` MUST each expose: `callSites: [CallSite!]!` (outgoing) and `incomingCalls: [CallSite!]!` (reverse index). `File` MUST expose `callSites: [CallSite!]!` which includes module-level calls.

### 11.4 Correctness

r[callgraph.correctness.resolution-status-visible]
Unresolved call sites MUST appear in query results with `resolutionStatus = Unresolved`. They MUST NOT be silently filtered out. Queries concerned only with resolved calls can filter explicitly.

r[callgraph.correctness.raw-receiver-preserved]
The `rawReceiver` field MUST preserve the surface text of any receiver expression at the call site, so downstream tools (or a more sophisticated future resolver) have enough information to reason about unresolved cases without re-parsing.

r[callgraph.correctness.resolver-tests]
The resolver MUST have exact-value fixture tests for at least: a local-function call, an imported-function call, a default-import call, a namespace-import call, an aliased import, a re-export chain, a DI-defaults call, an instance-binding method call, a `this.method` call inside a class, and an explicit unresolvable case (computed access).
```

### Implementation steps

1. Extend the oxc visitor in `repograph::analysis` to emit call-site records alongside existing facts. `Facts` grows a `call_sites: Vec<CallSiteRecord>` field.
2. Add `call_sites` to the normalized DuckDB schema (Phase A table list).
3. Create new module `repograph::resolver`:
   - Port `callslice/src/resolver/mod.rs` — rename types, strip in-memory-session concerns, adapt the file cache to pull from our `CacheReader` instead of a local `HashMap<String, ParsedFile>`.
   - Port `callslice/src/resolver/module_resolution.rs` verbatim — thin `oxc_resolver` wrapper.
   - Add a `QuerySession` with a `memo: HashMap<(CommitSha, BlobSha), Arc<ResolvedFileCalls>>`.
4. Wire into `repograph::model`:
   - New vertex types: `CallSite`.
   - `FunctionDecl.callSites` / `Method.callSites` / `File.callSites` edge resolvers.
   - Adapter batching discipline applies (Phase B) — these edge resolvers coalesce.
5. Update `src/schema.graphql` with the new vertices + edges.
6. Update CI (from Phase B) with call-graph query shapes added to the batching-bound test.

### Tests to add

- `analysis::tests::call_site_extraction` — for each fixture file, assert exact list of call sites extracted. Lift callslice's fixture patterns.
- `resolver::tests::*` — mirror callslice's resolver unit tests. The tests at `callslice/src/resolver/mod.rs:637–814` are the starting point; adapt to our `CacheReader` abstraction.
- `resolver::tests::stateless_property` — resolve the same call site twice via separate `QuerySession` instances; assert identical results. This checks the stateless-purity property.
- `resolver::tests::memoization_hits` — within one session, verify repeated `resolve_file_calls` calls don't hit the cache a second time. Instrumentation via counter.
- `model::tests::callsite_vertices_exact` — GraphQL query against a fixture repo; assert exact CallSite count and their `resolutionStatus` distribution.
- `model::tests::unresolved_surfaced` — verify a deliberately-unresolvable call appears in results with `Unresolved` status rather than being dropped.

### Exit criterion

All `callgraph.*` and `analysis.facts.call-sites` requirements covered in tracey. The callslice resolver test suite (adapted) passes. One end-to-end test: build a fixture repo with 3 files, 10 functions, known call relationships (including one external package call and one unresolvable computed-access call); GraphQL query for a specific function's callees; assert exact result.

---

## Sequencing

**Pre-A, then A, then B and C in parallel.**

- **Pre-A first.** It refactors cache and model semantics. Doing Phase A (DuckDB) before Pre-A would mean rewriting the storage backend twice — once to swap SQLite for DuckDB, once to teach it to lazy-fill. Pre-A first is meaningfully cheaper.
- **A second.** Phase A changes the storage backend; every downstream layer reads from it. B and C both assume the DuckDB + normalized-facts model.
- **B and C in parallel after A.** They touch different files:
  - B is cache/adapter/surface work.
  - C is analysis/resolver/schema work.

Suggested ordering:
1. Execute Phase Pre-A (restructure as lazy cache, remove index-as-precondition, add materialization tracker and fill coalescing).
2. Execute Phase A end-to-end (spike → spec changes → implementation → tests → exit criterion).
3. Execute Phase B and Phase C in parallel, rebasing on each other as needed. If the batching-discipline CI test from B lands first, it'll force the call-graph edge resolvers in C to comply from day one — which is the win.

**Alternative sequencing to consider:** Pre-A and A could merge into a single restructure if we decide to do them together. Merging saves some thrash (the cache API changes twice otherwise), but increases the scope of a single landing. Default to sequential unless merging feels cheap when we actually look at the code.

## After all three land

- Update `docs/plan.md` to reflect the new reality (change the Phase 2 description, add mention of Phase 4.5 call graph, add §10/§11 references). Or: replace `plan.md` entirely with a post-amendment version, archiving the original as `plan-v1.md`.
- Update `CLAUDE.md` to swap "SQLite" for "DuckDB" in the non-negotiable decisions list. Add call-graph mention.
- Retire this file or move to `docs/history/`. It's a one-time migration record, not an ongoing reference.

## What to do if cloud Claude took a different shape

Possibilities and responses:

- **Cloud Claude normalized facts already** (unlikely but possible if they read ahead) — skip Phase A's normalization work; still do the DuckDB migration if SQLite was used. Reconcile DDL against this file's spec diffs.
- **Cloud Claude didn't finish all 6 phases** — triage. Finish the original plan's remaining phases first (they block our amendments less than our amendments block themselves). Only start Phase A when Phases 0–4 at minimum are done.
- **Cloud Claude introduced a `CacheReader` trait already** — good, Phase A is cleaner; swap the implementation, leave the trait.
- **Cloud Claude stored facts as JSON instead of bincode** — doesn't matter, we're replacing the storage shape entirely.
- **Cloud Claude's schema drifted from the spec in small ways** — reconcile the current schema against `schema_sdl()` before adding call-graph vertex types. Don't assume the exact fields from the original spec.
- **Tracey coverage regressed or has stale requirement IDs** — clean up before adding new requirements. A fresh `tracey kill && tracey daemon .` should surface unresolved references; fix each before adding more.

In all cases: read the actual state first, don't assume.
