//! Officina's headless vector diagramming engine (docs/spec/officina-diagram.md).
//!
//! No UI toolkit, no XML parser, and no image decoder live in this crate.

pub mod arrows;
pub mod code_export;
pub mod containers;
pub mod draw;
pub mod geom;
pub mod journal;
pub mod jumps;
pub mod layout;
pub mod model;
pub mod native;
pub mod ops;
#[cfg(feature = "png")]
pub mod png;
pub mod routing;
pub mod shapesheet;
pub mod spatial;
pub mod stencils;
pub mod svg;
pub mod units;

pub use model::{Diagram, Page, Shape, Stencil};
