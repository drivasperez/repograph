//! Best-effort call-site resolution.
//!
//! Given the [`Facts`] for a source blob, the resolver classifies each
//! [`CallSiteRecord`] into one of:
//!
//! - [`ResolutionStatus::Resolved`] — the callee maps to a named declaration in the same
//!   blob (a file-local function, or, for `this.method()` inside a class method, a
//!   sibling method).
//! - [`ResolutionStatus::External`] — the callee is an identifier that came from an
//!   `import` statement whose specifier is a bare (non-relative) module name, so
//!   without `oxc_resolver` + `tsconfig.json` it cannot be followed further.
//! - [`ResolutionStatus::Unresolved`] — everything else (property calls we can't track
//!   to an instance binding, computed access, `new` with an unknown class, etc.).
//!
//! This is deliberately a thin port of the callslice heuristics — enough to classify
//! the common cases without pulling in `oxc_resolver` or chasing re-export cycles. A
//! richer resolver with module following, instance bindings, and DI defaults is a
//! planned follow-up; see `docs/execution-plan.md`.
//!
//! The resolver is a pure function of its input: it touches no files, no cache, and no
//! git. Callers who need cross-session memoization should wrap calls in a
//! [`QuerySession`].
//!
//! Requirements covered: `callgraph.layer`, `callgraph.resolver.stateless`,
//! `callgraph.resolver.query-scoped-memoization`, `callgraph.strategy.best-effort`,
//! `callgraph.strategy.name-in-scope`, `callgraph.strategy.this-method-calls`,
//! `callgraph.resolver.cross-file`, `callgraph.resolver.re-export-following`.

pub mod module_resolution;
pub mod tsconfig;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use gix::ObjectId;

use crate::analysis::{CallKindHint, CallSiteRecord, ExportKind, Facts};
use module_resolution::ResolvedPath;
use tsconfig::TsconfigPaths;

/// Fine-grained classification of a call-site target.
// r[impl callgraph.schema.callsite-enums]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionStatus {
    /// The callee binds to a declaration in the same blob.
    Resolved,
    /// The callee is imported from a non-relative (npm-style) module specifier.
    ExternalModule,
    /// Could not classify. Includes computed access, property calls whose receiver the
    /// resolver didn't track, relative imports (would need `oxc_resolver`), and any
    /// construct outside the v0.1 strategy set.
    Unresolved,
}

/// The target of a resolved call. Indexed positions refer back into the `Facts` passed
/// to [`resolve_file_calls`].
// r[impl callgraph.correctness.resolution-status-visible]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    /// `function name(...) {...}` at the given ordinal in the blob's `function_decls`.
    FunctionDecl { ordinal: usize, name: String },
    /// `ClassName.methodName` at `(class_ordinal, method_ordinal)`.
    Method {
        class_ordinal: usize,
        method_ordinal: usize,
        class_name: String,
        method_name: String,
    },
    /// The callee is an identifier imported from `specifier` (no further resolution in
    /// v0.1).
    ExternalModule { specifier: String },
    /// A cross-file function declaration: resolved through a relative-path import to
    /// a `function` declaration in another blob of the same revision.
    // r[impl callgraph.resolver.cross-file]
    CrossFileFunction {
        path: String,
        /// 20-byte blob SHA of the target file.
        blob_sha: Vec<u8>,
        ordinal: usize,
        name: String,
    },
    /// A cross-file arrow function: resolved through a relative-path import to
    /// `export const foo = (…) => …` in another blob.
    // r[impl callgraph.resolver.cross-file]
    CrossFileArrow {
        path: String,
        blob_sha: Vec<u8>,
        ordinal: usize,
        name: String,
    },
    /// A class method in another blob, reached via a named import of the class
    /// (`import { Svc } from './s'; Svc.doThing()`).
    // r[impl callgraph.resolver.cross-file-class-methods]
    CrossFileMethod {
        path: String,
        blob_sha: Vec<u8>,
        class_ordinal: usize,
        method_ordinal: usize,
        class_name: String,
        method_name: String,
    },
}

/// One resolved call site.
// r[impl callgraph.schema.callsite-vertex]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCall {
    pub site: CallSiteRecord,
    pub status: ResolutionStatus,
    pub target: Option<ResolvedTarget>,
}

/// Classify every call site in `facts`, producing one [`ResolvedCall`] per input record.
/// Pure — same input always yields the same output.
// r[impl callgraph.resolver.stateless]
// r[impl callgraph.strategy.best-effort]
pub fn resolve_file_calls(facts: &Facts) -> Vec<ResolvedCall> {
    let functions: HashMap<&str, usize> = facts
        .function_decls
        .iter()
        .enumerate()
        .filter_map(|(i, f)| f.name.as_deref().map(|n| (n, i)))
        .collect();
    // Arrow functions with a known binding name act like file-local functions for the
    // purposes of simple name resolution.
    let arrows: HashMap<&str, usize> = facts
        .arrow_functions
        .iter()
        .enumerate()
        .filter_map(|(i, a)| a.binding_name.as_deref().map(|n| (n, i)))
        .collect();

    // Imports: map `local_name` → (`specifier`, is_bare_module).
    // Also track bare module specifiers themselves for default / namespace imports.
    let mut import_index: HashMap<&str, &str> = HashMap::new();
    for imp in &facts.imports {
        for named in &imp.named_imports {
            import_index.insert(named.local.as_str(), imp.specifier.as_str());
        }
    }

    // Class methods grouped by class name, for `this.method()` resolution inside a
    // class method caller ordinal.
    let class_methods: BTreeMap<String, HashMap<String, (usize, usize)>> = facts
        .class_decls
        .iter()
        .enumerate()
        .filter_map(|(ci, cls)| {
            cls.name.clone().map(|name| {
                let methods: HashMap<String, (usize, usize)> = cls
                    .methods
                    .iter()
                    .enumerate()
                    .map(|(mi, m)| (m.name.clone(), (ci, mi)))
                    .collect();
                (name, methods)
            })
        })
        .collect();

    facts
        .call_sites
        .iter()
        .map(|cs| classify(cs, &functions, &arrows, &import_index, &class_methods))
        .collect()
}

fn classify(
    cs: &CallSiteRecord,
    functions: &HashMap<&str, usize>,
    arrows: &HashMap<&str, usize>,
    imports: &HashMap<&str, &str>,
    class_methods: &BTreeMap<String, HashMap<String, (usize, usize)>>,
) -> ResolvedCall {
    match cs.call_kind_hint {
        // r[impl callgraph.strategy.name-in-scope]
        CallKindHint::Simple => {
            if let Some(&ordinal) = functions.get(cs.method_name.as_str()) {
                return resolved_fn(cs.clone(), ordinal, &cs.method_name);
            }
            if let Some(&_ordinal) = arrows.get(cs.method_name.as_str()) {
                // Arrow functions don't have a distinct ResolvedTarget variant in v0.1;
                // treat them as resolved-in-file but flag the target as a
                // FunctionDecl-shaped record with a synthetic ordinal -1 not representable.
                // Cleaner: classify as Resolved with no explicit target.
                return ResolvedCall {
                    site: cs.clone(),
                    status: ResolutionStatus::Resolved,
                    target: None,
                };
            }
            if let Some(&specifier) = imports.get(cs.method_name.as_str())
                && is_bare_specifier(specifier)
            {
                return ResolvedCall {
                    site: cs.clone(),
                    status: ResolutionStatus::ExternalModule,
                    target: Some(ResolvedTarget::ExternalModule {
                        specifier: specifier.to_string(),
                    }),
                };
            }
            unresolved(cs.clone())
        }
        // r[impl callgraph.strategy.this-method-calls]
        CallKindHint::Property => {
            // Only `this.foo()` (with class context baked into receiver by the
            // extractor) gets resolved here: the receiver_syntax is the class name.
            if let Some(receiver) = &cs.receiver_syntax
                && let Some(methods) = class_methods.get(receiver)
                && let Some(&(class_ordinal, method_ordinal)) = methods.get(&cs.method_name)
            {
                return ResolvedCall {
                    site: cs.clone(),
                    status: ResolutionStatus::Resolved,
                    target: Some(ResolvedTarget::Method {
                        class_ordinal,
                        method_ordinal,
                        class_name: receiver.clone(),
                        method_name: cs.method_name.clone(),
                    }),
                };
            }
            // Namespace-style import: `import * as ns from "m"; ns.fn();`
            if let Some(receiver) = &cs.receiver_syntax
                && let Some(&specifier) = imports.get(receiver.as_str())
                && is_bare_specifier(specifier)
            {
                return ResolvedCall {
                    site: cs.clone(),
                    status: ResolutionStatus::ExternalModule,
                    target: Some(ResolvedTarget::ExternalModule {
                        specifier: specifier.to_string(),
                    }),
                };
            }
            unresolved(cs.clone())
        }
        CallKindHint::New => {
            // `new Foo()` — v0.1 doesn't track class names across imports. If the
            // class is declared in the same file as a same-named class_decl we'd treat
            // it as Resolved — but the extractor recorded the name as `receiver_syntax`
            // and `method_name = "constructor"`, so we check class_methods for a
            // constructor under the receiver name.
            if let Some(receiver) = &cs.receiver_syntax
                && let Some(methods) = class_methods.get(receiver)
                && let Some(&(class_ordinal, method_ordinal)) = methods.get("constructor")
            {
                return ResolvedCall {
                    site: cs.clone(),
                    status: ResolutionStatus::Resolved,
                    target: Some(ResolvedTarget::Method {
                        class_ordinal,
                        method_ordinal,
                        class_name: receiver.clone(),
                        method_name: "constructor".into(),
                    }),
                };
            }
            unresolved(cs.clone())
        }
        CallKindHint::Super => unresolved(cs.clone()),
    }
}

fn resolved_fn(site: CallSiteRecord, ordinal: usize, name: &str) -> ResolvedCall {
    ResolvedCall {
        site,
        status: ResolutionStatus::Resolved,
        target: Some(ResolvedTarget::FunctionDecl {
            ordinal,
            name: name.to_string(),
        }),
    }
}

fn unresolved(site: CallSiteRecord) -> ResolvedCall {
    ResolvedCall {
        site,
        status: ResolutionStatus::Unresolved,
        target: None,
    }
}

// r[impl callgraph.strategy.import-following]
fn is_bare_specifier(specifier: &str) -> bool {
    // Relative (./, ../) or absolute (/) paths are NOT bare — they'd need
    // `oxc_resolver` + tsconfig paths to classify, which is a planned follow-up.
    !(specifier.starts_with('.') || specifier.starts_with('/'))
}

/// Per-session memoization. Callers hold one [`QuerySession`] across a batch of calls
/// that share file context; the session caches resolver output keyed by
/// `(commit_sha, blob_sha)` so a file is resolved at most once per session.
// r[impl callgraph.resolver.query-scoped-memoization]
#[derive(Debug, Default)]
pub struct QuerySession {
    memo: Mutex<HashMap<(Vec<u8>, Vec<u8>), Arc<Vec<ResolvedCall>>>>,
}

impl QuerySession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the resolver output for `facts`, memoized under the
    /// `(commit_sha, blob_sha)` key. Missing keys trigger a fresh resolution.
    pub fn resolve(
        &self,
        commit_sha: &[u8],
        blob_sha: &[u8],
        facts: &Facts,
    ) -> Arc<Vec<ResolvedCall>> {
        let key = (commit_sha.to_vec(), blob_sha.to_vec());
        if let Some(hit) = self.memo.lock().unwrap().get(&key) {
            return hit.clone();
        }
        let resolved = Arc::new(resolve_file_calls(facts));
        self.memo
            .lock()
            .unwrap()
            .insert(key, resolved.clone());
        resolved
    }
}

/// Callback used by [`CrossFileResolver`] to fetch `Facts` for an arbitrary blob. The
/// model layer wires this to `RepographModel::facts_for`; the resolver never reaches
/// into the cache or git directly (that would break `arch.layers`).
///
/// The callback deliberately does NOT require `Send + Sync`: typical implementations
/// capture an `Arc<RepographModel>` which in turn holds a gix `Repository` containing
/// `RefCell`s that aren't `Sync`. The resolver is used single-threaded within a query
/// execution, so no thread-safety is required here.
pub type FactsFetcher = dyn Fn(&ObjectId) -> Option<Arc<Facts>>;

/// Revision-scoped cross-file call-site resolver.
///
/// A `CrossFileResolver` is constructed once per query session. It holds a snapshot of
/// the revision's tree (`path → blob_sha`) and a closure that returns `Facts` for an
/// arbitrary blob (typically `RepographModel::facts_for`). For each call site in the
/// input file it classifies into `Resolved | ExternalModule | Unresolved`, following
/// named imports through relative specifiers into other blobs' facts and following
/// re-export chains with cycle detection.
///
/// Scope for v0.1:
///
/// - ✅ Simple calls (`foo()`) → same-file function / arrow, cross-file function /
///   arrow via named import.
/// - ✅ `this.method()` → sibling method of the enclosing class.
/// - ✅ `new Foo()` → same-file class constructor.
/// - ✅ Re-export chain following: `export { x } from './a'`, `export * from './a'`.
/// - ❌ Default imports (`import foo from './x'`): the analyzer today records only
///   `has_default: bool`, not the local name binding; extending the `Import` fact
///   record unblocks this and is planned.
/// - ❌ Namespace imports (`import * as ns from './x'`): same fact-shape limitation.
/// - ❌ Cross-file class methods via property call on an imported class.
/// - ❌ `tsconfig.json` path mappings.
// r[impl callgraph.resolver.cross-file]
pub struct CrossFileResolver {
    /// 20-byte SHA of the revision this resolver is bound to. Participates in every
    /// memoization key so two resolvers for two revisions never cross-contaminate.
    commit_sha: Vec<u8>,
    tree: BTreeMap<String, ObjectId>,
    /// Reverse lookup `blob_sha → path` — needed when we resolve into a blob and want
    /// to report the target file path back to callers.
    path_by_blob: BTreeMap<ObjectId, String>,
    facts_fetcher: Arc<FactsFetcher>,
    /// Optional `tsconfig.json` path mapping. When present, bare specifiers go
    /// through the paths table before being classified as `External`.
    tsconfig: Option<TsconfigPaths>,
    /// Memoizes the result of [`Self::find_exported`] keyed by `(blob, exported_name)`.
    // r[impl callgraph.resolver.re-export-following]
    export_memo: Mutex<HashMap<(ObjectId, String), Option<ExportResolution>>>,
    /// Memoizes per-file call-site resolution keyed by `blob_sha` within this session.
    file_memo: Mutex<HashMap<ObjectId, Arc<Vec<ResolvedCall>>>>,
    /// Memoizes `facts_fetcher` results so we only materialize Facts per blob once per
    /// session — re-export chain walks otherwise refetch the same blob under several
    /// exported names.
    facts_cache: Mutex<HashMap<ObjectId, Option<Arc<Facts>>>>,
}

/// Result of resolving an `import { foo }` specifier — the concrete declaration the
/// imported name lands on, with path / blob SHA so downstream vertices can be assembled.
#[derive(Debug, Clone)]
pub struct ExportResolution {
    pub path: String,
    pub blob_sha: ObjectId,
    pub target: CrossFileExportTarget,
}

#[derive(Debug, Clone)]
pub enum CrossFileExportTarget {
    FunctionDecl { ordinal: usize, name: String },
    ArrowFunction { ordinal: usize, name: String },
    /// A class declaration. Used when a named import of a class is property-accessed
    /// (`import { Svc } from './s'; Svc.method()`); the caller then resolves the
    /// method via [`CrossFileResolver::find_method_of`].
    // r[impl callgraph.resolver.cross-file-class-methods]
    Class { ordinal: usize, name: String },
}

impl CrossFileResolver {
    pub fn new(
        commit_sha: Vec<u8>,
        tree: BTreeMap<String, ObjectId>,
        facts_fetcher: Arc<FactsFetcher>,
    ) -> Self {
        Self::with_tsconfig(commit_sha, tree, facts_fetcher, None)
    }

    pub fn with_tsconfig(
        commit_sha: Vec<u8>,
        tree: BTreeMap<String, ObjectId>,
        facts_fetcher: Arc<FactsFetcher>,
        tsconfig: Option<TsconfigPaths>,
    ) -> Self {
        let path_by_blob: BTreeMap<ObjectId, String> = tree
            .iter()
            .map(|(path, blob)| (*blob, path.clone()))
            .collect();
        Self {
            commit_sha,
            tree,
            path_by_blob,
            facts_fetcher,
            tsconfig,
            export_memo: Mutex::new(HashMap::new()),
            file_memo: Mutex::new(HashMap::new()),
            facts_cache: Mutex::new(HashMap::new()),
        }
    }

    fn resolve_module_path(&self, specifier: &str, from_path: &str) -> ResolvedPath {
        module_resolution::resolve_with_tsconfig(
            specifier,
            from_path,
            &self.tree,
            self.tsconfig.as_ref(),
        )
    }

    fn fetch_facts(&self, blob: &ObjectId) -> Option<Arc<Facts>> {
        {
            let cache = self.facts_cache.lock().unwrap();
            if let Some(hit) = cache.get(blob) {
                return hit.clone();
            }
        }
        let fetched = (self.facts_fetcher)(blob);
        self.facts_cache
            .lock()
            .unwrap()
            .insert(*blob, fetched.clone());
        fetched
    }

    pub fn commit_sha(&self) -> &[u8] {
        &self.commit_sha
    }

    /// Path associated with `blob` in this revision's tree, if any. Used by the
    /// Trustfall adapter to construct cross-file target vertices.
    pub fn path_for(&self, blob: &ObjectId) -> Option<&str> {
        self.path_by_blob.get(blob).map(|s| s.as_str())
    }

    /// Direct fetch of a target blob's facts through the cross-file cache. Exposed so
    /// the adapter can materialise cross-file `FunctionDecl` / `ArrowFunctionDecl`
    /// target vertices without a second trip through the model.
    pub fn facts_for_blob(&self, blob: &ObjectId) -> Option<Arc<Facts>> {
        self.fetch_facts(blob)
    }

    /// Classify every call site in `facts`, following cross-file imports where possible.
    /// Memoized per-blob within the session.
    pub fn resolve_file(
        &self,
        from_path: &str,
        blob_sha: &ObjectId,
        facts: &Facts,
    ) -> Arc<Vec<ResolvedCall>> {
        if let Some(hit) = self.file_memo.lock().unwrap().get(blob_sha) {
            return hit.clone();
        }
        let functions: HashMap<&str, usize> = facts
            .function_decls
            .iter()
            .enumerate()
            .filter_map(|(i, f)| f.name.as_deref().map(|n| (n, i)))
            .collect();
        let arrows: HashMap<&str, usize> = facts
            .arrow_functions
            .iter()
            .enumerate()
            .filter_map(|(i, a)| a.binding_name.as_deref().map(|n| (n, i)))
            .collect();
        let class_methods: BTreeMap<String, HashMap<String, (usize, usize)>> = facts
            .class_decls
            .iter()
            .enumerate()
            .filter_map(|(ci, cls)| {
                cls.name.clone().map(|name| {
                    let methods: HashMap<String, (usize, usize)> = cls
                        .methods
                        .iter()
                        .enumerate()
                        .map(|(mi, m)| (m.name.clone(), (ci, mi)))
                        .collect();
                    (name, methods)
                })
            })
            .collect();

        // Local-name → (specifier, imported_name_in_target_module).
        let mut named_imports: HashMap<&str, (&str, &str)> = HashMap::new();
        // Local-name → specifier, for default and namespace imports (whose "imported
        // name" in the target is `"default"` / an iterated property lookup).
        let mut default_imports: HashMap<&str, &str> = HashMap::new();
        let mut namespace_imports: HashMap<&str, &str> = HashMap::new();
        for imp in &facts.imports {
            for named in &imp.named_imports {
                named_imports.insert(
                    named.local.as_str(),
                    (imp.specifier.as_str(), named.imported.as_str()),
                );
            }
            if let Some(local) = imp.default_local.as_deref() {
                default_imports.insert(local, imp.specifier.as_str());
            }
            if let Some(local) = imp.namespace_local.as_deref() {
                namespace_imports.insert(local, imp.specifier.as_str());
            }
        }

        let resolved: Vec<ResolvedCall> = facts
            .call_sites
            .iter()
            .map(|cs| {
                self.classify(
                    cs,
                    from_path,
                    &functions,
                    &arrows,
                    &named_imports,
                    &default_imports,
                    &namespace_imports,
                    &class_methods,
                )
            })
            .collect();
        let arc = Arc::new(resolved);
        self.file_memo
            .lock()
            .unwrap()
            .insert(*blob_sha, arc.clone());
        arc
    }

    fn classify(
        &self,
        cs: &CallSiteRecord,
        from_path: &str,
        functions: &HashMap<&str, usize>,
        arrows: &HashMap<&str, usize>,
        named_imports: &HashMap<&str, (&str, &str)>,
        default_imports: &HashMap<&str, &str>,
        namespace_imports: &HashMap<&str, &str>,
        class_methods: &BTreeMap<String, HashMap<String, (usize, usize)>>,
    ) -> ResolvedCall {
        match cs.call_kind_hint {
            CallKindHint::Simple => {
                if let Some(&ordinal) = functions.get(cs.method_name.as_str()) {
                    return resolved_fn(cs.clone(), ordinal, &cs.method_name);
                }
                if arrows.contains_key(cs.method_name.as_str()) {
                    return ResolvedCall {
                        site: cs.clone(),
                        status: ResolutionStatus::Resolved,
                        target: None,
                    };
                }
                if let Some(&(specifier, imported)) =
                    named_imports.get(cs.method_name.as_str())
                {
                    return self.resolve_import_call(cs, specifier, imported, from_path);
                }
                // `import foo from './m'; foo()` — the target's `"default"` export.
                // r[impl callgraph.resolver.default-import]
                if let Some(&specifier) = default_imports.get(cs.method_name.as_str()) {
                    return self.resolve_import_call(cs, specifier, "default", from_path);
                }
                unresolved(cs.clone())
            }
            CallKindHint::Property => {
                if let Some(receiver) = &cs.receiver_syntax
                    && let Some(methods) = class_methods.get(receiver)
                    && let Some(&(class_ordinal, method_ordinal)) =
                        methods.get(&cs.method_name)
                {
                    return ResolvedCall {
                        site: cs.clone(),
                        status: ResolutionStatus::Resolved,
                        target: Some(ResolvedTarget::Method {
                            class_ordinal,
                            method_ordinal,
                            class_name: receiver.clone(),
                            method_name: cs.method_name.clone(),
                        }),
                    };
                }
                // `import * as ns from '…'; ns.fn()` — resolve `fn` as an export of
                // the target module. External specifiers still classify as
                // `ExternalModule` so downstream tools see the npm dependency.
                // r[impl callgraph.resolver.namespace-import]
                if let Some(receiver) = &cs.receiver_syntax
                    && let Some(&specifier) = namespace_imports.get(receiver.as_str())
                {
                    return self.resolve_import_call(
                        cs,
                        specifier,
                        cs.method_name.as_str(),
                        from_path,
                    );
                }
                // `import { Svc } from './s'; Svc.method()` — the import's local
                // name is the class; look up the method in the target's class
                // declaration. `resolve_import_method_call` itself classifies bare
                // specifiers (that don't route through tsconfig paths) as
                // `ExternalModule`, so a `Some(...)` result always terminates.
                // r[impl callgraph.resolver.cross-file-class-methods]
                if let Some(receiver) = &cs.receiver_syntax
                    && let Some(&(specifier, imported)) = named_imports.get(receiver.as_str())
                    && let Some(resolved) = self.resolve_import_method_call(
                        cs,
                        specifier,
                        imported,
                        cs.method_name.as_str(),
                        from_path,
                    )
                {
                    return resolved;
                }
                unresolved(cs.clone())
            }
            CallKindHint::New => {
                if let Some(receiver) = &cs.receiver_syntax
                    && let Some(methods) = class_methods.get(receiver)
                    && let Some(&(class_ordinal, method_ordinal)) =
                        methods.get("constructor")
                {
                    return ResolvedCall {
                        site: cs.clone(),
                        status: ResolutionStatus::Resolved,
                        target: Some(ResolvedTarget::Method {
                            class_ordinal,
                            method_ordinal,
                            class_name: receiver.clone(),
                            method_name: "constructor".into(),
                        }),
                    };
                }
                // `import { Svc } from './s'; new Svc()` — follow the class import
                // into the target blob and resolve its constructor if present.
                // r[impl callgraph.resolver.cross-file-class-methods]
                if let Some(receiver) = &cs.receiver_syntax
                    && let Some(&(specifier, imported)) = named_imports.get(receiver.as_str())
                    && let Some(resolved) = self.resolve_import_method_call(
                        cs,
                        specifier,
                        imported,
                        "constructor",
                        from_path,
                    )
                {
                    return resolved;
                }
                unresolved(cs.clone())
            }
            CallKindHint::Super => unresolved(cs.clone()),
        }
    }

    fn resolve_import_call(
        &self,
        cs: &CallSiteRecord,
        specifier: &str,
        imported: &str,
        from_path: &str,
    ) -> ResolvedCall {
        // Route through the module resolver first so tsconfig paths mappings have a
        // chance to turn an apparently-bare specifier (`@app/helpers`) into a tree
        // path. Only fall back to `ExternalModule` when the resolver reports the
        // specifier is genuinely not in-tree.
        match self.resolve_module_path(specifier, from_path) {
            ResolvedPath::InTree { blob_sha, .. } => {
                match self.find_exported(&blob_sha, imported) {
                    Some(export) => match cross_file_target(&export) {
                        Some(target) => ResolvedCall {
                            site: cs.clone(),
                            status: ResolutionStatus::Resolved,
                            target: Some(target),
                        },
                        None => unresolved(cs.clone()),
                    },
                    None => unresolved(cs.clone()),
                }
            }
            ResolvedPath::External => ResolvedCall {
                site: cs.clone(),
                status: ResolutionStatus::ExternalModule,
                target: Some(ResolvedTarget::ExternalModule {
                    specifier: specifier.to_string(),
                }),
            },
            ResolvedPath::Unresolved => unresolved(cs.clone()),
        }
    }

    /// Resolve `receiver.method()` where `receiver` is a named-imported class.
    /// Returns `Some(ResolvedCall)` when the import's target blob exports a class
    /// with `imported_name`, and the class has a matching method. Everything else
    /// (non-class exports, missing methods) yields `None` so the caller can fall
    /// through to unresolved.
    // r[impl callgraph.resolver.cross-file-class-methods]
    fn resolve_import_method_call(
        &self,
        cs: &CallSiteRecord,
        specifier: &str,
        imported_name: &str,
        method_name: &str,
        from_path: &str,
    ) -> Option<ResolvedCall> {
        let blob_sha = match self.resolve_module_path(specifier, from_path) {
            ResolvedPath::InTree { blob_sha, .. } => blob_sha,
            ResolvedPath::External => {
                return Some(ResolvedCall {
                    site: cs.clone(),
                    status: ResolutionStatus::ExternalModule,
                    target: Some(ResolvedTarget::ExternalModule {
                        specifier: specifier.to_string(),
                    }),
                });
            }
            ResolvedPath::Unresolved => return None,
        };
        let export = self.find_exported(&blob_sha, imported_name)?;
        let CrossFileExportTarget::Class {
            ordinal: class_ordinal,
            name: class_name,
        } = &export.target
        else {
            return None;
        };
        let facts = self.fetch_facts(&export.blob_sha)?;
        let cls = facts.class_decls.get(*class_ordinal)?;
        let (method_ordinal, _method) = cls
            .methods
            .iter()
            .enumerate()
            .find(|(_, m)| m.name == method_name)?;
        Some(ResolvedCall {
            site: cs.clone(),
            status: ResolutionStatus::Resolved,
            target: Some(ResolvedTarget::CrossFileMethod {
                path: export.path.clone(),
                blob_sha: export.blob_sha.as_slice().to_vec(),
                class_ordinal: *class_ordinal,
                method_ordinal,
                class_name: class_name.clone(),
                method_name: method_name.to_string(),
            }),
        })
    }

    /// Resolve `name` as an exported symbol in `blob`, following re-export chains with
    /// cycle detection keyed by `(blob, name)`. Memoized.
    // r[impl callgraph.resolver.re-export-following]
    pub fn find_exported(&self, blob: &ObjectId, name: &str) -> Option<ExportResolution> {
        self.find_exported_inner(blob, name, &mut HashSet::new())
    }

    fn find_exported_inner(
        &self,
        blob: &ObjectId,
        name: &str,
        visited: &mut HashSet<(ObjectId, String)>,
    ) -> Option<ExportResolution> {
        {
            let memo = self.export_memo.lock().unwrap();
            if let Some(hit) = memo.get(&(*blob, name.to_string())) {
                return hit.clone();
            }
        }
        if !visited.insert((*blob, name.to_string())) {
            return None;
        }

        let Some(facts) = self.fetch_facts(blob) else {
            self.memoize_export(blob, name, None);
            return None;
        };
        let path = self
            .path_by_blob
            .get(blob)
            .cloned()
            .unwrap_or_default();

        let mut result: Option<ExportResolution> = None;

        for export in &facts.exports {
            match &export.kind {
                ExportKind::Named { names } => {
                    if names.iter().any(|n| n == name) {
                        result = resolve_local_decl(&facts, name, blob, &path);
                        if result.is_some() {
                            break;
                        }
                    }
                }
                ExportKind::Default { name: local } => {
                    if name == "default"
                        && let Some(local) = local
                    {
                        result = resolve_local_decl(&facts, local, blob, &path);
                        if result.is_some() {
                            break;
                        }
                    }
                }
                ExportKind::ReExportNamed { source, specifiers } => {
                    if let Some(spec) = specifiers.iter().find(|s| s.exported == name)
                        && let ResolvedPath::InTree {
                            blob_sha: next_blob,
                            ..
                        } = self.resolve_module_path(source, &path)
                        && let Some(next) =
                            self.find_exported_inner(&next_blob, &spec.local, visited)
                    {
                        result = Some(next);
                        break;
                    }
                }
                ExportKind::ReExportAll {
                    source,
                    alias: None,
                } => {
                    if let ResolvedPath::InTree {
                        blob_sha: next_blob,
                        ..
                    } = self.resolve_module_path(source, &path)
                        && let Some(next) =
                            self.find_exported_inner(&next_blob, name, visited)
                    {
                        result = Some(next);
                        break;
                    }
                }
                // `export * as ns from "./m"` binds the whole module under `ns`; resolving
                // `ns.x` needs namespace-import tracking, which is a planned extension.
                ExportKind::ReExportAll { alias: Some(_), .. } => {}
                ExportKind::TypeScriptAssignment | ExportKind::TypeScriptNamespace { .. } => {}
            }
        }

        self.memoize_export(blob, name, result.clone());
        result
    }

    fn memoize_export(
        &self,
        blob: &ObjectId,
        name: &str,
        resolution: Option<ExportResolution>,
    ) {
        self.export_memo
            .lock()
            .unwrap()
            .insert((*blob, name.to_string()), resolution);
    }
}

fn resolve_local_decl(
    facts: &Facts,
    name: &str,
    blob: &ObjectId,
    path: &str,
) -> Option<ExportResolution> {
    if let Some((ordinal, found)) = find_function_ordinal(facts, name) {
        return Some(ExportResolution {
            path: path.to_string(),
            blob_sha: *blob,
            target: CrossFileExportTarget::FunctionDecl {
                ordinal,
                name: found,
            },
        });
    }
    if let Some((ordinal, found)) = find_arrow_ordinal(facts, name) {
        return Some(ExportResolution {
            path: path.to_string(),
            blob_sha: *blob,
            target: CrossFileExportTarget::ArrowFunction {
                ordinal,
                name: found,
            },
        });
    }
    if let Some((ordinal, found)) = find_class_ordinal(facts, name) {
        return Some(ExportResolution {
            path: path.to_string(),
            blob_sha: *blob,
            target: CrossFileExportTarget::Class {
                ordinal,
                name: found,
            },
        });
    }
    None
}

fn find_function_ordinal(facts: &Facts, name: &str) -> Option<(usize, String)> {
    facts
        .function_decls
        .iter()
        .enumerate()
        .find_map(|(i, f)| {
            f.name
                .as_ref()
                .filter(|n| n.as_str() == name)
                .map(|n| (i, n.clone()))
        })
}

fn find_arrow_ordinal(facts: &Facts, name: &str) -> Option<(usize, String)> {
    facts
        .arrow_functions
        .iter()
        .enumerate()
        .find_map(|(i, a)| {
            a.binding_name
                .as_ref()
                .filter(|n| n.as_str() == name)
                .map(|n| (i, n.clone()))
        })
}

fn find_class_ordinal(facts: &Facts, name: &str) -> Option<(usize, String)> {
    facts
        .class_decls
        .iter()
        .enumerate()
        .find_map(|(i, c)| {
            c.name
                .as_ref()
                .filter(|n| n.as_str() == name)
                .map(|n| (i, n.clone()))
        })
}

fn cross_file_target(export: &ExportResolution) -> Option<ResolvedTarget> {
    match &export.target {
        CrossFileExportTarget::FunctionDecl { ordinal, name } => {
            Some(ResolvedTarget::CrossFileFunction {
                path: export.path.clone(),
                blob_sha: export.blob_sha.as_slice().to_vec(),
                ordinal: *ordinal,
                name: name.clone(),
            })
        }
        CrossFileExportTarget::ArrowFunction { ordinal, name } => {
            Some(ResolvedTarget::CrossFileArrow {
                path: export.path.clone(),
                blob_sha: export.blob_sha.as_slice().to_vec(),
                ordinal: *ordinal,
                name: name.clone(),
            })
        }
        // A bare call to a class name isn't a call shape we resolve in v0.1 — `Svc()`
        // without `new` isn't a valid TS call target. The caller should pass through
        // to unresolved.
        CrossFileExportTarget::Class { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{
        CallKindHint, CallSiteRecord, ClassDecl, FunctionDecl, Import, Loc, Method,
        MethodKind, NamedImport,
    };

    fn loc() -> Loc {
        Loc {
            start_byte: 0,
            end_byte: 1,
            start_line: 1,
            end_line: 1,
        }
    }

    fn site(
        caller: &str,
        receiver: Option<&str>,
        method: &str,
        kind: CallKindHint,
    ) -> CallSiteRecord {
        CallSiteRecord {
            caller_ordinal: caller.into(),
            receiver_syntax: receiver.map(|s| s.to_string()),
            method_name: method.into(),
            line: 1,
            column: 1,
            call_kind_hint: kind,
            args: vec![],
        }
    }

    // r[verify callgraph.strategy.name-in-scope]
    #[test]
    fn bare_call_resolves_to_same_file_function() {
        let facts = Facts {
            function_decls: vec![FunctionDecl {
                name: Some("helper".into()),
                is_exported: false,
                is_async: false,
                loc: loc(),
            }],
            call_sites: vec![site("top", None, "helper", CallKindHint::Simple)],
            ..Default::default()
        };
        let resolved = resolve_file_calls(&facts);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        assert!(matches!(
            resolved[0].target,
            Some(ResolvedTarget::FunctionDecl { ordinal: 0, .. })
        ));
    }

    // r[verify callgraph.strategy.import-following]
    #[test]
    fn bare_call_to_named_import_is_external() {
        let facts = Facts {
            imports: vec![Import {
                specifier: "react".into(),
                is_type_only: false,
                named_imports: vec![NamedImport {
                    imported: "useState".into(),
                    local: "useState".into(),
                    is_type_only: false,
                }],
                has_default: false,
                has_namespace: false,
                default_local: None,
                namespace_local: None,
                loc: loc(),
            }],
            call_sites: vec![site("<module>", None, "useState", CallKindHint::Simple)],
            ..Default::default()
        };
        let resolved = resolve_file_calls(&facts);
        assert_eq!(resolved[0].status, ResolutionStatus::ExternalModule);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::ExternalModule { specifier }) if specifier == "react"
        ));
    }

    // r[verify callgraph.strategy.this-method-calls]
    #[test]
    fn this_method_call_resolves_to_sibling_method() {
        let facts = Facts {
            class_decls: vec![ClassDecl {
                name: Some("Service".into()),
                is_exported: false,
                loc: loc(),
                ctor_count: 0,
                methods: vec![
                    Method {
                        name: "run".into(),
                        is_static: false,
                        kind: MethodKind::Method,
                        loc: loc(),
                    },
                    Method {
                        name: "helper".into(),
                        is_static: false,
                        kind: MethodKind::Method,
                        loc: loc(),
                    },
                ],
            }],
            call_sites: vec![site(
                "Service.run",
                Some("Service"),
                "helper",
                CallKindHint::Property,
            )],
            ..Default::default()
        };
        let resolved = resolve_file_calls(&facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::Method {
                class_ordinal: 0,
                method_ordinal: 1,
                method_name,
                ..
            }) if method_name == "helper"
        ));
    }

    // r[verify callgraph.strategy.unresolvable]
    #[test]
    fn untracked_property_call_is_unresolved() {
        let facts = Facts {
            call_sites: vec![site(
                "top",
                Some("something"),
                "call",
                CallKindHint::Property,
            )],
            ..Default::default()
        };
        let resolved = resolve_file_calls(&facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Unresolved);
        assert!(resolved[0].target.is_none());
    }

    // r[verify callgraph.resolver.stateless]
    #[test]
    fn same_input_yields_same_output() {
        let facts = Facts {
            function_decls: vec![FunctionDecl {
                name: Some("foo".into()),
                is_exported: false,
                is_async: false,
                loc: loc(),
            }],
            call_sites: vec![site("<module>", None, "foo", CallKindHint::Simple)],
            ..Default::default()
        };
        let a = resolve_file_calls(&facts);
        let b = resolve_file_calls(&facts);
        assert_eq!(a, b);
    }

    // r[verify callgraph.resolver.query-scoped-memoization]
    #[test]
    fn query_session_returns_same_arc_for_same_key() {
        let facts = Facts {
            call_sites: vec![site("<module>", None, "foo", CallKindHint::Simple)],
            ..Default::default()
        };
        let session = QuerySession::new();
        let a = session.resolve(b"commit", b"blob", &facts);
        let b_result = session.resolve(b"commit", b"blob", &facts);
        assert!(Arc::ptr_eq(&a, &b_result));
    }

    // ------ CrossFileResolver tests ------

    use crate::analysis::{ArrowFunctionDecl, Export, ExportKind, ReExportSpecifier};
    use std::collections::BTreeMap;

    fn sha(n: u8) -> ObjectId {
        ObjectId::try_from([n; 20].as_slice()).unwrap()
    }

    fn make_resolver(
        tree_pairs: &[(&str, ObjectId)],
        facts_map: HashMap<ObjectId, Arc<Facts>>,
    ) -> CrossFileResolver {
        let tree: BTreeMap<String, ObjectId> = tree_pairs
            .iter()
            .map(|(p, o)| ((*p).to_string(), *o))
            .collect();
        let fetcher: Arc<FactsFetcher> = Arc::new(move |blob: &ObjectId| {
            facts_map.get(blob).cloned()
        });
        CrossFileResolver::new(vec![0xAA; 20], tree, fetcher)
    }

    fn named_import(specifier: &str, imported: &str, local: &str) -> Import {
        Import {
            specifier: specifier.into(),
            is_type_only: false,
            named_imports: vec![NamedImport {
                imported: imported.into(),
                local: local.into(),
                is_type_only: false,
            }],
            has_default: false,
            has_namespace: false,
            default_local: None,
            namespace_local: None,
            loc: loc(),
        }
    }

    fn default_import(specifier: &str, local: &str) -> Import {
        Import {
            specifier: specifier.into(),
            is_type_only: false,
            named_imports: vec![],
            has_default: true,
            has_namespace: false,
            default_local: Some(local.into()),
            namespace_local: None,
            loc: loc(),
        }
    }

    fn namespace_import(specifier: &str, local: &str) -> Import {
        Import {
            specifier: specifier.into(),
            is_type_only: false,
            named_imports: vec![],
            has_default: false,
            has_namespace: true,
            default_local: None,
            namespace_local: Some(local.into()),
            loc: loc(),
        }
    }

    // r[verify callgraph.resolver.cross-file]
    #[test]
    fn named_import_to_relative_function_resolves_cross_file() {
        let from_sha = sha(1);
        let target_sha = sha(2);
        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./helpers", "verifyOwnership", "verifyOwnership")],
            call_sites: vec![site(
                "handler",
                None,
                "verifyOwnership",
                CallKindHint::Simple,
            )],
            ..Default::default()
        });
        let target_facts = Arc::new(Facts {
            function_decls: vec![FunctionDecl {
                name: Some("verifyOwnership".into()),
                is_exported: true,
                is_async: false,
                loc: loc(),
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["verifyOwnership".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(from_sha, caller_facts.clone());
        map.insert(target_sha, target_facts);

        let resolver = make_resolver(
            &[("src/handler.ts", from_sha), ("src/helpers.ts", target_sha)],
            map,
        );
        let resolved = resolver.resolve_file("src/handler.ts", &from_sha, &caller_facts);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        match &resolved[0].target {
            Some(ResolvedTarget::CrossFileFunction {
                path,
                ordinal,
                name,
                ..
            }) => {
                assert_eq!(path, "src/helpers.ts");
                assert_eq!(*ordinal, 0);
                assert_eq!(name, "verifyOwnership");
            }
            other => panic!("unexpected target: {other:?}"),
        }
    }

    // r[verify callgraph.resolver.cross-file]
    #[test]
    fn named_import_resolves_to_arrow_function() {
        let from_sha = sha(1);
        let target_sha = sha(2);
        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./helpers", "verifyOwnership", "verifyOwnership")],
            call_sites: vec![site(
                "<module>",
                None,
                "verifyOwnership",
                CallKindHint::Simple,
            )],
            ..Default::default()
        });
        let target_facts = Arc::new(Facts {
            arrow_functions: vec![ArrowFunctionDecl {
                binding_name: Some("verifyOwnership".into()),
                is_exported: true,
                is_async: false,
                loc: loc(),
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["verifyOwnership".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(from_sha, caller_facts.clone());
        map.insert(target_sha, target_facts);

        let resolver = make_resolver(
            &[("src/a.ts", from_sha), ("src/helpers.ts", target_sha)],
            map,
        );
        let resolved = resolver.resolve_file("src/a.ts", &from_sha, &caller_facts);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::CrossFileArrow { name, .. }) if name == "verifyOwnership"
        ));
    }

    // r[verify callgraph.resolver.re-export-following]
    #[test]
    fn re_export_named_chain_is_followed() {
        // barrel.ts: export { verifyOwnership } from './helpers';
        // helpers.ts: export function verifyOwnership() {}
        let caller_sha = sha(1);
        let barrel_sha = sha(2);
        let helpers_sha = sha(3);

        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./barrel", "verifyOwnership", "verifyOwnership")],
            call_sites: vec![site(
                "handler",
                None,
                "verifyOwnership",
                CallKindHint::Simple,
            )],
            ..Default::default()
        });
        let barrel_facts = Arc::new(Facts {
            exports: vec![Export {
                kind: ExportKind::ReExportNamed {
                    source: "./helpers".into(),
                    specifiers: vec![ReExportSpecifier {
                        local: "verifyOwnership".into(),
                        exported: "verifyOwnership".into(),
                        is_type_only: false,
                    }],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let helpers_facts = Arc::new(Facts {
            function_decls: vec![FunctionDecl {
                name: Some("verifyOwnership".into()),
                is_exported: true,
                is_async: false,
                loc: loc(),
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["verifyOwnership".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(barrel_sha, barrel_facts);
        map.insert(helpers_sha, helpers_facts);

        let resolver = make_resolver(
            &[
                ("src/handler.ts", caller_sha),
                ("src/barrel.ts", barrel_sha),
                ("src/helpers.ts", helpers_sha),
            ],
            map,
        );
        let resolved = resolver.resolve_file("src/handler.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::CrossFileFunction { path, .. }) if path == "src/helpers.ts"
        ));
    }

    // r[verify callgraph.resolver.re-export-following]
    #[test]
    fn re_export_all_is_followed() {
        // barrel.ts: export * from './helpers';
        let caller_sha = sha(1);
        let barrel_sha = sha(2);
        let helpers_sha = sha(3);

        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./barrel", "verifyOwnership", "verifyOwnership")],
            call_sites: vec![site(
                "handler",
                None,
                "verifyOwnership",
                CallKindHint::Simple,
            )],
            ..Default::default()
        });
        let barrel_facts = Arc::new(Facts {
            exports: vec![Export {
                kind: ExportKind::ReExportAll {
                    source: "./helpers".into(),
                    alias: None,
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let helpers_facts = Arc::new(Facts {
            function_decls: vec![FunctionDecl {
                name: Some("verifyOwnership".into()),
                is_exported: true,
                is_async: false,
                loc: loc(),
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["verifyOwnership".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(barrel_sha, barrel_facts);
        map.insert(helpers_sha, helpers_facts);

        let resolver = make_resolver(
            &[
                ("src/handler.ts", caller_sha),
                ("src/barrel.ts", barrel_sha),
                ("src/helpers.ts", helpers_sha),
            ],
            map,
        );
        let resolved = resolver.resolve_file("src/handler.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
    }

    // r[verify callgraph.resolver.re-export-following]
    #[test]
    fn re_export_cycle_terminates_as_unresolved() {
        // a.ts: export * from './b';
        // b.ts: export * from './a';
        let caller_sha = sha(1);
        let a_sha = sha(2);
        let b_sha = sha(3);

        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./a", "foo", "foo")],
            call_sites: vec![site("<module>", None, "foo", CallKindHint::Simple)],
            ..Default::default()
        });
        let a_facts = Arc::new(Facts {
            exports: vec![Export {
                kind: ExportKind::ReExportAll {
                    source: "./b".into(),
                    alias: None,
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let b_facts = Arc::new(Facts {
            exports: vec![Export {
                kind: ExportKind::ReExportAll {
                    source: "./a".into(),
                    alias: None,
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(a_sha, a_facts);
        map.insert(b_sha, b_facts);

        let resolver = make_resolver(
            &[
                ("caller.ts", caller_sha),
                ("a.ts", a_sha),
                ("b.ts", b_sha),
            ],
            map,
        );
        let resolved = resolver.resolve_file("caller.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Unresolved);
    }

    // r[verify callgraph.resolver.cross-file]
    #[test]
    fn unresolvable_relative_import_stays_unresolved() {
        let caller_sha = sha(1);
        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./missing", "foo", "foo")],
            call_sites: vec![site("<module>", None, "foo", CallKindHint::Simple)],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());

        let resolver = make_resolver(&[("src/a.ts", caller_sha)], map);
        let resolved = resolver.resolve_file("src/a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Unresolved);
    }

    // r[verify callgraph.strategy.import-following]
    #[test]
    fn bare_specifier_via_cross_file_resolver_is_external() {
        let caller_sha = sha(1);
        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("react", "useState", "useState")],
            call_sites: vec![site(
                "<module>",
                None,
                "useState",
                CallKindHint::Simple,
            )],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        let resolver = make_resolver(&[("src/a.ts", caller_sha)], map);
        let resolved = resolver.resolve_file("src/a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::ExternalModule);
    }

    #[test]
    fn cross_file_resolver_memoizes_file_calls() {
        let caller_sha = sha(1);
        let caller_facts = Arc::new(Facts {
            call_sites: vec![site("<module>", None, "foo", CallKindHint::Simple)],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        let resolver = make_resolver(&[("src/a.ts", caller_sha)], map);
        let a = resolver.resolve_file("src/a.ts", &caller_sha, &caller_facts);
        let b = resolver.resolve_file("src/a.ts", &caller_sha, &caller_facts);
        assert!(Arc::ptr_eq(&a, &b));
    }

    // r[verify callgraph.resolver.default-import]
    #[test]
    fn default_import_resolves_to_target_default_export() {
        let caller_sha = sha(1);
        let target_sha = sha(2);
        let caller_facts = Arc::new(Facts {
            imports: vec![default_import("./mod", "defaulty")],
            call_sites: vec![site("<module>", None, "defaulty", CallKindHint::Simple)],
            ..Default::default()
        });
        let target_facts = Arc::new(Facts {
            function_decls: vec![FunctionDecl {
                name: Some("theDefault".into()),
                is_exported: true,
                is_async: false,
                loc: loc(),
            }],
            exports: vec![Export {
                kind: ExportKind::Default {
                    name: Some("theDefault".into()),
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(target_sha, target_facts);
        let resolver = make_resolver(
            &[("a.ts", caller_sha), ("mod.ts", target_sha)],
            map,
        );
        let resolved = resolver.resolve_file("a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::CrossFileFunction { name, .. }) if name == "theDefault"
        ));
    }

    // r[verify callgraph.resolver.default-import]
    #[test]
    fn bare_default_import_is_external() {
        let caller_sha = sha(1);
        let caller_facts = Arc::new(Facts {
            imports: vec![default_import("react", "React")],
            call_sites: vec![site("<module>", None, "React", CallKindHint::Simple)],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        let resolver = make_resolver(&[("a.ts", caller_sha)], map);
        let resolved = resolver.resolve_file("a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::ExternalModule);
    }

    // r[verify callgraph.resolver.namespace-import]
    #[test]
    fn namespace_import_property_call_resolves_to_target_export() {
        let caller_sha = sha(1);
        let target_sha = sha(2);
        let caller_facts = Arc::new(Facts {
            imports: vec![namespace_import("./mod", "ns")],
            call_sites: vec![site(
                "<module>",
                Some("ns"),
                "ping",
                CallKindHint::Property,
            )],
            ..Default::default()
        });
        let target_facts = Arc::new(Facts {
            function_decls: vec![FunctionDecl {
                name: Some("ping".into()),
                is_exported: true,
                is_async: false,
                loc: loc(),
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["ping".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(target_sha, target_facts);
        let resolver = make_resolver(
            &[("a.ts", caller_sha), ("mod.ts", target_sha)],
            map,
        );
        let resolved = resolver.resolve_file("a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::CrossFileFunction { name, .. }) if name == "ping"
        ));
    }

    // r[verify callgraph.resolver.namespace-import]
    #[test]
    fn bare_namespace_import_property_call_is_external() {
        let caller_sha = sha(1);
        let caller_facts = Arc::new(Facts {
            imports: vec![namespace_import("lodash", "_")],
            call_sites: vec![site(
                "<module>",
                Some("_"),
                "debounce",
                CallKindHint::Property,
            )],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        let resolver = make_resolver(&[("a.ts", caller_sha)], map);
        let resolved = resolver.resolve_file("a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::ExternalModule);
    }

    // r[verify callgraph.resolver.cross-file-class-methods]
    #[test]
    fn named_class_import_property_call_resolves_to_cross_file_method() {
        let caller_sha = sha(1);
        let target_sha = sha(2);
        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./svc", "Svc", "Svc")],
            call_sites: vec![site(
                "<module>",
                Some("Svc"),
                "check",
                CallKindHint::Property,
            )],
            ..Default::default()
        });
        let target_facts = Arc::new(Facts {
            class_decls: vec![ClassDecl {
                name: Some("Svc".into()),
                is_exported: true,
                loc: loc(),
                ctor_count: 0,
                methods: vec![
                    Method {
                        name: "other".into(),
                        is_static: true,
                        kind: MethodKind::Method,
                        loc: loc(),
                    },
                    Method {
                        name: "check".into(),
                        is_static: true,
                        kind: MethodKind::Method,
                        loc: loc(),
                    },
                ],
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["Svc".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(target_sha, target_facts);
        let resolver = make_resolver(
            &[("a.ts", caller_sha), ("svc.ts", target_sha)],
            map,
        );
        let resolved = resolver.resolve_file("a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        match &resolved[0].target {
            Some(ResolvedTarget::CrossFileMethod {
                path,
                class_name,
                method_name,
                class_ordinal,
                method_ordinal,
                ..
            }) => {
                assert_eq!(path, "svc.ts");
                assert_eq!(class_name, "Svc");
                assert_eq!(method_name, "check");
                assert_eq!(*class_ordinal, 0);
                assert_eq!(*method_ordinal, 1);
            }
            other => panic!("unexpected target: {other:?}"),
        }
    }

    // r[verify callgraph.resolver.cross-file-class-methods]
    #[test]
    fn named_class_import_new_resolves_to_cross_file_constructor() {
        let caller_sha = sha(1);
        let target_sha = sha(2);
        let caller_facts = Arc::new(Facts {
            imports: vec![named_import("./svc", "Svc", "Svc")],
            call_sites: vec![site(
                "<module>",
                Some("Svc"),
                "constructor",
                CallKindHint::New,
            )],
            ..Default::default()
        });
        let target_facts = Arc::new(Facts {
            class_decls: vec![ClassDecl {
                name: Some("Svc".into()),
                is_exported: true,
                loc: loc(),
                ctor_count: 1,
                methods: vec![Method {
                    name: "constructor".into(),
                    is_static: false,
                    kind: MethodKind::Constructor,
                    loc: loc(),
                }],
            }],
            exports: vec![Export {
                kind: ExportKind::Named {
                    names: vec!["Svc".into()],
                },
                loc: loc(),
            }],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        map.insert(target_sha, target_facts);
        let resolver = make_resolver(
            &[("a.ts", caller_sha), ("svc.ts", target_sha)],
            map,
        );
        let resolved = resolver.resolve_file("a.ts", &caller_sha, &caller_facts);
        assert_eq!(resolved[0].status, ResolutionStatus::Resolved);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::CrossFileMethod { method_name, .. }) if method_name == "constructor"
        ));
    }

    #[test]
    fn same_file_resolution_still_works_via_cross_file_resolver() {
        let caller_sha = sha(1);
        let caller_facts = Arc::new(Facts {
            function_decls: vec![FunctionDecl {
                name: Some("helper".into()),
                is_exported: false,
                is_async: false,
                loc: loc(),
            }],
            call_sites: vec![site("top", None, "helper", CallKindHint::Simple)],
            ..Default::default()
        });
        let mut map = HashMap::new();
        map.insert(caller_sha, caller_facts.clone());
        let resolver = make_resolver(&[("src/a.ts", caller_sha)], map);
        let resolved = resolver.resolve_file("src/a.ts", &caller_sha, &caller_facts);
        assert!(matches!(
            &resolved[0].target,
            Some(ResolvedTarget::FunctionDecl { .. })
        ));
    }
}
