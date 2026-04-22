//! Revision-scoped module path resolution.
//!
//! Given a tree snapshot (`path → blob_sha` from `tree_listings`), resolves a module
//! specifier from a requesting file to a target path in the same tree.
//!
//! # Why not `oxc_resolver`?
//!
//! The plan for the callgraph port (`docs/design-notes/transitive-callgraph-port.md`)
//! considered two options:
//!
//! 1. Hydrate the revision's tree into a temp directory and call `oxc_resolver`.
//! 2. A repograph-native resolver over the in-memory `tree_listings` map.
//!
//! We took option (2): repograph's model is already content-addressed by blob SHA, so a
//! pure in-memory resolver matches the layering, avoids fs I/O, avoids tempdir cleanup,
//! and scales to ghg-size trees without the 27k-file write the tempdir strategy would
//! have to do per query session. Scope for v0.1:
//!
//! - Relative specifiers (`./foo`, `../bar/baz`).
//! - Extension probing: `.ts`, `.tsx`, `.d.ts`, `.mts`, `.cts`, `.jsx`, `.js`, `.mjs`,
//!   `.cjs`.
//! - `.js` extension alias → prefer `.ts` (TS output convention for `import … from
//!   './mod.js'` that compiles from TS).
//! - Index fallback: `./foo` → `./foo/index.<ext>`.
//! - Bare specifiers classified as `External`.
//!
//! Not yet supported (planned follow-up): `tsconfig.json` `paths` mapping,
//! `package.json` `main` lookup for bare specifiers that happen to live in-tree.
//!
//! Requirements covered: `callgraph.resolver.module-following`.

use std::collections::BTreeMap;

use gix::ObjectId;

use super::tsconfig::TsconfigPaths;

/// Result of [`resolve`]: either a path in the revision's tree, an external (bare) module
/// specifier, or a relative specifier we couldn't map to anything in the tree.
// r[impl callgraph.resolver.module-following]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedPath {
    /// Specifier resolved to a file in the revision's tree.
    InTree {
        path: String,
        blob_sha: ObjectId,
    },
    /// Bare (non-relative) specifier: `"react"`, `"@scope/pkg"`. Not in scope for
    /// in-tree resolution.
    External,
    /// Relative specifier that didn't match any path in the tree. Treated as
    /// `Unresolved` by the call-site resolver.
    Unresolved,
}

/// Resolve a module specifier from `from_path` against `tree`. Without a
/// `tsconfig`, bare specifiers (`"react"`) are `External`; with one, they're
/// first checked against `compilerOptions.paths`.
pub fn resolve(
    specifier: &str,
    from_path: &str,
    tree: &BTreeMap<String, ObjectId>,
) -> ResolvedPath {
    resolve_with_tsconfig(specifier, from_path, tree, None)
}

/// `resolve` with an optional tsconfig paths mapper. For bare specifiers, path
/// mappings are tried (in tsconfig declaration order) before falling back to
/// classifying as `External`.
// r[impl callgraph.resolver.tsconfig-paths]
pub fn resolve_with_tsconfig(
    specifier: &str,
    from_path: &str,
    tree: &BTreeMap<String, ObjectId>,
    tsconfig: Option<&TsconfigPaths>,
) -> ResolvedPath {
    if !is_relative_specifier(specifier) {
        if let Some(cfg) = tsconfig {
            for candidate in cfg.map(specifier) {
                if let ResolvedPath::InTree { path, blob_sha } =
                    resolve_tree_path(&candidate, tree)
                {
                    return ResolvedPath::InTree { path, blob_sha };
                }
            }
        }
        return ResolvedPath::External;
    }
    let base = parent_dir(from_path);
    let Some(raw) = normalize_relative(base, specifier) else {
        return ResolvedPath::Unresolved;
    };

    resolve_tree_path(&raw, tree)
}

/// Given a tree-relative candidate path (already normalised — no `.`/`..`),
/// return the matching entry with extension probing, JS→TS aliasing, and index
/// fallback applied. Used by both the relative-specifier path and the tsconfig
/// paths branch.
fn resolve_tree_path(raw: &str, tree: &BTreeMap<String, ObjectId>) -> ResolvedPath {
    // Extension alias: `./mod.js` → prefer `./mod.ts` / `./mod.tsx`. This deliberately
    // runs BEFORE the exact-match lookup because TS projects often ship a compiled
    // `./mod.js` sibling next to `./mod.ts`, and for call-graph resolution we want the
    // source file (the one with the facts we can reason about), not the compiled
    // artifact.
    if let Some(stem) = strip_known_ext(raw) {
        for ext in [".ts", ".tsx"] {
            let candidate = format!("{stem}{ext}");
            if let Some(sha) = tree.get(&candidate) {
                return ResolvedPath::InTree {
                    path: candidate,
                    blob_sha: *sha,
                };
            }
        }
    }

    if let Some(sha) = tree.get(raw) {
        return ResolvedPath::InTree {
            path: raw.to_string(),
            blob_sha: *sha,
        };
    }

    for ext in EXTENSION_PROBE_ORDER {
        let candidate = format!("{raw}{ext}");
        if let Some(sha) = tree.get(&candidate) {
            return ResolvedPath::InTree {
                path: candidate,
                blob_sha: *sha,
            };
        }
    }

    for ext in EXTENSION_PROBE_ORDER {
        let candidate = format!("{raw}/index{ext}");
        if let Some(sha) = tree.get(&candidate) {
            return ResolvedPath::InTree {
                path: candidate,
                blob_sha: *sha,
            };
        }
    }

    ResolvedPath::Unresolved
}

const EXTENSION_PROBE_ORDER: [&str; 9] = [
    ".ts", ".tsx", ".d.ts", ".mts", ".cts", ".jsx", ".js", ".mjs", ".cjs",
];

fn is_relative_specifier(s: &str) -> bool {
    s == "." || s == ".." || s.starts_with("./") || s.starts_with("../")
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

fn strip_known_ext(path: &str) -> Option<&str> {
    // TS emits `import … from './mod.js'` by convention even when the source is
    // `./mod.ts`, so `.js` → `.ts` is the load-bearing alias. `.mjs` / `.cjs` get the
    // same treatment.
    for ext in [".js", ".mjs", ".cjs"] {
        if let Some(stem) = path.strip_suffix(ext) {
            return Some(stem);
        }
    }
    None
}

fn normalize_relative(base: &str, specifier: &str) -> Option<String> {
    let mut parts: Vec<&str> = if base.is_empty() {
        Vec::new()
    } else {
        base.split('/').collect()
    };
    for comp in specifier.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    // Escaping the tree root. A real filesystem would happily navigate
                    // above repo root; for our purposes that's definitionally
                    // unresolvable.
                    return None;
                }
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(pairs: &[(&str, [u8; 20])]) -> BTreeMap<String, ObjectId> {
        pairs
            .iter()
            .map(|(p, bytes)| ((*p).to_string(), ObjectId::try_from(bytes.as_slice()).unwrap()))
            .collect()
    }

    fn sha(n: u8) -> [u8; 20] {
        [n; 20]
    }

    // r[verify callgraph.resolver.module-following]
    #[test]
    fn exact_path_wins_over_probe() {
        let t = tree(&[("src/foo", sha(1)), ("src/foo.ts", sha(2))]);
        let got = resolve("./foo", "src/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "src/foo".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }

    #[test]
    fn probes_typescript_before_js() {
        let t = tree(&[("src/foo.ts", sha(1)), ("src/foo.js", sha(2))]);
        let got = resolve("./foo", "src/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "src/foo.ts".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }

    #[test]
    fn js_specifier_prefers_ts_source() {
        let t = tree(&[("src/foo.ts", sha(1)), ("src/foo.js", sha(2))]);
        let got = resolve("./foo.js", "src/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "src/foo.ts".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }

    #[test]
    fn falls_through_to_index_file() {
        let t = tree(&[("src/foo/index.ts", sha(1))]);
        let got = resolve("./foo", "src/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "src/foo/index.ts".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }

    #[test]
    fn parent_navigation() {
        let t = tree(&[("lib/shared.ts", sha(1))]);
        // from = src/a.ts → dirname = src → `../lib/shared` escapes to root-level
        // `lib/shared`.
        let got = resolve("../lib/shared", "src/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "lib/shared.ts".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }

    #[test]
    fn deep_parent_navigation() {
        let t = tree(&[("src/lib/shared.ts", sha(1))]);
        // dirname = src/nested/sub; `../../lib/shared` pops `sub` then `nested` →
        // `src/lib/shared`.
        let got = resolve("../../lib/shared", "src/nested/sub/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "src/lib/shared.ts".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }

    #[test]
    fn bare_specifier_is_external() {
        let t = tree(&[("src/foo.ts", sha(1))]);
        assert_eq!(resolve("react", "src/a.ts", &t), ResolvedPath::External);
        assert_eq!(
            resolve("@scope/pkg", "src/a.ts", &t),
            ResolvedPath::External
        );
    }

    #[test]
    fn missing_relative_is_unresolved() {
        let t = tree(&[("src/foo.ts", sha(1))]);
        assert_eq!(
            resolve("./missing", "src/a.ts", &t),
            ResolvedPath::Unresolved
        );
    }

    #[test]
    fn escape_above_root_is_unresolved() {
        let t = tree(&[("a.ts", sha(1))]);
        assert_eq!(resolve("../../x", "a.ts", &t), ResolvedPath::Unresolved);
    }

    #[test]
    fn dot_self_resolves_to_index() {
        let t = tree(&[("src/index.ts", sha(1))]);
        let got = resolve(".", "src/a.ts", &t);
        assert_eq!(
            got,
            ResolvedPath::InTree {
                path: "src/index.ts".into(),
                blob_sha: ObjectId::try_from(sha(1).as_slice()).unwrap()
            }
        );
    }
}
