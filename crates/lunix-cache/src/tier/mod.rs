//! TieredSegments and TieredPacks: local, then slab, then bucket (M10).
//!
//! The pure parts live here: [`plan`] turns a set of wanted extents into
//! requests, [`verify`] checks the bytes of one extent before anything is
//! cached, and [`footer`] opens and checks a container's trailer and footer.
//! They take bytes and return a verdict; none of them does I/O.

pub mod fetch;
pub mod flight;
pub mod footer;
pub mod plan;
pub mod stats;
pub mod verify;
