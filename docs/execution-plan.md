# Repograph — Execution Plan for the Amendment Work

**Status:** Active. This document supersedes the sequencing suggestions in
[`plan-amendments.md`](plan-amendments.md) with concrete, file-level steps that
account for what cloud Claude *actually* landed (not what was anticipated).

**Audience:** a fresh Claude Code instance after the user types `/clear`. Read
this file, then [`plan-amendments.md`](plan-amendments.md) and
[`design-notes/`](design-notes/) for the "why," then
[`spec/repograph.md`](spec/repograph.md) for the authoritative requirement list.

## Reading order for a fresh Claude

1. `CLAUDE.md` (project rules).
2. This file (where we are, what's next).
3. [`plan-amendments.md`](plan-amendments.md) — rationale and spec diffs for
   each amendment. Still the source of truth for spec diffs; this doc only adds
   execution sequencing and reconciliation notes.
4. [`design-notes/lazy-indexing.md`](design-notes/lazy-indexing.md),
   [`design-notes/storage-evolution.md`](design-notes/storage-evolution.md),
   [`design-notes/callslice-port.md`](design-notes/callslice-port.md),
   [`design-notes/downstream-tools.md`](design-notes/downstream-tools.md) as
   needed per pass.
5. [`plan.md`](plan.md) — original plan; still useful for layering rules and
   non-negotiables (§2, §4). Phases 0–6 there are done.
6. [`spec/repograph.md`](spec/repograph.md) — still the requirement list, will
   be mutated by the amendments.

## 1. Current state (as of 2026-04-21)

Cloud Claude completed plan.md Phases 0–6. Independent verification against the
source tree on main:

### What landed

- **Backend:** SQLite via `rusqlite 0.39` (bundled). One DB file at
  `.repograph/index.db`. Migrations are applied on open.
- **Cache tables:** `_schema_version`, `analyzers`, `parsed_blobs`
  (`(blob_sha, analyzer_id) → facts BLOB`), `indexed_commits`, `file_changes`
  (**dead — nothing reads or writes it**).
- **Facts serialization:** `bincode` 2 with serde feature. `encode_facts` /
  `decode_facts` helpers in `src/cache.rs` are public. `RepographModel` reads
  the cache and deserializes — **storage format leaks up through the model
  layer.**
- **Indexing model:** explicit batch via
  `RepographModel::index_branch(branch, WalkMode, progress)`. Resumable via
  `is_commit_indexed`. CLI `repograph index <repo>` drives it.
- **Cache API surface:** concrete `Cache` type; **no `CacheReader` trait**.
  `Mutex<Cache>` inside `RepographModel`.
- **Model:** `RepographModel` owns `Arc<Repository>` + `Mutex<Cache>` plus
  in-process `snapshots`, `facts_memo`, `blob_memo` maps. **Tree listings and
  diff records are NOT persisted** — only parse facts and commit-indexed
  markers are.
- **Adapter:** vertex-enum (`Vertex::File { rev, row }` etc.), each `resolve_*`
  does per-vertex work. No batching. No `CallSite` vertex. Schema in
  `src/schema.graphql`.
- **Parser:** oxc 0.127.0. Analyzer descriptor records version in the
  `analyzers` table.
- **Tests:** `analysis`, `cache`, `git`, `indexing`, `time_travel`, `trustfall`
  integration suites. `tests/support/fixture.rs` uses real `git` CLI (not gix)
  for determinism — good enough for Pre-A.

### Surprises / drift from amendments prerequisites

- `CacheReader` trait absent — must be introduced as Pass 0 seam.
- `file_changes` table in migration 0001 is dead; delete.
- `schema.graphql` exposes `firstParentOnly: Boolean` on `RevisionsOnBranch` /
  `RevisionsInRange` even though `WalkMode` is the correct enum internally.
  Violates `git.revision.walks.api` spirit. Fix in Pass 0.
- `snapshot()` / `changes_at()` are already lazy-at-process-level (rebuilt from
  gix per open, memoized via `snapshots`/`blob_memo`). Pre-A is "add a
  persistence layer behind them," not "refactor them out."
- `Export.names` in schema is a flat `String` (semicolon-joined) rather than a
  normalized child list. Defer — not a Pre-A/A concern but worth revisiting
  in Phase B when we normalize storage.

## 2. Execution plan — 4 passes

### Pass 0 — Prep seams (no behavior change)

Goal: land abstractions the amendments assume. No user-visible changes. Every
test still passes.

1. Introduce `trait CacheReader` and `trait CacheWriter` in `src/cache.rs`.
   `Cache` implements both. The read trait exposes: `read_facts(blob_sha,
   analyzer_id) -> Result<Option<Facts>>` (typed, not bytes), `is_commit_indexed`,
   `schema_version`. The write trait exposes `write_facts(blob_sha,
   analyzer_id, &Facts, parse_error) -> Result<()>`,
   `mark_commit_indexed`, `begin_batch`. `RepographModel` holds
   `Arc<dyn CacheReader + Send + Sync>` for reads.
2. Hide `encode_facts` / `decode_facts` behind the trait. They move into
   `cache::sqlite` submodule (module-private); the trait talks in `Facts`, not
   bytes. `RepographModel::facts_for` stops calling `decode_facts`.
3. Fix the `firstParentOnly: Boolean` schema leak. Add a GraphQL enum
   `WalkMode { FIRST_PARENT, FULL_DAG }`; default to `FULL_DAG`. Update
   adapter's `walk_mode_from` and the two starting-edge resolvers.
4. Delete the unused `file_changes` table from migration 0001. Remove any
   assertions about it from `tests/cache_tests.rs` (`open_creates_schema_and_is_idempotent`
   lists it — update the expected-tables vec).
5. Add a `r[verify schema.revision-scoped]` test: assert every non-`Revision`
   variant of `Vertex` carries a `rev` field via a match.

Exit: `cargo test` green. `tracey status` unchanged refs count (Pass 0 is
pure refactor + one schema tightening + one dead-table removal).

### Pass 1 — Phase Pre-A: lazy cache

Apply [`plan-amendments.md`](plan-amendments.md) §"Phase Pre-A" spec diffs
verbatim, then:

1. **Eager commit-DAG on `Cache::open`.** Walk every ref in the repo once,
   populate `commits(sha BLOB PK, author_name, author_email, authored_ts,
   committer_ts, message_raw BLOB)` and `commit_parents(sha, parent_sha,
   ordinal)`. Idempotent; on reopen, `INSERT OR IGNORE` everywhere.
   Replaces the per-query `parents_of` + `committer_time` gix calls.
2. **Add `commit_materialization(sha, has_tree, has_diff, has_blob_coverage,
   materialized_at)`.** Supersedes `indexed_commits` per
   `r[cache.lazy.commit-materialization-log]`.
3. **Persist tree listings:** table `tree_listings(commit_sha, path, blob_sha,
   mode)` keyed `(commit_sha, path)`. `snapshot()` fills on miss; the existing
   in-process `snapshots` map stays as the hot cache.
4. **Persist diff records:** table `diff_records(from_sha, to_sha, path,
   old_path, kind, added_lines, removed_lines, blob_sha, is_binary)`.
   `changes_at()` fills on miss. Big perf win for `File.history` queries.
5. **Fill coalescing:** add `model::fill_coalesce::FillCoordinator` — a
   `Mutex<HashMap<FillKey, Arc<OnceLock<T>>>>` keyed by
   `FillKey::{TreeAt(sha), DiffFrom(a,b), BlobFacts(sha)}`. Sync, not async.
   N concurrent queries for the same cell → 1 underlying work.
6. **Rename CLI `index` → `warm`.** Keep `index` as an alias delegating to
   `warm`. Add `WarmScope { Head, Branch(name), RevisionsInRange { from, to },
   All }`.
7. **Annotation migration:** replace `r[impl cache.resumable.*]` with
   `r[impl cache.lazy.*]` everywhere. Same for `r[verify …]`.
8. **Tests:** `open_without_index`, `lazy_fill_coalescing` (count parse calls
   on the analyzer), `warm_optional`, `materialization_log_consistency`.

Exit criterion: open a fresh repo, run `Head.files[0].lines` without calling
`warm`, returns correctly. `tracey status` shows `cache.lazy.*` at 100%. CLI
`warm --scope head` exists and works.

### Pass 2 — Phase A: DuckDB + normalized facts

**Status (as of the most recent execution pass):** the *normalization* half has landed.
Migration 0003 adds `blob_analyses` + the full set of per-kind fact tables
(`function_decls`, `arrow_function_decls`, `class_decls`, `methods`,
`interface_decls`, `type_alias_decls`, `enum_decls`, `imports`, `named_imports`,
`exports`, `export_names`, `export_re_export_specifiers`, and a reserved `call_sites`
table). The cache trait fans out / in across those tables; `bincode` is removed; the
`parsed_blobs` BLOB table is dropped. The **DuckDB swap is the remaining deliverable**;
see "Remaining Phase A work" below.

1. **Spike first** (half a day, per `plan-amendments.md`): scratch crate,
   `duckdb-rs` batched insert + point lookup + aggregation. Targets: 50k
   rows/sec batched inserts; p99 ≤ 1 ms point lookups on warm cache. If any
   misses by >2×, stop and reconsider.
2. **Swap crate:** `rusqlite` → `duckdb` in `Cargo.toml`. Remove `bincode`.
3. **Rewrite migrations** for the normalized schema from
   [`plan-amendments.md`](plan-amendments.md) §"Phase A" + the extra
   `call_sites` from §"Phase C". Exact columns:
   - `blob_analyses(blob_sha, analyzer_id, parse_status, language, total_lines,
     blank_lines, analyzed_at)`.
   - `function_decls(blob_sha, ordinal, name, is_exported, is_async, loc,
     start_line, end_line)`.
   - `arrow_function_decls(blob_sha, ordinal, binding_name, is_exported, loc)`.
   - `class_decls(blob_sha, ordinal, name, is_exported, loc, ctor_count,
     start_line, end_line)`.
   - `methods(blob_sha, class_ordinal, method_ordinal, name, is_static, kind)`.
   - `interface_decls`, `type_alias_decls`, `enum_decls` — same shape.
   - `imports(blob_sha, ordinal, specifier, is_type_only, has_default,
     has_namespace)`.
   - `named_imports(blob_sha, import_ordinal, ordinal, local_name,
     imported_name)`.
   - `exports(blob_sha, ordinal, kind, name, source_specifier)`.
   - `call_sites(blob_sha, ordinal, caller_ordinal, receiver_syntax,
     method_name, line, column, call_kind_hint)` — reserved now so Phase C
     doesn't need another migration.
4. **Rewrite `CacheReader::read_facts` / `CacheWriter::write_facts`** to fan
   out / in across the typed tables, all inside one transaction. `Facts`
   unchanged in memory.
5. **Delete `encode_facts` / `decode_facts`** — they don't exist anymore
   post-A. Remove `bincode` dep.
6. **Spec diffs:** apply all `plan-amendments.md` §"Phase A" replacements. Spec
   §4 becomes "Parse Cache (DuckDB)".
7. **CLAUDE.md update:** "SQLite" → "DuckDB" in non-negotiables table + fast
   facts. Right now CLAUDE.md lies about the backend.
8. **Tests:** `round_trip_all_fact_kinds`, `aggregation_shape`,
   `schema_migration` (v1 SQLite DB → clean error; current DuckDB → success —
   no data migration, old DB is thrown away), plus a recorded bench for
   batched insert throughput.

Exit: `cargo test` green, `tracey status` `cache.facts.*` at 100%, hand-run
aggregation on a few-thousand-blob fixture returns in <100ms.

**Remaining Phase A work (DuckDB swap).** The normalization has landed on SQLite. To
finish Phase A, swap the backend to DuckDB:

1. Run the spike in a scratch crate to validate `duckdb = "1.10502.0"` throughput
   targets (50k rows/s batched, p99 ≤ 1 ms point lookups). Stop and reconsider if any
   target misses by >2×.
2. Replace `rusqlite` with `duckdb` (features = `["bundled"]`) in `Cargo.toml`.
3. Rewrite `src/cache/sqlite.rs` migrations + statements for DuckDB. DDL is mostly
   portable but `AUTOINCREMENT` → `GENERATED BY DEFAULT AS IDENTITY`, `PRAGMA` is
   DuckDB-specific, and `unchecked_transaction` has a different shape.
4. Swap `CacheError::Sqlite(rusqlite::Error)` → `CacheError::DuckDb(duckdb::Error)`.
5. Update CLAUDE.md: "SQLite" → "DuckDB" in the non-negotiables table.
6. Add `schema_migration` test (v2 SQLite DB → clean error; current DuckDB → success)
   and recorded batched-insert bench.

Passes 3 and 4 can proceed against the current SQLite+normalized schema — neither
depends on DuckDB semantics, only on normalized columns.

### Pass 3 — Phase B (SQL surface + adapter batching)

**Status (as of the most recent execution pass):** the **SQL surface has landed**
(`Cache::query(sql) -> RowSet`, `Cache::sql_schema() -> &'static str` backed by
`src/cache/sql_schema.sql`). Snapshot-style tests pin the published DDL against the
runtime migration DDL. The **adapter batching refactor is deferred** to a Pass 3
follow-up — the adapter still does per-vertex resolution, which §10.3 marks as SHOULD,
not MUST, for v0.1.

Can run in parallel with Pass 4 (Phase C) since they touch different files.

1. `Cache::query(sql: &str) -> Result<RowSet>` backed by a second
   `duckdb` connection in `access_mode = 'read_only'`. `RowSet` is Arrow
   `RecordBatch`-shaped (long-term best for downstream consumers).
2. `Cache::sql_schema() -> &'static str` — generated from migration DDL,
   snapshot-tested (`api::tests::sql_schema_snapshot`).
3. **Refactor adapter for batching.** Every `resolve_property` /
   `resolve_neighbors` impl must issue at most ONE SQL query per call (not
   per input vertex). Introduce `BatchedResolver` helper: takes
   `Vec<(VertexId, Vertex)>` + SQL builder closure, issues one
   `WHERE x IN (?, ?, ?)` query, demuxes back. This is the biggest refactor
   in Phase B — the existing `resolve_neighbors_with` per-vertex pattern has
   to go.
4. Cache `PreparedStatement` handles on the adapter.
5. Round-trip CI test: wrap the DuckDB conn in a counter; assert each fixture
   Trustfall query's SQL count ≤ `depth(query) + small_constant`. 5–10 query
   shapes from [`design-notes/downstream-tools.md`](design-notes/downstream-tools.md)
   §"What the library enables".
6. Spec diffs: add §10 "API Surfaces" per
   [`plan-amendments.md`](plan-amendments.md) §"Phase B".

### Pass 4 — Phase C: call graph

**Status (as of the most recent execution pass):** `Facts.call_sites` + the
`CallSiteRecord` type are in the analysis layer. The `call_sites` cache table (reserved
in Pass 2) is wired through fan-out / fan-in so records round-trip. Spec §5 records
the `analysis.facts.call-sites` requirement. **Extraction** (populating
`Facts.call_sites` from the oxc AST) and the **resolver port** from callslice are both
deferred to a Pass 4 follow-up — they're the bulk of Phase C and require the
callslice oxc API-skew reconciliation that this session couldn't reach.

1. Extend the oxc visitor in `src/analysis.rs` with
   `Facts.call_sites: Vec<CallSiteRecord>`. Port
   `/Users/drpz/dev/callslice/src/parser/call_sites.rs` (~366 LOC).
   **Caveat:** callslice is on oxc 0.113, we're on 0.127 — expect API
   adjustments on AST walkers, `Statement::*` variants, and any
   `oxc_ast_visit` usage.
2. The `call_sites` table already exists from Pass 2 (we reserved it).
3. Create `src/resolver/` module. Port
   `callslice/src/resolver/mod.rs` (~819 LOC) + `module_resolution.rs` (~97
   LOC). Rewrites:
   - `FunctionId = (absolute_path, qualified_name)` →
     `(commit_sha, blob_sha, decl_ordinal)`.
   - `HashMap<String, ParsedFile>` file cache → our `CacheReader`.
   - Re-export cycle detection keys by `(blob_sha, exported_name)` instead
     of `{file_path}::{exported_name}`.
4. Add `QuerySession` abstraction with
   `memo: HashMap<(CommitSha, BlobSha), Arc<ResolvedFileCalls>>`.
5. **Schema additions** to `src/schema.graphql`:
   - `CallSite` vertex, `CallKind` enum, `CallResolutionStatus` enum — exact
     fields in `plan-amendments.md` §"Phase C" §11.3.
   - Edges `FunctionDecl.callSites`, `Method.callSites`, `File.callSites`,
     `CallSite.resolvedTo`, reverse `incomingCalls`.
6. **Tests:**
   - Lift callslice resolver tests (`src/resolver/mod.rs:637–814`).
   - Add end-to-end fixture: 3 files, 10 functions, known call relationships
     including one external-package call and one deliberately unresolvable
     computed-access call. Exact-value assertion on callee list.
   - `resolver::tests::stateless_property` and `memoization_hits`.
7. Spec diffs: add §11 "Call Graph" per
   [`plan-amendments.md`](plan-amendments.md) §"Phase C".

## 3. Post-amendments cleanup (after Pass 4)

- Replace `docs/plan.md` with a post-amendment version; archive the original
  as `docs/plan-v1.md`.
- CLAUDE.md: remove remaining SQLite references; add call graph mention.
- Move `docs/plan-amendments.md` → `docs/history/plan-amendments.md`. This
  execution-plan doc can go with it once every pass is done.
- Update
  [`design-notes/downstream-tools.md`](design-notes/downstream-tools.md) with
  real numbers from `warm --scope all` on ghg.

## 4. How to resume after a context clear

Claude starting cold, in this order:

1. Read `CLAUDE.md`, this file, `plan-amendments.md`, the design-notes
   relevant to the current pass.
2. `cargo check` — confirm current build state.
3. `tracey daemon .` then `tracey status` — see what's covered right now.
4. `jj status` / `git status` — see in-progress work.
5. Check the task list (in the session scratchpad) — the passes below map 1:1
   to TaskCreate entries. Pick the lowest-ID `pending` task with empty
   `blockedBy`. Most tasks have explicit dependencies.
6. Only advance a pass after its exit criterion is met. Don't open two passes
   at once unless the sequencing note above explicitly allows it (only Pass
   3 and Pass 4 can be parallel).

## 5. Non-negotiables carried forward

Not re-litigated here but still binding — see
[`plan.md`](plan.md) §2 and `CLAUDE.md`:

- oxc is the only parser. gix is the only git backend.
- `jj`, not `git`, for source-control actions.
- Boolean parameters become enums.
- Typed per-layer errors (`thiserror`); `anyhow::Error` forbidden in public
  APIs.
- `tracing` only — no `println!` / `eprintln!` in the library.
- Every feature has a tracey annotation. No orphan code.
- Tests assert exact values.
