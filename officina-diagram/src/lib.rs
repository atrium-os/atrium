//! Officina's headless vector diagramming engine (docs/spec/officina-diagram.md).
//!
//! No UI toolkit, no XML parser, and no image decoder live in this crate.

pub mod arrows;
pub mod boolean;
pub mod code_export;
pub mod comments;
pub mod containers;
pub mod diff;
pub mod dimension;
pub mod draw;
pub mod geom;
pub mod guides;
pub mod hyperlinks;
pub mod journal;
pub mod jumps;
pub mod layout;
pub mod legend;
pub mod masters;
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

pub use diff::{
    diff_diagrams, diff_summary_markdown, page_diff_highlights, ChangeKind, DiagramDiff,
    DiffHighlight, PageDiffSummary, ShapeChangeDetail, ShapeDiff, MAX_DIFF_ENTRIES,
    MAX_DIFF_MD_BYTES,
};
pub use guides::{
    add_guide_ops, clear_guides_ops, compute_smart_guides, move_guide_ops, remove_guide_ops,
    GuideLine, SmartSnapResult, MAX_GUIDE_CANDIDATES,
};
pub use hyperlinks::{
    clear_shape_hyperlink_ops, is_safe_external_url, resolve_hyperlink, set_shape_hyperlink_ops,
    HyperlinkTarget, MAX_HYPERLINK_BYTES,
};
pub use legend::{
    generate_bom_table_ops, generate_legend_ops, CELL_BOM_TAG, CELL_LEGEND_TAG, MAX_BOM_ROWS,
    MAX_LEGEND_ITEMS,
};
pub use masters::{
    create_master_from_selection_ops, diagram_to_stencil, extract_document_stencil,
    update_master_style_ops, MAX_SHAPES_PER_MASTER,
};
pub use model::{
    CommentAuthor, CommentEntry, Diagram, Guide, GuideAxis, Page, Shape, Stencil,
    MAX_GUIDES_PER_PAGE,
};
pub use validate::{
    fix_out_of_bounds_ops, validate_diagram, validate_page, RuleSet, Severity, ValidationIssue,
    MAX_VALIDATION_ISSUES,
};
