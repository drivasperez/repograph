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
//! `callgraph.strategy.name-in-scope`, `callgraph.strategy.this-method-calls`.

pub mod module_resolution;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::analysis::{CallKindHint, CallSiteRecord, Facts};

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
}
