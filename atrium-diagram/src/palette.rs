//! Fuzzy-searchable **Command Palette** (`Cmd+K` / `Ctrl+K`)
//! (`docs/spec/officina-diagram.md` §6.4).

use pergola::event::{Event, Key};
use pergola::geom::Rect;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{Button, TextField};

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
    PaletteEntry { label: "Toggle Stencil Dock", shortcut: "", cmd: Cmd::ToggleDock },
    PaletteEntry { label: "Toggle Inspector", shortcut: "", cmd: Cmd::ToggleInspector },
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

/// State of the Command Palette overlay.
#[derive(Clone)]
pub struct PaletteState {
    pub open: bool,
    pub query: Mutable<TextEdit>,
    pub selected: usize,
}

impl PaletteState {
    pub fn new(query: Mutable<TextEdit>) -> Self {
        PaletteState {
            open: false,
            query,
            selected: 0,
        }
    }

    pub fn open(&mut self) {
        self.open = true;
        self.selected = 0;
        self.query.set(TextEdit::new(""));
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Returns all entries matching `query` via case-insensitive subsequence fuzzy matching.
    pub fn matches(&self) -> Vec<PaletteEntry> {
        let q = self.query.get_cloned().text().trim().to_ascii_lowercase();
        if q.is_empty() {
            return ENTRIES.to_vec();
        }
        let mut scored: Vec<(usize, PaletteEntry)> = ENTRIES
            .iter()
            .filter_map(|&e| fuzzy_score(&e.label.to_ascii_lowercase(), &q).map(|s| (s, e)))
            .collect();
        scored.sort_by_key(|(score, _)| *score);
        scored.into_iter().map(|(_, e)| e).collect()
    }

    /// Handles navigation/execution keys while palette is open.
    /// Returns `Some(Some(cmd))` to run a command, `Some(None)` if handled without closing/running, or `None` if closed.
    pub fn handle_key(&mut self, ev: &Event) -> Option<Option<Cmd>> {
        let Event::Key { kind, key, .. } = ev else {
            return None;
        };
        if !kind.pressed() {
            return None;
        }
        let items = self.matches();
        match key {
            Key::Escape => {
                self.close();
                Some(None)
            }
            Key::Down => {
                if !items.is_empty() {
                    self.selected = (self.selected + 1) % items.len();
                }
                Some(None)
            }
            Key::Up => {
                if !items.is_empty() {
                    self.selected = if self.selected == 0 {
                        items.len() - 1
                    } else {
                        self.selected - 1
                    };
                }
                Some(None)
            }
            Key::Enter => {
                let chosen = items.get(self.selected).or_else(|| items.first()).map(|e| e.cmd);
                self.close();
                Some(chosen)
            }
            _ => None,
        }
    }
}

/// Simple deterministic fuzzy matcher: prefers prefix matches, then substring, then ordered subsequence.
fn fuzzy_score(haystack: &str, needle: &str) -> Option<usize> {
    if haystack.starts_with(needle) {
        return Some(0);
    }
    if let Some(pos) = haystack.find(needle) {
        return Some(10 + pos);
    }
    let mut hi = haystack.chars();
    let mut gaps = 0usize;
    for nc in needle.chars() {
        let mut found = false;
        for hc in hi.by_ref() {
            if hc == nc {
                found = true;
                break;
            }
            gaps += 1;
        }
        if !found {
            return None;
        }
    }
    Some(100 + gaps)
}

/// Renders the Command Palette as a centered top-level overlay.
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
    let t = ctx.theme;
    let w = 440.0_f32.min((win_w - 40.0).max(260.0));
    let matches = state.matches();
    let shown = matches.len().min(8);
    let h = 60.0 + (shown as f32 * 32.0).max(32.0);
    let x = ((win_w - w) * 0.5).max(16.0);
    let y = (win_h * 0.14).max(52.0);

    let panel = Rect::new(x, y, w, h);
    let query = state.query.clone();
    let sel = state.selected;

    ctx.overlay(move |ctx| {
        // Scrim background (click dismisses).
        let scrim = ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, win_w, win_h),
            fill: pergola::Color::rgba(0.0, 0.0, 0.0, 0.25),
            radius: 0.0,
        });
        let close_cb = on_close.clone();
        ctx.on_click(scrim, move || close_cb());

        // Elevated modal body.
        ctx.add(Node::Rect {
            rect: panel,
            fill: t.border_default(),
            radius: radius::MD,
        });
        ctx.add(Node::Rect {
            rect: Rect::new(panel.x() + 1.0, panel.y() + 1.0, panel.w() - 2.0, panel.h() - 2.0),
            fill: t.bg_elevated(),
            radius: radius::MD,
        });

        let pad = 10.0;
        let iw = panel.w() - pad * 2.0;
        let on_submit_pick = on_pick.clone();
        let first_cmd = matches.get(sel).or_else(|| matches.first()).map(|e| e.cmd);
        TextField::new(query)
            .placeholder("Type a command… (Enter to run, Esc to close)")
            .autofocus(true)
            .at(panel.x() + pad, panel.y() + pad)
            .width(iw)
            .on_submit(move |_| {
                if let Some(cmd) = first_cmd {
                    on_submit_pick(cmd);
                }
            })
            .render(ctx);

        let mut ry = panel.y() + 50.0;
        if matches.is_empty() {
            ctx.add(Node::Text {
                rect: Rect::new(panel.x() + pad, ry + 4.0, iw, 20.0),
                content: "No matching commands".into(),
                style: TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Regular,
                    color: t.text_secondary(),
                },
            });
        } else {
            for (i, entry) in matches.iter().take(8).enumerate() {
                let pick = on_pick.clone();
                let cmd = entry.cmd;
                let lbl = if entry.shortcut.is_empty() {
                    entry.label.to_string()
                } else {
                    format!("{}  [{}]", entry.label, entry.shortcut)
                };
                let btn = if i == sel {
                    Button::primary(lbl)
                } else {
                    Button::ghost(lbl)
                };
                btn.at(panel.x() + pad, ry)
                    .width(iw)
                    .on_click(move || pick(cmd))
                    .render(ctx);
                ry += 32.0;
            }
        }
    });
}
