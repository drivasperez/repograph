# Reproducing varves and exploratorium on repograph

**Status:** Reference; motivates what goes in repograph vs. what goes in downstream crates.
**Context:** Both prototypes live at `/Users/drpz/dev/{varves,exploratorium}`. The new library is meant to subsume both; this note records which parts fall out free vs. which need deliberate work.

## Varves: ~80% free, some additions, layered crate on top

**Free from the library as specified** (parse facts + revision-scoped schema + `Revision.changes`):
- Per-file LOC, blank lines, function / class / interface / type-alias / enum counts.
- Import list, export list.
- Churn (`Revision.changes` → lines added/removed, author, monthly groupings).
- Monthly snapshots: select mid-month first-parent commits via `RevisionsInRange`. No more worktree-per-month dance.
- Authors, committer timestamps, distinct-authors-per-file.

**Needs spec additions** (small, file-local, should be straightforward):
- **Cognitive complexity.** Port `varves/src/complexity.rs` (~500 lines of Sonar-model walker). Adds `r[analysis.facts.cognitive-complexity]`.
- **`@ts-ignore` / `@ts-expect-error` / `as` casts / non-null assertions.** Regex scans on source text. Adds `r[analysis.facts.type-safety-escapes]`.
- **Revert classification.** Subject + trailer regex, same as `varves/src/revert.rs`. Adds `r[git.revert.*]`.
- **Import-graph resolution.** Already have imports as facts; need `Import.resolvedFile` edge + `File.importedBy` back-edge. Fan-in / fan-out / cycles fall out of graph traversal.

**Downstream** (separate `repograph-analytics` crate, not in the library):
- Statistical layer — lift `varves/src/stats.rs` wholesale: OLS, bootstrap CI, Gini, Pareto, rolling avg, changepoint (BIC), Simpson's-paradox checks. These belong on the SQL surface for efficiency.
- HTML embedder with base64'd charts — lift `varves/src/embed.rs`.

**Effort:** ~1–2 weeks to rebuild varves-the-report-tool as `repograph-analytics` once the core library lands. Most of that is statistical layer + HTML templating; the library does the data work.

**Architectural win:** varves's monthly-worktree-checkout dance disappears. Content-addressed cache means each blob is parsed once, not 120 times. Unclear speedup at ghg scale — both approaches are dominated by different work — but the warm/incremental story is much better.

## Exploratorium: essentially free at library level

Our schema is a strict superset of exploratorium's (same vertex types plus revision-scoping). To reproduce:
- Queries anchor at `Head` and ignore history edges. Done.

**Downstream** (separate crates):
- `repograph-server`: thin axum wrapper exposing `/tile`, `/file`, `/file/highlighted`, `/query`. Trustfall's `execute_query` does most of the work. Rough estimate: ~500 LOC.
- Web UI: lift `exploratorium/web/` verbatim, point it at the new server.

**Effort:** ~2–3 days.

**Architectural win:** exploratorium's TODO.md complains "GitIndex crawl is shockingly slow." That problem is gone because we have real persistence and (under Phase Pre-A) lazy filling with in-process memoization. Incremental updates via file watching fall out for free.

## What the library enables that neither prototype can

The queries that justify repograph's existence are cross-axis — breadth (files) × depth (time). Neither varves nor exploratorium can express these:

1. **Per-file evolution graph.** `File.history` → `{revision, LOC, function count, complexity-p90, author}` across 200 revisions. Single Trustfall query.
2. **Hotspot.** Files where complexity-at-HEAD is top-10% AND churn-in-last-90-days is top-10%. SQL surface.
3. **API stability sweep.** For every exported function at HEAD, when was it introduced, who introduced it, how often has its signature changed. Requires time-travel on code declarations — only possible because declarations are revision-scoped.
4. **Rename-aware blame.** Follow a function through renames and relocations back to its first introduction. `git log --follow` + manual patch-reading slog today; one traversal here.
5. **Bus factor per subsystem.** `Directory.allFiles` × `File.history.author` aggregated per directory. SQL surface.
6. **PR risk (with future GitHub connector).** For each file in a PR: complexity vs. repo median, recent revert history. Library answers the code-facts half; connector supplies PR list; adapter joins them.

Pattern: breadth-only queries use `Directory.*`; depth-only queries use `Revision.*` / `File.history`; both-axes queries compose them. Content-addressed cache means the second and third of these run off warm data even when the repo is large — parse cost paid once.

## Initial scan time estimates for ghg

Rough order-of-magnitude — real numbers require measurement. Decision rationale for the lazy/hybrid model was informed by these.

**Varves on ghg (for comparison):** ~45–75 minutes. Dominated by ~120 worktree checkouts at tens of seconds each + oxc parse × 120 passes. Parsing work heavily duplicated across months.

**Repograph cold scan (old batch-indexing plan):** ~30–90 minutes. Savings on worktree creation, additional spend on per-commit diff + rename detection + SQLite writes. Plausibly 0.8× to 2× varves.

| Cost | Estimate | Notes |
|---|---|---|
| gix revision walk | < 30s | pure metadata |
| Per-commit tree diff + rename detection | 15–45 min | dominates; gix rewrite-detection has tuneable similarity budget |
| oxc parse over unique blobs | 5–15 min | 1–2M unique TS blobs; ~2–5k files/sec per core with rayon |
| SQLite inserts | 5–15 min | batched transactions with WAL |

**Repograph under Phase Pre-A (lazy model):**
- `Cache::open(repo)` returns in seconds to a few minutes (commit DAG only).
- First query against HEAD parses ~100k blobs — 5–15 min — then stays cached.
- Any query after HEAD is populated: sub-second for targeted lookups, bounded by hop count.
- Analytical "whole-history" query: slow first time (basically same as batch indexing), fast thereafter. `warm` available as explicit prefetch.

**Bottleneck candidates on ghg specifically:**
1. Rename detection on huge commits (hundreds of files moved → O(n²) similarity work). Mitigation: gix's configurable budget, exposed and tuned.
2. SQLite (now DuckDB) file size — comfortable in the 10–50 GB range on ghg, well within either engine's sweet spot.
3. Parallelism ceiling on per-commit diff work (first-parent walk is sequential). Probably fine; parallelize if profiling says otherwise.

None of these are certainties — they're educated guesses pending real measurement. Phase 6 of the original plan includes "first pass at ghg indexing, record numbers." That measurement supersedes this document.
