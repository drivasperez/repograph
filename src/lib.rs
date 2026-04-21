//! Repograph: a Trustfall-based query layer over git history and TypeScript source code.
//!
//! # Layers
//!
//! The library is organised into five layers, each documented in its own module:
//!
//! - [`git`] — gitoxide-based read-only access to revisions, trees, blobs, and diffs.
//! - [`cache`] — SQLite-backed content-addressed parse cache and resumable indexer state.
//! - [`analysis`] — language analyzers (oxc-based TypeScript/JavaScript implementation).
//! - [`model`] — revision-scoped vertex types and the glue that joins git data with analysis facts.
//! - [`trustfall_adapter`] — the Trustfall adapter and published schema SDL.
//!
//! The layering forms a DAG: `git`, `cache`, and `analysis` are leaves; `model` depends on all
//! three; `trustfall_adapter` depends on `model`. See `docs/spec/repograph.md` for the binding
//! requirements and invariants.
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
//!     Path::new(".repograph/index.db"),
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
pub mod resolver;
pub mod trustfall_adapter;

pub use trustfall_adapter::{execute_query, schema_sdl};
