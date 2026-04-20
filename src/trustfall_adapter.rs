//! Trustfall adapter and published schema SDL.
//!
//! This module hosts the `schema.graphql` SDL at compile time and exposes it via
//! [`schema_sdl`]. The adapter itself is a thin projection of the [`model`](crate::model)
//! layer into Trustfall's vertex/property/edge resolution API.
//!
//! Requirements covered: `arch.layers.trustfall`, `schema.*`, `api.schema-sdl-published`.

/// The Trustfall schema SDL served by this library.
///
/// The SDL is compiled in from `src/schema.graphql` so that CI can enforce that the
/// published SDL matches the adapter (see `r[api.schema-sdl-published]`).
// r[impl api.schema-sdl-published]
pub fn schema_sdl() -> &'static str {
    include_str!("schema.graphql")
}
