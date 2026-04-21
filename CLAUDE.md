# Claude Code guide for this repo

**Before doing anything else, read these two files in order:**

1. [`docs/plan.md`](docs/plan.md) — the current plan of record (post-amendments).
2. [`docs/spec/repograph.md`](docs/spec/repograph.md) — the authoritative list of requirements this library commits to.

The plan file is self-contained: it tells you what this project is, what's already decided, what's currently implemented, and what the next phase is. Do not skip it.

Historical context (read only if you need to reconstruct intent):
- [`docs/execution-plan.md`](docs/execution-plan.md) — the four-pass reconciliation plan that drove the last major change.
- [`docs/history/plan-v1.md`](docs/history/plan-v1.md) — the original plan before amendments.
- [`docs/history/plan-amendments.md`](docs/history/plan-amendments.md) — the amendment write-up that became the Phases Pre-A/A/B/C work.
- [`docs/design-notes/`](docs/design-notes/) — deep dives on individual choices (lazy indexing, storage evolution, callslice port, downstream tooling).

## Fast facts

- Rust library (`src/lib.rs`). Public consumer is anything that wants to run Trustfall queries over TS repo history.
- Single parser: **oxc**. Single git backend: **gix**. Single persistence: **DuckDB** (bundled) with normalized per-kind fact tables.
- Two peer query surfaces: Trustfall (graph traversals) + `Cache::query(sql)` (analytical workloads over the same tables).
- Source control is **jj**, not `git`. Read history with git if convenient; never commit or push with git.
- Parameters that would be booleans become enums (user-wide preference, baked into several requirements).
- Every feature gets a tracey annotation (`r[impl req.id]` in src/, `r[verify req.id]` in tests/). If you write code that doesn't correspond to a requirement, pause — either add the requirement or ask.

## Bootstrap commands

```bash
# Install tracey if not already on PATH
command -v tracey >/dev/null || \
  curl --proto '=https' --tlsv1.2 -LsSf \
    https://github.com/bearcove/tracey/releases/latest/download/tracey-installer.sh | sh

cargo check
tracey daemon .
tracey status
```

## Reference prototypes (do not import; consult for prior art)

- `/Users/drpz/dev/varves` — time-travel + statistical analysis. No Trustfall.
- `/Users/drpz/dev/exploratorium` — single-snapshot Trustfall adapter. No time-travel.

The user's primary target repo for this library is `/Users/drpz/dev/ghg` (~100k files × 50k commits). Persistence and resumable indexing exist because of this scale.
