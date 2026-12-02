//! Hardened clean-room Graphviz DOT (`.dot`) importer.
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker (Capsicum + rlimits, zero external parser crates).

#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{
    read, DotError, Loaded, MAX_EDGES, MAX_INPUT_BYTES, MAX_NODES, MAX_SUBGRAPH_DEPTH, MAX_TOKENS,
};
