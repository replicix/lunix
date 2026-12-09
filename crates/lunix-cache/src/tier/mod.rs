//! TieredSegments and TieredPacks: local, then slab, then bucket (M10).
//!
//! The pure parts live here: [`plan`] turns a set of wanted extents into
//! requests. It takes values and returns a verdict; it does no I/O.

pub mod plan;
