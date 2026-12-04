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
pub mod mindmap;
pub mod model;
pub mod native;
pub mod ops;
pub mod path_edit;
#[cfg(feature = "png")]
pub mod png;
pub mod richtext;
pub mod routing;
pub mod shapesheet;
pub mod spatial;
pub mod stencils;
pub mod svg;
pub mod swimlanes;
pub mod table;
pub mod templates;
pub mod themes;
pub mod timeline;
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
pub use mindmap::{
    add_mind_map_child_ops, add_mind_map_sibling_ops, create_mind_map_ops, is_mind_map_shape,
    relayout_mind_map_ops, CELL_MINDMAP_COLOR, CELL_MINDMAP_PARENT, CELL_MINDMAP_ROLE,
    CELL_MINDMAP_SIDE, MAX_MINDMAP_NODES,
};
pub use model::{
    CommentAuthor, CommentEntry, Diagram, Guide, GuideAxis, Page, Shape, Stencil,
    MAX_GUIDES_PER_PAGE,
};
#[cfg(feature = "png")]
pub use png::{export_png_at_dpi, render_page_png_at_dpi, MAX_EXPORT_PNG_DIM};
pub use richtext::{
    apply_rich_text_style_ops, format_inline_rich_text, parse_inline_rich_text,
    set_shape_rich_text_ops, RichTextPatch, TextAlign, BULLET_PREFIX, MAX_FONT_SIZE_PT,
    MAX_TEXT_BYTES, MAX_TEXT_RUNS, MIN_FONT_SIZE_PT, MONO_FONT_FAMILY,
};
pub use table::{
    add_table_col_ops, add_table_row_ops, create_table_ops, find_table_for_shape, is_table_shape,
    read_table_grid, set_table_cell_ops, CELL_TABLE_COL, CELL_TABLE_COLS, CELL_TABLE_ID,
    CELL_TABLE_ROLE, CELL_TABLE_ROW, CELL_TABLE_ROWS, MAX_TABLE_CELLS, MAX_TABLE_COLS,
    MAX_TABLE_ROWS,
};
pub use timeline::{
    add_timeline_milestone_ops, create_timeline_ops, find_timeline_bar_for_shape,
    is_timeline_shape, CELL_TIMELINE_BAR, CELL_TIMELINE_DATE, CELL_TIMELINE_ROLE,
    MAX_TIMELINE_MILESTONES,
};
pub use validate::{
    fix_out_of_bounds_ops, validate_diagram, validate_page, RuleSet, Severity, ValidationIssue,
    MAX_VALIDATION_ISSUES,
};
