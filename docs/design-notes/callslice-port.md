# Porting callslice's call graph into repograph

**Status:** Planned for Phase C of [`../plan-amendments.md`](../plan-amendments.md).
**Source of truth:** `/Users/drpz/dev/callslice` (not a dependency — consult for prior art).

This document is a condensed reference for what exists in callslice, what's portable, and what should be redesigned. Saves re-running an Explore agent.

## What callslice does

A best-effort TypeScript/JavaScript call-graph tool. Builds a directed graph of `FunctionId → FunctionId` edges, then serves:
- Forward BFS from entry points (`forward_bfs`, `callslice/src/graph/mod.rs:11`).
- Slice/paths-from-A-to-B (`slice_graph`, `callslice/src/graph/mod.rs:171`).
- Reverse queries via `reverse_edges`.
- Interactive UI over WebSocket: focus, search, source-view, collapse/group (`callslice/src/server/protocol.rs:11–94`).

Uses **oxc** (same parser we picked) at version 0.113.0. File walking uses `ignore`.

## Core data model

```rust
// callslice/src/graph/types.rs:80-100
pub struct FunctionNode {
    pub id: FunctionId,                   // (file_path, qualified_name)
    pub file_path: String,
    pub qualified_name: String,           // "foo" | "Class.method" | "Class.constructor" | "<module>"
    pub line: u32,
    pub end_line: Option<u32>,
    pub is_instrumented: bool,
    pub is_external: bool,
    pub signature: Option<String>,
    pub description: Option<String>,      // from JSDoc
}

// callslice/src/graph/types.rs:67-77
pub enum EdgeKind {
    Direct,             // foo() or imported call
    StaticMethod,       // Class.method() or imported static method
    InstanceMethod,     // via variable binding (const x = new Class())
    DiDefault,          // dependency injection via default parameter
    InstrumentWrapper,  // present in enum, not fully used
    ReExport,           // in enum, not active in current resolver
    External,           // npm package or unresolved
}
```

## Resolution strategy

Syntactic + import resolution + a few heuristics. **Not** type-aware. Here's the exact decision tree from `callslice/src/resolver/mod.rs`:

**Simple calls `foo()`:** check local file's declarations → imports → DI defaults. Fail → `None`.

**Property calls `obj.method()`:**
1. DI defaults: does `deps.method` match a constructor parameter mapping?
2. Imports: is `obj` an imported class? Look up its method.
3. Instance bindings: is `obj` a `const x = new Service()` binding? Look up `Service.method`.
4. Local class: does `ClassName.method` exist?
5. Object property bindings: shorthand or renamed reference to another function.
6. Constructor field assignments: was this field assigned from a DI default?

(`resolve_property_call`, `callslice/src/resolver/mod.rs:242`)

**Module resolution:** `oxc_resolver` with tsconfig support. Under `node_modules/` → classified `External` (`callslice/src/resolver/module_resolution.rs:64`).

**Re-export chains:** `find_export_inner` with cycle detection (`callslice/src/resolver/mod.rs:506–520`).

### Handled patterns (✓) and gaps (✗)

| Pattern | Handled? |
|---|---|
| Local function call | ✓ |
| Imported function | ✓ |
| Named/default/namespace imports | ✓ |
| Aliased imports (`import { foo as bar }`) | ✓ |
| Re-export chains (including barrel files) | ✓ |
| `this.method()` in a class | ✓ |
| Instance binding (`const x = new C()`) | ✓ |
| DI-default pattern | ✓ |
| Method call through variable-of-function (`const f = foo; f()`) | ✗ |
| Higher-order returns | ✗ |
| Dynamic dispatch via interfaces | ✗ |
| Destructured bindings from a module | ✗ |
| Dynamic imports (`import('./foo')`) | ✗ |
| Computed property access (`obj[name]()`) | ✗ |

Correctness stance is explicit in the code: best-effort, resolve what you can, return `None` otherwise. No ground-truth matching tests — unit tests verify specific-pattern extraction, not completeness.

## What to port

**Port mostly verbatim** (straightforward, already good, already on oxc):
- `callslice/src/parser/call_sites.rs` — recursive call-site extractor from oxc AST. Becomes part of our `analysis` layer as new facts.
- `callslice/src/resolver/mod.rs` — the ~600 LOC of resolution logic. Becomes the core of a new `repograph::resolver` module. Adapt `file_cache: HashMap<String, ParsedFile>` → pulls from our `CacheReader` instead.
- `callslice/src/resolver/module_resolution.rs` — thin `oxc_resolver` wrapper. Useful as-is; tsconfig path handling is fiddly and callslice already solved it.
- Resolver unit tests at `callslice/src/resolver/mod.rs:636–814`. Lift patterns; adapt to our fixture style and `CacheReader` interface.

**Reimagine / replace:**
- `FunctionId = (absolute_path, qualified_name)` → `(commit_sha, file_blob_sha, decl_ordinal_within_blob)`. Absolute paths don't survive the revision-scoped model.
- In-memory `RepoIndex` (`callslice/src/index/mod.rs`) → replaced by DuckDB cache queries. Same logical data, persistent and resumable.
- `forward_bfs` / `slice_graph` / `merge_graphs` → NOT library primitives. Trustfall's `@recurse` handles common cases. Custom traversals belong in an application crate.
- `EdgeKind` → `CallKind` in our schema, plus an explicit `resolutionStatus: Enum { Resolved, ExternalModule, Unresolved, Ambiguous }`. Queries must be able to filter unresolved calls rather than silently lose them.

**Explicitly DOES NOT go in the library:**
- Layout engine (hierarchical SOA layout in `callslice/src/layout/`). UI concern.
- Web UI + WebSocket server + layout protocol (`callslice/src/server/`, `callslice/web/`). Future `repograph-callgraph-viz` crate if we want one.
- BFS / slice / path-from-A-to-B as library APIs.

## Revision-scoping: what breaks and how to fix it

Callslice's `FunctionId = (absolute_path, qualified_name)` is stable across file edits *only* as long as the file doesn't get renamed and the declaration doesn't get renamed. Under repograph's revision-scoped model:

- **File path identity dies.** Same file at different commits with different paths. Our `FunctionId` becomes `(commit_sha, file_blob_sha, decl_ordinal)`.
- **Qualified name stability is a subset concern.** Within a single blob, `(blob_sha, decl_ordinal)` is stable. Across blobs, we don't try to be stable — call-graph edges live at a revision, and comparing edges across revisions is the caller's job.
- **Re-export chain cycle detection** keyed by `{file_path}::{exported_name}` needs to be keyed by `(blob_sha, exported_name)`.

## Concurrent resolution (integrates with Phase Pre-A)

The resolver is stateless per `r[callgraph.resolver.stateless]`. Memoization is `QuerySession`-scoped: `HashMap<(CommitSha, BlobSha), Arc<ResolvedFileCalls>>`. Within one query, repeated resolutions of the same file hit the memo; across queries, nothing is reused. This aligns with Phase Pre-A's in-process hot cache layered over the persistent DuckDB cache.

Resolved call sites are **not persisted** — parse facts in the cache plus stateless resolution are fast enough on-demand (roughly: 100 ns per call site × ~100 call sites per file × 100k files = ~1 second to cold-resolve the whole HEAD graph). Persisting resolved edges per-commit would be 50M+ rows of denormalized data for marginal speedup.

## Callslice's testing gaps worth closing when we port

- No end-to-end "given this TypeScript program, the call graph is this" tests. Unit tests verify parser and resolver components in isolation.
- No ground-truth call graphs to assert completeness against.
- No snapshot or fixture suite that's exhaustive on resolution patterns.

Our port should include a small fixture corpus with known-answer full call graphs covering each supported pattern, one unresolvable-by-design case, and one external-package case. Exact-value assertions per our general correctness discipline.
