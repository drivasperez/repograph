# Repograph — Implementation Plan

This document is a self-contained briefing for a fresh Claude Code instance. Read it top-to-bottom before making any changes. The authoritative requirements live in [`docs/spec/repograph.md`](spec/repograph.md); this document is the *how* and *when*.

## 1. What we're building

Repograph is a Rust library that exposes a Trustfall schema for querying a TypeScript repository across both file structure and git history. A `File` vertex only exists in the context of a `Revision`; navigating backward in time is a first-class edge, not a separate mode.

The design goal is a library that downstream tools (analytics dashboards, IDE integrations, PR-risk models, etc.) can build on. Future connectors — GitHub for PRs, Linear for tickets, etc. — will register additional vertex types and join edges against the core schema.

### Prototype ancestry

Two prior prototypes motivate the design. They are not dependencies and will not be imported, but they are authoritative references for prior art:

- **`/Users/drpz/dev/varves`** — walks all git history, monthly snapshots, statistical aggregation into HTML. Uses `oxc` + `git2` + per-month worktrees. No Trustfall.
- **`/Users/drpz/dev/exploratorium`** — single-snapshot file explorer with a clean Trustfall schema (Directory/File/FunctionDecl/…), SoA storage, flyweight IDs, Axum HTTP server + React tile UI. Uses `swc`. No time-travel.

The new library keeps exploratorium's schema-shape and SoA discipline, keeps varves' time-travel model and correctness ethos (exact-value tests, spec-with-traceability), and adds a revision-scoped schema + persistent SQLite cache that neither prototype has.

## 2. Non-negotiable decisions

These are locked in. Do not relitigate without explicit instruction from the user.

| Concern | Decision | Rationale |
|---|---|---|
| Language scope | TypeScript + JavaScript only (`.ts`, `.tsx`, `.mts`, `.cts`, `.d.ts`, `.js`, `.jsx`, `.mjs`, `.cjs`) | Matches both prototypes; other languages out of scope for v1 |
| Parser | `oxc` only | Chosen by user; single parser keeps cache keys and test oracles simple |
| Git backend | `gix` (gitoxide), read-only | Pure Rust, deterministic, fast. No libgit2, no shelling out |
| Persistence | SQLite, single file at `.repograph/index.db` | Queryable, resumable, atomic, works at ghg scale (100k files × 50k commits) |
| Serialization inside `parsed_blobs.facts` | Binary (not JSON). Pick `bincode` or `rkyv` during Phase 2 | Size + decode cost matter at scale |
| Trustfall schema | Revision-scoped — every non-`Revision` vertex is pinned to a `Revision` | Makes time-travel and snapshot queries use the same machinery |
| Walk modes | Enum (`WalkMode::FirstParent` / `WalkMode::FullDag`), never `bool firstParentOnly` | Call-site clarity; matches user's global Rust preferences |
| Errors | Typed per-layer (`thiserror`). `anyhow::Error` is forbidden in public library APIs | Library consumers need to match on errors |
| Logging | `tracing` structured events. No `println!`/`eprintln!` anywhere in the library | Caller owns output |
| Version control | `jj` in a collocated repo, not git CLI, for source-control actions on *this* repo | User preference |
| Correctness discipline | Fixture repos built programmatically + exact-value assertions + proptest for invariants + differential tests against `git ls-tree` and direct oxc + one pinned real-world corpus test | See spec §7 |
| Target repo | `/Users/drpz/dev/ghg` (~100k files, ~50k commits) | Implies persistence + resumable indexing from v1 |

## 3. Current state

**Phase 0 is complete.** What exists:

```
repograph/
├── Cargo.toml                        # library crate, no deps yet
├── src/
│   ├── lib.rs                        # module declarations + doc pointer
│   ├── git.rs                        # stub, documents requirements covered
│   ├── cache.rs                      # stub
│   ├── analysis.rs                   # stub
│   ├── model.rs                      # stub
│   ├── trustfall_adapter.rs          # one real fn: schema_sdl()
│   └── schema.graphql                # placeholder SDL (Phase 3 replaces)
├── .config/tracey/config.styx        # tracey config, prefix auto-inferred
└── docs/
    ├── spec/repograph.md             # 76 requirements — the source of truth
    └── plan.md                       # this file
```

`cargo check` passes. The tracey daemon runs cleanly and reports `rules=76 refs=1` — one `r[impl api.schema-sdl-published]` annotation on `schema_sdl()`.

Nothing substantive is implemented yet. Phase 1 is open.

## 4. House rules for working on this

### 4.1 Spec-driven: every feature has tracey annotations

Whenever you write code that implements a requirement, add `// r[impl requirement.id]` above it. For tests, use `// r[verify requirement.id]`. One function can cover multiple requirements.

To find what needs work:

```bash
tracey daemon .        # start the background daemon (once per session)
tracey status          # confirm it's running, check config errors
# For coverage queries use the MCP tools exposed by the daemon — your
# environment may expose them as tracey_status, tracey_uncovered, etc.
# Otherwise read docs/spec/repograph.md directly and grep src/ for existing refs.
```

If you find yourself writing code that doesn't correspond to any requirement, stop and think: does the spec need a new requirement, or are you building something we haven't agreed to? Add the requirement (or ask) before writing the code.

### 4.2 Booleans for parameters are forbidden

When a function takes a boolean flag, define an enum instead:

```rust
// Bad
pub fn walk(first_parent_only: bool) -> …

// Good
pub enum WalkMode { FirstParent, FullDag }
pub fn walk(mode: WalkMode) -> …
```

This is a user-wide preference and it's baked into multiple spec requirements (`git.revision.walks.api`, among others).

### 4.3 No dependency cycles between layers

Layer dependencies MUST form a DAG:

```
trustfall_adapter → model → { git, cache, analysis }
```

`analysis` must never call into `git` or `cache`. `cache` must never call into `analysis` or `model`. Tests should guard this (see Phase 3).

### 4.4 Tests assert exact values

Never write `assert!(!result.is_empty())` when you know the answer. Compute the expected value by hand and assert equality. If the expected value depends on fixture SHAs, make fixtures programmatic so SHAs are deterministic.

### 4.5 Version control

Use `jj` for all source-control operations. You may read history with `git log` / `git status` if it's convenient, but do not stage, commit, or push with `git`.

### 4.6 No unsolicited doc files

Don't create `README.md`, additional architecture docs, or changelog files unless the user asks. The spec + this plan file + inline module docs are enough.

## 5. Phased roadmap

Each phase has an exit criterion. Don't advance until the current phase's exit criterion is met.

### Phase 1 — `repograph::git`

**Goal.** Read-only gix wrapper exposing revisions, trees, blobs, and diffs.

**Deliverables.**
1. `Revision` handle (holds `ObjectId`, backed by `gix::ObjectId`).
2. `open(path: &Path) -> Result<Repository, GitError>` — validates the path is a gix repo.
3. Revision lookup: `head()`, `revision(sha)`, `branch(name)`.
4. Walks: `revisions_on_branch(name, WalkMode)`, `revisions_in_range(from, to, WalkMode)`. Sorted by committer ts desc, topological tiebreak.
5. Tree enumeration at a revision: yields `(path, blob_sha, mode)`.
6. Blob read: raw bytes, no charset conversion.
7. Two-point diff with rename detection (gix rewrite detection, 50% similarity default, configurable). Returns `FileChange { kind, path, old_path, added, removed, blob_sha, is_binary }`.
8. Typed error enum: `GitError`.

**Fixture infrastructure (lands in this phase, reused later).**
- A `tests/support/fixture.rs` module with a `FixtureRepo` builder: programmatically build tiny git repos returning `(tempdir, gix::Repository, expected_shas_map)`. Seed with a deterministic identity + timestamp so SHAs are reproducible.
- Seed scenarios: single-file repo, add-modify-delete chain, rename above and below threshold, copy, merge commit, binary file, non-UTF-8 file, revert commit.

**Exit criterion.** For every spec requirement in §3 of the spec (`git.*`), an annotated implementation exists and an annotated exact-value fixture test passes. `tracey status` shows the git-layer section at 100%.

### Phase 2 — `repograph::cache`

**Goal.** SQLite-backed content-addressed parse cache + resumability checkpoints.

**Deliverables.**
1. `Cache::open(path) -> Result<Cache, CacheError>` — applies migrations, runs pragmas (`WAL`, `synchronous=NORMAL`, `foreign_keys=ON`, `mmap_size`).
2. Migration framework: numbered migrations, idempotent, applied in a transaction, recorded in `_schema_version`. Opening a newer-than-library db returns an error.
3. Tables: `analyzers`, `parsed_blobs`, `indexed_commits`, `file_changes` (optional for v1), `_schema_version`.
4. APIs:
   - `get_or_compute(blob_sha, analyzer_id, F: FnOnce() -> Facts) -> Facts`
   - `mark_commit_indexed(sha)` / `is_commit_indexed(sha)` (in-transaction safe)
   - Batch insert helpers for `parsed_blobs` (prepared statements, `INSERT OR IGNORE`).
5. Binary serialization for `parsed_blobs.facts` — pick between `bincode` and `rkyv` during this phase. Whichever is picked, record format version in the `analyzers` row.
6. Interruption tests: start indexing, kill mid-transaction, reopen, verify no partial commits marked complete.

**Exit criterion.** All `cache.*` requirements covered. An indexing dry-run writes N rows, is killed with SIGKILL mid-batch, and on restart produces the same final database as a clean run.

### Phase 3 — `repograph::analysis` (oxc for TS/JS)

**Goal.** `LanguageAnalyzer` trait + oxc-backed implementation extracting the full fact set from §5 of the spec.

**Deliverables.**
1. `LanguageAnalyzer` trait: `analyze(&self, source: &[u8]) -> ParseOutcome`. `ParseOutcome` is one of `Ok(Facts)`, `Failed { diagnostics }`, `NotUtf8`.
2. `Facts` struct: function_decls, arrow_functions, class_decls (with method lists), interface_decls, type_alias_decls, enum_decls, imports, exports, line counts.
3. `OxcAnalyzer` implementation — visitor-based extraction. Records oxc version.
4. Differential tests: each fixture file has its facts computed both via `OxcAnalyzer` and via a direct `oxc_parser::Parser::new(…)` call in-test. Assert equality.
5. Robustness corpus: a dozen deliberately-malformed TS files. Verify none cause panics.

**Exit criterion.** All `analysis.*` requirements covered. Fact extraction matches direct oxc parsing for every fixture file. Robustness corpus produces `Failed { diagnostics }` on every malformed input — no panics, no silent passes.

### Phase 4 — `repograph::model` + `repograph::trustfall_adapter` (single revision)

**Goal.** Revision-scoped vertex types and a working Trustfall adapter for a *single* revision (no time-travel edges yet).

**Deliverables.**
1. `model::Revision`, `model::Directory`, `model::File`, plus all code-decl vertices. Each vertex carries the revision it's pinned to.
2. Flyweight IDs: `FunctionId(u32)`, `ClassId(u32)`, etc., populated on demand from cache hits (see exploratorium's SoA pattern).
3. Real `schema.graphql` replacing the placeholder, covering §6.1–6.2 of the spec. Back-edges from code decls to their `File`.
4. Trustfall adapter: property resolvers + edge resolvers for every schema field. `RootSchemaQuery { Head, Revision(sha), Root, Files }`.
5. `schema_sdl()` and the SDL-vs-adapter parity check (CI-enforceable).
6. Invariant tests for §6.3: `allFiles` identity, `blobSha` determines facts, etc.

**Exit criterion.** All single-revision schema requirements covered. Trustfall queries against fixture repos return exact expected results. Schema invariants from §6.3 pass `proptest` generators.

### Phase 5 — Time-travel edges

**Goal.** Add `Revision.parents`, `Revision.changes`, `File.history`, `File.atRevision`, `FileChange` — the time-travel surface.

**Deliverables.**
1. `FileChange` vertex + all properties from spec §6.2.
2. `File.history` edge: walk revisions, filter changes touching this file, follow renames via `old_path` chain.
3. `File.atRevision(sha)`: resolve the same logical file at another revision, following renames forward and backward.
4. Multi-commit fixtures with renames and copies. Differential tests against `git log --follow`.
5. Property test for `r[schema.invariant.history-order]`.

**Exit criterion.** All `schema.invariant.*` and `schema.file.time-travel` requirements covered. `File.history` through a rename chain yields the expected sequence on every fixture.

### Phase 6 — CLI + corpus test + docs

**Goal.** Make the library usable end-to-end and prove it on real code.

**Deliverables.**
1. `src/bin/repograph.rs` thin CLI: `repograph index <repo>`, `repograph query <repo> <graphql>`.
2. Progress channel wired up (`observe.progress-reporting`).
3. Corpus test: one pinned public TS repo fetched and indexed in CI, snapshot assertions on canonical queries.
4. Top-level doc comment on `lib.rs` describing the public API.
5. First pass at `ghg` indexing on the user's machine — note wall-clock, tune pragmas if needed, record numbers in a comment on `r[cache.sqlite.pragmas]`.

**Exit criterion.** Indexing `ghg` completes without OOM or corruption. Corpus snapshot tests pass in CI.

### Deferred (not v1)

- GitHub / Linear connectors and the connector registration mechanism. Revisit schema shape once Phase 4 is done and we know what we'd actually join on.
- HTTP server + web client. Exploratorium's is a fine reference when we want one.
- Statistical aggregations (varves-style). These are applications on top of the library, not part of the library.
- Other languages (Python, Go, Rust self-analysis).

## 6. Quick reference

### Where things live

| Thing | Path |
|---|---|
| Spec (authoritative) | `docs/spec/repograph.md` |
| This plan | `docs/plan.md` |
| Library source | `src/` |
| Tracey config | `.config/tracey/config.styx` |
| Varves prototype (reference only) | `/Users/drpz/dev/varves` |
| Exploratorium prototype (reference only) | `/Users/drpz/dev/exploratorium` |
| Target repo for corpus/ghg test | `/Users/drpz/dev/ghg` |

### Commands

```bash
# Install tracey (once per machine; no-op if already installed)
curl --proto '=https' --tlsv1.2 -LsSf \
    https://github.com/bearcove/tracey/releases/latest/download/tracey-installer.sh | sh

# Build/check
cargo check
cargo test                      # or: cargo nextest run, if installed

# Tracey
tracey daemon .                 # start background daemon (reads .config/tracey/config.styx)
tracey status                   # confirm daemon is running; surface config errors
tracey logs                     # tail daemon logs
tracey kill                     # stop the daemon

# jj (source control — do not use `git commit`/`git push`)
jj status
jj diff
jj new -m "message"
jj describe
```

### Verifying you haven't broken tracey coverage

Before declaring a phase done:

1. `tracey kill && tracey daemon .` — force a fresh scan.
2. `tracey logs | tail -5` — look for the `dashboard build done` line. The `refs` count should have increased by the number of annotations you added. The `rules` count should match the total requirements in the spec.
3. If a requirement ID doesn't resolve, tracey logs will warn. Fix the typo.

## 7. Open questions (resolve during the relevant phase)

- **Phase 2:** `bincode` vs `rkyv` for `parsed_blobs.facts`? Bench both on a representative facts struct, pick winner by decode throughput.
- **Phase 2:** What's the right `mmap_size`? Probably scale with DB file size, capped. Measure on `ghg`.
- **Phase 4:** Symbol ID scheme for stable cross-revision identity of e.g. a renamed function. Placeholder: `(file.blob_sha, decl_kind, start_byte_offset)`. Revisit if property tests fail.
- **Phase 5:** Rename-detection similarity threshold default. Spec says 50%; verify on real renames in `ghg`.
- **Phase 6:** Which public TS repo to pin for the corpus test. Candidates: TypeScript compiler (huge), zod (medium), a small utility lib (tight). Pick one with interesting history (renames, merges, reverts).

## 8. How to resume this work

If you are a fresh Claude Code instance starting work on this repo:

1. Read this file fully.
2. Read [`docs/spec/repograph.md`](spec/repograph.md) fully.
3. Bootstrap the environment:
   ```bash
   # Install tracey if the `tracey` command isn't already on PATH
   command -v tracey >/dev/null || \
     curl --proto '=https' --tlsv1.2 -LsSf \
       https://github.com/bearcove/tracey/releases/latest/download/tracey-installer.sh | sh

   cargo check                   # library should compile as-is
   tracey daemon .               # start the daemon (once per session)
   tracey status                 # confirm it picked up the spec cleanly
   ```
4. `tracey logs | tail -20` to see the current `rules` / `refs` / coverage counts.
5. Find the current phase: whichever phase has some requirements covered but not all, or the earliest phase with zero coverage. Start there.
6. Create a TaskCreate list for the phase's deliverables before coding.
7. Write the fixture / test first, then the implementation. Annotate with `r[impl …]` and `r[verify …]`. Verify coverage moved.
