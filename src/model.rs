//! Revision-scoped vertex types and the glue that joins git data with analysis facts.
//!
//! Every vertex here exists in the context of a specific revision. The model layer
//! assembles `Directory`, `File`, `FunctionDecl`, etc. values on demand from the git
//! layer (for tree structure and history) and the cache (for analysis facts).
//!
//! Requirements covered: `arch.layers.model`, `schema.revision-scoped` (model side),
//! `schema.invariant.blob-identity` (enforced here).
