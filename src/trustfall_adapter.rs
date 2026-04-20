//! Trustfall adapter and published schema SDL.
//!
//! This module hosts the `schema.graphql` SDL at compile time and exposes it via
//! [`schema_sdl`]. The adapter is a thin projection of the [`model`](crate::model)
//! layer into Trustfall's vertex/property/edge resolution API.
//!
//! Requirements covered: `arch.layers.trustfall`, `schema.*`, `api.schema-sdl-published`.

use std::sync::{Arc, OnceLock};

use trustfall::FieldValue;
use trustfall::Schema;
use trustfall::provider::{
    AsVertex, BasicAdapter, ContextIterator, ContextOutcomeIterator, EdgeParameters,
    VertexIterator, resolve_neighbors_with, resolve_property_with,
};

use crate::analysis::{
    ArrowFunctionDecl, ClassDecl, EnumDecl, Export, ExportKind, Facts, FunctionDecl, Import,
    InterfaceDecl, Method, MethodKind, TypeAliasDecl,
};
use crate::git::is_binary_bytes;
use crate::model::{
    FileRow, RepographModel, RevisionMeta, RevisionSnapshot, children_of, files_under,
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
        decl: Arc<FunctionDecl>,
    },
    ArrowFunctionDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<ArrowFunctionDecl>,
    },
    ClassDecl {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
        decl: Arc<ClassDecl>,
    },
    Method {
        rev: Arc<RevisionMeta>,
        file: Arc<FileRow>,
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
}

impl RepographAdapter {
    pub fn new(model: Arc<RepographModel>) -> Self {
        Self { model }
    }

    pub fn model(&self) -> &Arc<RepographModel> {
        &self.model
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

            // ---- Back-edges on code-decl vertices ----
            (
                "FunctionDecl" | "ArrowFunctionDecl" | "ClassDecl" | "InterfaceDecl"
                | "TypeAliasDecl" | "EnumDecl" | "Method" | "Import" | "Export",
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
                | Vertex::Export { rev, file, .. } => {
                    Box::new(std::iter::once(Vertex::File {
                        rev: rev.clone(),
                        row: file.clone(),
                    }))
                }
                _ => Box::new(std::iter::empty()),
            }),

            // ---- ClassDecl.methods ----
            ("ClassDecl", "methods") => resolve_neighbors_with(contexts, |v| match v {
                Vertex::ClassDecl { rev, file, decl } => {
                    let rev = rev.clone();
                    let file = file.clone();
                    let methods: Vec<Vertex> = decl
                        .methods
                        .iter()
                        .cloned()
                        .map(|m| Vertex::Method {
                            rev: rev.clone(),
                            file: file.clone(),
                            method: Arc::new(m),
                        })
                        .collect();
                    Box::new(methods.into_iter()) as VertexIterator<'a, _>
                }
                _ => Box::new(std::iter::empty()),
            }),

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
                .map(move |d| Vertex::FunctionDecl {
                    rev: rev.clone(),
                    file: file.clone(),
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
                .map(move |d| Vertex::ArrowFunctionDecl {
                    rev: rev.clone(),
                    file: file.clone(),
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
                .map(move |d| Vertex::ClassDecl {
                    rev: rev.clone(),
                    file: file.clone(),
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
        "startLine" => FieldValue::Int64(d.loc.start_line as i64),
        "endLine" => FieldValue::Int64(d.loc.end_line as i64),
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

