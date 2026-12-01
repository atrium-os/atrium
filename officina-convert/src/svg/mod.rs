//! Bounded clean-room SVG 1.1 reader (`docs/spec/officina-diagram.md` §4.1, §4.3, §9 D5).
//!
//! Runs exclusively under `feature = "read"` inside the sandboxed
//! `officina-convert` worker (zero `usvg`/`roxmltree` dependency). SVG export
//! lives in `officina_diagram::svg::write_page_svg`.

#[cfg(feature = "read")]
pub(crate) mod path;
#[cfg(feature = "read")]
pub mod read;

#[cfg(feature = "read")]
pub use read::{read, Loaded, SvgError, MAX_EXPANDED_NODES, MAX_SVG_BYTES, MAX_USE_DEPTH};
