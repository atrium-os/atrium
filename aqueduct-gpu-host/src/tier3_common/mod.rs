//! Target-agnostic Tier-3 execution helpers shared across GPU backends.
//!
//! Nothing in this module may depend on any vendor-specific crate
//! (`atrium_rdna4_*`, `tier3_rdna4`, etc.).

pub mod isa_cache;
pub mod shader_meta;
pub mod wire_decode;
