//! Officina's headless vector diagramming engine (docs/spec/officina-diagram.md).
//!
//! No UI toolkit, no XML parser, and no image decoder live in this crate.

pub mod arrows;
pub mod boolean;
pub mod code_export;
pub mod comments;
pub mod containers;
pub mod dimension;
pub mod draw;
pub mod geom;
pub mod hyperlinks;
pub mod journal;
pub mod jumps;
pub mod layout;
pub mod model;
pub mod native;
pub mod ops;
pub mod path_edit;
#[cfg(feature = "png")]
pub mod png;
pub mod routing;
pub mod shapesheet;
pub mod spatial;
pub mod stencils;
pub mod svg;
pub mod swimlanes;
pub mod templates;
pub mod themes;
pub mod units;
pub mod validate;

pub use hyperlinks::{
    clear_shape_hyperlink_ops, is_safe_external_url, resolve_hyperlink, set_shape_hyperlink_ops,
    HyperlinkTarget, MAX_HYPERLINK_BYTES,
};
pub use model::{CommentAuthor, CommentEntry, Diagram, Page, Shape, Stencil};
pub use validate::{
    fix_out_of_bounds_ops, validate_diagram, validate_page, RuleSet, Severity, ValidationIssue,
    MAX_VALIDATION_ISSUES,
};
