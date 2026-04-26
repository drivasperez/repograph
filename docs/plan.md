# Repograph — Plan (Post-Amendments)

This is the current plan of record. The original v1 plan (before the four amendments
were applied) lives at [`history/plan-v1.md`](history/plan-v1.md); the amendment
sequencing and file-level reconciliation that drove the most recent execution lives at
[`execution-plan.md`](execution-plan.md). Spec is
[`spec/repograph.md`](spec/repograph.md).

## What repograph is

A Rust library that exposes a **Trustfall** query surface and a peer **read-only SQL**
surface over a git repository's full history of TypeScript / JavaScript code. Both
surfaces read from the same persistent cache.

The library is shaped by two target workloads:

1. Exploratory graph traversal ("what did this file look like at commit X?",
   "how has this function's call neighbourhood evolved?") — served by Trustfall.
2. Analytical aggregation ("top 10% of files by complexity", "bus factor over time")
   — served by SQL.

Primary target repo: `/Users/drpz/dev/ghg` (~100k files × 50k commits). Persistence,
lazy materialization, and batching discipline exist because of that scale.

## Non-negotiables

- **Parser:** `oxc` (oxc_parser + oxc_ast).
- **Git backend:** `gix` (gitoxide), read-only.
- **Persistence:** `duckdb` (bundled), with normalized per-kind fact tables.
- **Errors:** typed per-layer (`thiserror`); `anyhow::Error` forbidden in public APIs.
- **Logging:** `tracing` only. No `println!` / `eprintln!` in the library.
- **Source control:** `jj` (collocated). Never commit or push via `git`.
- **Boolean parameters become enums.** Project-wide preference; holds even where
  Trustfall 0.8 forces a String-valued parameter (`walkMode`) because Trustfall
  doesn't model enums. The Rust-side type is still an enum.
- **Tracey annotations for every feature.** `r[impl req.id]` in `src/`,
  `r[verify req.id]` in `tests/`. Code with no requirement → add the requirement or
  delete the code.

## Five layers

```
git  ─┐
cache ├── model ── trustfall_adapter
analysis ┘           resolver
```

- `repograph::git` — thin gitoxide wrapper over revisions, trees, blobs, diffs.
- `repograph::cache` — DuckDB-backed persistent cache behind `CacheReader` +
  `CacheWriter` traits. Hot path: `read_facts_batch` + `fill_coalesce::FillCoordinator`.
- `repograph::analysis` — oxc-based TS/JS analyzer. Pure function of source bytes.
- `repograph::model` — revision-scoped vertex types; lazy-fills `snapshot()` and
  `changes_at()` through the cache; eager commit-DAG populate on open.
- `repograph::trustfall_adapter` — the Trustfall adapter + the `schema.graphql` SDL.
- `repograph::resolver` — best-effort call-site resolution (pure, with `QuerySession`
  memoization).

## Commands

```bash
cargo check
cargo test
tracey daemon .
tracey status
```

## Worked examples

[`queries.md`](queries.md) — a cookbook of Trustfall + SQL queries to try, from
cold-cache sanity checks through God-class detection. Starts with the two example
scripts in the repo root (`query.sh`, `query-diff.sh`) and adds a dozen or so more
across fan-in, audits, history archaeology, and analytical SQL.

## Reference prototypes (consult; do not import)

- `/Users/drpz/dev/varves` — time-travel + statistical analysis. No Trustfall.
- `/Users/drpz/dev/exploratorium` — single-snapshot Trustfall adapter. No time-travel.
- `/Users/drpz/dev/callslice` — oxc call-graph resolver. v0.1's `resolver` module is a
  trimmed port of its call-site walker.

## Status (of the last reconciliation pass)

Every requirement in [`spec/repograph.md`](spec/repograph.md) is either fully
implemented or explicitly documented as a planned extension. The
[`execution-plan.md`](execution-plan.md) carries per-pass detail and the list of
follow-up items.

**Transitive callgraph port (2026-04):** the cross-file resolver, re-export chain
following, and `FunctionDecl` / `Method` `outgoingCalls` / `incomingCalls` /
`transitiveCallees(maxDepth)` / `transitiveCallers(maxDepth)` edges all shipped.
Callers can now express the transitive permission-drift lint in the Trustfall schema
(see `docs/queries.md` §L8). The follow-up pass landed too:

- Default imports (`import foo from './m'`) and namespace imports
  (`import * as ns from './m'; ns.method()`) resolve cross-file through the target
  blob's exports. `Import` facts now carry `default_local` / `namespace_local`
  (schema v5 migration). Covered by `callgraph.resolver.default-import` /
  `callgraph.resolver.namespace-import`.
- Cross-file class-method resolution via property calls on imported classes
  (`import { Svc } from './s'; Svc.check(…)`) and cross-file `new` all produce
  `CrossFileMethod` targets. Covered by
  `callgraph.resolver.cross-file-class-methods`.
- `tsconfig.json` `compilerOptions.paths` with `*` wildcard, loaded from the
  revision's tree root (JSONC-tolerant). Covered by
  `callgraph.resolver.tsconfig-paths`. `extends` and project references remain
  planned.

See `docs/design-notes/transitive-callgraph-port.md` for the design brief that
framed the initial pass; the follow-up parity pass closed the scope gap with
callslice's resolver.

**Query planner (2026-04):** `repograph plan <repo> <query>` executes a Trustfall
query, drops result rows, and reports the data-source access shape — DuckDB
reads/writes, gix tree/diff/blob walks, oxc parses — with per-source and
per-table aggregates. The report flags N+1 reads (repeated single-key reads on
one table) and row-by-row writes (runs of `rows == 1` inserts). Cold-cache mode
(`--cold-cache`) opens an in-memory DuckDB so the plan reflects fresh-run cost
without touching `.repograph/`. The wiring lives in `src/plan/`; spec §12 lists
the commitments. This is the primary tool for diagnosing reasonable-looking
queries that take minutes.
