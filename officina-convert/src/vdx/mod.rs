//! Hardened Visio 2003–2010 XML Drawing (`.vdx`, DatadiagramML) importer
//! (docs/spec/officina-diagram.md §4.1, §4.3).
//!
//! `read` compiles only under `feature = "read"` (inside the sandboxed
//! `officina-convert` worker). With `--no-default-features`, this module links
//! zero XML or image parsers.

#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{read, Loaded, VdxError};

/// Visio 2003–2010 DatadiagramML XML namespace.
pub const NS_VISIO_2003: &str = "http://schemas.microsoft.com/visio/2003/core";
/// Visio 2011 core XML namespace.
pub const NS_VISIO_2011: &str = "http://schemas.microsoft.com/office/visio/2011/1/core";
/// Alternate Visio 2011 core XML namespace.
pub const NS_VISIO_2011_ALT: &str = "http://schemas.microsoft.com/visio/2011/1/core";
