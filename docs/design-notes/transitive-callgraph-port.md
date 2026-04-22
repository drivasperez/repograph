# Plan — Porting Callslice's Transitive Callgraph Resolver

## Why this is worth doing

Today's resolver (`src/resolver/mod.rs`) is file-local: it classifies a call-site
into `Resolved | ExternalModule | Unresolved` using only the facts of the one file
the call lives in. Same-file function lookup + same-class `this.method()` +
`named-import → bare-specifier` classification. Everything crossing a file boundary
drops to `ExternalModule` (npm-style) or `Unresolved` (relative path).

What that costs us:

- **Permission-drift lints** (§L7+ in `queries.md`, `query-perms-diff.sh`) only detect
  *direct* calls to `PermissionsService.check(...)`. Service methods whose permission
  checks are behind a helper — `verifyOwnership(user, resource)` which internally
  calls `permissions.check(...)` — are invisible. In ghg, most service methods go
  through at least one helper, so the direct-call lint has a low recall ceiling.
- **Blast-radius queries** ("if I change `Foo.bar`, what does it transitively reach?")
  can't be expressed at all — there's no cross-file edge in the call graph.
- **Dead-code detection** is weaker than it should be: we can say "function X is
  declared but not directly called in its own file"; we can't say "... and nothing
  anywhere else calls it either."

Callslice *already* has this resolver. It's ~819 LOC in
`/Users/drpz/dev/callslice/src/resolver/mod.rs` plus ~97 LOC in
`module_resolution.rs`. It runs in well under a second on non-trivial repos —
the user confirmed this — because it's a structural AST walk, not a type-checker.

Porting it unblocks a materially more powerful schema without adding persistence
complexity (resolved edges are still per-session, never persisted).

## Scope of the port

### What to lift from callslice verbatim

- **`resolver/module_resolution.rs`** (~97 LOC). Thin wrapper over
  `oxc_resolver` that resolves a specifier + a requesting file path into a resolved
  absolute path (or `External`). Handles tsconfig paths, `node_modules`, relative
  imports, and `.ts`/`.tsx`/`.js` extension inference. We need the full behaviour.
  API skew from oxc 0.113 to 0.127 is minimal here — it's mostly the `oxc_resolver`
  crate itself, not `oxc_ast`.

- **Core resolution algorithm** from `resolver/mod.rs`:
  1. Parse a file's call sites + imports + function/class decls (already have this
     as `Facts`).
  2. For each call site, classify by shape:
     - Bare call `foo()` → look up `foo` in local function decls; else
       named-imports map + module follow; else unresolved.
     - Property call `obj.method()` → track instance bindings (`const x = new C()`
       → look up `C.method`); DI defaults (`function f(deps = { bar })`).
     - `this.method()` → same-class lookup (already have this).
     - Super, computed, higher-order → unresolved.
  3. Re-export chain following: `export { x } from './other'` + cycle detection
     keyed by `(blob_sha, exported_name)`.
  4. Memoize per-file resolution under a `QuerySession` keyed by
     `(commit_sha, blob_sha)`.

### What changes relative to callslice

- **Identity.** Callslice uses `FunctionId = (absolute_path, qualified_name)`.
  Repograph uses `(commit_sha, blob_sha, decl_ordinal)`. This matters because
  repograph's facts are content-addressed by blob, not path — two files with the
  same content share facts.
- **File cache.** Callslice holds a `HashMap<String, ParsedFile>`. Repograph pulls
  from `CacheReader::read_facts(blob_sha, analyzer_id)` which returns the full
  `Facts` for a blob. One-line substitution.
- **Module resolver scope.** Callslice resolves against the file system directly.
  Repograph works at a revision — the resolver needs the *tree listing* of that
  revision, not the working-copy file system. Two options:
  1. Hydrate the revision's tree to a temp directory, point `oxc_resolver` at it.
     Simple; wasteful for large trees.
  2. Implement a repograph-specific path resolver that walks the `tree_listings`
     table (`commit_sha`, `path`, `blob_sha`) directly, replicating
     `oxc_resolver`'s extension-inference and `package.json` `main` lookup.
     More work, no I/O.

  Recommend (1) for v1 — correctness first, optimise later. The temp directory
  can be a DuckDB-style scratch location under `.repograph/resolver-scratch/`.

### What NOT to lift

- **Callslice's CLI + server layers.** We have our own CLI (`src/bin/repograph.rs`)
  and adapter; we wire the resolver as a library.
- **`graph/` module.** Callslice builds a graph datastructure for offline analysis.
  We expose the call graph via Trustfall instead; the resolver just returns
  classified call sites per request and `QuerySession` handles memoization.
- **Callslice-specific test fixtures.** Rewrite the fixture tests against repograph's
  `FixtureRepo` builder + the `resolver` module.

## Trustfall schema changes

New vertex + edges the schema needs once the resolver lands:

```graphql
type CallSite {
  # existing fields
  resolutionStatus: CallResolutionStatus!        # enum-as-string
  resolvedTo: FunctionDecl                        # when Resolved
  resolvedToMethod: Method                        # when Resolved to a method
  externalModule: String                          # specifier when External
}

extend type FunctionDecl {
  outgoingCalls: [CallSite!]!                    # call sites with this as caller
  incomingCalls: [CallSite!]!                    # call sites that resolve here
  # transitive closure — capped by depth to bound cost
  transitiveCallees(maxDepth: Int): [FunctionDecl!]!
  transitiveCallers(maxDepth: Int): [FunctionDecl!]!
}

extend type Method {
  outgoingCalls: [CallSite!]!
  incomingCalls: [CallSite!]!
  transitiveCallees(maxDepth: Int): [FunctionDecl!]!
  transitiveCallers(maxDepth: Int): [FunctionDecl!]!
}
```

`CallResolutionStatus` is a String (Trustfall 0.8 doesn't do enums): `"resolved" |
"external" | "unresolved" | "ambiguous"`.

`transitiveCallees` / `transitiveCallers` are the load-bearing new edges for
permission-drift lints and blast-radius queries. They're bounded by `maxDepth`
because an unbounded DFS is a footgun on large codebases.

## Phased execution

### Phase 1 — Library resolver (no Trustfall changes)

1. Add `oxc_resolver` dep. Pin to the version callslice uses or the nearest
   compatible release.
2. Port `module_resolution.rs` into `src/resolver/module_resolution.rs`.
3. Extend `src/resolver/mod.rs`:
   - `ResolutionStatus` gains `External` variant disambiguation for
     `node_modules` vs repo-internal.
   - New `CrossFileResolver` struct holds a `Arc<dyn CacheReader>`, a `QuerySession`,
     and a `TreeSnapshot` (paths → blob_shas at the revision being resolved).
   - `resolve_file_calls_cross(&self, commit_sha, blob_sha, facts) ->
     Vec<ResolvedCall>` follows imports into other blobs' facts.
   - Instance-binding tracking (`const x = new C()` → `x.method` resolves to
     `C.method`): a per-scope `HashMap<String, FunctionId>`. Ported from callslice's
     `BindingTracker`.
   - Re-export chain following: `resolve_exported(blob, name)` walks
     `exports @ kind = ReExport*` with cycle detection.
4. Tests:
   - Lift callslice's resolver test suite (fixtures at
     `callslice/src/resolver/mod.rs:637-814`) into
     `tests/resolver_integration_tests.rs`.
   - Add a repograph-native end-to-end: 3 files, 10 functions, known call chain
     including one through a named import and one through a re-export, exact
     assertion on the classification.

Exit: `cargo test` green; `cargo run --example resolve -- <repo>` prints a
per-call classification for HEAD's files.

### Phase 2 — Trustfall surface

1. Schema: add the `CallSite.resolutionStatus` + `resolvedTo` + `externalModule`
   fields; `FunctionDecl.outgoingCalls` / `incomingCalls`.
2. Adapter: a per-query `QuerySession` (bundled into the existing
   `RepographAdapter`) so the resolver's memoization is scoped to one Trustfall
   query execution, not leaked across queries.
3. Tests — single-revision Trustfall query returning the resolved target's name
   for a known call.

### Phase 3 — Transitive edges

1. Schema: `transitiveCallees(maxDepth: Int): [FunctionDecl!]!` +
   `transitiveCallers(maxDepth: Int): [FunctionDecl!]!` on `FunctionDecl` and
   `Method`.
2. Adapter: BFS over the resolved callgraph, bounded by `maxDepth`. Results
   de-duplicated by `FunctionId`.
3. The permission-drift lint rewritten to use transitive closure:

   ```graphql
   query {
     Branch(name: "main") {
       files { functionDecls {
         name: name @output @tag(name: "n") @filter(op: "=", value: ["$method"])
         transitiveCallees(maxDepth: 10) {
           receiverSyntax @filter(op: "=", value: ["$permSvc"])
           methodName @filter(op: "=", value: ["$check"])
           args { kind @filter(op: "=", value: ["$string"])
                  perm: literalValue @output @tag(name: "p") }
         }
         # Same tag structure at HEAD; fold + count-zero to detect changed set.
       } }
     }
   }
   ```

### Phase 4 — Backfill + perf

1. Benchmark: time `transitiveCallees(maxDepth: 5)` on every exported service
   method on ghg. Target: sub-second for a single method, <30 s for whole repo.
2. If slow, add: prepared-statement caching in the resolver's cross-file fact
   fetches (already have this in `Cache::read_facts_batch` — wire it).
3. Update `docs/queries.md`: add a transitive-permissions lint that supersedes
   `query-perms-diff.sh`'s direct-only form.

## Risks and open questions

- **`oxc_resolver` API skew.** 0.113 → 0.127 mostly changes `oxc_ast`, but
  `oxc_resolver` has its own version cadence. Confirm the dep pin works on a
  scratch crate before wiring into the repograph tree.
- **Revision-scoped resolution vs filesystem resolution.** The tempdir trick
  pollutes the filesystem. Acceptable for v1; revisit if it becomes the bottleneck.
- **Cycle handling.** Re-export cycles (`export * from './a'; ./a: export * from
  './b'; ./b: export * from './this-file'`) need the callslice cycle-detection
  keys. Lift verbatim.
- **Transitive closure on a sparse cache.** If `transitiveCallees` walks into a
  blob whose facts aren't cached, we need to trigger a lazy fill. That's the
  existing `facts_for` path — works but makes the first query slow. Document
  and recommend `warm --scope head` before transitive queries.
- **Schema stability.** Adding `resolutionStatus` is forward-compatible (new
  field). Adding `transitiveCallees` with a required-ish `maxDepth` parameter
  needs a sensible default — `5` is a reasonable starting point.

## What this unblocks (recap)

- **Transitive permission-drift lint** — the actual reason we're doing this.
- **Blast-radius queries**: "if I change `X.foo()`, what surfaces transitively
  reach it?"
- **Dead-code detection across files** — a function with zero incoming calls
  anywhere is a real candidate for removal.
- **Pattern archaeology with resolution** — "when was the first commit where
  any transitive caller of `Logger.error` ran on a user-facing route handler?"
  Currently unexpressible; becomes a `transitiveCallers @filter(…, "$routeHandler")`
  composition.
