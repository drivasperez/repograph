//! Thin CLI over the [`repograph`] library.
//!
//! Usage:
//!   repograph index <repo> [--branch <name>] [--first-parent]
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
use repograph::model::{IndexEvent, RepographModel};
use repograph::trustfall_adapter::{execute_query, schema_sdl};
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
        "index" => cmd_index(rest),
        "query" => cmd_query(rest),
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
    repograph index  <repo> [--branch <name>] [--first-parent]
    repograph query  <repo> <graphql>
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

fn cmd_index(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: repograph index <repo> [--branch <name>] [--first-parent]".into());
    }
    let repo = PathBuf::from(&args[0]);
    let mut branch = "main".to_string();
    let mut mode = WalkMode::FullDag;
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
                mode = WalkMode::FirstParent;
            }
            other => return Err(format!("unknown flag: {other}")),
        }
        i += 1;
    }

    let model = open_model(&repo)?;
    let mut out = std::io::stdout().lock();
    let stats = model
        .index_branch(&branch, mode, |event| {
            // Progress is delivered through a callback; the CLI pretty-prints it.
            // r[impl observe.progress-reporting]
            match event {
                IndexEvent::CommitStarted { sha, index, total } => {
                    let _ = writeln!(out, "[{}/{}] {}", index + 1, total, short(&sha));
                }
                IndexEvent::CommitSkipped { sha } => {
                    let _ = writeln!(out, "    skipped {}", short(&sha));
                }
                IndexEvent::BlobParsed { .. } => {
                    // Too noisy by default; omit.
                }
                IndexEvent::CommitFinished { .. } => {}
            }
        })
        .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "visited {} commits, indexed {} ({} blobs parsed, {} cache hits)",
        stats.commits_visited, stats.commits_indexed, stats.blobs_parsed, stats.blobs_cached
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn cmd_query(args: &[String]) -> Result<(), String> {
    if args.len() != 2 {
        return Err("usage: repograph query <repo> <graphql>".into());
    }
    let repo = PathBuf::from(&args[0]);
    let query = &args[1];
    let model = open_model(&repo)?;
    let rows = execute_query(model, query, BTreeMap::new()).map_err(|e| e)?;
    let mut out = std::io::stdout().lock();
    for row in rows {
        write!(out, "{{").map_err(|e| e.to_string())?;
        let mut first = true;
        for (k, v) in &row {
            if !first {
                write!(out, ", ").map_err(|e| e.to_string())?;
            }
            first = false;
            write!(out, "\"{k}\": {}", render_value(v)).map_err(|e| e.to_string())?;
        }
        writeln!(out, "}}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn open_model(repo: &Path) -> Result<Arc<RepographModel>, String> {
    let cache = repo.join(".repograph/index.db");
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
