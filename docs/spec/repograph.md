# Repograph Specification

Repograph is a Rust library for querying information about a code repository across both file structure and git history. It exposes a Trustfall schema that treats time (git revisions) as a first-class navigation axis, so that queries like "what does this file look like at commit X" and "how has this function evolved" use the same machinery.

This specification records the requirements the library commits to. Every requirement is annotated in source code (`r[impl id]`) and tests (`r[verify id]`). Every annotation is traceable back to a requirement here.

## 1. Scope and Non-Goals

r[scope.typescript-javascript]
The library MUST extract code-structure facts from TypeScript (`.ts`, `.tsx`, `.mts`, `.cts`, `.d.ts`) and JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`) source files. Other languages are out of scope for v1.

r[scope.git-repo-required]
The library MUST operate on a git repository. Non-git directories are not supported.

r[scope.read-only]
The library MUST NOT write to the user's git repository. All persistence MUST go to a separate index directory (default: `.repograph/`).

r[scope.library-first]
The primary deliverable MUST be a Rust library crate. CLIs, servers, and dashboards are downstream consumers, not part of the library's public interface.

## 2. Architecture

### 2.1 Layering

r[arch.layers]
The crate MUST be organised into five layers, each with a stable internal interface that downstream layers depend on:

> r[arch.layers.git]
> `repograph::git` — a thin wrapper around gitoxide that exposes revisions, trees, blobs, and diffs. This layer MUST NOT depend on any other repograph layer.

> r[arch.layers.cache]
> `repograph::cache` — the SQLite-backed persistent index. Stores the content-addressed parse cache, per-commit indexing checkpoints, and optional pre-computed diff tables. This layer MUST NOT depend on `repograph::analysis` or `repograph::model`.

> r[arch.layers.analysis]
> `repograph::analysis` — language analyzers that turn a source blob into facts. Contains the `LanguageAnalyzer` trait and the oxc-based TypeScript implementation. This layer MUST NOT depend on `repograph::git` or `repograph::cache`; analyzers receive source bytes, nothing else.

> r[arch.layers.model]
> `repograph::model` — revision-scoped vertex types, stable vertex IDs, and the glue that joins git data and analysis facts. Depends on `git`, `cache`, and `analysis`.

> r[arch.layers.trustfall]
> `repograph::trustfall_adapter` — the Trustfall adapter and the `schema.graphql` SDL. Projects model data into the schema; contains no business logic.

r[arch.no-cycles]
The layer dependencies MUST form a DAG. CI MUST fail if a cycle is introduced.

### 2.2 Error Handling

r[arch.errors.typed]
Each layer MUST expose a typed error enum (`thiserror`). Returning `anyhow::Error` from a public library function is forbidden — that's for application code.

r[arch.errors.malformed-source]
Malformed source files MUST NOT cause the indexer to crash. The indexer MUST record the error against the blob, continue, and surface the failure as a property on the relevant vertex.

## 3. Git Layer

### 3.1 Backend

r[git.backend.gitoxide]
The git backend MUST use `gix` (gitoxide). Shelling out to `git`, or using `git2`/libgit2, is forbidden in this layer.

r[git.backend.read-only]
The git backend MUST only use read-only gix APIs. No reference writes, no worktrees created, no packfile rewrites.

### 3.2 Revision Model

r[git.revision.identity]
A revision MUST be identified by its full 20-byte git object ID. Short SHAs are a display concern and MUST be derived, never stored as keys.

r[git.revision.walks]
The library MUST support two walk modes: full DAG walk (all ancestors) and first-parent walk. The caller chooses per query.

> r[git.revision.walks.api]
> Walk modes are expressed as enum values (e.g. `WalkMode::FirstParent`, `WalkMode::FullDag`), never as booleans, to avoid call-site ambiguity.

r[git.revision.range]
Range walks MUST accept an inclusive `from` revision (or None for "root"), an inclusive `to` revision, and a walk mode. Output is sorted by committer timestamp descending, with topological ordering as tiebreak.

### 3.3 Trees and Blobs

r[git.tree.enumeration]
Given a revision, the library MUST be able to enumerate all files in that revision's tree, yielding `(path, blob_sha, mode)` tuples. Symlinks and submodules MUST be reported but not followed.

r[git.blob.read]
Reading a blob MUST return its raw bytes without charset conversion. Callers decide encoding.

### 3.4 Diffs and Rename Detection

r[git.diff.two-point]
The library MUST compute the set of file changes between two revisions, returning `FileChange` records with kind ∈ {added, modified, removed, renamed, copied}.

r[git.diff.rename-detection]
Rename and copy detection MUST be performed using gix's rewrite-detection machinery with a documented similarity threshold (default 50%). The threshold MUST be configurable per call.

r[git.diff.rename-explicit]
When a change is classified as `renamed` or `copied`, the `FileChange` record MUST include the pre-change path in `old_path`. For all other kinds, `old_path` MUST be `None`.

r[git.diff.binary-flag]
`FileChange` records MUST flag binary files. Line-count fields for binary files MUST be `None`, not zero.

## 4. Parse Cache (DuckDB)

### 4.1 Storage Choice

r[cache.backend.duckdb]
The persistent index MUST be a single DuckDB database file (default `.repograph/index.duckdb`). The backend is chosen because our workload is analytical-heavy (aggregations, percentiles, time-series rollups) on a single-repo scope, where columnar execution pays off. Alternative backends (SQLite, sled, Postgres, Parquet-only) are explicitly rejected for v1.

r[cache.duckdb.settings]
On open, the database MUST be configured with a `threads` value matched to the host core count and, for indexer connections, `access_mode = 'read_write'`. The indexer MUST NOT open the database in auto-commit mode; it MUST explicitly manage transactions around batched inserts.

### 4.1a Open Semantics

r[cache.open.lazy-commit-dag]
`Cache::open` / `RepographModel::open` MUST NOT walk the repository's commit graph eagerly. Commit headers and parent edges populate lazily: the first time a query touches a commit that isn't in the cache, the model hydrates it from gix and writes it through. This keeps opens O(1) regardless of repo history depth — a HEAD-only query pays for HEAD plus whatever commits `snapshot()` / `changes_at()` subsequently request, and nothing else. (Prior revisions of this spec mandated eager walking; on large repos that cost dominated every open, so the requirement was flipped.)

r[cache.open.no-index-phase]
`Cache::open` MUST NOT require a prior `repograph index` invocation. A freshly-opened cache against an unseen repository MUST be queryable immediately; missing data fills lazily.

r[cache.open.warm-optional]
The library MAY expose a `Cache::warm(scope)` primitive that proactively triggers the same lazy-fill paths that queries would. `warm` MUST NOT be a precondition of any query; it's a latency optimization only. In particular, history-heavy analytical queries that benefit from a populated commit DAG SHOULD be preceded by `warm --scope branch:<name>` or `warm --scope all`.

### 4.2 Schema and Migrations

r[cache.schema.version-table]
The database MUST contain a `_schema_version` table with exactly one row holding the current schema version as an integer.

r[cache.schema.migrations-idempotent]
Schema migrations MUST be idempotent: running migrations twice MUST be a no-op after the first. Migrations MUST be applied in a transaction.

r[cache.schema.migrations-on-open]
Opening a database whose version is older than the current library version MUST apply pending migrations before returning. Opening a database newer than the library version MUST return an error; repograph never silently downgrades.

### 4.3 Content-Addressed Parse Cache

r[cache.blob-analyses.table]
The `blob_analyses` table MUST record, for each parsed blob, its primary key `(blob_sha, analyzer_id)`, its `parse_status` (`ok` | `failed` | `not_utf8`), language, total line count, blank line count, and the timestamp the analysis was produced. This is the metadata record; the detailed facts live in the normalized per-fact-kind tables below.

r[cache.blob-analyses.idempotent]
Writing an analysis for an already-present `(blob_sha, analyzer_id)` MUST be idempotent (insert-or-ignore semantics across the header and every child row). Re-parsing a blob that already has a cached analysis is not required.

### 4.3a Normalized Fact Tables

r[cache.facts.normalized]
Parse facts MUST be stored in per-kind normalized tables, not as opaque serialized blobs. Column-oriented storage over these tables is what makes analytical queries (aggregations, percentiles, time-series rollups) fast enough to be useful.

r[cache.facts.function-decls-table]
The `function_decls` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)` where `ordinal` is the 0-based index of the declaration within the blob. Columns: `name` (TEXT NULL), `is_exported` (BOOLEAN), `is_async` (BOOLEAN), `loc_start_byte`, `loc_end_byte`, `start_line`, `end_line`.

r[cache.facts.arrow-functions-table]
The `arrow_function_decls` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `binding_name` (TEXT NULL), `is_exported`, `is_async`, plus Loc columns.

r[cache.facts.class-decls-table]
The `class_decls` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `name` (TEXT NULL), `is_exported`, `ctor_count`, plus Loc columns.

r[cache.facts.methods-table]
The `methods` table MUST be keyed by `(blob_sha, analyzer_id, class_ordinal, method_ordinal)`. Columns: `name` (TEXT), `is_static`, `kind` (INTEGER enum: Method|Constructor|Get|Set), plus Loc columns.

r[cache.facts.interfaces-table]
The `interface_decls` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `name`, `is_exported`, plus Loc columns.

r[cache.facts.type-aliases-table]
The `type_alias_decls` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `name`, `is_exported`, plus Loc columns.

r[cache.facts.enums-table]
The `enum_decls` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `name`, `is_exported`, plus Loc columns.

r[cache.facts.imports-table]
The `imports` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `specifier`, `is_type_only`, `has_default`, `has_namespace`, plus Loc columns. Named imports live in a separate child table.

r[cache.facts.named-imports-table]
The `named_imports` table MUST be keyed by `(blob_sha, analyzer_id, import_ordinal, ordinal)` and reference a parent row in `imports`. Columns: `local_name`, `imported_name`, `is_type_only`.

r[cache.facts.exports-table]
The `exports` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `kind_code`, `primary_name` (NULL for named), `source_specifier`, `alias`, plus Loc columns. Named / re-export child lists live in `export_names` / `export_re_export_specifiers`.

r[cache.facts.call-sites-table]
The `call_sites` table MUST be keyed by `(blob_sha, analyzer_id, ordinal)`. Columns: `caller_ordinal` (TEXT), `receiver_syntax` (TEXT NULL), `method_name` (TEXT), `line` (INTEGER), `col` (INTEGER), `call_kind_hint` (TEXT). Population is Phase C work.

r[cache.parsed-blobs.facts-format]
The analyzer identity row MUST include a `facts_format_version` integer so that if the fact-table schema changes, an older analyzer entry's rows can be distinguished from a newer one's. Changing the fact schema bumps the migration version; old rows are not migrated in place.

### 4.4 Lazy Fill

r[cache.lazy.fill-transactional]
Each lazy fill (tree listing, diff record set, blob parse result) MUST be written to the cache inside a single transaction. An interrupted fill MUST leave the cache in a state consistent with "this data has not yet been populated"; partial results are forbidden.

r[cache.lazy.idempotent]
Fills MUST be idempotent on `(commit_sha, path)` for tree entries, `(commit_sha, parent_sha, path)` for diff records, and `(blob_sha, analyzer_id)` for parse results. Multiple queries that race to populate the same cell MUST converge on the same state without error.

r[cache.lazy.coalescing]
The library MUST coalesce concurrent in-process fills of the same key so that N concurrent queries asking for the same blob's parse facts trigger at most ONE underlying parse. This prevents thundering-herd parsing under concurrent query load.

r[cache.lazy.tree-listings-table]
The `tree_listings` table (or equivalent materialization) MUST be keyed by `(commit_sha, path)`. The presence of any row for a given `commit_sha` MUST NOT be interpreted as "this commit's tree is fully cached"; completeness is tracked separately.

r[cache.lazy.commit-materialization-log]
A `commit_materialization` table MUST record, per commit, whether each materialized data kind (tree | diff-vs-parent | blob-parse-coverage) has been fully populated. Queries MUST consult this table before trusting aggregation results that depend on a commit being complete. Partially-materialized commits MUST be completable by a later fill without rework of already-present rows.

## 5. Analysis Layer

### 5.1 Parser Choice

r[analysis.parser.oxc]
TypeScript and JavaScript source MUST be parsed with `oxc` (oxc_parser + oxc_ast). Alternative parsers (swc, tree-sitter, tsc-bridge) are explicitly rejected for v1.

r[analysis.parser.version-recorded]
The oxc version in use MUST be recorded in the `analyzers` table row that a cached parse result references, so that cache entries from a different parser version can be identified and (if needed) invalidated.

### 5.2 Extracted Facts

r[analysis.facts.function-decls]
For each source file, the analyzer MUST extract every top-level function declaration with fields: name (Option<String>), is_exported, is_async, loc, start_line, end_line.

r[analysis.facts.arrow-functions]
For each source file, the analyzer MUST extract top-level arrow functions assigned to `const`/`let`/`var` bindings, with fields: binding_name (Option<String>), is_exported, loc.

r[analysis.facts.class-decls]
For each source file, the analyzer MUST extract class declarations with fields: name (Option<String>), is_exported, loc, ctor_count, and the list of methods.

r[analysis.facts.methods]
Class methods MUST be extracted with fields: name, is_static, kind ∈ {method, get, set, constructor}.

r[analysis.facts.interface-decls]
The analyzer MUST extract TypeScript `interface` declarations with fields: name, is_exported, loc.

r[analysis.facts.type-aliases]
The analyzer MUST extract TypeScript `type` alias declarations with fields: name, is_exported, loc.

r[analysis.facts.enum-decls]
The analyzer MUST extract TypeScript `enum` declarations with fields: name, is_exported, loc.

r[analysis.facts.imports]
The analyzer MUST extract import declarations with fields: specifier, is_type_only, named_imports, has_default, has_namespace.

r[analysis.facts.exports]
The analyzer MUST extract export declarations (`export`, `export default`, `export *`, `export { … } from …`) with enough detail to reconstruct the module's public API.

r[analysis.facts.line-counts]
The analyzer MUST record total lines, blank lines, and (for each declaration) start_line / end_line in 1-indexed line numbers.

r[analysis.facts.call-sites]
The analyzer MUST extract call-site records from each source blob with fields: `caller_ordinal` (TEXT — the qualified name of the enclosing function/method, or `<module>` for module-level calls), `receiver_syntax` (TEXT NULL — the surface text of any receiver expression, e.g. `foo.bar` or `this`), `method_name` (TEXT — the name being called), `line` (INTEGER), `column` (INTEGER), `call_kind_hint` (TEXT: `simple` | `property` | `new` | `super`). Resolution happens later and does NOT persist; the raw call sites are the stored fact.

Each call-site MUST additionally carry a tree of argument-expression nodes in its `args` field. Every node MUST be recorded with: `node_ordinal` (DFS-sequential within the call-site), `parent_node_ordinal` (NULL for top-level positional args), `position_in_parent` (array index / object-property source-order index / top-level positional ordinal), `key_name` (TEXT NULL — non-NULL when the node is the value of an object property with a statically-nameable key), `kind` (TEXT: `string` | `number` | `boolean` | `null` | `identifier` | `member` | `object` | `array` | `spread` | `other`), and `literal_value` (TEXT NULL — canonical literal text / identifier name / rendered member chain / spread identifier; NULL for containers and unrenderable shapes). Container kinds (`object`, `array`) MUST have their children populated recursively; leaf kinds MUST NOT. Walker depth is soft-capped at 64; deeper structure degrades to `other` without children.

### 5.3 Failure Modes

r[analysis.failure.parse-errors-captured]
When oxc reports a parse error, the analyzer MUST return a `ParseOutcome::Failed { errors }` value rather than panicking. The indexer records this against the blob and moves on.

r[analysis.failure.non-utf8]
Non-UTF-8 source files MUST be reported as `ParseOutcome::NotUtf8` without attempting partial parses.

## 6. Schema (Trustfall)

### 6.1 Revision-Scoped Vertices

r[schema.revision-scoped]
Every vertex except `Revision` MUST exist in the context of exactly one revision. Navigating to a vertex implicitly fixes its revision; there is no "bare `File`" floating outside of time.

r[schema.entry-points]
The `RootSchemaQuery` MUST expose, at minimum: `Head`, `Revision(sha: String!)`, `Branch(name: String!)`, `RevisionsOnBranch(name: String!, walkMode: String)`, and `RevisionsInRange(from: String, to: String!, walkMode: String)`. The `walkMode` parameter accepts the string values `"FULL_DAG"` (default) or `"FIRST_PARENT"`; a true GraphQL enum would be preferable but is not supported by Trustfall 0.8.

r[schema.entry-points.head-shortcuts]
The schema MAY expose `Root: Directory`, `Files: [File!]!`, and `Commits: [Revision!]!` as convenience shortcuts equivalent to navigating from `Head`.

### 6.2 Vertex Types

r[schema.revision.fields]
The `Revision` vertex MUST expose: sha, shortSha (derived), authorName, authorEmail, authoredTs, committerTs, shortMessage, message, parents, firstParent, root (Directory), file(path) (File), files, changes ([FileChange]), addedFiles, modifiedFiles, removedFiles, renames.

r[schema.directory.fields]
The `Directory` vertex MUST expose: revision, name, relativePath, files (direct children), subdirectories, allFiles (recursive), parent (Directory, null for root).

r[schema.file.fields]
The `File` vertex MUST expose: revision, name, relativePath, blobSha, lines, bytes, content (nullable for binary), language, directory, plus the code-fact edges in §5.2 and the time-travel edges below.

r[schema.file.time-travel]
The `File` vertex MUST expose time-travel edges: `history: [FileChange]` (changes touching this file, reverse chronological), `atRevision(sha): File` (this file at a different revision, following renames), `firstRevision: Revision` (when the file was added), `latestChange: FileChange`.

r[schema.file-change]
The `FileChange` vertex MUST expose: kind, path, oldPath (null unless rename/copy), addedLines (null if binary), removedLines (null if binary), file (nullable if removed), previous (nullable if added), revision.

r[schema.code-decls]
The schema MUST expose vertex types for FunctionDecl, ArrowFunctionDecl, ClassDecl, Method, InterfaceDecl, TypeAliasDecl, EnumDecl, Import, Export. Each code-decl vertex MUST have a back-edge `file: File!` to its containing file.

### 6.3 Schema Invariants

r[schema.invariant.subfiles]
For every `Directory`, `allFiles` MUST equal `files ∪ ⋃ subdirectories.allFiles`. No file is reachable from a directory unless it lives under that directory.

r[schema.invariant.history-order]
`File.history` MUST be returned in reverse-chronological order by committer timestamp, stable under topological tiebreak.

r[schema.invariant.rename-old-path]
For every `FileChange` with kind ∈ {renamed, copied}, `oldPath` MUST be non-null. For every other kind, `oldPath` MUST be null.

r[schema.invariant.added-no-previous]
For every `FileChange` with kind = `added`, the `previous` edge MUST resolve to null. For every other kind, `previous` MUST resolve to a file (or null if the parent revision had no such file, which indicates an inconsistency that MUST be reported).

r[schema.invariant.blob-identity]
Two `File` vertices with the same `blobSha` MUST return the same set of code-decl vertices (modulo vertex identity). This is what makes the content-addressed cache correct.

## 7. Correctness Discipline

### 7.1 Fixture Repositories

r[correctness.fixtures.programmatic]
Tests MUST construct fixture git repositories programmatically (not by checking in `.git` directories), so that commit SHAs are deterministic and the test is self-documenting.

r[correctness.fixtures.coverage]
The fixture suite MUST include at least one repository exercising each of: a file modification, a file rename (above and below the similarity threshold), a file copy, a file deletion, a merge commit, a binary file, a non-UTF-8 file, a malformed TypeScript file, a revert.

### 7.2 Exact-Value Tests

r[correctness.exact-values]
Tests for analysis facts, diff records, and schema queries MUST assert exact expected values, not just non-emptiness or shape. Vague "assert the query returned something" tests are forbidden.

### 7.3 Property and Invariant Tests

r[correctness.invariants.tested]
Every schema invariant in §6.3 MUST have at least one property-based test (via `proptest`) that generates queries against fixture repositories and asserts the invariant holds.

r[correctness.no-order-assumptions]
Tests MUST NOT depend on the order in which edges yield vertices, except where the schema explicitly guarantees an order (e.g. `File.history`).

### 7.4 Differential Tests

r[correctness.differential.git-ground-truth]
For each fixture repository, there MUST be a differential test that computes the expected file set at a revision by shelling out to `git ls-tree` and asserts the trustfall query returns the same set. The library's own git layer MUST NOT be used as the ground truth.

r[correctness.differential.analyzer-ground-truth]
For each fixture TypeScript file, there MUST be a differential test that computes facts via a direct call to oxc (bypassing the cache) and asserts the facts returned via the trustfall schema match.

### 7.5 Corpus Tests

r[correctness.corpus.pinned]
The test suite MUST include at least one "corpus" test that runs against a real-world TypeScript repository pinned by SHA, with snapshot assertions on a canonical set of queries. This catches semantic drift that unit tests miss.

## 8. Observability

r[observe.structured-logging]
The indexer MUST emit structured log events (via `tracing`) at every major phase boundary (commit started, blob cached, commit committed), with enough detail to debug a stuck run without re-running.

r[observe.progress-reporting]
Long-running operations MUST expose a progress channel that callers can subscribe to. The library itself MUST NOT print to stdout/stderr.

## 9. Public API Stability

r[api.semver]
The crate MUST follow SemVer. Schema changes that remove vertex types, fields, or edges are breaking and MUST bump the major version.

r[api.schema-sdl-published]
The trustfall schema SDL MUST be available at runtime (`repograph::schema_sdl() -> &'static str`) and MUST match the SDL used by the adapter at load time. CI MUST enforce this.

## 10. API Surfaces

Repograph exposes two query surfaces over the same cache: a Trustfall-based graph-traversal API for shape-based queries, and a read-only SQL view layer for analytical queries. Neither is derived from the other; they are peers.

### 10.1 Trustfall Surface Scope

r[api.surfaces.trustfall-scope]
The Trustfall schema MUST expose properties and edges that naturally traverse the repository graph. It MUST NOT expose properties whose resolution requires non-trivial aggregation (percentiles, window functions, GROUP BY TOP-N). Such queries belong on the SQL surface.

r[api.surfaces.trustfall-materialization]
Summary properties (e.g. `Directory.fileCount`, `File.lineCount`) MAY appear on the Trustfall surface only if they are materialized by the indexer as columns, or resolvable via a single aggregation query with bounded cost. Dynamic-cost properties are forbidden.

### 10.2 SQL View Surface

r[api.surfaces.sql-views]
The library MUST expose a read-only SQL query API (`Cache::query(sql: &str) -> Result<RowSet>`) for analytical workloads. The implementation MUST NOT permit writes via this API; write-capable statements (`INSERT`, `UPDATE`, `DELETE`, DDL) are a SHOULD-reject today and MUST be rejected once the DuckDB swap lands (`access_mode = 'read_only'`).

r[api.surfaces.sql-schema-public]
The set and schema of tables exposed to the SQL surface is part of the public API and MUST be versioned under the same SemVer contract as the Trustfall schema. Removing a column or changing its type is a breaking change.

r[api.surfaces.sql-schema-published]
The library MUST expose `Cache::sql_schema() -> &'static str` returning the full DDL (CREATE TABLE statements) for the SQL-visible tables. CI MUST enforce that this DDL covers every runtime table.

### 10.3 Adapter Batching Discipline

r[api.adapter.batching]
File code-decl edge resolution (and any analogous N-to-M vertex expansion) MUST pre-fetch facts for the full input context batch in one round-trip per fact-kind table, not once per vertex. `RepographModel::prefetch_facts_for_blobs` is the primitive; `Cache::read_facts_batch` is the underlying SQL (one `WHERE blob_sha IN (…)` per table).

r[api.adapter.prepared-statements]
Prepared statement handles SHOULD be cached per-adapter-session. Repeated edge traversals within a single Trustfall query SHOULD reuse prepared statements rather than re-parse.

r[api.adapter.filter-pushdown]
When a `@filter` directive maps to a SQL predicate expressible on an edge-resolution query (e.g. `is_exported = true`), implementations SHOULD push the filter into the WHERE clause rather than fetch all candidates and filter in Rust.

r[api.adapter.roundtrip-bound]
For every supported Trustfall query shape, the number of SQL round trips MUST be bounded by the depth of the query, not by the total vertex count. Today this is enforced by (a) the lazy-cache `FillCoordinator` coalescing duplicate fills to ≤1 parse per blob, and (b) the batched code-decl path collapsing N vertices × K fact kinds into K queries.

## 11. Call Graph

Call-graph extraction is a higher-level analysis that layers on top of parse facts. Call-site extraction is per-blob and cached; resolution (turning a call site into a concrete target function) is on-demand and NOT persisted.

### 11.1 Layering

r[callgraph.layer]
Call-graph resolution lives in a dedicated module `repograph::resolver`. The module depends on `analysis::Facts` (for call sites, function decls, imports, class methods) but NOT on `git`, `cache`, or `model`. Resolution is a pure function of its input; nothing is persisted.

r[callgraph.resolver.stateless]
The resolver MUST be a pure function of its input `Facts`. Repeated resolution within a query session MUST reuse a caller-supplied memoization map.

r[callgraph.resolver.query-scoped-memoization]
`QuerySession` scopes the memoization. Within one session, repeated `resolve` calls for the same `(commit_sha, blob_sha)` key MUST return the same `Arc`. Across sessions, nothing is reused.

### 11.2 Resolution Strategy

r[callgraph.strategy.best-effort]
Resolution is explicitly best-effort. Every call site MUST be classified into `Resolved | ExternalModule | Unresolved`.

r[callgraph.strategy.name-in-scope]
A simple call `foo()` MUST resolve to a same-file `function foo` (or an arrow function bound to `const foo = () => …`). If no local match exists but `foo` is a named import from a bare (npm-style) specifier, the call MUST be classified `ExternalModule`.

r[callgraph.strategy.this-method-calls]
`this.method()` inside a class method MUST resolve to a sibling method of the enclosing class when one exists with the matching name. The extractor handles scope plumbing by substituting the class name for `this` in the record's `receiver_syntax`.

r[callgraph.strategy.import-following]
The v0.1 resolver classifies bare specifiers (e.g. `"react"`) as `ExternalModule` without following them. Relative specifiers (`./foo`) are `Unresolved` — full `oxc_resolver` + tsconfig-aware following is a planned extension.

r[callgraph.resolver.module-following]
The resolver MUST provide a revision-scoped module path resolver that, given a specifier, a requesting file's path, and a tree snapshot (`path → blob_sha`), returns one of: a resolved path inside the tree, `External` (bare specifier), or `Unresolved` (relative specifier that does not match any in-tree path). The resolver MUST handle relative specifiers (`./`, `../`), extension probing (`.ts`, `.tsx`, `.d.ts`, `.mts`, `.cts`, `.jsx`, `.js`, `.mjs`, `.cjs`), index fallback (`./foo` → `./foo/index.<ext>`), and the TS convention alias `./mod.js` → `./mod.ts` (preferring the TS source over a sibling `.js` artifact). `tsconfig.json` path mapping and `package.json` `main` lookup are planned extensions.

r[callgraph.resolver.cross-file]
The resolver MUST provide a `CrossFileResolver` that, given a revision's tree snapshot and a callback returning `Facts` for an arbitrary blob, follows named imports through relative specifiers into the target blob's exports. A named import whose target blob exports a matching `function` or arrow function binding MUST classify the call site as `Resolved` with a `CrossFileFunction` / `CrossFileArrow` target that carries the target path, blob SHA, and declaration ordinal.

r[callgraph.resolver.default-import]
Default imports (`import foo from './m'`) MUST resolve through the same pipeline as named imports, treating `foo` as the local binding of the target module's `"default"` export. Relative specifiers resolve cross-file; bare specifiers (`import React from "react"`) classify as `ExternalModule`.

r[callgraph.resolver.namespace-import]
Namespace imports (`import * as ns from './m'`) MUST resolve property calls `ns.method()` through the target module's exports: `method` is looked up in the target's export table (via the same re-export chain following as named imports). Bare specifiers (`import * as _ from "lodash"`) classify calls as `ExternalModule`.

r[callgraph.resolver.cross-file-class-methods]
When a property call `Cls.method()` has a receiver that is a named-imported class (`import { Cls } from './c'`), the resolver MUST follow the import into the target blob, find the class declaration matching the imported name, and resolve to the matching method — producing a `CrossFileMethod` target carrying the target path, blob SHA, class ordinal, and method ordinal. The same applies to `new Cls()` (resolves to the target class's constructor). Bare specifiers still classify as `ExternalModule`.

r[callgraph.resolver.tsconfig-paths]
When a `tsconfig.json` exists at the tree root, the resolver MUST load its `compilerOptions.paths` (JSONC format, with line comments / block comments / trailing commas supported) and route bare specifiers through it before classifying them as `ExternalModule`. Pattern matching supports exact strings and a single `*` wildcard (non-empty-match); `baseUrl` defaults to `"."` and is resolved relative to the `tsconfig.json`'s directory. Candidates that resolve to a tree path are treated identically to relative imports (extension probing + index fallback). `extends` and project references are a planned extension.

r[callgraph.resolver.re-export-following]
The cross-file resolver MUST follow re-export chains: `export { x } from './a'` and `export * from './a'` (without alias) are traversed transparently when looking up an exported name. Traversal MUST detect cycles, keyed by `(blob_sha, exported_name)`, and return `Unresolved` on cycle detection rather than looping.

r[callgraph.strategy.unresolvable]
The following call shapes are NOT required to resolve and MUST be classified `Unresolved` without error: property calls whose receiver the resolver didn't track, computed access (`obj[name]()`), calls through higher-order return values, `super.x()`, `new Foo()` where `Foo` is not a same-file class, and imports from relative paths.

### 11.3 Schema Additions (Trustfall)

r[callgraph.schema.callsite-vertex]
The Trustfall schema MUST expose a `CallSite` vertex with fields: `callerOrdinal: String!`, `receiverSyntax: String`, `methodName: String!`, `line: Int!`, `column: Int!`, `callKindHint: String!` (`"simple" | "property" | "new" | "super"`), `file: File!`. Full resolution fields (`resolutionStatus`, `resolvedTo`, `incomingCalls`) are a planned follow-up on top of this raw-record surface.

r[callgraph.schema.caller-edges]
`File` MUST expose `callSites: [CallSite!]!` (module-level + any descendant call in the file's AST). `FunctionDecl.callSites` / `Method.callSites` (call sites whose `caller_ordinal` matches the decl's qualified name) are planned follow-ups.

r[callgraph.schema.callsite-edges]
The `CallSite` vertex MUST expose resolution-carrying fields: `resolutionStatus: String!` (`"resolved" | "external" | "unresolved"`), `externalModule: String` (specifier when status is `external`; null otherwise), and the target edges `resolvedTo: FunctionDecl`, `resolvedToArrow: ArrowFunctionDecl`, `resolvedToMethod: Method` — at most one of which is non-null for any given call site. Unresolved call sites MUST still appear in query results with `resolutionStatus = "unresolved"` and all target edges null.

r[callgraph.schema.callable-call-edges]
`FunctionDecl` and `Method` MUST expose `outgoingCalls: [CallSite!]!` (call sites whose `caller_ordinal` matches the decl's qualified name — plain name for top-level functions, `ClassName.methodName` for methods) and `incomingCalls: [CallSite!]!` (call sites anywhere in the revision that resolve to this decl). They MUST also expose `transitiveCallees(maxDepth: Int): [FunctionDecl!]!` and `transitiveCallers(maxDepth: Int): [FunctionDecl!]!` — BFS closures over the resolved call graph bounded by `maxDepth` (default 5), de-duplicated by `(blob_sha, ordinal)`. Transitive edges intentionally yield only `FunctionDecl` targets in v0.1; arrow-function and method targets appear in `outgoingCalls` / `resolvedToArrow` / `resolvedToMethod` but are not re-entered by the transitive walk. `ArrowFunctionDecl` MUST expose `outgoingCalls` / `incomingCalls` too.

### 11.4 Correctness

r[callgraph.correctness.resolution-status-visible]
Unresolved call sites MUST appear in query results with a classification — they MUST NOT be silently dropped.

r[callgraph.correctness.raw-receiver-preserved]
The `receiverSyntax` field MUST preserve the surface text of any receiver expression at the call site so downstream tools (or a more sophisticated future resolver) have enough information to reason about unresolved cases without re-parsing.

r[callgraph.correctness.resolver-tests]
The resolver MUST have fixture tests for, at minimum: a local-function call, an imported-function call, a `this.method` call inside a class, and an explicit unresolvable case. Tests are in `src/resolver/mod.rs::tests`.

## 12. Query Planner

Repograph exposes a "plan" mode that, given a Trustfall query, executes the query but discards result rows and emits a structured report of every data-source access the query caused. This is the EXPLAIN ANALYZE equivalent for the Trustfall surface; it answers "what does this query touch, and where does its time go?" without committing to a full run on a large repository, and is the primary tool for diagnosing N+1 read patterns and row-by-row writes.

### 12.1 Execution Model

r[plan.dry-run.execution-model]
Plan mode MUST execute the underlying Trustfall query, not statically analyse it. Access patterns depend on intermediate fetched values (a Directory's children, a File's blob bytes), so a true zero-execution dry run is impossible. The planner's contract is "report every access the query would cause, given the current cache state" — equivalent to SQL EXPLAIN ANALYZE. Plan mode MUST drain the Trustfall row iterator (so every neighbor traversal happens) and discard the rows themselves.

### 12.2 Recorder

r[plan.recorder.source-agnostic]
The planner MUST record events through a source-agnostic `AccessRecorder` trait that accepts a single `AccessOp` enum covering cache reads, cache writes, git tree walks, git diffs, git blob reads, and analyzer parses. The enum MUST be `#[non_exhaustive]` and MUST reserve room for future data sources (HTTP APIs, language servers); adding a new source MUST NOT be a breaking change to the recorder API.

r[plan.recorder.mode-enum]
The recorder mode MUST be expressed as an enum (`ExecuteAndRecord | DryRunRecord`), not a boolean, consistent with the project-wide preference. `DryRunRecord` MUST suppress cache writes while still recording them with `suppressed: true`; reads MUST always pass through because subsequent traversal depends on the data they return.

### 12.3 Cold-Cache Simulation

r[plan.cold-cache.in-memory]
Plan mode MUST support a cold-cache option that opens an in-memory DuckDB cache rather than the persistent index. Running plan mode with cold-cache SHALL NOT modify any file under `.repograph/`. This is the primitive for "what would a fresh run of this query against an unindexed repo do?" Cold-cache mode MUST coexist with `ExecuteAndRecord`: writes land in the throwaway in-memory DB so subsequent reads in the same query see the just-filled rows, mirroring real first-run behaviour.

### 12.4 CLI

r[plan.cli.subcommand]
The repograph CLI MUST expose a `plan` subcommand: `repograph plan <repo> <graphql> [--var NAME=VALUE]... [--limit N] [--format text|json] [--cold-cache] [--suppress-writes] [--verbose]`. Plan output MUST go to stdout; the library itself MUST NOT print, consistent with `r[observe.progress-reporting]`. The default format is text; JSON is opt-in via `--format json`. `--suppress-writes` is only valid with `--cold-cache` (suppressing writes against the persistent index would silently drop fills the next query reads back).

### 12.5 Output

r[plan.output.aggregates]
The text renderer MUST produce per-source totals (Cache, Git, Analyzer, …) and per-table totals (reads, hits, misses, writes, suppressed-writes, row counts, elapsed). Per-event drill-down MUST be opt-in via `--verbose`. The aggregate report — not the raw event log — is the primary user-facing surface.

r[plan.output.smell-detection]
The renderer MUST flag at least these anti-patterns when the recorded event log evidences them: repeated single-key reads on a single table (N+1 read), runs of `rows == 1` writes on a single table (row-by-row write), and the same blob fetched from gix more than once within a query (failed memo). Threshold tuning is implementation-defined but defaults SHOULD be conservative enough to avoid false positives on small queries.

r[plan.output.json-stable]
The JSON output MUST carry a top-level `"version"` integer and MUST be valid JSON. Adding fields to events, aggregates, or smells without bumping the version is allowed; removing or renaming fields, or changing the shape of an existing `AccessOp` variant, MUST bump the version. The set of `AccessOp` tags is part of the public surface.
