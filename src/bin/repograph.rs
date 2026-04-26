//! Thin CLI over the [`repograph`] library.
//!
//! Usage:
//!   repograph warm  <repo> [--scope head|branch:<name>|range:<from>..<to>|all]
//!   repograph index <repo> [--branch <name>] [--first-parent]   (legacy alias for warm)
//!   repograph query <repo> <graphql>
//!   repograph head  <repo>
//!   repograph schema
//!
//! All output goes to stdout; the library itself never writes to stdout or stderr —
//! that's what `observe.progress-reporting` mandates.
//!
//! r[impl observe.progress-reporting]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use repograph::git::WalkMode;
use repograph::model::{CachePolicy, IndexEvent, RepographModel, WarmScope};
use repograph::plan::{PlanOptions, RecorderMode, plan_query};
use repograph::trustfall_adapter::{RepographAdapter, schema, schema_sdl};
use trustfall::FieldValue;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        return ExitCode::from(2);
    }
    let cmd = args[0].as_str();
    let rest = &args[1..];
    let result = match cmd {
        "warm" => cmd_warm(rest),
        "index" => cmd_index_legacy(rest),
        "query" => cmd_query(rest),
        "plan" => cmd_plan(rest),
        "head" => cmd_head(rest),
        "schema" => cmd_schema(rest),
        "help" | "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        other => {
            eprintln!("unknown command: {other}");
            print_usage();
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!(
        "repograph — query a TS repo across git history

commands:
    repograph warm   <repo> [--scope head|branch:<name>|range:<from>..<to>|all]
    repograph index  <repo> [--branch <name>] [--first-parent]   (legacy alias)
    repograph query  <repo> <graphql> [--limit N] [--var NAME=VALUE]...
    repograph plan   <repo> <graphql> [--limit N] [--var NAME=VALUE]...
                                      [--format text|json] [--cold-cache]
                                      [--suppress-writes] [--verbose]
    repograph head   <repo>
    repograph schema"
    );
}

fn cmd_schema(_: &[String]) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    out.write_all(schema_sdl().as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn cmd_head(args: &[String]) -> Result<(), String> {
    if args.len() != 1 {
        return Err("usage: repograph head <repo>".into());
    }
    let model = open_model(&PathBuf::from(&args[0]))?;
    let sha = model.head_sha().map_err(|e| e.to_string())?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{sha}").map_err(|e| e.to_string())?;
    Ok(())
}

// r[impl cache.open.warm-optional]
fn cmd_warm(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: repograph warm <repo> [--scope head|branch:<name>|range:<from>..<to>|all]".into());
    }
    let repo = PathBuf::from(&args[0]);
    let mut scope = WarmScope::Head;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--scope" => {
                i += 1;
                let raw = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| "--scope requires a value".to_string())?;
                scope = parse_scope(&raw)?;
            }
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }

    let model = open_model(&repo)?;
    run_warm(&model, &scope)
}

fn parse_scope(raw: &str) -> Result<WarmScope, String> {
    if raw == "head" {
        Ok(WarmScope::Head)
    } else if raw == "all" {
        Ok(WarmScope::All)
    } else if let Some(name) = raw.strip_prefix("branch:") {
        Ok(WarmScope::Branch(name.to_string()))
    } else if let Some(range) = raw.strip_prefix("range:") {
        let (from, to) = range
            .split_once("..")
            .ok_or_else(|| "range scope expects <from>..<to>".to_string())?;
        let from = if from.is_empty() {
            None
        } else {
            Some(from.to_string())
        };
        Ok(WarmScope::RevisionsInRange {
            from,
            to: to.to_string(),
        })
    } else {
        Err(format!(
            "unknown scope `{raw}` (expected head, branch:<name>, range:<from>..<to>, all)"
        ))
    }
}

fn cmd_index_legacy(args: &[String]) -> Result<(), String> {
    // Legacy surface: `repograph index <repo> [--branch <name>] [--first-parent]` is kept
    // so downstream scripts don't break. It now routes through warm with the equivalent
    // scope. `--first-parent` is documented in the legacy help but ignored by warm
    // because WarmScope::Branch always uses FullDag; users who need first-parent walks
    // should switch to the Trustfall API.
    if args.is_empty() {
        return Err("usage: repograph index <repo> [--branch <name>] [--first-parent]".into());
    }
    let repo = PathBuf::from(&args[0]);
    let mut branch = "main".to_string();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--branch" => {
                i += 1;
                branch = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| "--branch requires a value".to_string())?;
            }
            "--first-parent" => {
                // Legacy flag; the warm CLI doesn't expose first-parent walks.
            }
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }
    let model = open_model(&repo)?;
    run_warm(&model, &WarmScope::Branch(branch))
}

fn run_warm(model: &Arc<RepographModel>, scope: &WarmScope) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    let stats = model
        .warm(scope, |event| match event {
            IndexEvent::CommitStarted { sha, index, total } => {
                let _ = writeln!(out, "[{}/{}] {}", index + 1, total, short(&sha));
            }
            IndexEvent::CommitSkipped { sha } => {
                let _ = writeln!(out, "    skipped {}", short(&sha));
            }
            IndexEvent::BlobParsed { .. } => {}
            IndexEvent::CommitFinished { .. } => {}
        })
        .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "warmed {} commits ({} indexed, {} blobs parsed, {} cache hits)",
        stats.commits_visited, stats.commits_indexed, stats.blobs_parsed, stats.blobs_cached
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn cmd_query(args: &[String]) -> Result<(), String> {
    // Parse flags.
    let mut positional: Vec<&str> = Vec::new();
    let mut limit: Option<usize> = None;
    let mut vars: BTreeMap<String, FieldValue> = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--limit requires a value".to_string())?;
                limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("--limit must be a non-negative integer, got {raw}"))?,
                );
            }
            "--var" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--var requires a NAME=VALUE argument".to_string())?;
                let (name, value) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("--var expects NAME=VALUE, got {raw}"))?;
                // Autodetect: integer literals → Int64, `true`/`false` → Boolean,
                // everything else → String. Good enough for typical use; callers who
                // need explicit typing can quote or format upstream.
                let field = if let Ok(n) = value.parse::<i64>() {
                    FieldValue::Int64(n)
                } else if value == "true" {
                    FieldValue::Boolean(true)
                } else if value == "false" {
                    FieldValue::Boolean(false)
                } else {
                    FieldValue::String(value.into())
                };
                vars.insert(name.to_string(), field);
            }
            other => positional.push(other),
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(
            "usage: repograph query <repo> <graphql> [--limit N] [--var NAME=VALUE]...".into(),
        );
    }
    let repo = PathBuf::from(positional[0]);
    let query = positional[1];
    let model = open_model(&repo)?;

    // Stream rows straight from Trustfall's iterator so the first match prints as soon
    // as the adapter resolves it. When the consumer (shell `| head`, or the `--limit`
    // cap below) stops pulling, Trustfall stops producing — the adapter's lazy-fill
    // work on later blobs is never done.
    let adapter = Arc::new(RepographAdapter::new(model));
    let rows = trustfall::execute_query(schema(), adapter, query, vars)
        .map_err(|e| format!("{e:#}"))?;
    let mut out = std::io::stdout().lock();
    let mut printed = 0usize;
    for row in rows {
        if let Some(cap) = limit
            && printed >= cap
        {
            break;
        }
        // `write!` on a closed stdout (e.g. `| head -N` exiting) yields BrokenPipe —
        // treat it as a clean end-of-stream rather than an error.
        let line = render_row(&row);
        match writeln!(out, "{line}") {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
        printed += 1;
    }
    Ok(())
}

// r[impl plan.cli.subcommand]
fn cmd_plan(args: &[String]) -> Result<(), String> {
    let mut positional: Vec<&str> = Vec::new();
    let mut limit: Option<usize> = None;
    let mut vars: BTreeMap<String, FieldValue> = BTreeMap::new();
    let mut format = PlanFormat::Text;
    let mut cold_cache = false;
    let mut suppress_writes = false;
    let mut verbose = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--limit requires a value".to_string())?;
                limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("--limit must be a non-negative integer, got {raw}"))?,
                );
            }
            "--var" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--var requires a NAME=VALUE argument".to_string())?;
                let (name, value) = raw
                    .split_once('=')
                    .ok_or_else(|| format!("--var expects NAME=VALUE, got {raw}"))?;
                let field = if let Ok(n) = value.parse::<i64>() {
                    FieldValue::Int64(n)
                } else if value == "true" {
                    FieldValue::Boolean(true)
                } else if value == "false" {
                    FieldValue::Boolean(false)
                } else {
                    FieldValue::String(value.into())
                };
                vars.insert(name.to_string(), field);
            }
            "--format" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "--format requires a value".to_string())?;
                format = match raw.as_str() {
                    "text" => PlanFormat::Text,
                    "json" => PlanFormat::Json,
                    other => return Err(format!("--format must be text or json, got {other}")),
                };
            }
            "--cold-cache" => cold_cache = true,
            "--suppress-writes" => suppress_writes = true,
            "--verbose" => verbose = true,
            other => positional.push(other),
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(
            "usage: repograph plan <repo> <graphql> [--limit N] [--var NAME=VALUE]... [--format text|json] [--cold-cache] [--suppress-writes] [--verbose]"
                .into(),
        );
    }
    if suppress_writes && !cold_cache {
        // Suppressing writes against the persistent cache would silently drop fills
        // the next query reads back, which isn't useful and can be confusing.
        return Err(
            "--suppress-writes only makes sense with --cold-cache; aborting before we corrupt expectations".into(),
        );
    }
    let repo = PathBuf::from(positional[0]);
    let query = positional[1];

    let cache_policy = if cold_cache {
        CachePolicy::InMemory
    } else {
        CachePolicy::Persistent(repo.join(".repograph/index.duckdb"))
    };
    let mode = if suppress_writes {
        RecorderMode::DryRunRecord
    } else {
        RecorderMode::ExecuteAndRecord
    };
    let options = PlanOptions {
        limit,
        cache_policy,
        mode,
    };

    let plan = plan_query(&repo, query, vars, options).map_err(|e| e.to_string())?;
    let mut out = std::io::stdout().lock();
    match format {
        PlanFormat::Text => {
            let text = plan.render_text(verbose);
            match out.write_all(text.as_bytes()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(e.to_string()),
            }
        }
        PlanFormat::Json => {
            let json = plan.to_json_v1();
            match writeln!(out, "{json}") {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum PlanFormat {
    Text,
    Json,
}

fn render_row(row: &BTreeMap<Arc<str>, FieldValue>) -> String {
    let mut buf = String::from("{");
    let mut first = true;
    for (k, v) in row {
        if !first {
            buf.push_str(", ");
        }
        first = false;
        buf.push_str(&format!("\"{k}\": {}", render_value(v)));
    }
    buf.push('}');
    buf
}

fn open_model(repo: &Path) -> Result<Arc<RepographModel>, String> {
    let cache = repo.join(".repograph/index.duckdb");
    RepographModel::open(repo, &cache)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn render_value(v: &FieldValue) -> String {
    match v {
        FieldValue::Null => "null".into(),
        FieldValue::Int64(i) => format!("{i}"),
        FieldValue::Uint64(i) => format!("{i}"),
        FieldValue::Float64(f) => format!("{f}"),
        FieldValue::Boolean(b) => format!("{b}"),
        FieldValue::String(s) => format!("{:?}", s.as_ref()),
        FieldValue::Enum(s) => format!("{:?}", s.as_ref()),
        FieldValue::List(xs) => {
            let inner: Vec<String> = xs.iter().map(render_value).collect();
            format!("[{}]", inner.join(", "))
        }
        other => format!("{other:?}"),
    }
}

// Touch WalkMode to keep the re-export's "used" status unambiguous for linters even if
// we drop first-parent walks from the CLI in the future.
#[allow(dead_code)]
fn _walk_mode_touch(_: WalkMode) {}
