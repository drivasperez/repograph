//! Language analyzers.
//!
//! Analyzers turn source bytes into facts. The public entry point is the
//! `LanguageAnalyzer` trait; the v1 implementation is oxc-based and handles TypeScript
//! and JavaScript.
//!
//! Analyzers receive source bytes and nothing else — they have no access to the git
//! layer or the cache. This keeps them trivially testable and cacheable by blob SHA.
//!
//! Requirements covered: `arch.layers.analysis`, `analysis.parser.oxc`,
//! `analysis.parser.version-recorded`, `analysis.facts.*`, `analysis.failure.*`.
