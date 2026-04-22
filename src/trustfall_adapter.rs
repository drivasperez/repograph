//! Trustfall adapter and published schema SDL.
//!
//! This module hosts the `schema.graphql` SDL at compile time and exposes it via
//! [`schema_sdl`]. The adapter is a thin projection of the [`model`](crate::model)
//! layer into Trustfall's vertex/property/edge resolution API.
//!
//! Requirements covered: `arch.layers.trustfall`, `schema.*`, `api.schema-sdl-published`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};

use gix::ObjectId;
use trustfall::FieldValue;
use trustfall::Schema;
use trustfall::provider::{
    AsVertex, BasicAdapter, ContextIterator, ContextOutcomeIterator, EdgeParameters,
    VertexIterator, resolve_neighbors_with, resolve_property_with,
};

use crate::analysis::{
    ArrowFunctionDecl, CallArgKind, CallArgRecord, CallKindHint, CallSiteRecord, ClassDecl,
    EnumDecl, Export, ExportKind, Facts, FunctionDecl, Import, InterfaceDecl, Method, MethodKind,
    TypeAliasDecl,
};
use crate::git::{FileChange as GitFileChange, WalkMode, is_binary_bytes};
use crate::model::{
    FileRow, RepographModel, RevisionMeta, RevisionSnapshot, children_of, files_under,
};
use crate::resolver::{
    CrossFileResolver, FactsFetcher, ResolutionStatus, ResolvedCall, ResolvedTarget,
    tsconfig::TsconfigPaths,
};

/// The Trustfall schema SDL served by this library.
///
/// The SDL is compiled in from `src/schema.graphql` so CI can enforce that the
/// published SDL matches the adapter (see `r[api.schema-sdl-published]`).
// r[impl api.schema-sdl-published]
pub fn schema_sdl() -> &'static str {
    include_str!("schema.graphql")
}

/// Parsed [`Schema`] for the published SDL, cached for the life of the process.
pub fn schema() -> &'static Schema {
    static SCHEMA: OnceLock<Schema> = OnceLock::new();
    SCHEMA.get_or_init(|| Schema::parse(schema_sdl()).expect("published schema must parse"))
}

/// Vertex enum. Every non-`Revision` vertex carries the revision SHA it is pinned to —
/// that's how [`schema.revision-scoped`] is enforced in this adapter.
// r[impl schema.revision-scoped]
#[derive(Debug, Clone)]
pub enum Vertex {
    Revision(Arc<RevisionMeta>),
    Directory {
        rev: Arc<RevisionMeta>,
        path: String,
    },
    File {
        rev: Arc<RevisionMeta>,
        row: Arc<FileRow>,
    },
    FunctionDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        /// Index into `facts.function_decls` for the containing blob. Needed so
        /// `incomingCalls` / `transitiveCallers` can identify this decl as a
        /// resolver target without searching by name (which ambiguates if two
        /// files each export a function called `foo`).
        ordinal: usize,
        decl: Arc<FunctionDecl>,
    },
    ArrowFunctionDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        ordinal: usize,
        decl: Arc<ArrowFunctionDecl>,
    },
    ClassDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        /// Index into `facts.class_decls`. Needed so `ClassDecl.methods` can emit
        /// `Vertex::Method` values with their `class_ordinal` set (which the
        /// resolver's `Method` target refers to).
        ordinal: usize,
        decl: Arc<ClassDecl>,
    },
    Method {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        /// Enclosing class name (unwrapped from `ClassDecl.name`). Needed to
        /// reconstruct the `caller_ordinal` of call sites inside this method —
        /// the call-site extractor stores it as `{class_name}.{method_name}`.
        class_name: String,
        /// Index of the enclosing class within `facts.class_decls`. Lets
        /// `incomingCalls` identify this method as a resolved-to target without
        /// searching by name.
        class_ordinal: usize,
        /// Index of this method within `class.methods`.
        method_ordinal: usize,
        method: Arc<Method>,
    },
    InterfaceDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<InterfaceDecl>,
    },
    TypeAliasDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<TypeAliasDecl>,
    },
    EnumDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<EnumDecl>,
    },
    Import {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<Import>,
    },
    Export {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<Export>,
    },
    // r[impl callgraph.schema.callsite-vertex]
    CallSite {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        record: Arc<CallSiteRecord>,
        /// 0-based index into the containing blob's `facts.call_sites`. Needed to
        /// cross-reference the resolver's per-file `Vec<ResolvedCall>` output without
        /// re-running the classification.
        ordinal: usize,
    },
    CallArg {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        call_site: Arc<CallSiteRecord>,
        /// Ordinal of the enclosing `CallSite` within its blob — carried so the
        /// `CallArg.callSite` back-edge can reconstruct a `Vertex::CallSite` that
        /// still keys correctly into the resolver's per-file `ResolvedCall` list.
        call_site_ordinal: usize,
        arg: Arc<CallArgRecord>,
    },
    // r[impl schema.file-change]
    FileChange {
        rev: Arc<RevisionMeta>,
        /// Parent revision used as the "before" side of the diff. `None` iff the commit
        /// had no parents (initial commit).
        parent_sha: Option<String>,
        change: Arc<GitFileChange>,
    },
}

impl Vertex {
    fn type_name(&self) -> &'static str {
        match self {
            Vertex::Revision(_) => "Revision",
            Vertex::Directory { .. } => "Directory",
            Vertex::File { .. } => "File",
            Vertex::FunctionDecl { .. } => "FunctionDecl",
            Vertex::ArrowFunctionDecl { .. } => "ArrowFunctionDecl",
            Vertex::ClassDecl { .. } => "ClassDecl",
            Vertex::Method { .. } => "Method",
            Vertex::InterfaceDecl { .. } => "InterfaceDecl",
            Vertex::TypeAliasDecl { .. } => "TypeAliasDecl",
            Vertex::EnumDecl { .. } => "EnumDecl",
            Vertex::Import { .. } => "Import",
            Vertex::Export { .. } => "Export",
            Vertex::CallSite { .. } => "CallSite",
            Vertex::CallArg { .. } => "CallArg",
            Vertex::FileChange { .. } => "FileChange",
        }
    }
}

impl trustfall::provider::Typename for Vertex {
    fn typename(&self) -> &'static str {
        self.type_name()
    }
}

/// The Trustfall adapter. Holds an [`Arc<RepographModel>`] so it can be cheaply cloned
/// into multiple query executions.
// r[impl arch.layers.trustfall]
pub struct RepographAdapter {
    model: Arc<RepographModel>,
    /// One cross-file resolver per revision. Created lazily the first time a
    /// resolution property is requested for a given revision; reused for the rest of
    /// the query, so re-export chain following and facts-for-target-blob caches
    /// amortise across every resolved call within the same query.
    resolvers: Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
}

impl RepographAdapter {
    pub fn new(model: Arc<RepographModel>) -> Self {
        Self {
            model,
            resolvers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn model(&self) -> &Arc<RepographModel> {
        &self.model
    }

}

/// Free-function equivalent of [`RepographAdapter::resolver_for`]; lets closures that
/// capture `Arc<RepographModel>` + the resolver cache directly avoid borrowing `&self`.
fn get_or_create_resolver(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev_sha: &str,
) -> Option<Arc<CrossFileResolver>> {
    {
        let cache = resolvers.lock().unwrap();
        if let Some(hit) = cache.get(rev_sha) {
            return Some(hit.clone());
        }
    }
    let snap = model.snapshot(rev_sha).ok()?;
    let mut tree: BTreeMap<String, ObjectId> = BTreeMap::new();
    for row in &snap.files {
        tree.insert(row.path.clone(), row.blob_sha);
    }
    let tsconfig = load_tsconfig(model, &tree);
    let path_by_blob: Arc<BTreeMap<ObjectId, String>> = Arc::new(
        tree.iter().map(|(p, b)| (*b, p.clone())).collect(),
    );
    let model_clone = model.clone();
    let fetcher: Arc<FactsFetcher> = Arc::new(move |blob: &ObjectId| {
        let path = path_by_blob.get(blob)?;
        let arc_opt = model_clone.facts_for(path, blob).ok()?;
        match arc_opt.as_ref() {
            Some(f) => Some(Arc::new(f.clone())),
            None => None,
        }
    });
    let resolver = Arc::new(CrossFileResolver::with_tsconfig(
        hex_to_bytes(rev_sha),
        tree,
        fetcher,
        tsconfig,
    ));
    resolvers
        .lock()
        .unwrap()
        .insert(rev_sha.to_string(), resolver.clone());
    Some(resolver)
}

/// Look for a `tsconfig.json` at the tree root and parse its paths mapping.
/// Nested tsconfigs under `packages/*/tsconfig.json` (monorepos) are ignored
/// for v1 — the common case is a single root-level config that everyone
/// inherits. Returns `None` if the file is missing, unparseable, or has no
/// `compilerOptions.paths`.
// r[impl callgraph.resolver.tsconfig-paths]
fn load_tsconfig(
    model: &Arc<RepographModel>,
    tree: &BTreeMap<String, ObjectId>,
) -> Option<TsconfigPaths> {
    let tsconfig_path = "tsconfig.json";
    let blob = tree.get(tsconfig_path)?;
    let bytes = model.blob_bytes(blob).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    TsconfigPaths::parse(text, tsconfig_path)
}

fn resolved_call(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    file: &Arc<FileRow>,
    ordinal: usize,
) -> Option<ResolvedCall> {
    let resolver = get_or_create_resolver(model, resolvers, &rev.sha)?;
    let facts_arc = model.facts_for(&file.path, &file.blob_sha).ok()?;
    let facts = facts_arc.as_ref().as_ref()?;
    let resolved = resolver.resolve_file(&file.path, &file.blob_sha, facts);
    resolved.get(ordinal).cloned()
}

/// Emit every `CallSite` vertex inside `file` whose `caller_ordinal` equals
/// `qualified_caller`. Used by `FunctionDecl.outgoingCalls` and
/// `Method.outgoingCalls`.
fn outgoing_call_sites<'a>(
    model: &Arc<RepographModel>,
    rev: &Arc<RevisionMeta>,
    file: &Arc<FileRow>,
    qualified_caller: &str,
) -> VertexIterator<'a, Vertex> {
    let Ok(facts_arc) = model.facts_for(&file.path, &file.blob_sha) else {
        return Box::new(std::iter::empty());
    };
    let Some(facts) = facts_arc.as_ref().as_ref() else {
        return Box::new(std::iter::empty());
    };
    let out: Vec<Vertex> = facts
        .call_sites
        .iter()
        .cloned()
        .enumerate()
        .filter(|(_, r)| r.caller_ordinal == qualified_caller)
        .map(|(ordinal, r)| Vertex::CallSite {
            rev: rev.clone(),
            file: file.clone(),
            record: Arc::new(r),
            ordinal,
        })
        .collect();
    Box::new(out.into_iter())
}

/// Identity of a callee target within a revision. Used as a dedup key for the BFS
/// and for matching `incomingCalls` targets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CalleeKey {
    /// A same-file or cross-file FunctionDecl.
    Function { blob_sha: Vec<u8>, ordinal: usize },
    /// An arrow function.
    Arrow { blob_sha: Vec<u8>, ordinal: usize },
    /// A class method.
    Method {
        blob_sha: Vec<u8>,
        class_ordinal: usize,
        method_ordinal: usize,
    },
}

fn callee_key(blob_sha: &[u8], target: &ResolvedTarget) -> Option<CalleeKey> {
    match target {
        ResolvedTarget::FunctionDecl { ordinal, .. } => Some(CalleeKey::Function {
            blob_sha: blob_sha.to_vec(),
            ordinal: *ordinal,
        }),
        ResolvedTarget::CrossFileFunction {
            blob_sha: target_blob,
            ordinal,
            ..
        } => Some(CalleeKey::Function {
            blob_sha: target_blob.clone(),
            ordinal: *ordinal,
        }),
        ResolvedTarget::CrossFileArrow {
            blob_sha: target_blob,
            ordinal,
            ..
        } => Some(CalleeKey::Arrow {
            blob_sha: target_blob.clone(),
            ordinal: *ordinal,
        }),
        ResolvedTarget::Method {
            class_ordinal,
            method_ordinal,
            ..
        } => Some(CalleeKey::Method {
            blob_sha: blob_sha.to_vec(),
            class_ordinal: *class_ordinal,
            method_ordinal: *method_ordinal,
        }),
        ResolvedTarget::CrossFileMethod {
            blob_sha: target_blob,
            class_ordinal,
            method_ordinal,
            ..
        } => Some(CalleeKey::Method {
            blob_sha: target_blob.clone(),
            class_ordinal: *class_ordinal,
            method_ordinal: *method_ordinal,
        }),
        ResolvedTarget::ExternalModule { .. } => None,
    }
}

/// Walk every file in the revision, calling `visit` with each resolved call plus
/// the enclosing CallSite ordinal. Used by `incomingCalls` / `transitiveCallers`.
fn walk_revision_call_sites<F>(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    mut visit: F,
) where
    F: FnMut(&Arc<FileRow>, usize, &ResolvedCall),
{
    let Ok(snap) = model.snapshot(&rev.sha) else {
        return;
    };
    let Some(resolver) = get_or_create_resolver(model, resolvers, &rev.sha) else {
        return;
    };
    for row in &snap.files {
        let path = row.path.clone();
        let blob = row.blob_sha;
        let Ok(facts_arc) = model.facts_for(&path, &blob) else {
            continue;
        };
        let Some(facts) = facts_arc.as_ref().as_ref() else {
            continue;
        };
        let resolved = resolver.resolve_file(&path, &blob, facts);
        let file_arc = Arc::new(row.clone());
        for (i, rc) in resolved.iter().enumerate() {
            visit(&file_arc, i, rc);
        }
    }
}

/// Find CallSite vertices across the revision that resolve to `target_key`.
fn incoming_call_sites<'a>(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    target_key: CalleeKey,
) -> VertexIterator<'a, Vertex> {
    let mut out: Vec<Vertex> = Vec::new();
    walk_revision_call_sites(model, resolvers, rev, |file, ordinal, rc| {
        if let Some(target) = &rc.target
            && let Some(key) = callee_key(file.blob_sha.as_slice(), target)
            && key == target_key
        {
            out.push(Vertex::CallSite {
                rev: rev.clone(),
                file: file.clone(),
                record: Arc::new(rc.site.clone()),
                ordinal,
            });
        }
    });
    Box::new(out.into_iter())
}

/// BFS over outgoing calls. Starts at `(start_blob, start_caller)` and collects
/// every FunctionDecl reached within `max_depth` hops, de-duplicated by
/// `(blob_sha, ordinal)`.
fn transitive_callees_vertices<'a>(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    start_file: &Arc<FileRow>,
    start_caller: &str,
    max_depth: usize,
) -> VertexIterator<'a, Vertex> {
    use std::collections::{HashSet, VecDeque};
    let Some(_resolver) = get_or_create_resolver(model, resolvers, &rev.sha) else {
        return Box::new(std::iter::empty());
    };
    let mut visited: HashSet<(Vec<u8>, usize)> = HashSet::new();
    let mut out: Vec<Vertex> = Vec::new();
    // Frontier items: (file, caller_qualified_name, depth).
    let mut frontier: VecDeque<(Arc<FileRow>, String, usize)> = VecDeque::new();
    frontier.push_back((start_file.clone(), start_caller.to_string(), 0));

    while let Some((file, caller, depth)) = frontier.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let Ok(facts_arc) = model.facts_for(&file.path, &file.blob_sha) else {
            continue;
        };
        let Some(facts) = facts_arc.as_ref().as_ref() else {
            continue;
        };
        let Some(resolver) = get_or_create_resolver(model, resolvers, &rev.sha) else {
            continue;
        };
        let resolved = resolver.resolve_file(&file.path, &file.blob_sha, facts);
        for rc in resolved.iter() {
            if rc.site.caller_ordinal != caller {
                continue;
            }
            let Some(target) = &rc.target else { continue };
            let (target_blob, target_ordinal, target_path, target_name, decl_opt): (
                Vec<u8>,
                usize,
                String,
                String,
                Option<FunctionDecl>,
            ) = match target {
                ResolvedTarget::FunctionDecl { ordinal, name } => {
                    let decl = facts.function_decls.get(*ordinal).cloned();
                    (
                        file.blob_sha.as_slice().to_vec(),
                        *ordinal,
                        file.path.clone(),
                        name.clone(),
                        decl,
                    )
                }
                ResolvedTarget::CrossFileFunction {
                    path,
                    blob_sha,
                    ordinal,
                    name,
                } => {
                    let Ok(bid) = ObjectId::try_from(blob_sha.as_slice()) else {
                        continue;
                    };
                    let decl = resolver
                        .facts_for_blob(&bid)
                        .and_then(|f| f.function_decls.get(*ordinal).cloned());
                    (
                        blob_sha.clone(),
                        *ordinal,
                        path.clone(),
                        name.clone(),
                        decl,
                    )
                }
                // Arrows / methods are not counted as FunctionDecl output — the
                // transitive edge schema is `[FunctionDecl!]` by design.
                _ => continue,
            };
            if !visited.insert((target_blob.clone(), target_ordinal)) {
                continue;
            }
            let Some(decl) = decl_opt else { continue };
            let Some(target_file) = find_file_row(model, &rev.sha, &target_path) else {
                continue;
            };
            let target_file = Arc::new(target_file);
            out.push(Vertex::FunctionDecl {
                rev: rev.clone(),
                file: target_file.clone(),
                ordinal: target_ordinal,
                decl: Arc::new(decl.clone()),
            });
            // Enqueue for deeper BFS; the qualified caller name in the target
            // file is the function's own name (top-level functions have no class
            // prefix).
            frontier.push_back((target_file, target_name, depth + 1));
        }
    }
    Box::new(out.into_iter())
}

/// BFS over incoming calls. Starts at `target_key` and walks backwards through
/// resolvers; each hop asks "who resolves to this?" and adds the *caller's*
/// FunctionDecl (if the caller_ordinal matches a FunctionDecl in the caller's
/// file).
fn transitive_callers_vertices<'a>(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    start_key: CalleeKey,
    max_depth: usize,
) -> VertexIterator<'a, Vertex> {
    use std::collections::{HashSet, VecDeque};
    let mut visited: HashSet<CalleeKey> = HashSet::new();
    let mut out: Vec<Vertex> = Vec::new();
    let mut frontier: VecDeque<(CalleeKey, usize)> = VecDeque::new();
    frontier.push_back((start_key, 0));

    while let Some((target, depth)) = frontier.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let mut this_hop_callers: Vec<(Arc<FileRow>, String)> = Vec::new();
        walk_revision_call_sites(model, resolvers, rev, |file, _ordinal, rc| {
            if let Some(t) = &rc.target
                && let Some(k) = callee_key(file.blob_sha.as_slice(), t)
                && k == target
            {
                this_hop_callers.push((file.clone(), rc.site.caller_ordinal.clone()));
            }
        });

        for (caller_file, caller_name) in this_hop_callers {
            let Ok(facts_arc) = model.facts_for(&caller_file.path, &caller_file.blob_sha) else {
                continue;
            };
            let Some(facts) = facts_arc.as_ref().as_ref() else {
                continue;
            };
            // Only promote the caller to a FunctionDecl vertex (and enqueue) when
            // its caller_ordinal names a top-level function in its file.
            let Some((ordinal, decl)) = facts
                .function_decls
                .iter()
                .enumerate()
                .find(|(_, f)| f.name.as_deref() == Some(caller_name.as_str()))
            else {
                continue;
            };
            let key = CalleeKey::Function {
                blob_sha: caller_file.blob_sha.as_slice().to_vec(),
                ordinal,
            };
            if !visited.insert(key.clone()) {
                continue;
            }
            out.push(Vertex::FunctionDecl {
                rev: rev.clone(),
                file: caller_file.clone(),
                ordinal,
                decl: Arc::new(decl.clone()),
            });
            frontier.push_back((key, depth + 1));
        }
    }
    Box::new(out.into_iter())
}

fn max_depth_from(parameters: &EdgeParameters) -> usize {
    match parameters.get("maxDepth") {
        Some(FieldValue::Int64(n)) if *n > 0 => *n as usize,
        Some(FieldValue::Uint64(n)) if *n > 0 => *n as usize,
        _ => 5,
    }
}

fn find_file_row(
    model: &Arc<RepographModel>,
    rev_sha: &str,
    path: &str,
) -> Option<FileRow> {
    let snap = model.snapshot(rev_sha).ok()?;
    let idx = snap.files_by_path.get(path).copied()?;
    Some(snap.files[idx].clone())
}

/// Build the target vertex for one of `CallSite.resolvedTo / resolvedToArrow /
/// resolvedToMethod`. Same-file targets read the caller's own facts; cross-file
/// targets go through the resolver's blob cache.
fn resolved_target_vertex<'a>(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    file: &Arc<FileRow>,
    rc: &ResolvedCall,
    edge: &str,
) -> VertexIterator<'a, Vertex> {
    let Some(target) = &rc.target else {
        return Box::new(std::iter::empty());
    };
    match (edge, target) {
        ("resolvedTo", ResolvedTarget::FunctionDecl { ordinal, .. }) => {
            let Ok(facts_arc) = model.facts_for(&file.path, &file.blob_sha) else {
                return Box::new(std::iter::empty());
            };
            let Some(facts) = facts_arc.as_ref().as_ref() else {
                return Box::new(std::iter::empty());
            };
            let Some(decl) = facts.function_decls.get(*ordinal) else {
                return Box::new(std::iter::empty());
            };
            Box::new(std::iter::once(Vertex::FunctionDecl {
                rev: rev.clone(),
                file: file.clone(),
                ordinal: *ordinal,
                decl: Arc::new(decl.clone()),
            }))
        }
        (
            "resolvedTo",
            ResolvedTarget::CrossFileFunction {
                path,
                blob_sha,
                ordinal,
                ..
            },
        ) => {
            let Ok(blob_id) = ObjectId::try_from(blob_sha.as_slice()) else {
                return Box::new(std::iter::empty());
            };
            let Some(resolver) = get_or_create_resolver(model, resolvers, &rev.sha) else {
                return Box::new(std::iter::empty());
            };
            let Some(facts) = resolver.facts_for_blob(&blob_id) else {
                return Box::new(std::iter::empty());
            };
            let Some(decl) = facts.function_decls.get(*ordinal) else {
                return Box::new(std::iter::empty());
            };
            let Some(target_file) = find_file_row(model, &rev.sha, path) else {
                return Box::new(std::iter::empty());
            };
            Box::new(std::iter::once(Vertex::FunctionDecl {
                rev: rev.clone(),
                file: Arc::new(target_file),
                ordinal: *ordinal,
                decl: Arc::new(decl.clone()),
            }))
        }
        (
            "resolvedToArrow",
            ResolvedTarget::CrossFileArrow {
                path,
                blob_sha,
                ordinal,
                ..
            },
        ) => {
            let Ok(blob_id) = ObjectId::try_from(blob_sha.as_slice()) else {
                return Box::new(std::iter::empty());
            };
            let Some(resolver) = get_or_create_resolver(model, resolvers, &rev.sha) else {
                return Box::new(std::iter::empty());
            };
            let Some(facts) = resolver.facts_for_blob(&blob_id) else {
                return Box::new(std::iter::empty());
            };
            let Some(decl) = facts.arrow_functions.get(*ordinal) else {
                return Box::new(std::iter::empty());
            };
            let Some(target_file) = find_file_row(model, &rev.sha, path) else {
                return Box::new(std::iter::empty());
            };
            Box::new(std::iter::once(Vertex::ArrowFunctionDecl {
                rev: rev.clone(),
                file: Arc::new(target_file),
                ordinal: *ordinal,
                decl: Arc::new(decl.clone()),
            }))
        }
        (
            "resolvedToMethod",
            ResolvedTarget::Method {
                class_ordinal,
                method_ordinal,
                class_name,
                ..
            },
        ) => {
            let Ok(facts_arc) = model.facts_for(&file.path, &file.blob_sha) else {
                return Box::new(std::iter::empty());
            };
            let Some(facts) = facts_arc.as_ref().as_ref() else {
                return Box::new(std::iter::empty());
            };
            let Some(cls) = facts.class_decls.get(*class_ordinal) else {
                return Box::new(std::iter::empty());
            };
            let Some(method) = cls.methods.get(*method_ordinal) else {
                return Box::new(std::iter::empty());
            };
            Box::new(std::iter::once(Vertex::Method {
                rev: rev.clone(),
                file: file.clone(),
                class_name: class_name.clone(),
                class_ordinal: *class_ordinal,
                method_ordinal: *method_ordinal,
                method: Arc::new(method.clone()),
            }))
        }
        (
            "resolvedToMethod",
            ResolvedTarget::CrossFileMethod {
                path,
                blob_sha,
                class_ordinal,
                method_ordinal,
                class_name,
                ..
            },
        ) => {
            let Ok(blob_id) = ObjectId::try_from(blob_sha.as_slice()) else {
                return Box::new(std::iter::empty());
            };
            let Some(resolver) = get_or_create_resolver(model, resolvers, &rev.sha) else {
                return Box::new(std::iter::empty());
            };
            let Some(facts) = resolver.facts_for_blob(&blob_id) else {
                return Box::new(std::iter::empty());
            };
            let Some(cls) = facts.class_decls.get(*class_ordinal) else {
                return Box::new(std::iter::empty());
            };
            let Some(method) = cls.methods.get(*method_ordinal) else {
                return Box::new(std::iter::empty());
            };
            let Some(target_file) = find_file_row(model, &rev.sha, path) else {
                return Box::new(std::iter::empty());
            };
            Box::new(std::iter::once(Vertex::Method {
                rev: rev.clone(),
                file: Arc::new(target_file),
                class_name: class_name.clone(),
                class_ordinal: *class_ordinal,
                method_ordinal: *method_ordinal,
                method: Arc::new(method.clone()),
            }))
        }
        _ => Box::new(std::iter::empty()),
    }
}

fn resolved_status(
    model: &Arc<RepographModel>,
    resolvers: &Arc<Mutex<HashMap<String, Arc<CrossFileResolver>>>>,
    rev: &Arc<RevisionMeta>,
    file: &Arc<FileRow>,
    ordinal: usize,
) -> &'static str {
    match resolved_call(model, resolvers, rev, file, ordinal) {
        Some(rc) => match rc.status {
            ResolutionStatus::Resolved => "resolved",
            ResolutionStatus::ExternalModule => "external",
            ResolutionStatus::Unresolved => "unresolved",
        },
        None => "unresolved",
    }
}

fn hex_to_bytes(sha: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(sha.len() / 2);
    let bytes = sha.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = hex_digit(bytes[i]);
        let lo = hex_digit(bytes[i + 1]);
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_digit(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Run a query against a model. Returns the raw Trustfall row iterator.
pub fn execute_query(
    model: Arc<RepographModel>,
    query: &str,
    variables: std::collections::BTreeMap<String, FieldValue>,
) -> Result<Vec<std::collections::BTreeMap<Arc<str>, FieldValue>>, String> {
    let adapter = Arc::new(RepographAdapter::new(model));
    let rows = trustfall::execute_query(schema(), adapter, query, variables)
        .map_err(|e| format!("{e:#}"))?;
    Ok(rows.collect())
}

impl<'a> BasicAdapter<'a> for RepographAdapter {
    type Vertex = Vertex;

    fn resolve_starting_vertices(
        &self,
        edge_name: &str,
        parameters: &EdgeParameters,
    ) -> VertexIterator<'a, Self::Vertex> {
        match edge_name {
            // r[impl schema.entry-points]
            "Head" => {
                let sha = self
                    .model
                    .head_sha()
                    .expect("model must know its HEAD revision");
                let snap = self
                    .model
                    .snapshot(&sha)
                    .expect("HEAD snapshot must resolve");
                Box::new(std::iter::once(Vertex::Revision(Arc::new(
                    snap.meta.clone(),
                ))))
            }
            "Revision" => {
                let sha = match parameters.get("sha") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => return Box::new(std::iter::empty()),
                };
                match self.model.snapshot(&sha) {
                    Ok(snap) => Box::new(std::iter::once(Vertex::Revision(Arc::new(
                        snap.meta.clone(),
                    )))),
                    Err(_) => Box::new(std::iter::empty()),
                }
            }
            "Branch" => {
                let name = match parameters.get("name") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => return Box::new(std::iter::empty()),
                };
                let Ok(rev) = self.model.repo().branch(&name) else {
                    return Box::new(std::iter::empty());
                };
                let Ok(snap) = self.model.snapshot(&rev.sha()) else {
                    return Box::new(std::iter::empty());
                };
                Box::new(std::iter::once(Vertex::Revision(Arc::new(
                    snap.meta.clone(),
                ))))
            }
            // r[impl schema.entry-points.head-shortcuts]
            "Root" => {
                let sha = self.model.head_sha().expect("head sha");
                let snap = self.model.snapshot(&sha).expect("head snapshot");
                Box::new(std::iter::once(Vertex::Directory {
                    rev: Arc::new(snap.meta.clone()),
                    path: String::new(),
                }))
            }
            "Files" => {
                let sha = self.model.head_sha().expect("head sha");
                let snap = self.model.snapshot(&sha).expect("head snapshot");
                vertex_iter_files(&snap, &snap.meta)
            }
            "RevisionsOnBranch" => {
                let name = match parameters.get("name") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => return Box::new(std::iter::empty()),
                };
                let mode = walk_mode_from(parameters);
                let Ok(shas) = self.model.revisions_on_branch(&name, mode) else {
                    return Box::new(std::iter::empty());
                };
                let model = self.model.clone();
                Box::new(shas.into_iter().filter_map(move |sha| {
                    model
                        .snapshot(&sha)
                        .ok()
                        .map(|snap| Vertex::Revision(Arc::new(snap.meta.clone())))
                }))
            }
            "RevisionsInRange" => {
                let to = match parameters.get("to") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => return Box::new(std::iter::empty()),
                };
                let from = match parameters.get("from") {
                    Some(FieldValue::String(s)) => Some(s.to_string()),
                    _ => None,
                };
                let mode = walk_mode_from(parameters);
                let Ok(shas) = self
                    .model
                    .revisions_in_range(from.as_deref(), &to, mode)
                else {
                    return Box::new(std::iter::empty());
                };
                let model = self.model.clone();
                Box::new(shas.into_iter().filter_map(move |sha| {
                    model
                        .snapshot(&sha)
                        .ok()
                        .map(|snap| Vertex::Revision(Arc::new(snap.meta.clone())))
                }))
            }
            other => panic!("unknown starting edge: {other}"),
        }
    }

    fn resolve_property<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &str,
        property_name: &str,
    ) -> ContextOutcomeIterator<'a, V, FieldValue> {
        let model = self.model.clone();
        match (type_name, property_name) {
            // ---- Revision ----
            ("Revision", "sha") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::String(m.sha.clone().into()),
                _ => FieldValue::Null,
            }),
            ("Revision", "shortSha") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::String(m.short_sha().into()),
                _ => FieldValue::Null,
            }),
            ("Revision", "authorName") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::String(m.author_name.clone().into()),
                _ => FieldValue::Null,
            }),
            ("Revision", "authorEmail") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::String(m.author_email.clone().into()),
                _ => FieldValue::Null,
            }),
            ("Revision", "authoredTs") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::Int64(m.authored_ts),
                _ => FieldValue::Null,
            }),
            ("Revision", "committerTs") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::Int64(m.committer_ts),
                _ => FieldValue::Null,
            }),
            ("Revision", "shortMessage") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::String(m.short_message().into()),
                _ => FieldValue::Null,
            }),
            ("Revision", "message") => resolve_property_with(contexts, |v| match v {
                Vertex::Revision(m) => FieldValue::String(m.message.clone().into()),
                _ => FieldValue::Null,
            }),

            // ---- Directory ----
            ("Directory", "name") => resolve_property_with(contexts, |v| match v {
                Vertex::Directory { path, .. } => FieldValue::String(
                    path.rsplit('/').next().unwrap_or("").to_string().into(),
                ),
                _ => FieldValue::Null,
            }),
            ("Directory", "relativePath") => resolve_property_with(contexts, |v| match v {
                Vertex::Directory { path, .. } => FieldValue::String(path.clone().into()),
                _ => FieldValue::Null,
            }),

            // ---- File ----
            ("File", "name") => resolve_property_with(contexts, |v| match v {
                Vertex::File { row, .. } => {
                    FieldValue::String(row.name().to_string().into())
                }
                _ => FieldValue::Null,
            }),
            ("File", "relativePath") => resolve_property_with(contexts, |v| match v {
                Vertex::File { row, .. } => FieldValue::String(row.path.clone().into()),
                _ => FieldValue::Null,
            }),
            ("File", "blobSha") => resolve_property_with(contexts, |v| match v {
                Vertex::File { row, .. } => {
                    FieldValue::String(row.blob_sha.to_hex().to_string().into())
                }
                _ => FieldValue::Null,
            }),
            ("File", "bytes") => {
                let model = model.clone();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::File { row, .. } => match model.blob_bytes(&row.blob_sha) {
                        Ok(b) => FieldValue::Int64(b.len() as i64),
                        Err(_) => FieldValue::Null,
                    },
                    _ => FieldValue::Null,
                })
            }
            ("File", "lines") => {
                let model = model.clone();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::File { row, .. } => match model.blob_bytes(&row.blob_sha) {
                        Ok(b) => {
                            if is_binary_bytes(&b) {
                                FieldValue::Null
                            } else {
                                FieldValue::Int64(count_lines(&b) as i64)
                            }
                        }
                        Err(_) => FieldValue::Null,
                    },
                    _ => FieldValue::Null,
                })
            }
            ("File", "content") => {
                let model = model.clone();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::File { row, .. } => match model.blob_bytes(&row.blob_sha) {
                        Ok(b) => {
                            if is_binary_bytes(&b) {
                                FieldValue::Null
                            } else {
                                match std::str::from_utf8(&b) {
                                    Ok(s) => FieldValue::String(s.to_string().into()),
                                    Err(_) => FieldValue::Null,
                                }
                            }
                        }
                        Err(_) => FieldValue::Null,
                    },
                    _ => FieldValue::Null,
                })
            }
            ("File", "language") => resolve_property_with(contexts, |v| match v {
                Vertex::File { row, .. } => match language_of(&row.path) {
                    Some(lang) => FieldValue::String(lang.into()),
                    None => FieldValue::Null,
                },
                _ => FieldValue::Null,
            }),
            ("File", "isBinary") => {
                let model = model.clone();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::File { row, .. } => match model.blob_bytes(&row.blob_sha) {
                        Ok(b) => FieldValue::Boolean(is_binary_bytes(&b)),
                        Err(_) => FieldValue::Null,
                    },
                    _ => FieldValue::Null,
                })
            }

            // ---- FunctionDecl ----
            ("FunctionDecl", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::FunctionDecl { decl, .. } => function_decl_property(decl, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- ArrowFunctionDecl ----
            ("ArrowFunctionDecl", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::ArrowFunctionDecl { decl, .. } => arrow_property(decl, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- ClassDecl ----
            ("ClassDecl", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::ClassDecl { decl, .. } => class_property(decl, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- Method ----
            ("Method", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::Method { method, .. } => method_property(method, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- InterfaceDecl / TypeAliasDecl / EnumDecl ----
            ("InterfaceDecl", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::InterfaceDecl { decl, .. } => named_decl_property(
                        &decl.name,
                        decl.is_exported,
                        decl.loc.start_line,
                        decl.loc.end_line,
                        &prop,
                    ),
                    _ => FieldValue::Null,
                })
            }
            ("TypeAliasDecl", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::TypeAliasDecl { decl, .. } => named_decl_property(
                        &decl.name,
                        decl.is_exported,
                        decl.loc.start_line,
                        decl.loc.end_line,
                        &prop,
                    ),
                    _ => FieldValue::Null,
                })
            }
            ("EnumDecl", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::EnumDecl { decl, .. } => named_decl_property(
                        &decl.name,
                        decl.is_exported,
                        decl.loc.start_line,
                        decl.loc.end_line,
                        &prop,
                    ),
                    _ => FieldValue::Null,
                })
            }

            // ---- Import ----
            ("Import", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::Import { decl, .. } => import_property(decl, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- Export ----
            ("Export", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::Export { decl, .. } => export_property(decl, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- CallSite ----
            // r[impl callgraph.schema.callsite-vertex]
            // r[impl callgraph.correctness.resolution-status-visible]
            ("CallSite", "resolutionStatus") => {
                // Resolution lives on the adapter (it owns the CrossFileResolver cache),
                // not as a pure function of the record — so we branch out to a
                // closure that captures `self` indirectly through the adapter state.
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::CallSite {
                        rev, file, ordinal, ..
                    } => {
                        let status =
                            resolved_status(&model, &resolvers, rev, file, *ordinal);
                        FieldValue::String(status.into())
                    }
                    _ => FieldValue::Null,
                })
            }
            ("CallSite", "externalModule") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::CallSite {
                        rev, file, ordinal, ..
                    } => match resolved_call(&model, &resolvers, rev, file, *ordinal) {
                        Some(rc) => match rc.target {
                            Some(ResolvedTarget::ExternalModule { specifier }) => {
                                FieldValue::String(specifier.into())
                            }
                            _ => FieldValue::Null,
                        },
                        None => FieldValue::Null,
                    },
                    _ => FieldValue::Null,
                })
            }
            ("CallSite", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::CallSite { record, .. } => call_site_property(record, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- CallArg ----
            ("CallArg", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::CallArg { arg, .. } => call_arg_property(arg, &prop),
                    _ => FieldValue::Null,
                })
            }

            // ---- FileChange ----
            ("FileChange", p) => {
                let prop = p.to_string();
                resolve_property_with(contexts, move |v| match v {
                    Vertex::FileChange { change, .. } => file_change_property(change, &prop),
                    _ => FieldValue::Null,
                })
            }

            (ty, p) => panic!("unknown property {ty}.{p}"),
        }
    }

    fn resolve_neighbors<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        contexts: ContextIterator<'a, V>,
        type_name: &str,
        edge_name: &str,
        _parameters: &EdgeParameters,
    ) -> ContextOutcomeIterator<'a, V, VertexIterator<'a, Self::Vertex>> {
        let model = self.model.clone();
        match (type_name, edge_name) {
            // ---- Revision edges ----
            ("Revision", "root") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Revision(m) => {
                        let _ = model.snapshot(&m.sha);
                        let out: VertexIterator<'a, Vertex> =
                            Box::new(std::iter::once(Vertex::Directory {
                                rev: m.clone(),
                                path: String::new(),
                            }));
                        out
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Revision", "files") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Revision(m) => match model.snapshot(&m.sha) {
                        Ok(snap) => vertex_iter_files(&snap, m),
                        Err(_) => Box::new(std::iter::empty()),
                    },
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Revision", "file") => {
                let model = model.clone();
                let path = match _parameters.get("path") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => String::new(),
                };
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Revision(m) => {
                        let snap = match model.snapshot(&m.sha) {
                            Ok(s) => s,
                            Err(_) => return Box::new(std::iter::empty()) as VertexIterator<'a, _>,
                        };
                        if let Some(&idx) = snap.files_by_path.get(&path) {
                            Box::new(std::iter::once(Vertex::File {
                                rev: m.clone(),
                                row: Arc::new(snap.files[idx].clone()),
                            }))
                        } else {
                            Box::new(std::iter::empty())
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Revision", "parents") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Revision(m) => {
                        let Ok(shas) = model.parents_of(&m.sha) else {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        };
                        let model_cloned = model.clone();
                        let parents: Vec<Vertex> = shas
                            .into_iter()
                            .filter_map(|p| {
                                model_cloned
                                    .snapshot(&p)
                                    .ok()
                                    .map(|snap| Vertex::Revision(Arc::new(snap.meta.clone())))
                            })
                            .collect();
                        Box::new(parents.into_iter())
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Revision", "firstParent") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Revision(m) => {
                        let Ok(shas) = model.parents_of(&m.sha) else {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        };
                        if let Some(p) = shas.into_iter().next() {
                            match model.snapshot(&p) {
                                Ok(snap) => Box::new(std::iter::once(Vertex::Revision(Arc::new(
                                    snap.meta.clone(),
                                )))),
                                Err(_) => Box::new(std::iter::empty()),
                            }
                        } else {
                            Box::new(std::iter::empty())
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Revision", edge @ ("changes" | "addedFiles" | "modifiedFiles" | "removedFiles" | "renames")) => {
                let model = model.clone();
                let edge = edge.to_string();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Revision(m) => {
                        let (parent_sha, changes) = match model.changes_at(&m.sha) {
                            Ok(x) => x,
                            Err(_) => return Box::new(std::iter::empty()) as VertexIterator<'a, _>,
                        };
                        revision_edge_to_vertices(
                            m.clone(),
                            parent_sha,
                            changes,
                            &edge,
                            model.clone(),
                        )
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- Directory edges ----
            ("Directory", "revision") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::Directory { rev, .. } => {
                    Box::new(std::iter::once(Vertex::Revision(rev.clone())))
                }
                _ => Box::new(std::iter::empty()),
            }),
            ("Directory", "files") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Directory { rev, path } => match model.snapshot(&rev.sha) {
                        Ok(snap) => {
                            let (files, _subs) = children_of(&snap, path);
                            let rev_c = rev.clone();
                            let files: Vec<Vertex> = files
                                .into_iter()
                                .map(|f| Vertex::File {
                                    rev: rev_c.clone(),
                                    row: Arc::new(f.clone()),
                                })
                                .collect();
                            Box::new(files.into_iter()) as VertexIterator<'a, _>
                        }
                        Err(_) => Box::new(std::iter::empty()),
                    },
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Directory", "subdirectories") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Directory { rev, path } => match model.snapshot(&rev.sha) {
                        Ok(snap) => {
                            let (_files, subs) = children_of(&snap, path);
                            let rev_c = rev.clone();
                            let subs: Vec<Vertex> = subs
                                .into_iter()
                                .map(|p| Vertex::Directory {
                                    rev: rev_c.clone(),
                                    path: p,
                                })
                                .collect();
                            Box::new(subs.into_iter()) as VertexIterator<'a, _>
                        }
                        Err(_) => Box::new(std::iter::empty()),
                    },
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Directory", "allFiles") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Directory { rev, path } => match model.snapshot(&rev.sha) {
                        Ok(snap) => {
                            let files = files_under(&snap, path);
                            let rev_c = rev.clone();
                            let out: Vec<Vertex> = files
                                .into_iter()
                                .map(|f| Vertex::File {
                                    rev: rev_c.clone(),
                                    row: Arc::new(f.clone()),
                                })
                                .collect();
                            Box::new(out.into_iter()) as VertexIterator<'a, _>
                        }
                        Err(_) => Box::new(std::iter::empty()),
                    },
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Directory", "parent") => resolve_neighbors_with(contexts, move |v| match v {
                Vertex::Directory { rev, path } => {
                    if path.is_empty() {
                        Box::new(std::iter::empty()) as VertexIterator<'a, _>
                    } else {
                        let parent = match path.rfind('/') {
                            Some(i) => path[..i].to_string(),
                            None => String::new(),
                        };
                        Box::new(std::iter::once(Vertex::Directory {
                            rev: rev.clone(),
                            path: parent,
                        }))
                    }
                }
                _ => Box::new(std::iter::empty()),
            }),

            // ---- File edges ----
            ("File", "revision") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::File { rev, .. } => {
                    Box::new(std::iter::once(Vertex::Revision(rev.clone())))
                }
                _ => Box::new(std::iter::empty()),
            }),
            ("File", "directory") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::File { rev, row } => Box::new(std::iter::once(Vertex::Directory {
                    rev: rev.clone(),
                    path: row.directory_path().to_string(),
                })),
                _ => Box::new(std::iter::empty()),
            }),
            ("File", edge) if is_code_decl_edge(edge) => {
                // r[impl api.adapter.batching]
                //
                // Earlier revisions collected the full context batch up-front and ran a
                // single prefetch across every blob. That was fast on a warm cache but
                // broke streaming (the first row of output had to wait for every File
                // context to arrive) and added zero value on a cold cache, where the
                // batched SELECT returned empty and every blob was subsequently parsed
                // one-by-one anyway. We stream per-context instead; the in-process
                // `facts_memo` + `FillCoordinator` still coalesce duplicate blob work.
                // The explicit batch primitive is still available — callers who know
                // they want to pre-hydrate can call
                // `RepographModel::prefetch_facts_for_blobs` themselves.
                let model = model.clone();
                let edge = edge.to_string();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::File { rev, row } => match model.facts_for(&row.path, &row.blob_sha) {
                        Ok(arc) => file_code_decl_edge(rev.clone(), row.clone(), &arc, &edge),
                        Err(_) => Box::new(std::iter::empty()),
                    },
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- File time-travel edges ----
            // r[impl schema.file.time-travel]
            ("File", "history") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::File { rev, row } => {
                        let out = file_history(&model, &rev.sha, &row.path);
                        Box::new(out.into_iter()) as VertexIterator<'a, _>
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("File", "atRevision") => {
                let model = model.clone();
                let target_sha = match _parameters.get("sha") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => String::new(),
                };
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::File { row, .. } => {
                        let Ok(snap) = model.snapshot(&target_sha) else {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        };
                        // Rename-aware resolution: follow the rename chain forward from the
                        // vertex's own revision down to `target_sha`, then back up from
                        // `target_sha` toward the vertex.
                        let resolved = resolve_path_at_revision(&model, &row.path, &target_sha);
                        match resolved {
                            Some(p) => {
                                if let Some(&idx) = snap.files_by_path.get(&p) {
                                    Box::new(std::iter::once(Vertex::File {
                                        rev: Arc::new(snap.meta.clone()),
                                        row: Arc::new(snap.files[idx].clone()),
                                    }))
                                } else {
                                    Box::new(std::iter::empty())
                                }
                            }
                            None => Box::new(std::iter::empty()),
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            // Convenience edge: `File.atBranch(name: "main")` is just `atRevision(sha: <tip>)`
            // with the sha lookup baked in, so callers don't have to shell out to git.
            ("File", "atBranch") => {
                let model = model.clone();
                let branch = match _parameters.get("name") {
                    Some(FieldValue::String(s)) => s.to_string(),
                    _ => String::new(),
                };
                let target_sha = model
                    .repo()
                    .branch(&branch)
                    .ok()
                    .map(|rev| rev.sha())
                    .unwrap_or_default();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::File { row, .. } => {
                        if target_sha.is_empty() {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        }
                        let Ok(snap) = model.snapshot(&target_sha) else {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        };
                        let resolved = resolve_path_at_revision(&model, &row.path, &target_sha);
                        match resolved {
                            Some(p) => {
                                if let Some(&idx) = snap.files_by_path.get(&p) {
                                    Box::new(std::iter::once(Vertex::File {
                                        rev: Arc::new(snap.meta.clone()),
                                        row: Arc::new(snap.files[idx].clone()),
                                    }))
                                } else {
                                    Box::new(std::iter::empty())
                                }
                            }
                            None => Box::new(std::iter::empty()),
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("File", "firstRevision") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::File { rev, row } => {
                        let hist = file_history(&model, &rev.sha, &row.path);
                        // Added is always the last entry in reverse-chronological history.
                        let added = hist.into_iter().rev().find_map(|v| match v {
                            Vertex::FileChange { rev, change, .. }
                                if change.kind == crate::git::ChangeKind::Added =>
                            {
                                Some(Vertex::Revision(rev))
                            }
                            _ => None,
                        });
                        match added {
                            Some(v) => Box::new(std::iter::once(v)) as VertexIterator<'a, _>,
                            None => Box::new(std::iter::empty()),
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("File", "latestChange") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::File { rev, row } => {
                        let hist = file_history(&model, &rev.sha, &row.path);
                        match hist.into_iter().next() {
                            Some(v) => Box::new(std::iter::once(v)) as VertexIterator<'a, _>,
                            None => Box::new(std::iter::empty()),
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- FileChange edges ----
            ("FileChange", "revision") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::FileChange { rev, .. } => {
                    Box::new(std::iter::once(Vertex::Revision(rev.clone())))
                }
                _ => Box::new(std::iter::empty()),
            }),
            ("FileChange", "file") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::FileChange { rev, change, .. } => {
                        use crate::git::ChangeKind;
                        if matches!(change.kind, ChangeKind::Removed) {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        }
                        let Ok(snap) = model.snapshot(&rev.sha) else {
                            return Box::new(std::iter::empty());
                        };
                        if let Some(&idx) = snap.files_by_path.get(&change.path) {
                            Box::new(std::iter::once(Vertex::File {
                                rev: rev.clone(),
                                row: Arc::new(snap.files[idx].clone()),
                            }))
                        } else {
                            Box::new(std::iter::empty())
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("FileChange", "previous") => {
                let model = model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::FileChange {
                        parent_sha, change, ..
                    } => {
                        use crate::git::ChangeKind;
                        if matches!(change.kind, ChangeKind::Added) {
                            return Box::new(std::iter::empty()) as VertexIterator<'a, _>;
                        }
                        let Some(parent_sha) = parent_sha.as_ref() else {
                            return Box::new(std::iter::empty());
                        };
                        let Ok(parent_snap) = model.snapshot(parent_sha) else {
                            return Box::new(std::iter::empty());
                        };
                        let prev_path = match change.kind {
                            ChangeKind::Renamed | ChangeKind::Copied => {
                                change.old_path.clone().unwrap_or_else(|| change.path.clone())
                            }
                            _ => change.path.clone(),
                        };
                        if let Some(&idx) = parent_snap.files_by_path.get(&prev_path) {
                            Box::new(std::iter::once(Vertex::File {
                                rev: Arc::new(parent_snap.meta.clone()),
                                row: Arc::new(parent_snap.files[idx].clone()),
                            }))
                        } else {
                            Box::new(std::iter::empty())
                        }
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- CallSite.args ----
            // Yields top-level positional args only (parent_node_ordinal = None).
            // Traverse `CallArg.children` to recurse into object / array structure.
            ("CallSite", "args") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::CallSite {
                    rev,
                    file,
                    record,
                    ordinal,
                } => {
                    let rev = rev.clone();
                    let file = file.clone();
                    let cs = record.clone();
                    let call_site_ordinal = *ordinal;
                    let args: Vec<Vertex> = record
                        .args
                        .iter()
                        .filter(|a| a.parent_node_ordinal.is_none())
                        .cloned()
                        .map(|a| Vertex::CallArg {
                            rev: rev.clone(),
                            file: file.clone(),
                            call_site: cs.clone(),
                            call_site_ordinal,
                            arg: Arc::new(a),
                        })
                        .collect();
                    Box::new(args.into_iter()) as VertexIterator<'a, _>
                }
                _ => Box::new(std::iter::empty()),
            }),

            // ---- CallArg.children / CallArg.parent ----
            ("CallArg", "children") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::CallArg {
                    rev,
                    file,
                    call_site,
                    call_site_ordinal,
                    arg,
                } => {
                    let parent_ordinal = arg.node_ordinal;
                    let rev = rev.clone();
                    let file = file.clone();
                    let cs = call_site.clone();
                    let cso = *call_site_ordinal;
                    let mut kids: Vec<CallArgRecord> = call_site
                        .args
                        .iter()
                        .filter(|r| r.parent_node_ordinal == Some(parent_ordinal))
                        .cloned()
                        .collect();
                    kids.sort_by_key(|r| r.position_in_parent);
                    let out: Vec<Vertex> = kids
                        .into_iter()
                        .map(|r| Vertex::CallArg {
                            rev: rev.clone(),
                            file: file.clone(),
                            call_site: cs.clone(),
                            call_site_ordinal: cso,
                            arg: Arc::new(r),
                        })
                        .collect();
                    Box::new(out.into_iter()) as VertexIterator<'a, _>
                }
                _ => Box::new(std::iter::empty()),
            }),
            ("CallArg", "parent") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::CallArg {
                    rev,
                    file,
                    call_site,
                    call_site_ordinal,
                    arg,
                } => match arg.parent_node_ordinal {
                    Some(parent_ord) => {
                        let parent = call_site
                            .args
                            .iter()
                            .find(|r| r.node_ordinal == parent_ord)
                            .cloned();
                        match parent {
                            Some(p) => Box::new(std::iter::once(Vertex::CallArg {
                                rev: rev.clone(),
                                file: file.clone(),
                                call_site: call_site.clone(),
                                call_site_ordinal: *call_site_ordinal,
                                arg: Arc::new(p),
                            })) as VertexIterator<'a, _>,
                            None => Box::new(std::iter::empty()),
                        }
                    }
                    None => Box::new(std::iter::empty()),
                },
                _ => Box::new(std::iter::empty()),
            }),

            // ---- CallSite.resolvedTo / resolvedToArrow / resolvedToMethod ----
            // r[impl callgraph.schema.callsite-edges]
            (
                "CallSite",
                edge @ ("resolvedTo" | "resolvedToArrow" | "resolvedToMethod"),
            ) => {
                let model_a = self.model.clone();
                let resolvers = self.resolvers.clone();
                let edge = edge.to_string();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::CallSite {
                        rev,
                        file,
                        ordinal,
                        ..
                    } => match resolved_call(&model_a, &resolvers, rev, file, *ordinal) {
                        Some(rc) => resolved_target_vertex(
                            &model_a,
                            &resolvers,
                            rev,
                            file,
                            &rc,
                            &edge,
                        ),
                        None => Box::new(std::iter::empty()) as VertexIterator<'a, _>,
                    },
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- CallArg.callSite / CallArg.file ----
            ("CallArg", "callSite") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::CallArg {
                    rev,
                    file,
                    call_site,
                    call_site_ordinal,
                    ..
                } => Box::new(std::iter::once(Vertex::CallSite {
                    rev: rev.clone(),
                    file: file.clone(),
                    record: call_site.clone(),
                    ordinal: *call_site_ordinal,
                })),
                _ => Box::new(std::iter::empty()),
            }),

            // ---- Back-edges on code-decl vertices ----
            (
                "FunctionDecl" | "ArrowFunctionDecl" | "ClassDecl" | "InterfaceDecl"
                | "TypeAliasDecl" | "EnumDecl" | "Method" | "Import" | "Export" | "CallSite"
                | "CallArg",
                "file",
            ) => resolve_neighbors_with(contexts, |v| match v {
                Vertex::FunctionDecl { rev, file, .. }
                | Vertex::ArrowFunctionDecl { rev, file, .. }
                | Vertex::ClassDecl { rev, file, .. }
                | Vertex::InterfaceDecl { rev, file, .. }
                | Vertex::TypeAliasDecl { rev, file, .. }
                | Vertex::EnumDecl { rev, file, .. }
                | Vertex::Method { rev, file, .. }
                | Vertex::Import { rev, file, .. }
                | Vertex::Export { rev, file, .. }
                | Vertex::CallSite { rev, file, .. }
                | Vertex::CallArg { rev, file, .. } => {
                    Box::new(std::iter::once(Vertex::File {
                        rev: rev.clone(),
                        row: file.clone(),
                    }))
                }
                _ => Box::new(std::iter::empty()),
            }),

            // ---- ClassDecl.methods ----
            ("ClassDecl", "methods") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::ClassDecl {
                    rev,
                    file,
                    ordinal: class_ordinal,
                    decl,
                } => {
                    let rev = rev.clone();
                    let file = file.clone();
                    let class_name = decl.name.clone().unwrap_or_default();
                    let class_ordinal = *class_ordinal;
                    let methods: Vec<Vertex> = decl
                        .methods
                        .iter()
                        .cloned()
                        .enumerate()
                        .map(|(method_ordinal, m)| Vertex::Method {
                            rev: rev.clone(),
                            file: file.clone(),
                            class_name: class_name.clone(),
                            class_ordinal,
                            method_ordinal,
                            method: Arc::new(m),
                        })
                        .collect();
                    Box::new(methods.into_iter()) as VertexIterator<'a, _>
                }
                _ => Box::new(std::iter::empty()),
            }),

            // ---- FunctionDecl outgoingCalls / incomingCalls / transitive ----
            // r[impl callgraph.schema.callable-call-edges]
            ("FunctionDecl", "outgoingCalls") => {
                let model = self.model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::FunctionDecl { rev, file, decl, .. } => {
                        let caller = decl.name.clone().unwrap_or_default();
                        outgoing_call_sites(&model, rev, file, &caller)
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("FunctionDecl", "incomingCalls") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::FunctionDecl {
                        rev,
                        file,
                        ordinal,
                        ..
                    } => {
                        let key = CalleeKey::Function {
                            blob_sha: file.blob_sha.as_slice().to_vec(),
                            ordinal: *ordinal,
                        };
                        incoming_call_sites(&model, &resolvers, rev, key)
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("FunctionDecl", "transitiveCallees") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                let max_depth = max_depth_from(_parameters);
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::FunctionDecl { rev, file, decl, .. } => {
                        let caller = decl.name.clone().unwrap_or_default();
                        transitive_callees_vertices(
                            &model, &resolvers, rev, file, &caller, max_depth,
                        )
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("FunctionDecl", "transitiveCallers") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                let max_depth = max_depth_from(_parameters);
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::FunctionDecl {
                        rev,
                        file,
                        ordinal,
                        ..
                    } => {
                        let key = CalleeKey::Function {
                            blob_sha: file.blob_sha.as_slice().to_vec(),
                            ordinal: *ordinal,
                        };
                        transitive_callers_vertices(
                            &model, &resolvers, rev, key, max_depth,
                        )
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- ArrowFunctionDecl outgoingCalls / incomingCalls ----
            ("ArrowFunctionDecl", "outgoingCalls") => {
                let model = self.model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::ArrowFunctionDecl { rev, file, decl, .. } => {
                        let caller = decl.binding_name.clone().unwrap_or_default();
                        outgoing_call_sites(&model, rev, file, &caller)
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("ArrowFunctionDecl", "incomingCalls") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::ArrowFunctionDecl {
                        rev,
                        file,
                        ordinal,
                        ..
                    } => {
                        let key = CalleeKey::Arrow {
                            blob_sha: file.blob_sha.as_slice().to_vec(),
                            ordinal: *ordinal,
                        };
                        incoming_call_sites(&model, &resolvers, rev, key)
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }

            // ---- Method outgoingCalls / incomingCalls / transitive ----
            ("Method", "outgoingCalls") => {
                let model = self.model.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Method {
                        rev,
                        file,
                        class_name,
                        method,
                        ..
                    } => {
                        let caller = format!("{class_name}.{}", method.name);
                        outgoing_call_sites(&model, rev, file, &caller)
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Method", "incomingCalls") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Method {
                        rev,
                        file,
                        class_ordinal,
                        method_ordinal,
                        ..
                    } => {
                        let key = CalleeKey::Method {
                            blob_sha: file.blob_sha.as_slice().to_vec(),
                            class_ordinal: *class_ordinal,
                            method_ordinal: *method_ordinal,
                        };
                        incoming_call_sites(&model, &resolvers, rev, key)
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Method", "transitiveCallees") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                let max_depth = max_depth_from(_parameters);
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Method {
                        rev,
                        file,
                        class_name,
                        method,
                        ..
                    } => {
                        let caller = format!("{class_name}.{}", method.name);
                        transitive_callees_vertices(
                            &model, &resolvers, rev, file, &caller, max_depth,
                        )
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }
            ("Method", "transitiveCallers") => {
                let model = self.model.clone();
                let resolvers = self.resolvers.clone();
                let max_depth = max_depth_from(_parameters);
                resolve_neighbors_with(contexts, move |v| match v {
                    Vertex::Method {
                        rev,
                        file,
                        class_ordinal,
                        method_ordinal,
                        ..
                    } => {
                        let key = CalleeKey::Method {
                            blob_sha: file.blob_sha.as_slice().to_vec(),
                            class_ordinal: *class_ordinal,
                            method_ordinal: *method_ordinal,
                        };
                        transitive_callers_vertices(
                            &model, &resolvers, rev, key, max_depth,
                        )
                    }
                    _ => Box::new(std::iter::empty()),
                })
            }

            (ty, edge) => panic!("unknown edge {ty}.{edge}"),
        }
    }

    fn resolve_coercion<V: AsVertex<Self::Vertex> + 'a>(
        &self,
        _contexts: ContextIterator<'a, V>,
        _type_name: &str,
        _coerce_to_type: &str,
    ) -> ContextOutcomeIterator<'a, V, bool> {
        // No subtyping in the current schema.
        unreachable!("repograph schema has no type coercions")
    }
}

// r[impl git.revision.walks.api]
fn walk_mode_from(parameters: &EdgeParameters) -> WalkMode {
    match parameters.get("walkMode") {
        Some(FieldValue::Enum(s)) => match s.as_ref() {
            "FIRST_PARENT" => WalkMode::FirstParent,
            _ => WalkMode::FullDag,
        },
        Some(FieldValue::String(s)) => match s.as_ref() {
            "FIRST_PARENT" => WalkMode::FirstParent,
            _ => WalkMode::FullDag,
        },
        _ => WalkMode::FullDag,
    }
}

/// Given a Revision's computed `(parent_sha, changes)`, project the subset the caller
/// asked for into Trustfall vertices.
// r[impl schema.revision.fields]
fn revision_edge_to_vertices<'a>(
    rev: Arc<RevisionMeta>,
    parent_sha: Option<String>,
    changes: Vec<GitFileChange>,
    edge: &str,
    model: Arc<RepographModel>,
) -> VertexIterator<'a, Vertex> {
    use crate::git::ChangeKind;
    let parent_sha = parent_sha;
    let snap = model.snapshot(&rev.sha).ok();
    let mut out: Vec<Vertex> = Vec::new();
    for change in changes {
        match edge {
            "changes" => out.push(Vertex::FileChange {
                rev: rev.clone(),
                parent_sha: parent_sha.clone(),
                change: Arc::new(change),
            }),
            "addedFiles" => {
                if matches!(change.kind, ChangeKind::Added)
                    && let Some(snap) = snap.as_ref()
                    && let Some(&idx) = snap.files_by_path.get(&change.path)
                {
                    out.push(Vertex::File {
                        rev: rev.clone(),
                        row: Arc::new(snap.files[idx].clone()),
                    });
                }
            }
            "modifiedFiles" => {
                if matches!(change.kind, ChangeKind::Modified)
                    && let Some(snap) = snap.as_ref()
                    && let Some(&idx) = snap.files_by_path.get(&change.path)
                {
                    out.push(Vertex::File {
                        rev: rev.clone(),
                        row: Arc::new(snap.files[idx].clone()),
                    });
                }
            }
            "removedFiles" => {
                if matches!(change.kind, ChangeKind::Removed) {
                    out.push(Vertex::FileChange {
                        rev: rev.clone(),
                        parent_sha: parent_sha.clone(),
                        change: Arc::new(change),
                    });
                }
            }
            "renames" => {
                if matches!(change.kind, ChangeKind::Renamed | ChangeKind::Copied) {
                    out.push(Vertex::FileChange {
                        rev: rev.clone(),
                        parent_sha: parent_sha.clone(),
                        change: Arc::new(change),
                    });
                }
            }
            _ => {}
        }
    }
    Box::new(out.into_iter())
}

/// Walk the DAG from `start_sha` backwards and collect every `FileChange` that touches
/// the file at `path`, following renames through `old_path`. Returns vertices in reverse
/// chronological order (committer-time desc with topological tiebreak).
// r[impl schema.invariant.history-order]
// r[impl schema.file.time-travel]
fn file_history(
    model: &Arc<RepographModel>,
    start_sha: &str,
    start_path: &str,
) -> Vec<Vertex> {
    let Ok(shas) = model.revisions_in_range(None, start_sha, WalkMode::FullDag) else {
        return Vec::new();
    };
    let mut current_path = start_path.to_string();
    let mut out = Vec::new();
    for sha in shas {
        let (parent_sha, changes) = match model.changes_at(&sha) {
            Ok(x) => x,
            Err(_) => continue,
        };
        let Ok(snap) = model.snapshot(&sha) else {
            continue;
        };
        let rev_arc = Arc::new(snap.meta.clone());
        for change in changes {
            if change.path == current_path {
                // This change touches the file. Walk through renames by updating
                // `current_path` so earlier history tracks the pre-rename path.
                let parent_sha_clone = parent_sha.clone();
                out.push(Vertex::FileChange {
                    rev: rev_arc.clone(),
                    parent_sha: parent_sha_clone,
                    change: Arc::new(change.clone()),
                });
                if matches!(
                    change.kind,
                    crate::git::ChangeKind::Renamed | crate::git::ChangeKind::Copied
                ) && let Some(old) = &change.old_path
                {
                    current_path = old.clone();
                }
                break;
            }
        }
    }
    out
}

/// Walk from `source_sha` toward `target_sha` following renames, yielding the path the
/// file has at `target_sha` if it still exists there.
fn resolve_path_at_revision(
    model: &Arc<RepographModel>,
    source_path: &str,
    target_sha: &str,
) -> Option<String> {
    // Try exact path first — the common case and much cheaper.
    if let Ok(snap) = model.snapshot(target_sha)
        && snap.files_by_path.contains_key(source_path)
    {
        return Some(source_path.to_string());
    }
    // For a richer implementation we'd walk both forward and backward from the source
    // revision. Given phase-5 scope, we approximate: look at the full history of the
    // target revision and see if the file was ever known as `source_path`.
    let Ok(shas) = model.revisions_in_range(None, target_sha, WalkMode::FullDag) else {
        return None;
    };
    let mut current_path: String = source_path.to_string();
    for sha in shas {
        let (_parent_sha, changes) = match model.changes_at(&sha) {
            Ok(x) => x,
            Err(_) => continue,
        };
        let cur = current_path.clone();
        for change in changes {
            if matches!(
                change.kind,
                crate::git::ChangeKind::Renamed | crate::git::ChangeKind::Copied
            ) && change.old_path.as_deref() == Some(cur.as_str())
            {
                current_path = change.path.clone();
            }
        }
    }
    Some(current_path)
}

fn vertex_iter_files<'a>(
    snap: &RevisionSnapshot,
    meta: &RevisionMeta,
) -> VertexIterator<'a, Vertex> {
    let rev = Arc::new(meta.clone());
    let files: Vec<Vertex> = snap
        .files
        .iter()
        .cloned()
        .map(|row| Vertex::File {
            rev: rev.clone(),
            row: Arc::new(row),
        })
        .collect();
    Box::new(files.into_iter())
}

fn is_code_decl_edge(edge: &str) -> bool {
    matches!(
        edge,
        "functionDecls"
            | "arrowFunctions"
            | "classDecls"
            | "interfaceDecls"
            | "typeAliasDecls"
            | "enumDecls"
            | "imports"
            | "exports"
            | "callSites"
    )
}

fn file_code_decl_edge<'a>(
    rev: Arc<RevisionMeta>,
    file: Arc<FileRow>,
    facts: &Option<Facts>,
    edge: &str,
) -> VertexIterator<'a, Vertex> {
    let Some(facts) = facts.as_ref() else {
        return Box::new(std::iter::empty());
    };
    match edge {
        "functionDecls" => Box::new(
            facts
                .function_decls
                .clone()
                .into_iter()
                .enumerate()
                .map(move |(ordinal, d)| Vertex::FunctionDecl {
                    rev: rev.clone(),
                    file: file.clone(),
                    ordinal,
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "arrowFunctions" => Box::new(
            facts
                .arrow_functions
                .clone()
                .into_iter()
                .enumerate()
                .map(move |(ordinal, d)| Vertex::ArrowFunctionDecl {
                    rev: rev.clone(),
                    file: file.clone(),
                    ordinal,
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "classDecls" => Box::new(
            facts
                .class_decls
                .clone()
                .into_iter()
                .enumerate()
                .map(move |(ordinal, d)| Vertex::ClassDecl {
                    rev: rev.clone(),
                    file: file.clone(),
                    ordinal,
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "interfaceDecls" => Box::new(
            facts
                .interface_decls
                .clone()
                .into_iter()
                .map(move |d| Vertex::InterfaceDecl {
                    rev: rev.clone(),
                    file: file.clone(),
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "typeAliasDecls" => Box::new(
            facts
                .type_alias_decls
                .clone()
                .into_iter()
                .map(move |d| Vertex::TypeAliasDecl {
                    rev: rev.clone(),
                    file: file.clone(),
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "enumDecls" => Box::new(
            facts
                .enum_decls
                .clone()
                .into_iter()
                .map(move |d| Vertex::EnumDecl {
                    rev: rev.clone(),
                    file: file.clone(),
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "imports" => Box::new(
            facts
                .imports
                .clone()
                .into_iter()
                .map(move |d| Vertex::Import {
                    rev: rev.clone(),
                    file: file.clone(),
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "exports" => Box::new(
            facts
                .exports
                .clone()
                .into_iter()
                .map(move |d| Vertex::Export {
                    rev: rev.clone(),
                    file: file.clone(),
                    decl: Arc::new(d),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        "callSites" => Box::new(
            facts
                .call_sites
                .clone()
                .into_iter()
                .enumerate()
                .map(move |(i, r)| Vertex::CallSite {
                    rev: rev.clone(),
                    file: file.clone(),
                    record: Arc::new(r),
                    ordinal: i,
                })
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        _ => Box::new(std::iter::empty()),
    }
}

fn count_lines(bytes: &[u8]) -> u32 {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|b| **b == b'\n').count() as u32;
    if bytes.ends_with(b"\n") {
        newlines
    } else {
        newlines + 1
    }
}

fn language_of(path: &str) -> Option<&'static str> {
    let lower = path.to_lowercase();
    if lower.ends_with(".d.ts") {
        Some("typescript")
    } else if lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
    {
        Some("typescript")
    } else if lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
    {
        Some("javascript")
    } else {
        None
    }
}

// ---- Property helpers ----

fn function_decl_property(decl: &FunctionDecl, p: &str) -> FieldValue {
    match p {
        "name" => match &decl.name {
            Some(n) => FieldValue::String(n.clone().into()),
            None => FieldValue::Null,
        },
        "isExported" => FieldValue::Boolean(decl.is_exported),
        "isAsync" => FieldValue::Boolean(decl.is_async),
        "startLine" => FieldValue::Int64(decl.loc.start_line as i64),
        "endLine" => FieldValue::Int64(decl.loc.end_line as i64),
        _ => FieldValue::Null,
    }
}

fn arrow_property(decl: &ArrowFunctionDecl, p: &str) -> FieldValue {
    match p {
        "bindingName" => match &decl.binding_name {
            Some(n) => FieldValue::String(n.clone().into()),
            None => FieldValue::Null,
        },
        "isExported" => FieldValue::Boolean(decl.is_exported),
        "isAsync" => FieldValue::Boolean(decl.is_async),
        "startLine" => FieldValue::Int64(decl.loc.start_line as i64),
        "endLine" => FieldValue::Int64(decl.loc.end_line as i64),
        _ => FieldValue::Null,
    }
}

fn class_property(decl: &ClassDecl, p: &str) -> FieldValue {
    match p {
        "name" => match &decl.name {
            Some(n) => FieldValue::String(n.clone().into()),
            None => FieldValue::Null,
        },
        "isExported" => FieldValue::Boolean(decl.is_exported),
        "startLine" => FieldValue::Int64(decl.loc.start_line as i64),
        "endLine" => FieldValue::Int64(decl.loc.end_line as i64),
        "ctorCount" => FieldValue::Int64(decl.ctor_count as i64),
        _ => FieldValue::Null,
    }
}

fn method_property(m: &Method, p: &str) -> FieldValue {
    match p {
        "name" => FieldValue::String(m.name.clone().into()),
        "isStatic" => FieldValue::Boolean(m.is_static),
        "kind" => FieldValue::String(
            match m.kind {
                MethodKind::Constructor => "constructor",
                MethodKind::Get => "get",
                MethodKind::Set => "set",
                MethodKind::Method => "method",
            }
            .into(),
        ),
        "startLine" => FieldValue::Int64(m.loc.start_line as i64),
        "endLine" => FieldValue::Int64(m.loc.end_line as i64),
        _ => FieldValue::Null,
    }
}

fn named_decl_property(name: &str, exported: bool, start: u32, end: u32, p: &str) -> FieldValue {
    match p {
        "name" => FieldValue::String(name.to_string().into()),
        "isExported" => FieldValue::Boolean(exported),
        "startLine" => FieldValue::Int64(start as i64),
        "endLine" => FieldValue::Int64(end as i64),
        _ => FieldValue::Null,
    }
}

fn import_property(d: &Import, p: &str) -> FieldValue {
    match p {
        "specifier" => FieldValue::String(d.specifier.clone().into()),
        "isTypeOnly" => FieldValue::Boolean(d.is_type_only),
        "hasDefault" => FieldValue::Boolean(d.has_default),
        "hasNamespace" => FieldValue::Boolean(d.has_namespace),
        "defaultLocal" => match &d.default_local {
            Some(s) => FieldValue::String(s.clone().into()),
            None => FieldValue::Null,
        },
        "namespaceLocal" => match &d.namespace_local {
            Some(s) => FieldValue::String(s.clone().into()),
            None => FieldValue::Null,
        },
        "startLine" => FieldValue::Int64(d.loc.start_line as i64),
        "endLine" => FieldValue::Int64(d.loc.end_line as i64),
        _ => FieldValue::Null,
    }
}

fn file_change_property(c: &GitFileChange, p: &str) -> FieldValue {
    use crate::git::ChangeKind;
    match p {
        "kind" => FieldValue::String(
            match c.kind {
                ChangeKind::Added => "added",
                ChangeKind::Modified => "modified",
                ChangeKind::Removed => "removed",
                ChangeKind::Renamed => "renamed",
                ChangeKind::Copied => "copied",
            }
            .into(),
        ),
        "path" => FieldValue::String(c.path.clone().into()),
        "oldPath" => match &c.old_path {
            Some(s) => FieldValue::String(s.clone().into()),
            None => FieldValue::Null,
        },
        "addedLines" => match c.added_lines {
            Some(n) => FieldValue::Int64(n as i64),
            None => FieldValue::Null,
        },
        "removedLines" => match c.removed_lines {
            Some(n) => FieldValue::Int64(n as i64),
            None => FieldValue::Null,
        },
        "isBinary" => FieldValue::Boolean(c.is_binary),
        _ => FieldValue::Null,
    }
}

fn call_site_property(record: &CallSiteRecord, p: &str) -> FieldValue {
    match p {
        "callerOrdinal" => FieldValue::String(record.caller_ordinal.clone().into()),
        "receiverSyntax" => match &record.receiver_syntax {
            Some(s) => FieldValue::String(s.clone().into()),
            None => FieldValue::Null,
        },
        "methodName" => FieldValue::String(record.method_name.clone().into()),
        "line" => FieldValue::Int64(record.line as i64),
        "column" => FieldValue::Int64(record.column as i64),
        "callKindHint" => FieldValue::String(
            match record.call_kind_hint {
                CallKindHint::Simple => "simple",
                CallKindHint::Property => "property",
                CallKindHint::New => "new",
                CallKindHint::Super => "super",
            }
            .into(),
        ),
        _ => FieldValue::Null,
    }
}

fn call_arg_property(arg: &CallArgRecord, p: &str) -> FieldValue {
    match p {
        "ordinal" => FieldValue::Int64(arg.position_in_parent as i64),
        "keyName" => match &arg.key_name {
            Some(s) => FieldValue::String(s.clone().into()),
            None => FieldValue::Null,
        },
        "kind" => FieldValue::String(
            match arg.kind {
                CallArgKind::String => "string",
                CallArgKind::Number => "number",
                CallArgKind::Boolean => "boolean",
                CallArgKind::Null => "null",
                CallArgKind::Identifier => "identifier",
                CallArgKind::Member => "member",
                CallArgKind::Object => "object",
                CallArgKind::Array => "array",
                CallArgKind::Spread => "spread",
                CallArgKind::Other => "other",
            }
            .into(),
        ),
        "literalValue" => match &arg.literal_value {
            Some(s) => FieldValue::String(s.clone().into()),
            None => FieldValue::Null,
        },
        _ => FieldValue::Null,
    }
}

fn export_property(d: &Export, p: &str) -> FieldValue {
    match p {
        "kind" => FieldValue::String(
            match d.kind {
                ExportKind::Named { .. } => "named",
                ExportKind::Default { .. } => "default",
                ExportKind::ReExportAll { .. } => "reExportAll",
                ExportKind::ReExportNamed { .. } => "reExportNamed",
                ExportKind::TypeScriptAssignment => "tsAssignment",
                ExportKind::TypeScriptNamespace { .. } => "tsNamespace",
            }
            .into(),
        ),
        "source" => match &d.kind {
            ExportKind::ReExportAll { source, .. } | ExportKind::ReExportNamed { source, .. } => {
                FieldValue::String(source.clone().into())
            }
            _ => FieldValue::Null,
        },
        "names" => FieldValue::String(
            match &d.kind {
                ExportKind::Named { names } => names.join(";"),
                ExportKind::Default { name } => name.clone().unwrap_or_default(),
                ExportKind::ReExportAll { alias, .. } => alias.clone().unwrap_or_default(),
                ExportKind::ReExportNamed { specifiers, .. } => specifiers
                    .iter()
                    .map(|s| format!("{}={}", s.local, s.exported))
                    .collect::<Vec<_>>()
                    .join(";"),
                ExportKind::TypeScriptAssignment => String::new(),
                ExportKind::TypeScriptNamespace { name } => name.clone(),
            }
            .into(),
        ),
        "startLine" => FieldValue::Int64(d.loc.start_line as i64),
        "endLine" => FieldValue::Int64(d.loc.end_line as i64),
        _ => FieldValue::Null,
    }
}

#[cfg(test)]
mod schema_invariant_tests {
    use super::*;

    /// Compile-time projection: every non-`Revision` variant of [`Vertex`] exposes a
    /// `rev: Arc<RevisionMeta>` field. Adding a new variant without a `rev` field (or
    /// with a different type) will make this match non-exhaustive and fail to compile,
    /// catching the invariant regression before it reaches a reviewer.
    // r[verify schema.revision-scoped]
    fn vertex_revision_arc(v: &Vertex) -> Option<&Arc<RevisionMeta>> {
        match v {
            Vertex::Revision(_) => None,
            Vertex::Directory { rev, .. } => Some(rev),
            Vertex::File { rev, .. } => Some(rev),
            Vertex::FunctionDecl { rev, .. } => Some(rev),
            Vertex::ArrowFunctionDecl { rev, .. } => Some(rev),
            Vertex::ClassDecl { rev, .. } => Some(rev),
            Vertex::Method { rev, .. } => Some(rev),
            Vertex::InterfaceDecl { rev, .. } => Some(rev),
            Vertex::TypeAliasDecl { rev, .. } => Some(rev),
            Vertex::EnumDecl { rev, .. } => Some(rev),
            Vertex::Import { rev, .. } => Some(rev),
            Vertex::Export { rev, .. } => Some(rev),
            Vertex::CallSite { rev, .. } => Some(rev),
            Vertex::CallArg { rev, .. } => Some(rev),
            Vertex::FileChange { rev, .. } => Some(rev),
        }
    }

    // r[verify schema.revision-scoped]
    #[test]
    fn every_non_revision_vertex_variant_carries_a_rev_field() {
        let meta = Arc::new(RevisionMeta {
            sha: "00".into(),
            author_name: "a".into(),
            author_email: "a@x".into(),
            authored_ts: 0,
            committer_ts: 0,
            message: String::new(),
        });
        // The Revision variant deliberately has no rev field.
        assert!(vertex_revision_arc(&Vertex::Revision(meta.clone())).is_none());
        // Sanity-check one of the other variants to prove the helper wires a real Arc.
        let v = Vertex::Directory {
            rev: meta.clone(),
            path: String::new(),
        };
        let out = vertex_revision_arc(&v).expect("Directory carries a rev");
        assert_eq!(out.sha, "00");
    }
}
