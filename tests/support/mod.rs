//! Test fixture builders.
//!
//! Repograph tests never check in `.git` directories — fixtures are built programmatically
//! with a fixed identity and clock so every commit SHA is deterministic.
//! r[verify correctness.fixtures.programmatic]

pub mod fixture;
