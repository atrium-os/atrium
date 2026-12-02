//! Hardened clean-room Mermaid diagram (`.mmd`) importer.
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker (Capsicum + rlimits, zero external parser crates).

#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{
    read, Loaded, MermaidError, MAX_EDGES, MAX_INPUT_BYTES, MAX_NODES, MAX_SUBGRAPH_DEPTH,
    MAX_TOKENS,
};
