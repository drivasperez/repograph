//! Repograph: a Trustfall + SQL query layer over git history and TypeScript source code.
//!
//! # Layers
//!
//! - [`git`] — gitoxide-based read-only access to revisions, trees, blobs, and diffs.
//! - [`cache`] — DuckDB-backed cache with normalized per-kind fact tables, behind
//!   the [`cache::CacheReader`] / [`cache::CacheWriter`] traits.
//! - [`analysis`] — language analyzers (oxc TypeScript/JavaScript implementation).
//! - [`model`] — revision-scoped vertex types; lazy-fills snapshot/changes_at through
//!   the cache; eager commit-DAG population on open.
//! - [`trustfall_adapter`] — the Trustfall adapter and the `schema.graphql` SDL.
//! - [`resolver`] — best-effort call-site resolution (pure function over `Facts`, with
//!   a `QuerySession` memo).
//! - [`fill_coalesce`] — synchronization primitive that coalesces concurrent lazy fills.
//!
//! See `docs/spec/repograph.md` for the binding requirements and `docs/plan.md` for
//! the current plan of record.
//!
//! # Quick start
//!
//! ```ignore
//! use std::collections::BTreeMap;
//! use std::path::Path;
//! use std::sync::Arc;
//!
//! use repograph::model::RepographModel;
//! use repograph::trustfall_adapter::execute_query;
//!
//! let model = Arc::new(RepographModel::open(
//!     Path::new("."),
//!     Path::new(".repograph/index.duckdb"),
//! )?);
//!
//! let rows = execute_query(
//!     model,
//!     r#"
//!     query {
//!         Head {
//!             sha @output
//!             files { path: relativePath @output }
//!         }
//!     }
//!     "#,
//!     BTreeMap::new(),
//! )?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod analysis;
pub mod cache;
pub mod fill_coalesce;
pub mod git;
pub mod model;
pub mod plan;
pub mod resolver;
pub mod trustfall_adapter;

pub use plan::{
    AccessEvent, AccessOp, AccessRecorder, DataSourceKind, NoopRecorder, PlanError, PlanOptions,
    PlanSmell, QueryPlan, RecorderMode, VecRecorder, plan_query,
};
pub use trustfall_adapter::{execute_query, schema_sdl};
