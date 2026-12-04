//! Fuzzy-searchable **Command Palette** (`Ctrl+Shift+P` / `Cmd+Shift+P`, plus
//! Diagram alias `Ctrl+K` / `Cmd+K`) backed by `officina_chrome::CommandPalette`
//! (`docs/spec/officina-ui.md` §5.2, §6.1).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use officina_chrome::{
    fuzzy_score as chrome_fuzzy_score, CommandPalette, CommandPaletteState,
    PaletteEntry as ChromePaletteEntry,
};
use pergola::event::Event;
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::view::{Ctx, View};

use crate::app::Cmd;

/// One command entry surfaced in the Command Palette.
#[derive(Debug, Clone, Copy)]
pub struct PaletteEntry {
    pub label: &'static str,
    pub shortcut: &'static str,
    pub cmd: Cmd,
}

/// Complete catalog of diagram commands accessible from the Command Palette.
pub const ENTRIES: &[PaletteEntry] = &[
    PaletteEntry { label: "Select Tool", shortcut: "V", cmd: Cmd::ToolSelect },
    PaletteEntry { label: "Connector: Orthogonal", shortcut: "C", cmd: Cmd::ToolConnectorOrtho },
    PaletteEntry { label: "Connector: Straight", shortcut: "", cmd: Cmd::ToolConnectorStraight },
    PaletteEntry { label: "Connector: Curved", shortcut: "", cmd: Cmd::ToolConnectorCurved },
    PaletteEntry { label: "Pen / Freehand Tool", shortcut: "P", cmd: Cmd::ToolPen },
    PaletteEntry { label: "Toggle Vertex Edit Mode", shortcut: "V", cmd: Cmd::ToggleVertexEdit },
    PaletteEntry { label: "Dimension Line Tool", shortcut: "D", cmd: Cmd::ToolDimension },
    PaletteEntry { label: "Text Tool", shortcut: "T", cmd: Cmd::ToolText },
    PaletteEntry { label: "Pan Tool", shortcut: "H", cmd: Cmd::ToolPan },
    PaletteEntry { label: "Boolean: Union", shortcut: "", cmd: Cmd::BoolUnion },
    PaletteEntry { label: "Boolean: Subtract", shortcut: "", cmd: Cmd::BoolSubtract },
    PaletteEntry { label: "Boolean: Intersect", shortcut: "", cmd: Cmd::BoolIntersect },
    PaletteEntry { label: "Boolean: Exclude", shortcut: "", cmd: Cmd::BoolExclude },
    PaletteEntry { label: "Boolean: Fragment", shortcut: "", cmd: Cmd::BoolFragment },
    PaletteEntry { label: "Insert Rectangle", shortcut: "", cmd: Cmd::InsertRect },
    PaletteEntry { label: "Insert Rounded Rectangle", shortcut: "", cmd: Cmd::InsertRoundRect },
    PaletteEntry { label: "Insert Ellipse", shortcut: "", cmd: Cmd::InsertEllipse },
    PaletteEntry { label: "Insert Diamond", shortcut: "", cmd: Cmd::InsertDiamond },
    PaletteEntry { label: "Insert Table", shortcut: "", cmd: Cmd::InsertTable },
    PaletteEntry { label: "Table: Add Row", shortcut: "", cmd: Cmd::AddTableRow },
    PaletteEntry { label: "Table: Add Column", shortcut: "", cmd: Cmd::AddTableCol },
    PaletteEntry { label: "Text: Toggle Bold", shortcut: "Ctrl+B", cmd: Cmd::RichTextBold },
    PaletteEntry { label: "Text: Toggle Italic", shortcut: "Ctrl+I", cmd: Cmd::RichTextItalic },
    PaletteEntry { label: "Text: Toggle Underline", shortcut: "Ctrl+U", cmd: Cmd::RichTextUnderline },
    PaletteEntry { label: "Text: Toggle Bullets", shortcut: "", cmd: Cmd::RichTextBullet },
    PaletteEntry { label: "Text: Larger Font", shortcut: "", cmd: Cmd::RichTextSizeUp },
    PaletteEntry { label: "Text: Smaller Font", shortcut: "", cmd: Cmd::RichTextSizeDown },
    PaletteEntry { label: "Undo", shortcut: "Ctrl+Z", cmd: Cmd::Undo },
    PaletteEntry { label: "Redo", shortcut: "Ctrl+Shift+Z", cmd: Cmd::Redo },
    PaletteEntry { label: "Show Undo History", shortcut: "", cmd: Cmd::ToggleHistory },
    PaletteEntry { label: "Keyboard Shortcuts", shortcut: "?", cmd: Cmd::ToggleShortcuts },
    PaletteEntry { label: "Copy", shortcut: "Ctrl+C", cmd: Cmd::Copy },
    PaletteEntry { label: "Paste", shortcut: "Ctrl+V", cmd: Cmd::Paste },
    PaletteEntry { label: "Format Painter: Copy Style", shortcut: "Ctrl+Shift+C", cmd: Cmd::CopyFormat },
    PaletteEntry { label: "Format Painter: Apply Style", shortcut: "Ctrl+Shift+V", cmd: Cmd::PasteFormat },
    PaletteEntry { label: "Duplicate", shortcut: "Ctrl+D", cmd: Cmd::Duplicate },
    PaletteEntry { label: "Delete Selected", shortcut: "Del", cmd: Cmd::DeleteSelected },
    PaletteEntry { label: "Select All", shortcut: "Ctrl+A", cmd: Cmd::SelectAll },
    PaletteEntry { label: "Find & Replace…", shortcut: "Ctrl+F", cmd: Cmd::ToggleFind },
    PaletteEntry { label: "Find Next Match", shortcut: "", cmd: Cmd::FindNext },
    PaletteEntry { label: "Find Previous Match", shortcut: "", cmd: Cmd::FindPrev },
    PaletteEntry { label: "Group Selected", shortcut: "Ctrl+G", cmd: Cmd::Group },
    PaletteEntry { label: "Ungroup", shortcut: "Ctrl+Shift+G", cmd: Cmd::Ungroup },
    PaletteEntry { label: "Bring to Front", shortcut: "", cmd: Cmd::BringToFront },
    PaletteEntry { label: "Send to Back", shortcut: "", cmd: Cmd::SendToBack },
    PaletteEntry { label: "Bring Forward", shortcut: "", cmd: Cmd::BringForward },
    PaletteEntry { label: "Send Backward", shortcut: "", cmd: Cmd::SendBackward },
    PaletteEntry { label: "Align Left", shortcut: "", cmd: Cmd::AlignLeft },
    PaletteEntry { label: "Align Center", shortcut: "", cmd: Cmd::AlignCenter },
    PaletteEntry { label: "Align Right", shortcut: "", cmd: Cmd::AlignRight },
    PaletteEntry { label: "Align Top", shortcut: "", cmd: Cmd::AlignTop },
    PaletteEntry { label: "Align Middle", shortcut: "", cmd: Cmd::AlignMiddle },
    PaletteEntry { label: "Align Bottom", shortcut: "", cmd: Cmd::AlignBottom },
    PaletteEntry { label: "Distribute Horizontally", shortcut: "", cmd: Cmd::DistributeH },
    PaletteEntry { label: "Distribute Vertically", shortcut: "", cmd: Cmd::DistributeV },
    PaletteEntry { label: "Match Width", shortcut: "", cmd: Cmd::MatchWidth },
    PaletteEntry { label: "Match Height", shortcut: "", cmd: Cmd::MatchHeight },
    PaletteEntry { label: "Match Size", shortcut: "", cmd: Cmd::MatchSize },
    PaletteEntry { label: "Layout: Top-Down", shortcut: "", cmd: Cmd::LayoutTopDown },
    PaletteEntry { label: "Layout: Left-Right", shortcut: "", cmd: Cmd::LayoutLeftRight },
    PaletteEntry { label: "Layout: Bottom-Up", shortcut: "", cmd: Cmd::LayoutBottomUp },
    PaletteEntry { label: "Layout: Right-Left", shortcut: "", cmd: Cmd::LayoutRightLeft },
    PaletteEntry { label: "Layout: Org Tree", shortcut: "", cmd: Cmd::LayoutOrgTree },
    PaletteEntry { label: "Layout: Network", shortcut: "", cmd: Cmd::LayoutNetwork },
    PaletteEntry { label: "Fit Page to Content", shortcut: "", cmd: Cmd::FitPageToContent },
    PaletteEntry { label: "Theme: Atrium Classic", shortcut: "", cmd: Cmd::ThemeAtriumClassic },
    PaletteEntry { label: "Theme: Nordic Slate", shortcut: "", cmd: Cmd::ThemeNordicSlate },
    PaletteEntry { label: "Theme: Terracotta Warm", shortcut: "", cmd: Cmd::ThemeTerracottaWarm },
    PaletteEntry { label: "Theme: Blueprint Technical", shortcut: "", cmd: Cmd::ThemeBlueprintTechnical },
    PaletteEntry { label: "Theme: Forest Editorial", shortcut: "", cmd: Cmd::ThemeForestEditorial },
    PaletteEntry { label: "Theme: High-Contrast Monochrome", shortcut: "", cmd: Cmd::ThemeHighContrastMono },
    PaletteEntry { label: "New from Template Gallery…", shortcut: "", cmd: Cmd::ToggleTemplates },
    PaletteEntry { label: "Template: System Architecture", shortcut: "", cmd: Cmd::NewTemplateSystemArch },
    PaletteEntry { label: "Template: Microservices Topology", shortcut: "", cmd: Cmd::NewTemplateMicroservices },
    PaletteEntry { label: "Template: Cross-Functional Process", shortcut: "", cmd: Cmd::NewTemplateBpmn },
    PaletteEntry { label: "Template: Engineering Org Chart", shortcut: "", cmd: Cmd::NewTemplateOrgChart },
    PaletteEntry { label: "Template: Database ER Schema", shortcut: "", cmd: Cmd::NewTemplateErSchema },
    PaletteEntry { label: "Template: Office Floor Plan", shortcut: "", cmd: Cmd::NewTemplateFloorPlan },
    PaletteEntry { label: "Template: Product Mind Map", shortcut: "", cmd: Cmd::NewTemplateMindMap },
    PaletteEntry { label: "Template: Project Timeline", shortcut: "", cmd: Cmd::NewTemplateTimeline },
    PaletteEntry { label: "Insert Cross-Functional Swimlane (Horizontal)", shortcut: "", cmd: Cmd::InsertSwimlaneHorizontal },
    PaletteEntry { label: "Insert Cross-Functional Swimlane (Vertical)", shortcut: "", cmd: Cmd::InsertSwimlaneVertical },
    PaletteEntry { label: "Add Swimlane to Pool", shortcut: "", cmd: Cmd::AddSwimlane },
    PaletteEntry { label: "Add Org Chart Subordinate", shortcut: "", cmd: Cmd::AddOrgSubordinate },
    PaletteEntry { label: "Insert Legend Card", shortcut: "", cmd: Cmd::InsertLegend },
    PaletteEntry { label: "Insert BOM Summary Table", shortcut: "", cmd: Cmd::InsertBomTable },
    PaletteEntry { label: "Insert Mind Map", shortcut: "", cmd: Cmd::InsertMindMap },
    PaletteEntry { label: "Mind Map: Add Child Topic", shortcut: "", cmd: Cmd::AddMindMapChild },
    PaletteEntry { label: "Mind Map: Add Sibling Topic", shortcut: "", cmd: Cmd::AddMindMapSibling },
    PaletteEntry { label: "Insert Project Timeline", shortcut: "", cmd: Cmd::InsertTimeline },
    PaletteEntry { label: "Timeline: Add Milestone", shortcut: "", cmd: Cmd::AddTimelineMilestone },
    PaletteEntry { label: "Compare with Baseline (Diff)", shortcut: "", cmd: Cmd::CompareWithBaseline },
    PaletteEntry { label: "Compare with File…", shortcut: "", cmd: Cmd::CompareWithFile },
    PaletteEntry { label: "Export Diff Markdown (.md)…", shortcut: "", cmd: Cmd::ExportDiffMarkdown },
    PaletteEntry { label: "Clear Diff Overlay", shortcut: "", cmd: Cmd::ClearDiff },
    PaletteEntry { label: "Add Review Comment", shortcut: "", cmd: Cmd::AddComment },
    PaletteEntry { label: "Toggle Comments Review Panel", shortcut: "", cmd: Cmd::ToggleComments },
    PaletteEntry { label: "Check Diagram", shortcut: "", cmd: Cmd::CheckDiagram },
    PaletteEntry { label: "Auto-Fix Off-Page Shapes", shortcut: "", cmd: Cmd::AutoFixOutOfBounds },
    PaletteEntry { label: "Add Horizontal Guide", shortcut: "", cmd: Cmd::AddHorizontalGuide },
    PaletteEntry { label: "Add Vertical Guide", shortcut: "", cmd: Cmd::AddVerticalGuide },
    PaletteEntry { label: "Clear Page Guides", shortcut: "", cmd: Cmd::ClearGuides },
    PaletteEntry { label: "Save Selection as Master", shortcut: "", cmd: Cmd::SaveSelectionAsMaster },
    PaletteEntry { label: "Update Master Style from Selection", shortcut: "", cmd: Cmd::PropagateMasterStyle },
    PaletteEntry { label: "Presentation Mode", shortcut: "F5", cmd: Cmd::TogglePresentation },
    PaletteEntry { label: "Zoom Fit Page", shortcut: "Ctrl+0", cmd: Cmd::ZoomFit },
    PaletteEntry { label: "Zoom 100%", shortcut: "Ctrl+1", cmd: Cmd::ZoomReset },
    PaletteEntry { label: "Zoom In", shortcut: "Ctrl++", cmd: Cmd::ZoomIn },
    PaletteEntry { label: "Zoom Out", shortcut: "Ctrl+-", cmd: Cmd::ZoomOut },
    PaletteEntry { label: "Toggle Snap Grid", shortcut: "", cmd: Cmd::ToggleGrid },
    PaletteEntry { label: "Toggle Snap to Grid", shortcut: "", cmd: Cmd::ToggleSnap },
    PaletteEntry { label: "Toggle Rulers", shortcut: "", cmd: Cmd::ToggleRulers },
    PaletteEntry { label: "Toggle Stencil Dock", shortcut: "", cmd: Cmd::ToggleDock },
    PaletteEntry { label: "Toggle Inspector", shortcut: "Ctrl+Alt+I", cmd: Cmd::ToggleInspector },
    PaletteEntry { label: "Toggle Mini-map", shortcut: "M", cmd: Cmd::ToggleMinimap },
    PaletteEntry { label: "Add New Page", shortcut: "", cmd: Cmd::AddPage },
    PaletteEntry { label: "Duplicate Page", shortcut: "", cmd: Cmd::DuplicatePage },
    PaletteEntry { label: "Delete Page", shortcut: "", cmd: Cmd::DeletePage },
    PaletteEntry { label: "Open File…", shortcut: "Ctrl+O", cmd: Cmd::Open },
    PaletteEntry { label: "Save", shortcut: "Ctrl+S", cmd: Cmd::Save },
    PaletteEntry { label: "Save As…", shortcut: "Ctrl+Shift+S", cmd: Cmd::SaveAs },
    PaletteEntry { label: "Export SVG…", shortcut: "", cmd: Cmd::ExportSvg },
    PaletteEntry { label: "Export PNG…", shortcut: "", cmd: Cmd::ExportPng },
    PaletteEntry { label: "Export PNG (150 DPI High-DPI)…", shortcut: "", cmd: Cmd::ExportPngHighDpi },
    PaletteEntry { label: "Export ODG (.odg)…", shortcut: "", cmd: Cmd::ExportOdg },
    PaletteEntry { label: "Export Mermaid (.mmd)…", shortcut: "", cmd: Cmd::ExportMermaid },
    PaletteEntry { label: "Export Graphviz DOT (.dot)…", shortcut: "", cmd: Cmd::ExportDot },
    PaletteEntry { label: "Export PlantUML (.puml)…", shortcut: "", cmd: Cmd::ExportPlantUml },
    PaletteEntry { label: "Export D2 (.d2)…", shortcut: "", cmd: Cmd::ExportD2 },
    PaletteEntry { label: "Export Document Stencil (.ostencil)…", shortcut: "", cmd: Cmd::ExportStencil },
    PaletteEntry { label: "Export Visio Stencil (.vssx)…", shortcut: "", cmd: Cmd::ExportVssx },
    PaletteEntry { label: "Export draw.io (.drawio)…", shortcut: "", cmd: Cmd::ExportDrawio },
    PaletteEntry { label: "Export Excalidraw (.excalidraw)…", shortcut: "", cmd: Cmd::ExportExcalidraw },
    PaletteEntry { label: "Import Shape Data (CSV)…", shortcut: "", cmd: Cmd::ImportShapeDataCsv },
    PaletteEntry { label: "Export Shape Data (CSV)…", shortcut: "", cmd: Cmd::ExportShapeDataCsv },
    PaletteEntry { label: "Export Shape Data (JSON)…", shortcut: "", cmd: Cmd::ExportShapeDataJson },
    PaletteEntry { label: "Print…", shortcut: "Ctrl+P", cmd: Cmd::Print },
];

fn category_for(cmd: Cmd) -> &'static str {
    match cmd {
        Cmd::ToolSelect
        | Cmd::ToolConnectorOrtho
        | Cmd::ToolConnectorStraight
        | Cmd::ToolConnectorCurved
        | Cmd::ToolPen
        | Cmd::ToggleVertexEdit
        | Cmd::ToolDimension
        | Cmd::ToolText
        | Cmd::ToolPan => "Tools",
        Cmd::InsertRect
        | Cmd::InsertRoundRect
        | Cmd::InsertEllipse
        | Cmd::InsertDiamond
        | Cmd::InsertTable
        | Cmd::AddTableRow
        | Cmd::AddTableCol => "Insert",
        Cmd::RichTextBold
        | Cmd::RichTextItalic
        | Cmd::RichTextUnderline
        | Cmd::RichTextBullet
        | Cmd::RichTextSizeUp
        | Cmd::RichTextSizeDown => "Text",
        Cmd::BoolUnion
        | Cmd::BoolSubtract
        | Cmd::BoolIntersect
        | Cmd::BoolExclude
        | Cmd::BoolFragment
        | Cmd::Group
        | Cmd::Ungroup
        | Cmd::BringToFront
        | Cmd::SendToBack
        | Cmd::BringForward
        | Cmd::SendBackward
        | Cmd::AlignLeft
        | Cmd::AlignCenter
        | Cmd::AlignRight
        | Cmd::AlignTop
        | Cmd::AlignMiddle
        | Cmd::AlignBottom
        | Cmd::DistributeH
        | Cmd::DistributeV
        | Cmd::MatchWidth
        | Cmd::MatchHeight
        | Cmd::MatchSize => "Arrange",
        Cmd::LayoutTopDown
        | Cmd::LayoutLeftRight
        | Cmd::LayoutBottomUp
        | Cmd::LayoutRightLeft
        | Cmd::LayoutOrgTree
        | Cmd::LayoutNetwork
        | Cmd::FitPageToContent => "Layout",
        Cmd::ThemeAtriumClassic
        | Cmd::ThemeNordicSlate
        | Cmd::ThemeTerracottaWarm
        | Cmd::ThemeBlueprintTechnical
        | Cmd::ThemeForestEditorial
        | Cmd::ThemeHighContrastMono => "Theme",
        Cmd::ToggleTemplates
        | Cmd::NewTemplateSystemArch
        | Cmd::NewTemplateMicroservices
        | Cmd::NewTemplateBpmn
        | Cmd::NewTemplateOrgChart
        | Cmd::NewTemplateErSchema
        | Cmd::NewTemplateFloorPlan
        | Cmd::NewTemplateMindMap
        | Cmd::NewTemplateTimeline => "Templates",
        Cmd::InsertSwimlaneHorizontal
        | Cmd::InsertSwimlaneVertical
        | Cmd::AddSwimlane
        | Cmd::AddOrgSubordinate
        | Cmd::InsertLegend
        | Cmd::InsertBomTable
        | Cmd::InsertMindMap
        | Cmd::AddMindMapChild
        | Cmd::AddMindMapSibling
        | Cmd::InsertTimeline
        | Cmd::AddTimelineMilestone => "Builders",
        Cmd::CompareWithBaseline
        | Cmd::CompareWithFile
        | Cmd::ExportDiffMarkdown
        | Cmd::ClearDiff
        | Cmd::AddComment
        | Cmd::ToggleComments
        | Cmd::CheckDiagram
        | Cmd::AutoFixOutOfBounds => "Review",
        Cmd::AddHorizontalGuide
        | Cmd::AddVerticalGuide
        | Cmd::ClearGuides
        | Cmd::ZoomIn
        | Cmd::ZoomOut
        | Cmd::ZoomReset
        | Cmd::ZoomFit
        | Cmd::ToggleGrid
        | Cmd::ToggleSnap
        | Cmd::ToggleRulers
        | Cmd::ToggleDock
        | Cmd::ToggleInspector
        | Cmd::ToggleMinimap
        | Cmd::TogglePresentation => "View",
        Cmd::AddPage | Cmd::DuplicatePage | Cmd::DeletePage => "Pages",
        Cmd::ExportSvg
        | Cmd::ExportPng
        | Cmd::ExportPngHighDpi
        | Cmd::ExportOdg
        | Cmd::ExportPdf
        | Cmd::ExportMermaid
        | Cmd::ExportDot
        | Cmd::ExportPlantUml
        | Cmd::ExportD2
        | Cmd::ExportStencil
        | Cmd::ExportVssx
        | Cmd::ExportDrawio
        | Cmd::ExportExcalidraw
        | Cmd::ImportShapeDataCsv
        | Cmd::ExportShapeDataCsv
        | Cmd::ExportShapeDataJson => "Export",
        Cmd::Open | Cmd::Save | Cmd::SaveAs | Cmd::Print => "File",
        _ => "Edit",
    }
}

/// Shared static slice of `officina_chrome::PaletteEntry<Cmd>` entries mirroring
/// every command in [`ENTRIES`].
pub fn chrome_entries() -> &'static [ChromePaletteEntry<Cmd>] {
    static CACHE: OnceLock<Vec<ChromePaletteEntry<Cmd>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        ENTRIES
            .iter()
            .map(|e| {
                ChromePaletteEntry::new(e.label, e.cmd)
                    .category(category_for(e.cmd))
                    .shortcut(e.shortcut)
            })
            .collect()
    })
}

/// State of the Command Palette overlay (wraps `officina_chrome::CommandPaletteState`
/// while preserving `open` / `query` / `selected` fields for existing callers).
#[derive(Clone)]
pub struct PaletteState {
    pub open: bool,
    pub query: Mutable<TextEdit>,
    pub selected: usize,
    pub chrome: CommandPaletteState,
}

impl PaletteState {
    pub fn new(query: Mutable<TextEdit>) -> Self {
        let chrome = CommandPaletteState {
            open: Mutable::new(false),
            query: query.clone(),
            selected: Mutable::new(0),
        };
        PaletteState {
            open: false,
            query,
            selected: 0,
            chrome,
        }
    }

    pub fn with_dirty(dirty: Arc<AtomicBool>) -> Self {
        let chrome = CommandPaletteState::with_dirty(dirty);
        let query = chrome.query.clone();
        PaletteState {
            open: false,
            query,
            selected: 0,
            chrome,
        }
    }

    pub fn open(&mut self) {
        self.chrome.open();
        self.open = true;
        self.selected = 0;
    }

    pub fn close(&mut self) {
        self.chrome.close();
        self.open = false;
    }

    /// Returns all entries matching `query` via case-insensitive fuzzy matching.
    pub fn matches(&self) -> Vec<PaletteEntry> {
        let q = self.query.get_cloned().text().trim().to_ascii_lowercase();
        if q.is_empty() {
            return ENTRIES.to_vec();
        }
        let mut scored: Vec<(usize, usize, PaletteEntry)> = ENTRIES
            .iter()
            .enumerate()
            .filter_map(|(idx, &e)| {
                chrome_fuzzy_score(&e.label.to_ascii_lowercase(), &q).map(|s| (s, idx, e))
            })
            .collect();
        scored.sort_by_key(|(score, idx, _)| (*score, *idx));
        scored.into_iter().map(|(_, _, e)| e).collect()
    }

    /// Handles navigation/execution keys while palette is open.
    /// Returns `Some(Some(cmd))` to run a command, `Some(None)` if handled without closing/running, or `None` if closed.
    pub fn handle_key(&mut self, ev: &Event) -> Option<Option<Cmd>> {
        self.chrome.open.set(self.open);
        self.chrome.selected.set(self.selected);
        let res = self.chrome.handle_key(ev, chrome_entries());
        self.open = self.chrome.is_open();
        self.selected = self.chrome.selected.get();
        res
    }
}

/// Renders the Command Palette as a centered top-level overlay using
/// `officina_chrome::CommandPalette`.
pub fn render_palette(
    ctx: &mut Ctx,
    win_w: f32,
    win_h: f32,
    state: &PaletteState,
    on_pick: impl Fn(Cmd) + Clone + Send + Sync + 'static,
    on_close: impl Fn() + Clone + Send + Sync + 'static,
) {
    if !state.open {
        return;
    }
    state.chrome.open.set(true);
    CommandPalette::new(state.chrome.clone(), chrome_entries(), win_w, win_h, move |cmd| {
        on_pick(cmd);
    })
    .on_close(move || on_close())
    .render(ctx);
}
