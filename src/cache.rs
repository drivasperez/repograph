//! Persistent SQLite index.
//!
//! The cache stores three kinds of data:
//!
//! - Content-addressed parse facts (`parsed_blobs`, keyed by `(blob_sha, analyzer_id)`).
//! - Per-commit indexing checkpoints (`indexed_commits`) for resumable indexing.
//! - Optional pre-computed diff records (`file_changes`).
//!
//! Schema migrations live here and are applied automatically on open. Opening a database
//! newer than the library version is an error; repograph never silently downgrades.
//!
//! Requirements covered: `arch.layers.cache`, `cache.backend.sqlite`, `cache.sqlite.pragmas`,
//! `cache.schema.*`, `cache.parsed-blobs.*`, `cache.resumable.*`.
