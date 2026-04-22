//! Minimal `tsconfig.json` loader for path-mapping support.
//!
//! Scope: loads a single `tsconfig.json` (no `extends`, no project references),
//! strips JSONC comments and trailing commas, and exposes
//! `compilerOptions.baseUrl` + `compilerOptions.paths` as a lookup table.
//!
//! Path mapping semantics:
//!
//! - A pattern can be an exact string (`"@app"`) or contain exactly one `*`
//!   (`"@app/*"`).
//! - `*` matches any non-empty suffix; the captured substring is substituted into
//!   the corresponding `*` in each candidate template.
//! - Candidates are joined to `baseUrl` relative to the `tsconfig.json` directory,
//!   producing an in-tree path suitable for `module_resolution::resolve`.
//!
//! This is intentionally smaller than a full `oxc_resolver` — most TS projects use
//! a handful of simple patterns, and a faithful implementation would need
//! `extends`, `references`, and JSONC quirks none of our fixtures need today.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

/// Parsed `tsconfig.json` path-mapping state.
// r[impl callgraph.resolver.tsconfig-paths]
#[derive(Debug, Clone)]
pub struct TsconfigPaths {
    /// Directory the `baseUrl` is relative to — the `tsconfig.json`'s directory.
    tsconfig_dir: String,
    /// `compilerOptions.baseUrl`, normalised as a path segment. Defaults to `"."`
    /// if `paths` is set but `baseUrl` isn't — the tsc behaviour.
    base_url: String,
    /// One entry per `compilerOptions.paths` key. Order is preserved; the first
    /// pattern that matches wins.
    patterns: Vec<(PathPattern, Vec<String>)>,
}

#[derive(Debug, Clone)]
struct PathPattern {
    prefix: String,
    suffix: String,
    has_star: bool,
}

impl PathPattern {
    fn parse(raw: &str) -> Self {
        match raw.find('*') {
            Some(idx) => PathPattern {
                prefix: raw[..idx].to_string(),
                suffix: raw[idx + 1..].to_string(),
                has_star: true,
            },
            None => PathPattern {
                prefix: raw.to_string(),
                suffix: String::new(),
                has_star: false,
            },
        }
    }

    fn matches<'a>(&self, specifier: &'a str) -> Option<&'a str> {
        if !specifier.starts_with(&self.prefix) {
            return None;
        }
        let rest = &specifier[self.prefix.len()..];
        if !self.has_star {
            // Exact pattern: remaining must be empty.
            if rest.is_empty() { Some("") } else { None }
        } else {
            if rest.len() < self.suffix.len() {
                return None;
            }
            let (middle, tail) = rest.split_at(rest.len() - self.suffix.len());
            if tail != self.suffix {
                return None;
            }
            if middle.is_empty() {
                // `*` is typically not allowed to match the empty string — this
                // matches tsc's behaviour and avoids absurd mappings.
                return None;
            }
            Some(middle)
        }
    }
}

#[derive(Debug, Deserialize)]
struct Root {
    #[serde(rename = "compilerOptions")]
    compiler_options: Option<CompilerOptions>,
}

#[derive(Debug, Deserialize)]
struct CompilerOptions {
    #[serde(rename = "baseUrl")]
    base_url: Option<String>,
    paths: Option<std::collections::BTreeMap<String, Vec<String>>>,
}

impl TsconfigPaths {
    /// Parse `tsconfig.json` contents given the path the file lives at (so we
    /// can resolve `baseUrl` relative to its directory). Returns `None` if the
    /// file has no `compilerOptions.paths` (or no `compilerOptions` at all) —
    /// nothing to map.
    pub fn parse(raw: &str, tsconfig_path: &str) -> Option<Self> {
        let cleaned = strip_jsonc(raw);
        let root: Root = serde_json::from_str(&cleaned).ok()?;
        let options = root.compiler_options?;
        let paths = options.paths?;
        if paths.is_empty() {
            return None;
        }
        let base_url = options.base_url.unwrap_or_else(|| ".".into());
        let tsconfig_dir = parent_dir(tsconfig_path).to_string();

        let patterns: Vec<(PathPattern, Vec<String>)> = paths
            .into_iter()
            .map(|(pat, cands)| (PathPattern::parse(&pat), cands))
            .collect();

        Some(Self {
            tsconfig_dir,
            base_url,
            patterns,
        })
    }

    /// Map `specifier` through the paths table. Returns every candidate path
    /// (as a tree-relative string) that might exist in the tree — the caller
    /// tries extension probing on each in order.
    pub fn map(&self, specifier: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (pattern, candidates) in &self.patterns {
            let Some(captured) = pattern.matches(specifier) else {
                continue;
            };
            for cand in candidates {
                let substituted = if pattern.has_star {
                    cand.replacen('*', captured, 1)
                } else {
                    cand.clone()
                };
                if let Some(joined) =
                    join_relative(&self.tsconfig_dir, &self.base_url, &substituted)
                {
                    out.push(joined);
                }
            }
            // tsc uses the first matching pattern; keep behaviour consistent.
            break;
        }
        out
    }
}

/// Strip JSONC comments and trailing commas so `serde_json` can parse. Handles
/// `//` line comments and `/* … */` block comments; honours quoted strings so
/// `"//"` inside a value isn't eaten. Not a full tokenizer — doesn't handle
/// regex literals (JSON has none) or template strings (also none).
pub(crate) fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            out.push(c as char);
            if escape {
                escape = false;
            } else if c == b'\\' {
                escape = true;
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'/' => {
                    // Line comment: skip through newline (keep the newline).
                    i += 2;
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                b'*' => {
                    // Block comment: skip through the closing `*/`.
                    i += 2;
                    while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                _ => {}
            }
        }
        out.push(c as char);
        i += 1;
    }
    strip_trailing_commas(&out)
}

/// Remove `,` that immediately precedes `}` or `]` (after any intervening
/// whitespace). Scoped outside strings.
fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut in_string = false;
    let mut escape = false;
    let mut pending_comma: Option<usize> = None;
    for (i, &c) in bytes.iter().enumerate() {
        if in_string {
            out.push(c as char);
            if escape {
                escape = false;
            } else if c == b'\\' {
                escape = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        if c == b'"' {
            if let Some(pc) = pending_comma {
                out.push_str(&input[pc..i]);
                pending_comma = None;
            }
            in_string = true;
            out.push('"');
            continue;
        }
        if c == b',' {
            if let Some(pc) = pending_comma {
                out.push_str(&input[pc..i]);
            }
            pending_comma = Some(i);
            continue;
        }
        if c.is_ascii_whitespace() {
            // Keep whitespace in the pending window so we emit it if the comma
            // turns out not to be trailing.
            continue;
        }
        if c == b'}' || c == b']' {
            // Drop the pending comma; emit the whitespace that followed it.
            if let Some(pc) = pending_comma {
                // Emit everything after the comma up to this point (just
                // whitespace) followed by the bracket.
                out.push_str(&input[pc + 1..i]);
                pending_comma = None;
            }
            out.push(c as char);
            continue;
        }
        // Anything else: emit the pending region and then this char.
        if let Some(pc) = pending_comma {
            out.push_str(&input[pc..i]);
            pending_comma = None;
        }
        out.push(c as char);
    }
    if let Some(pc) = pending_comma {
        out.push_str(&input[pc..]);
    }
    out
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// Join `base_dir` + `base_url` + `candidate`, normalising `..` / `.` segments
/// without touching the filesystem. Result is forward-slash, no leading `/`.
/// Returns `None` if the candidate escapes the tree root.
fn join_relative(base_dir: &str, base_url: &str, candidate: &str) -> Option<String> {
    let mut buf = PathBuf::new();
    if !base_dir.is_empty() {
        buf.push(base_dir);
    }
    buf.push(base_url);
    buf.push(candidate);
    let mut out: Vec<String> = Vec::new();
    for comp in buf.components() {
        match comp {
            Component::Normal(s) => out.push(s.to_string_lossy().to_string()),
            Component::ParentDir => {
                if out.pop().is_none() {
                    return None;
                }
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Some(out.join("/"))
}

/// Convenience for callers that know the tsconfig path but want to skip the
/// filesystem: given just the raw JSON text and the path, produce a paths
/// mapping (or `None` if there's nothing to map).
pub fn load_from_text(raw: &str, tsconfig_path: &str) -> Option<TsconfigPaths> {
    TsconfigPaths::parse(raw, tsconfig_path)
}

/// Ensures `Path::new` never trips on Windows-style input by forcing forward
/// slashes everywhere. The tree paths we consume are always `/`-separated.
pub(crate) fn _forward_slashes(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    // r[verify callgraph.resolver.tsconfig-paths]
    #[test]
    fn maps_simple_wildcard() {
        let json = r#"{
            "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                    "@app/*": ["src/*"]
                }
            }
        }"#;
        let cfg = TsconfigPaths::parse(json, "tsconfig.json").unwrap();
        assert_eq!(cfg.map("@app/foo"), vec!["src/foo".to_string()]);
        assert_eq!(cfg.map("@app/nested/bar"), vec!["src/nested/bar".to_string()]);
    }

    // r[verify callgraph.resolver.tsconfig-paths]
    #[test]
    fn exact_pattern_does_not_match_suffix() {
        let json = r#"{
            "compilerOptions": {
                "paths": {
                    "@root": ["src/index"]
                }
            }
        }"#;
        let cfg = TsconfigPaths::parse(json, "tsconfig.json").unwrap();
        assert_eq!(cfg.map("@root"), vec!["src/index".to_string()]);
        assert!(cfg.map("@root/foo").is_empty());
    }

    #[test]
    fn nested_tsconfig_applies_its_own_base_dir() {
        let json = r#"{
            "compilerOptions": {
                "baseUrl": ".",
                "paths": {
                    "@lib/*": ["lib/*"]
                }
            }
        }"#;
        let cfg = TsconfigPaths::parse(json, "packages/app/tsconfig.json").unwrap();
        assert_eq!(
            cfg.map("@lib/x"),
            vec!["packages/app/lib/x".to_string()]
        );
    }

    #[test]
    fn star_cannot_match_empty() {
        let json = r#"{ "compilerOptions": { "paths": { "@x/*": ["src/*"] } } }"#;
        let cfg = TsconfigPaths::parse(json, "tsconfig.json").unwrap();
        assert!(cfg.map("@x/").is_empty());
    }

    #[test]
    fn strip_jsonc_removes_line_and_block_comments() {
        let raw = r#"{
            // keep this shape
            "a": 1, /* block
                       comment */
            "b": "no // comments inside strings"
        }"#;
        let cleaned = strip_jsonc(raw);
        assert!(cleaned.contains("\"no // comments inside strings\""));
        assert!(!cleaned.contains("keep this shape"));
        assert!(!cleaned.contains("block"));
    }

    #[test]
    fn strip_jsonc_strips_trailing_commas() {
        let raw = r#"{
            "a": 1,
            "b": [1, 2, 3,],
        }"#;
        let cleaned = strip_jsonc(raw);
        let parsed: serde_json::Value = serde_json::from_str(&cleaned).expect("parses");
        assert_eq!(parsed["a"], serde_json::json!(1));
        assert_eq!(parsed["b"], serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn no_paths_returns_none() {
        let json = r#"{ "compilerOptions": { "strict": true } }"#;
        assert!(TsconfigPaths::parse(json, "tsconfig.json").is_none());
    }

    #[test]
    fn escape_above_root_is_dropped() {
        let json = r#"{ "compilerOptions": { "paths": { "@up": ["../outside"] } } }"#;
        let cfg = TsconfigPaths::parse(json, "tsconfig.json").unwrap();
        assert!(cfg.map("@up").is_empty());
    }
}
