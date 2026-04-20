//! Git backend.
//!
//! A thin, read-only wrapper over `gix` (gitoxide) exposing revisions, trees, blobs, and
//! diffs. This layer has no dependency on any other repograph module — analyzers and the
//! cache receive data from here but do not call back into it.
//!
//! Requirements covered: `arch.layers.git`, `git.backend.gitoxide`, `git.backend.read-only`,
//! `git.revision.*`, `git.tree.*`, `git.blob.*`, `git.diff.*`.
