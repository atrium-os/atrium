//! Top-level Pergola `DiagramApp` view, toolbar, keyboard shortcuts,
//! alignment/distribution/group/z-order actions, Import Notes banner, and
//! Monstrator hyperlink dispatch (`docs/spec/officina-diagram.md` §6.4, §7.2).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use officina_chrome::{
    CommandPaletteState, StatusToggle, ZoomAction, ZoomState, ZoomStatusBar, RIBBON_EXPANDED_H,
    STATUS_BAR_H,
};
use officina_diagram::boolean::BoolOp;
use officina_diagram::diff::{
    diff_diagrams, diff_summary_markdown, page_diff_highlights, ChangeKind, DiagramDiff,
};
use officina_diagram::hyperlinks::{resolve_hyperlink, HyperlinkTarget};
use officina_diagram::layout::{
    AlignMode, DistributeAxis, LayoutAlgorithm, LayoutDir, LayoutOptions, MatchSizeMode,
};
use officina_diagram::model::{
    CharStyle, Color as ModelColor, Diagram, Fill, GuideAxis, Shadow, ShapeId, Stencil, Stroke,
};
use officina_diagram::ops::{
    duplicate_selection_ops, group_shapes_ops, reorder_op, ungroup_shape_ops, DiagramOp,
    ZOrderAction,
};
use officina_diagram::richtext::RichTextPatch;
use officina_diagram::routing::{LineRouteExt, RouteStyle};
use officina_diagram::swimlanes::SwimlaneOrientation;
use officina_diagram::table::find_table_for_shape;
use officina_diagram::templates::{builtin_templates, instantiate_template};
use officina_diagram::validate::{validate_diagram, RuleSet, ValidationIssue};
use officina_text::layout::{FixedFonts, Fonts, PinnedFonts};
use pergola::event::{Event, Key, Modifiers};
use pergola::geom::{Point, Rect};
use pergola::interaction::ScrollKind;
use pergola::node::{Node, TextStyle};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, type_size, Weight};
use pergola::view::{Ctx, View};
use pergola::widgets::{phosphor, Button, TextField};

use crate::canvas::{CanvasOutcome, CanvasState, QuickShapeKind, Tool};
use crate::clipboard;
use crate::doc::Doc;
use crate::find::{self, FindAction, FindMatch, FindState};
use crate::frame::FrameEdit;
use crate::inspector::{self, InspectorAction, InspectorState, INSPECTOR_W};
use crate::palette::{self, PaletteState};
use crate::render::{
    compute_minimap_layout, render_display_list_cached, render_minimap, render_overlays,
    render_page_paper, render_rulers, render_snap_grid, shape_center_in, DisplayListCache,
    RenderStats, RULER_SIZE,
};
use crate::ribbon::{self, DiagramRibbonState, RibbonDispatch, RibbonSnapshot};
use crate::stencil_dock::{self, DockAction, DockTab, DockUiState, DOCK_W, MY_MASTERS_PACK};

pub const PICKER_SLOT: u64 = 1;
pub const TOOLBAR_H: f32 = RIBBON_EXPANDED_H;
pub const BANNER_H: f32 = 28.0;
pub const STATUS_H: f32 = STATUS_BAR_H;

static NEXT_DOC_KEY: AtomicU64 = AtomicU64::new(1);

/// Commands queued from UI controls, keyboard shortcuts, or the Command Palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    // I/O commands handled by the binary event loop.
    Open,
    Save,
    SaveAs,
    ExportSvg,
    ExportPng,
    ExportPngHighDpi,
    ExportOdg,
    ExportPdf,
    ExportMermaid,
    ExportDot,
    ExportPlantUml,
    ExportD2,
    ExportStencil,
    ExportVssx,
    ExportDrawio,
    ExportExcalidraw,
    CompareWithFile,
    ExportDiffMarkdown,
    ImportShapeDataCsv,
    ExportShapeDataCsv,
    ExportShapeDataJson,
    Print,
    LoadStencil,
    InsertPicture,
    PasswordDone,
    PasswordClose,
    CloseSave,
    CloseDiscard,
    CloseCancel,

    // In-process editing & view commands handled directly by `DiagramApp`.
    Undo,
    Redo,
    Copy,
    Cut,
    Paste,
    Duplicate,
    DeleteSelected,
    SelectAll,
    ToolSelect,
    ToolConnectorOrtho,
    ToolConnectorStraight,
    ToolConnectorCurved,
    ToolText,
    ToolPan,
    ToolPen,
    ToggleVertexEdit,
    ToolDimension,
    BoolUnion,
    BoolSubtract,
    BoolIntersect,
    BoolExclude,
    BoolFragment,
    InsertRect,
    InsertRoundRect,
    InsertEllipse,
    InsertDiamond,
    Group,
    Ungroup,
    BringToFront,
    SendToBack,
    BringForward,
    SendBackward,
    AlignLeft,
    AlignCenter,
    AlignRight,
    AlignTop,
    AlignMiddle,
    AlignBottom,
    DistributeH,
    DistributeV,
    MatchWidth,
    MatchHeight,
    MatchSize,
    LayoutTopDown,
    LayoutLeftRight,
    LayoutBottomUp,
    LayoutRightLeft,
    LayoutOrgTree,
    LayoutNetwork,
    FitPageToContent,
    ThemeAtriumClassic,
    ThemeNordicSlate,
    ThemeTerracottaWarm,
    ThemeBlueprintTechnical,
    ThemeForestEditorial,
    ThemeHighContrastMono,
    ToggleTemplates,
    NewTemplateSystemArch,
    NewTemplateMicroservices,
    NewTemplateBpmn,
    NewTemplateOrgChart,
    NewTemplateErSchema,
    NewTemplateFloorPlan,
    NewTemplateMindMap,
    NewTemplateTimeline,
    InsertSwimlaneHorizontal,
    InsertSwimlaneVertical,
    AddSwimlane,
    AddOrgSubordinate,
    InsertLegend,
    InsertBomTable,
    InsertMindMap,
    AddMindMapChild,
    AddMindMapSibling,
    InsertTimeline,
    AddTimelineMilestone,
    InsertTable,
    AddTableRow,
    AddTableCol,
    RichTextBold,
    RichTextItalic,
    RichTextUnderline,
    RichTextBullet,
    RichTextSizeUp,
    RichTextSizeDown,
    ToggleHistory,
    ToggleShortcuts,
    CompareWithBaseline,
    ClearDiff,
    AddComment,
    ToggleComments,
    CheckDiagram,
    AutoFixOutOfBounds,
    AddHorizontalGuide,
    AddVerticalGuide,
    ClearGuides,
    SaveSelectionAsMaster,
    PropagateMasterStyle,
    TogglePresentation,
    PresentationNext,
    PresentationPrev,
    ExitPresentation,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ZoomFit,
    ToggleGrid,
    ToggleSnap,
    ToggleRulers,
    ToggleDock,
    ToggleInspector,
    TogglePalette,
    ToggleFind,
    FindNext,
    FindPrev,
    CopyFormat,
    PasteFormat,
    FormatPainter,
    ToggleMinimap,
    AddPage,
    DuplicatePage,
    DeletePage,
    ExitGroupEdit,
    DismissNotes,
}

/// Visual + base character style captured by Format Painter (`Cmd+Shift+C`).
#[derive(Debug, Clone, PartialEq)]
pub struct CopiedFormat {
    pub fill: Option<Fill>,
    pub stroke: Option<Stroke>,
    pub shadow: Option<Shadow>,
    pub opacity: Option<f32>,
    pub text_bkgnd: Option<ModelColor>,
    pub base_char_style: Option<CharStyle>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ui {
    pub asking: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasswordBar {
    pub open: bool,
    pub prompt: String,
    pub setting: bool,
}

enum UiAction {
    Cmd(Cmd),
    Dock(DockAction),
    Inspector(InspectorAction),
    Ribbon(RibbonDispatch),
    Zoom(ZoomAction),
    CloseInspector,
    Find(FindAction),
    JumpToIssue(usize),
    CloseValidation,
    JumpToDiff(usize),
    CloseDiff,
    ClosePalette,
    CloseHistory,
    CloseShortcuts,
}

/// Pergola `View` for Atrium Diagram.
#[derive(Clone)]
pub struct DiagramApp {
    pub doc: Rc<RefCell<Doc>>,
    pub canvas: Rc<RefCell<CanvasState>>,
    pub ui: Mutable<Ui>,
    pub rev: Mutable<u64>,
    pub dirty_flag: Arc<AtomicBool>,
    io_cmds: Arc<Mutex<Vec<Cmd>>>,
    ui_actions: Arc<Mutex<Vec<UiAction>>>,
    pub size: Rc<Cell<(f32, f32)>>,
    pub scale: Rc<Cell<f64>>,
    pub dock_open: Rc<Cell<bool>>,
    pub inspector_open: Rc<Cell<bool>>,
    pub rulers_open: Rc<Cell<bool>>,
    pub minimap_open: Rc<Cell<bool>>,
    pub ribbon_state: DiagramRibbonState,
    pub dock_ui: DockUiState,
    pub zoom_state: ZoomState,
    pub templates_open: Rc<Cell<bool>>,
    pub comments_open: Rc<Cell<bool>>,
    pub validation_open: Rc<Cell<bool>>,
    pub validation_issues: Rc<RefCell<Vec<ValidationIssue>>>,
    pub diff_open: Rc<Cell<bool>>,
    pub active_diff: Rc<RefCell<Option<DiagramDiff>>>,
    pub diff_source_label: Rc<RefCell<String>>,
    pub history_open: Rc<Cell<bool>>,
    pub shortcuts_open: Rc<Cell<bool>>,
    pub presentation_mode: Rc<Cell<bool>>,
    replaced_doc: Rc<RefCell<Option<Doc>>>,
    pub dock_tab: Rc<Cell<DockTab>>,
    pub active_pack: Rc<Cell<usize>>,
    pub shapesheet_open: Rc<Cell<bool>>,
    pub inspector_state: Rc<RefCell<InspectorState>>,
    pub find: Rc<RefCell<FindState>>,
    pub copied_format: Rc<RefCell<Option<CopiedFormat>>>,
    pub format_painter_armed: Rc<Cell<bool>>,
    pub renaming_page: Rc<Cell<Option<usize>>>,
    pub page_rename_text: Mutable<TextEdit>,
    pub renaming_layer: Rc<Cell<Option<u32>>>,
    pub layer_rename_text: Mutable<TextEdit>,
    pub notes_dismissed: Rc<Cell<bool>>,
    pub stencils: Rc<RefCell<Vec<Stencil>>>,
    pub stencil_search: Mutable<TextEdit>,
    pub palette: Rc<RefCell<PaletteState>>,
    pub password: Mutable<PasswordBar>,
    pub password_text: Mutable<TextEdit>,
    pub closing: Mutable<bool>,
    pub display_cache: Rc<RefCell<DisplayListCache>>,
    pub last_stats: Rc<Cell<RenderStats>>,
    fonts: Rc<dyn Fonts>,
    doc_key: Rc<Cell<u64>>,
    last_mods: Rc<Cell<Modifiers>>,
}

impl DiagramApp {
    pub fn new(
        doc: Doc,
        dirty: Arc<AtomicBool>,
        size: (f32, f32),
    ) -> Self {
        let fonts: Rc<dyn Fonts> = match PinnedFonts::new() {
            Ok(f) => Rc::new(f),
            Err(_) => Rc::new(FixedFonts),
        };
        let mut packs = stencil_dock::all_builtin_stencils();
        packs.extend(crate::doc::load_custom_stencils());

        let mut canvas = CanvasState::default();
        let canvas_rect = compute_canvas_viewport(
            size,
            RIBBON_EXPANDED_H,
            true,
            false,
            false,
            !doc.notes.is_empty(),
        );
        canvas.camera.viewport = canvas_rect;
        if let Some(p) = doc.current_page() {
            canvas.camera.fit_page(p.width_in, p.height_in);
        }

        let ui = Mutable::with_dirty(Ui::default(), dirty.clone());
        let rev = Mutable::with_dirty(0u64, dirty.clone());
        let stencil_search = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let palette_state = PaletteState::with_dirty(dirty.clone());
        let ribbon_state = DiagramRibbonState::with_dirty(dirty.clone());
        let dock_ui = DockUiState::with_dirty(dirty.clone());
        let zoom_state = ZoomState::with_dirty(canvas.camera.zoom, dirty.clone());
        let password = Mutable::with_dirty(PasswordBar::default(), dirty.clone());
        let password_text = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let page_rename_text = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let layer_rename_text = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let inspector_state = InspectorState::new(dirty.clone());
        let find_state = FindState::new(dirty.clone());
        let closing = Mutable::with_dirty(false, dirty.clone());

        DiagramApp {
            doc: Rc::new(RefCell::new(doc)),
            canvas: Rc::new(RefCell::new(canvas)),
            ui,
            rev,
            dirty_flag: dirty,
            io_cmds: Arc::new(Mutex::new(Vec::new())),
            ui_actions: Arc::new(Mutex::new(Vec::new())),
            size: Rc::new(Cell::new(size)),
            scale: Rc::new(Cell::new(1.0)),
            dock_open: Rc::new(Cell::new(true)),
            inspector_open: Rc::new(Cell::new(false)),
            rulers_open: Rc::new(Cell::new(false)),
            minimap_open: Rc::new(Cell::new(true)),
            ribbon_state,
            dock_ui,
            zoom_state,
            templates_open: Rc::new(Cell::new(false)),
            comments_open: Rc::new(Cell::new(false)),
            validation_open: Rc::new(Cell::new(false)),
            validation_issues: Rc::new(RefCell::new(Vec::new())),
            diff_open: Rc::new(Cell::new(false)),
            active_diff: Rc::new(RefCell::new(None)),
            diff_source_label: Rc::new(RefCell::new(String::new())),
            history_open: Rc::new(Cell::new(false)),
            shortcuts_open: Rc::new(Cell::new(false)),
            presentation_mode: Rc::new(Cell::new(false)),
            replaced_doc: Rc::new(RefCell::new(None)),
            dock_tab: Rc::new(Cell::new(DockTab::Stencils)),
            active_pack: Rc::new(Cell::new(0)),
            shapesheet_open: Rc::new(Cell::new(false)),
            inspector_state: Rc::new(RefCell::new(inspector_state)),
            find: Rc::new(RefCell::new(find_state)),
            copied_format: Rc::new(RefCell::new(None)),
            format_painter_armed: Rc::new(Cell::new(false)),
            renaming_page: Rc::new(Cell::new(None)),
            page_rename_text,
            renaming_layer: Rc::new(Cell::new(None)),
            layer_rename_text,
            notes_dismissed: Rc::new(Cell::new(false)),
            stencils: Rc::new(RefCell::new(packs)),
            stencil_search,
            palette: Rc::new(RefCell::new(palette_state)),
            password,
            password_text,
            closing,
            display_cache: Rc::new(RefCell::new(DisplayListCache::default())),
            last_stats: Rc::new(Cell::new(RenderStats::default())),
            fonts,
            doc_key: Rc::new(Cell::new(NEXT_DOC_KEY.fetch_add(1, Ordering::Relaxed))),
            last_mods: Rc::new(Cell::new(Modifiers::default())),
        }
    }

    pub fn fonts(&self) -> &dyn Fonts {
        self.fonts.as_ref()
    }

    pub fn doc_key(&self) -> u64 {
        self.doc_key.get()
    }

    pub fn changed(&self) {
        self.rev.set(self.rev.get().wrapping_add(1));
        self.dirty_flag.store(true, Ordering::Release);
    }

    /// Replaces the open document (e.g. after File -> Open or recovery) and returns the old one.
    pub fn replace(&self, next: Doc) -> Doc {
        let old_key = self.doc_key.get();
        crate::decode::clear_doc_cache(old_key);
        self.doc_key.set(NEXT_DOC_KEY.fetch_add(1, Ordering::Relaxed));
        self.display_cache.borrow_mut().invalidate();
        self.renaming_page.set(None);
        self.renaming_layer.set(None);
        self.inspector_state.borrow_mut().clear_edits();
        self.find.borrow_mut().close();
        self.templates_open.set(false);
        self.diff_open.set(false);
        self.history_open.set(false);
        self.shortcuts_open.set(false);
        *self.active_diff.borrow_mut() = None;
        self.diff_source_label.borrow_mut().clear();
        self.format_painter_armed.set(false);
        self.notes_dismissed.set(false);
        let old = std::mem::replace(&mut *self.doc.borrow_mut(), next);
        {
            let mut cv = self.canvas.borrow_mut();
            cv.selected.clear();
            cv.editing_group = None;
            cv.text_edit = None;
            cv.active_vertex = None;
            if cv.tool == Tool::VertexEdit {
                cv.tool = Tool::Select;
            }
            if let Some(p) = self.doc.borrow().current_page() {
                cv.camera.fit_page(p.width_in, p.height_in);
            }
        }
        self.changed();
        old
    }

    /// Adds a loaded custom stencil pack to the dock and persists it in persona storage.
    pub fn add_custom_stencil(&self, stencil: Stencil) {
        let name = stencil.name.clone();
        let _ = crate::doc::save_custom_stencil(&stencil);
        let idx = {
            let mut st = self.stencils.borrow_mut();
            st.push(stencil);
            st.len().saturating_sub(1)
        };
        self.active_pack.set(idx);
        self.dock_tab.set(DockTab::Stencils);
        self.doc.borrow_mut().status = format!("Loaded stencil “{name}”.");
        self.changed();
    }

    /// Pops pending I/O commands queued for the desktop binary event loop.
    pub fn take_cmds(&self) -> Vec<Cmd> {
        let mut guard = self.io_cmds.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    pub fn ask_password(&self, prompt: &str, setting: bool) {
        self.password.set(PasswordBar {
            open: true,
            prompt: prompt.into(),
            setting,
        });
        self.password_text.set(TextEdit::new(""));
        self.changed();
    }

    pub fn take_password(&self) -> (PasswordBar, String) {
        let bar = self.password.get_cloned();
        let text = self.password_text.get_cloned().text().to_string();
        self.password.set(PasswordBar::default());
        self.password_text.set(TextEdit::new(""));
        self.changed();
        (bar, text)
    }

    /// Drains any button/widget actions queued since the previous render pass.
    pub fn drain_actions(&self) {
        let actions: Vec<UiAction> = {
            let mut g = self.ui_actions.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *g)
        };
        for act in actions {
            match act {
                UiAction::Cmd(c) => self.run_cmd(c),
                UiAction::Dock(da) => self.run_dock_action(da),
                UiAction::Inspector(ia) => self.run_inspector_action(ia),
                UiAction::Ribbon(rd) => match rd {
                    RibbonDispatch::Cmd(c) => self.run_cmd(c),
                    RibbonDispatch::Inspector(ia) => self.run_inspector_action(ia),
                    RibbonDispatch::InsertTableSized { rows, cols } => {
                        let _ = self.insert_table_sized(rows, cols);
                    }
                    RibbonDispatch::SetPageSize { width_in, height_in } => {
                        self.set_page_size(width_in, height_in);
                    }
                },
                UiAction::Zoom(za) => match za {
                    ZoomAction::SetZoom(z) => self.set_zoom(z),
                    ZoomAction::ZoomIn => self.run_cmd(Cmd::ZoomIn),
                    ZoomAction::ZoomOut => self.run_cmd(Cmd::ZoomOut),
                    ZoomAction::FitPage => self.run_cmd(Cmd::ZoomFit),
                    ZoomAction::FitWidth => {
                        if let Some(p) = self.doc.borrow().current_page() {
                            let vw = (self.canvas.borrow().camera.viewport.w() as f64 - 48.0).max(64.0);
                            let pw = (p.width_in * 96.0).max(1.0);
                            self.set_zoom((vw / pw).clamp(0.10, 8.0));
                        }
                    }
                },
                UiAction::CloseInspector => {
                    self.inspector_open.set(false);
                    self.changed();
                }
                UiAction::Find(fa) => self.run_find_action(fa),
                UiAction::JumpToIssue(idx) => {
                    let _ = self.jump_to_validation_issue(idx);
                }
                UiAction::CloseValidation => {
                    self.validation_open.set(false);
                    self.changed();
                }
                UiAction::JumpToDiff(idx) => {
                    let _ = self.jump_to_diff_entry(idx);
                }
                UiAction::CloseDiff => {
                    self.diff_open.set(false);
                    self.changed();
                }
                UiAction::ClosePalette => {
                    self.palette.borrow_mut().close();
                    self.changed();
                }
                UiAction::CloseHistory => {
                    self.history_open.set(false);
                    self.changed();
                }
                UiAction::CloseShortcuts => {
                    self.shortcuts_open.set(false);
                    self.changed();
                }
            }
        }
    }

    /// Executes a command immediately (or queues it for the binary loop if I/O).
    pub fn run_cmd(&self, cmd: Cmd) {
        match cmd {
            Cmd::Open
            | Cmd::Save
            | Cmd::SaveAs
            | Cmd::ExportSvg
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
            | Cmd::CompareWithFile
            | Cmd::ExportDiffMarkdown
            | Cmd::ImportShapeDataCsv
            | Cmd::ExportShapeDataCsv
            | Cmd::ExportShapeDataJson
            | Cmd::Print
            | Cmd::LoadStencil
            | Cmd::InsertPicture
            | Cmd::PasswordDone
            | Cmd::PasswordClose
            | Cmd::CloseSave
            | Cmd::CloseDiscard => {
                self.io_cmds
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(cmd);
                self.changed();
            }
            Cmd::CloseCancel => {
                self.closing.set(false);
                self.changed();
            }
            Cmd::Undo => {
                if self.doc.borrow_mut().undo() {
                    self.prune_selection_after_history();
                    self.changed();
                }
            }
            Cmd::Redo => {
                if self.doc.borrow_mut().redo() {
                    self.prune_selection_after_history();
                    self.changed();
                }
            }
            Cmd::Copy => {
                let sel = self.canvas.borrow().selected.clone();
                let mut doc = self.doc.borrow_mut();
                if let Err(msg) = clipboard::copy_selected(&mut doc, &sel, self.fonts.as_ref()) {
                    doc.status = msg;
                }
                drop(doc);
                self.changed();
            }
            Cmd::Cut => {
                let sel = self.canvas.borrow().selected.clone();
                let copied = {
                    let mut doc = self.doc.borrow_mut();
                    match clipboard::copy_selected(&mut doc, &sel, self.fonts.as_ref()) {
                        Ok(()) => true,
                        Err(msg) => {
                            doc.status = msg;
                            false
                        }
                    }
                };
                if copied {
                    self.delete_selected();
                }
                self.changed();
            }
            Cmd::Paste => {
                let pasted = clipboard::paste_into(&mut self.doc.borrow_mut(), (0.25, -0.25));
                match pasted {
                    Ok(ids) => {
                        self.canvas.borrow_mut().selected = ids;
                    }
                    Err(msg) => {
                        self.doc.borrow_mut().status = msg;
                    }
                }
                self.changed();
            }
            Cmd::Duplicate => {
                let sel = self.canvas.borrow().selected.clone();
                let mut doc = self.doc.borrow_mut();
                if let Some(pid) = doc.current_page_id() {
                    if let Some((new_ids, ops)) =
                        duplicate_selection_ops(&doc.diagram, pid, &sel, (0.35, -0.35))
                    {
                        doc.run("Duplicate", ops);
                        drop(doc);
                        self.canvas.borrow_mut().selected = new_ids;
                        self.changed();
                    }
                }
            }
            Cmd::DeleteSelected => {
                self.delete_selected();
                self.changed();
            }
            Cmd::SelectAll => {
                let ids: Vec<ShapeId> = self
                    .doc
                    .borrow()
                    .current_page()
                    .map(|p| {
                        p.top_level
                            .iter()
                            .copied()
                            .filter(|&id| {
                                p.shape(id).is_some_and(|s| {
                                    let (vis, _, _, _, locked, _) =
                                        p.effective_layer_state(&s.layer_members);
                                    vis && !locked
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.canvas.borrow_mut().selected = ids;
                self.changed();
            }
            Cmd::ToolSelect => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Select;
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToolConnectorOrtho => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Connector {
                    style: RouteStyle::RightAngle,
                    ext: LineRouteExt::Straight,
                };
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToolConnectorStraight => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Connector {
                    style: RouteStyle::Straight,
                    ext: LineRouteExt::Straight,
                };
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToolConnectorCurved => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Connector {
                    style: RouteStyle::RightAngle,
                    ext: LineRouteExt::Curved,
                };
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToolText => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Text;
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToolPan => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Pan;
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToolPen => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Pen;
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::ToggleVertexEdit => {
                let mut cv = self.canvas.borrow_mut();
                if cv.tool == Tool::VertexEdit {
                    cv.tool = Tool::Select;
                    cv.active_vertex = None;
                } else if cv.selected.len() == 1 {
                    cv.tool = Tool::VertexEdit;
                    cv.active_vertex = None;
                } else {
                    drop(cv);
                    self.doc.borrow_mut().status =
                        "Select a single shape to edit vertices.".into();
                    self.changed();
                    return;
                }
                drop(cv);
                self.changed();
            }
            Cmd::ToolDimension => {
                let mut cv = self.canvas.borrow_mut();
                cv.tool = Tool::Dimension;
                cv.active_vertex = None;
                drop(cv);
                self.changed();
            }
            Cmd::BoolUnion => self.run_boolean(BoolOp::Union),
            Cmd::BoolSubtract => self.run_boolean(BoolOp::Subtract),
            Cmd::BoolIntersect => self.run_boolean(BoolOp::Intersect),
            Cmd::BoolExclude => self.run_boolean(BoolOp::Exclude),
            Cmd::BoolFragment => self.run_boolean(BoolOp::Fragment),
            Cmd::InsertRect => self.insert_centered_shape(QuickShapeKind::Rectangle),
            Cmd::InsertRoundRect => self.insert_centered_shape(QuickShapeKind::RoundedRect),
            Cmd::InsertEllipse => self.insert_centered_shape(QuickShapeKind::Ellipse),
            Cmd::InsertDiamond => self.insert_centered_shape(QuickShapeKind::Diamond),
            Cmd::Group => {
                let sel = self.canvas.borrow().selected.clone();
                let mut doc = self.doc.borrow_mut();
                if let Some(pid) = doc.current_page_id() {
                    if let Some((gid, ops)) = group_shapes_ops(&mut doc.diagram, pid, &sel) {
                        doc.run("Group", ops);
                        drop(doc);
                        self.canvas.borrow_mut().selected = vec![gid];
                        self.changed();
                    }
                }
            }
            Cmd::Ungroup => {
                let sel = self.canvas.borrow().selected.clone();
                if let Some(&gid) = sel.first() {
                    let mut doc = self.doc.borrow_mut();
                    if let Some(pid) = doc.current_page_id() {
                        let children = doc
                            .current_page()
                            .and_then(|p| p.shape(gid))
                            .map(|s| s.children.clone())
                            .unwrap_or_default();
                        if let Some(ops) = ungroup_shape_ops(&doc.diagram, pid, gid) {
                            doc.run("Ungroup", ops);
                            drop(doc);
                            let mut cv = self.canvas.borrow_mut();
                            cv.editing_group = None;
                            cv.selected = children;
                            self.changed();
                        }
                    }
                }
            }
            Cmd::BringToFront => self.apply_zorder(ZOrderAction::BringToFront),
            Cmd::SendToBack => self.apply_zorder(ZOrderAction::SendToBack),
            Cmd::BringForward => self.apply_zorder(ZOrderAction::BringForward),
            Cmd::SendBackward => self.apply_zorder(ZOrderAction::SendBackward),
            Cmd::AlignLeft => self.align_selected(AlignMode::Left),
            Cmd::AlignCenter => self.align_selected(AlignMode::CenterX),
            Cmd::AlignRight => self.align_selected(AlignMode::Right),
            Cmd::AlignTop => self.align_selected(AlignMode::Top),
            Cmd::AlignMiddle => self.align_selected(AlignMode::MiddleY),
            Cmd::AlignBottom => self.align_selected(AlignMode::Bottom),
            Cmd::DistributeH => self.distribute_selected(DistributeAxis::Horizontal),
            Cmd::DistributeV => self.distribute_selected(DistributeAxis::Vertical),
            Cmd::MatchWidth => self.match_selected_size(MatchSizeMode::Width),
            Cmd::MatchHeight => self.match_selected_size(MatchSizeMode::Height),
            Cmd::MatchSize => self.match_selected_size(MatchSizeMode::Both),
            Cmd::LayoutTopDown => {
                self.run_auto_layout(LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom))
            }
            Cmd::LayoutLeftRight => {
                self.run_auto_layout(LayoutAlgorithm::Hierarchical(LayoutDir::LeftToRight))
            }
            Cmd::LayoutBottomUp => {
                self.run_auto_layout(LayoutAlgorithm::Hierarchical(LayoutDir::BottomToTop))
            }
            Cmd::LayoutRightLeft => {
                self.run_auto_layout(LayoutAlgorithm::Hierarchical(LayoutDir::RightToLeft))
            }
            Cmd::LayoutOrgTree => {
                self.run_auto_layout(LayoutAlgorithm::Tree(LayoutDir::TopToBottom))
            }
            Cmd::LayoutNetwork => self.run_auto_layout(LayoutAlgorithm::Network),
            Cmd::FitPageToContent => self.fit_page_to_content(),
            Cmd::ThemeAtriumClassic => self.apply_theme_by_name("atrium-classic"),
            Cmd::ThemeNordicSlate => self.apply_theme_by_name("nordic-slate"),
            Cmd::ThemeTerracottaWarm => self.apply_theme_by_name("terracotta-warm"),
            Cmd::ThemeBlueprintTechnical => self.apply_theme_by_name("blueprint-technical"),
            Cmd::ThemeForestEditorial => self.apply_theme_by_name("forest-editorial"),
            Cmd::ThemeHighContrastMono => self.apply_theme_by_name("high-contrast-monochrome"),
            Cmd::ToggleTemplates => {
                self.templates_open.set(!self.templates_open.get());
                self.changed();
            }
            Cmd::NewTemplateSystemArch => {
                let _ = self.open_template("blank-architecture");
            }
            Cmd::NewTemplateMicroservices => {
                let _ = self.open_template("microservices");
            }
            Cmd::NewTemplateBpmn => {
                let _ = self.open_template("cross-functional-bpmn");
            }
            Cmd::NewTemplateOrgChart => {
                let _ = self.open_template("org-chart");
            }
            Cmd::NewTemplateErSchema => {
                let _ = self.open_template("er-schema");
            }
            Cmd::NewTemplateFloorPlan => {
                let _ = self.open_template("office-floor-plan");
            }
            Cmd::NewTemplateMindMap => {
                let _ = self.open_template("product-mind-map");
            }
            Cmd::NewTemplateTimeline => {
                let _ = self.open_template("project-timeline");
            }
            Cmd::InsertSwimlaneHorizontal => {
                self.run_inspector_action(InspectorAction::InsertSwimlane(
                    SwimlaneOrientation::Horizontal,
                ));
            }
            Cmd::InsertSwimlaneVertical => {
                self.run_inspector_action(InspectorAction::InsertSwimlane(
                    SwimlaneOrientation::Vertical,
                ));
            }
            Cmd::AddSwimlane => {
                self.run_inspector_action(InspectorAction::AddSwimlane);
            }
            Cmd::AddOrgSubordinate => {
                self.run_inspector_action(InspectorAction::AddOrgSubordinate);
            }
            Cmd::InsertLegend => {
                let _ = self.insert_legend();
            }
            Cmd::InsertBomTable => {
                let _ = self.insert_bom_table();
            }
            Cmd::InsertMindMap => {
                let _ = self.insert_mind_map();
            }
            Cmd::AddMindMapChild => {
                let _ = self.add_mind_map_child();
            }
            Cmd::AddMindMapSibling => {
                let _ = self.add_mind_map_sibling();
            }
            Cmd::InsertTimeline => {
                let _ = self.insert_timeline();
            }
            Cmd::AddTimelineMilestone => {
                let _ = self.add_timeline_milestone();
            }
            Cmd::CompareWithBaseline => {
                self.compare_with_baseline();
            }
            Cmd::ClearDiff => {
                self.clear_diff();
            }
            Cmd::AddComment => {
                self.comments_open.set(true);
                self.run_inspector_action(InspectorAction::AddComment);
            }
            Cmd::ToggleComments => {
                let next = !self.comments_open.get();
                self.comments_open.set(next);
                if !next {
                    self.inspector_state.borrow_mut().editing_comment = None;
                }
                self.changed();
            }
            Cmd::CheckDiagram => {
                self.check_diagram();
            }
            Cmd::AutoFixOutOfBounds => {
                let _ = self.auto_fix_out_of_bounds();
            }
            Cmd::AddHorizontalGuide => {
                self.add_default_guide(GuideAxis::Horizontal);
            }
            Cmd::AddVerticalGuide => {
                self.add_default_guide(GuideAxis::Vertical);
            }
            Cmd::ClearGuides => {
                let _ = self.clear_page_guides();
            }
            Cmd::SaveSelectionAsMaster => {
                let _ = self.save_selection_as_master(None);
            }
            Cmd::PropagateMasterStyle => {
                let _ = self.propagate_selected_master_style();
            }
            Cmd::TogglePresentation => {
                self.toggle_presentation_mode();
            }
            Cmd::InsertTable => {
                let _ = self.insert_table();
            }
            Cmd::AddTableRow => {
                let _ = self.add_table_row();
            }
            Cmd::AddTableCol => {
                let _ = self.add_table_col();
            }
            Cmd::RichTextBold => {
                self.run_inspector_action(InspectorAction::RichTextToggleBold);
            }
            Cmd::RichTextItalic => {
                self.run_inspector_action(InspectorAction::RichTextToggleItalic);
            }
            Cmd::RichTextUnderline => {
                let next_u = {
                    let sel = self.canvas.borrow().selected.clone();
                    let d = self.doc.borrow();
                    sel.first()
                        .and_then(|&id| d.current_page().and_then(|p| p.shape(id)))
                        .is_some_and(|s| !s.text.char_styles.first().is_some_and(|c| c.underline))
                };
                let _ = self.apply_rich_text_style(&RichTextPatch {
                    underline: Some(next_u),
                    ..Default::default()
                });
            }
            Cmd::RichTextBullet => {
                self.run_inspector_action(InspectorAction::RichTextToggleBullet);
            }
            Cmd::RichTextSizeUp => {
                self.run_inspector_action(InspectorAction::RichTextFontSizeDelta(2.0));
            }
            Cmd::RichTextSizeDown => {
                self.run_inspector_action(InspectorAction::RichTextFontSizeDelta(-2.0));
            }
            Cmd::ToggleHistory => {
                self.history_open.set(!self.history_open.get());
                self.changed();
            }
            Cmd::ToggleShortcuts => {
                self.shortcuts_open.set(!self.shortcuts_open.get());
                self.changed();
            }
            Cmd::PresentationNext => {
                let _ = self.presentation_step(1);
            }
            Cmd::PresentationPrev => {
                let _ = self.presentation_step(-1);
            }
            Cmd::ExitPresentation => {
                self.exit_presentation_mode();
            }
            Cmd::ZoomIn => self.zoom_factor(1.25),
            Cmd::ZoomOut => self.zoom_factor(0.8),
            Cmd::ZoomReset => self.set_zoom(1.0),
            Cmd::ZoomFit => {
                if let Some(p) = self.doc.borrow().current_page() {
                    self.canvas.borrow_mut().camera.fit_page(p.width_in, p.height_in);
                }
                self.changed();
            }
            Cmd::ToggleGrid => {
                let mut cv = self.canvas.borrow_mut();
                cv.show_grid = !cv.show_grid;
                drop(cv);
                self.changed();
            }
            Cmd::ToggleSnap => {
                let mut cv = self.canvas.borrow_mut();
                cv.snap_to_grid = !cv.snap_to_grid;
                drop(cv);
                self.changed();
            }
            Cmd::ToggleRulers => {
                self.rulers_open.set(!self.rulers_open.get());
                self.changed();
            }
            Cmd::ToggleDock => {
                self.dock_open.set(!self.dock_open.get());
                self.changed();
            }
            Cmd::ToggleInspector => {
                self.inspector_open.set(!self.inspector_open.get());
                self.changed();
            }
            Cmd::TogglePalette => {
                let mut pal = self.palette.borrow_mut();
                if pal.open {
                    pal.close();
                } else {
                    pal.open();
                }
                drop(pal);
                self.changed();
            }
            Cmd::ToggleFind => {
                let is_open = self.find.borrow().open;
                if is_open {
                    self.find.borrow_mut().close();
                } else {
                    let mut f = self.find.borrow_mut();
                    f.open();
                    let doc = self.doc.borrow();
                    f.force_refresh(&doc.diagram, doc.page_idx, doc.generation);
                }
                self.changed();
            }
            Cmd::FindNext => {
                let _ = self.find_next();
            }
            Cmd::FindPrev => {
                let _ = self.find_prev();
            }
            Cmd::CopyFormat => {
                let _ = self.copy_format();
            }
            Cmd::PasteFormat => {
                let _ = self.paste_format();
            }
            Cmd::FormatPainter => {
                if self.format_painter_armed.get() && self.copied_format.borrow().is_some() {
                    if self.paste_format() {
                        self.format_painter_armed.set(false);
                    }
                } else if self.copy_format() {
                    self.format_painter_armed.set(true);
                }
                self.changed();
            }
            Cmd::ToggleMinimap => {
                self.minimap_open.set(!self.minimap_open.get());
                self.changed();
            }
            Cmd::AddPage => {
                stencil_dock::add_page(&mut self.doc.borrow_mut());
                self.canvas.borrow_mut().selected.clear();
                self.renaming_page.set(None);
                self.changed();
            }
            Cmd::DuplicatePage => {
                let idx = self.doc.borrow().page_idx;
                self.run_dock_action(DockAction::DuplicatePage(idx));
            }
            Cmd::DeletePage => {
                let idx = self.doc.borrow().page_idx;
                self.run_dock_action(DockAction::DeletePage(idx));
            }
            Cmd::ExitGroupEdit => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.selected.clear();
                drop(cv);
                self.changed();
            }
            Cmd::DismissNotes => {
                self.notes_dismissed.set(true);
                self.changed();
            }
        }
    }

    fn prune_selection_after_history(&self) {
        let doc = self.doc.borrow();
        let mut cv = self.canvas.borrow_mut();
        if let Some(p) = doc.current_page() {
            cv.selected.retain(|id| p.shape(*id).is_some());
            if let Some(gid) = cv.editing_group {
                if p.shape(gid).is_none() {
                    cv.editing_group = None;
                }
            }
        } else {
            cv.selected.clear();
            cv.editing_group = None;
        }
        cv.active_vertex = None;
        if cv.tool == Tool::VertexEdit && cv.selected.len() != 1 {
            cv.tool = Tool::Select;
        }
        drop(cv);
        drop(doc);
        self.inspector_state.borrow_mut().clear_edits();
        self.renaming_page.set(None);
        self.renaming_layer.set(None);
    }

    pub fn set_zoom(&self, z: f64) {
        let mut cv = self.canvas.borrow_mut();
        let vp = cv.camera.viewport;
        let center = Point::new(vp.x() + vp.w() * 0.5, vp.y() + vp.h() * 0.5);
        cv.camera.zoom_at(z, center);
        drop(cv);
        self.changed();
    }

    fn zoom_factor(&self, mult: f64) {
        let cur = self.canvas.borrow().camera.zoom;
        self.set_zoom(cur * mult);
    }

    fn insert_centered_shape(&self, kind: QuickShapeKind) {
        let center_in = {
            let doc = self.doc.borrow();
            let h = doc.current_page().map_or(8.5, |p| p.height_in);
            let cv = self.canvas.borrow();
            let vp = cv.camera.viewport;
            cv.camera
                .screen_to_in(h, Point::new(vp.x() + vp.w() * 0.5, vp.y() + vp.h() * 0.5))
        };
        if let Some(sid) =
            crate::canvas::insert_quick_shape(&mut self.doc.borrow_mut(), kind, center_in)
        {
            self.canvas.borrow_mut().selected = vec![sid];
            self.changed();
        }
    }

    fn delete_selected(&self) {
        let sel = self.canvas.borrow().selected.clone();
        if sel.is_empty() {
            return;
        }
        let mut doc = self.doc.borrow_mut();
        let Some(page_id) = doc.current_page_id() else {
            return;
        };
        let mut ops = Vec::new();
        if let Some(page) = doc.current_page() {
            // Remove connects referencing deleted shapes in reverse index order.
            let mut conn_indices: Vec<usize> = page
                .connects
                .iter()
                .enumerate()
                .filter(|(_, c)| sel.contains(&c.from_sheet) || sel.contains(&c.to_sheet))
                .map(|(i, _)| i)
                .collect();
            conn_indices.sort_unstable();
            for idx in conn_indices.into_iter().rev() {
                ops.push(DiagramOp::RemoveConnect { page_id, index: idx });
            }
        }
        for sid in sel {
            ops.push(DiagramOp::RemoveShape {
                page_id,
                shape_id: sid,
            });
        }
        doc.run("Delete", ops);
        drop(doc);
        self.canvas.borrow_mut().selected.clear();
    }

    fn apply_zorder(&self, action: ZOrderAction) {
        let sel = self.canvas.borrow().selected.clone();
        let Some(&sid) = sel.first() else { return };
        let mut doc = self.doc.borrow_mut();
        let Some(pid) = doc.current_page_id() else { return };
        if let Some(op) = reorder_op(&doc.diagram, pid, sid, action) {
            doc.run("Reorder", vec![op]);
            drop(doc);
            self.changed();
        }
    }

    fn align_selected(&self, mode: AlignMode) {
        let sel = self.canvas.borrow().selected.clone();
        if self.doc.borrow_mut().align_shapes(&sel, mode) {
            self.changed();
        }
    }

    fn distribute_selected(&self, axis: DistributeAxis) {
        let sel = self.canvas.borrow().selected.clone();
        if self.doc.borrow_mut().distribute_shapes(&sel, axis) {
            self.changed();
        }
    }

    fn match_selected_size(&self, mode: MatchSizeMode) {
        let sel = self.canvas.borrow().selected.clone();
        if self.doc.borrow_mut().match_size(&sel, mode) {
            self.changed();
        }
    }

    fn run_auto_layout(&self, algo: LayoutAlgorithm) {
        let res = self
            .doc
            .borrow_mut()
            .auto_layout(algo, LayoutOptions::default());
        match res {
            Ok(true) => self.changed(),
            Ok(false) => {}
            Err(e) => {
                self.doc.borrow_mut().status = format!("Layout failed: {e}");
                self.changed();
            }
        }
    }

    fn fit_page_to_content(&self) {
        let changed = self.doc.borrow_mut().fit_page_to_content(0.5);
        if changed {
            if let Some(p) = self.doc.borrow().current_page() {
                self.canvas.borrow_mut().camera.fit_page(p.width_in, p.height_in);
            }
            self.changed();
        }
    }

    /// Applies one of the 6 built-in themes by name or slug id atomically.
    pub fn apply_theme_by_name(&self, name_or_id: &str) {
        if let Some(preset) = officina_diagram::themes::find_builtin_theme(name_or_id) {
            if self.doc.borrow_mut().apply_theme(&preset) {
                self.changed();
            }
        }
    }

    /// Instantiates one of the 6 built-in starter templates as a fresh diagram document,
    /// stashing the displaced previous document so the host event loop clears its save
    /// target, finalizes the old autosave, and attaches a fresh autosave directory.
    pub fn open_template(&self, template_id: &str) -> bool {
        match instantiate_template(template_id) {
            Ok(diagram) => {
                let label = builtin_templates()
                    .iter()
                    .find(|t| t.id == template_id)
                    .map_or_else(|| diagram.title.clone(), |t| t.name.to_string());
                let mut next = Doc::from_diagram(format!("{label}.odiagram"), diagram);
                next.status = format!(
                    "New diagram from template “{label}”. Save will choose a new location."
                );
                let old = self.replace(next);
                if let Some(mut prev) = self.replaced_doc.borrow_mut().replace(old) {
                    if prev.dirty {
                        if let Some(a) = prev.autosave() {
                            let _ = a.sync();
                        }
                    } else {
                        let _ = prev.close();
                    }
                }
                true
            }
            Err(e) => {
                self.doc.borrow_mut().status = format!("Template error: {e}");
                self.changed();
                false
            }
        }
    }

    /// Takes the document displaced by an in-app replacement (such as [`Self::open_template`])
    /// so the binary event loop can clear `run.target`, sync/close the old autosave, and
    /// bind a fresh autosave directory to the new document.
    pub fn take_replaced_doc(&self) -> Option<Doc> {
        self.replaced_doc.borrow_mut().take()
    }

    /// Runs a 2D planar Boolean operation (`Union`, `Subtract`, `Intersect`, `Exclude`,
    /// or `Fragment`) on the current selection and selects the resulting shape(s).
    pub fn run_boolean(&self, op: BoolOp) {
        let sel = self.canvas.borrow().selected.clone();
        let res = self.doc.borrow_mut().boolean_shapes(&sel, op);
        match res {
            Ok(new_ids) => {
                let mut cv = self.canvas.borrow_mut();
                cv.selected = new_ids;
                cv.active_vertex = None;
                if cv.tool == Tool::VertexEdit {
                    cv.tool = Tool::Select;
                }
                drop(cv);
                self.changed();
            }
            Err(e) => {
                self.doc.borrow_mut().status = format!("Boolean op failed: {e}");
                self.changed();
            }
        }
    }

    pub fn run_dock_action(&self, action: DockAction) {
        match action {
            DockAction::SwitchTab(tab) => {
                self.dock_tab.set(tab);
            }
            DockAction::SelectPack(idx) => {
                self.active_pack.set(idx);
            }
            DockAction::SelectMyMasters => {
                self.active_pack.set(MY_MASTERS_PACK);
            }
            DockAction::PlaceDocMaster(master_idx) => {
                let master = self.doc.borrow().diagram.masters.get(master_idx).cloned();
                if let Some(m) = master {
                    let (cx, cy) = {
                        let doc = self.doc.borrow();
                        let page = doc.current_page();
                        let w = page.map_or(11.0, |p| p.width_in);
                        let h = page.map_or(8.5, |p| p.height_in);
                        let offset = (page.map_or(0, |p| p.shapes.len()) % 6) as f64 * 0.35;
                        ((w * 0.5 + offset).min(w - 1.0), (h * 0.5 - offset).max(1.0))
                    };
                    if let Some(sid) =
                        stencil_dock::place_master(&mut self.doc.borrow_mut(), &m, cx, cy)
                    {
                        self.canvas.borrow_mut().selected = vec![sid];
                    }
                }
            }
            DockAction::SaveSelectionAsMaster => {
                let _ = self.save_selection_as_master(None);
                return;
            }
            DockAction::ExportDocStencil => {
                self.run_cmd(Cmd::ExportStencil);
                return;
            }
            DockAction::PlaceMaster {
                pack_idx,
                master_idx,
            } => {
                let master = self
                    .stencils
                    .borrow()
                    .get(pack_idx)
                    .and_then(|p| p.masters.get(master_idx))
                    .cloned();
                if let Some(m) = master {
                    let (cx, cy) = {
                        let doc = self.doc.borrow();
                        let page = doc.current_page();
                        let w = page.map_or(11.0, |p| p.width_in);
                        let h = page.map_or(8.5, |p| p.height_in);
                        let offset = (page.map_or(0, |p| p.shapes.len()) % 6) as f64 * 0.35;
                        ((w * 0.5 + offset).min(w - 1.0), (h * 0.5 - offset).max(1.0))
                    };
                    if let Some(sid) = stencil_dock::place_master(&mut self.doc.borrow_mut(), &m, cx, cy) {
                        self.canvas.borrow_mut().selected = vec![sid];
                    }
                }
            }
            DockAction::LoadCustomStencil => {
                self.run_cmd(Cmd::LoadStencil);
                return;
            }
            DockAction::AddLayer => {
                let count = self
                    .doc
                    .borrow()
                    .current_page()
                    .map_or(0, |p| p.layers.len());
                let _ = stencil_dock::add_layer(&mut self.doc.borrow_mut(), format!("Layer {}", count + 1));
            }
            DockAction::BeginRenameLayer(lid) => {
                if let Some(name) = self
                    .doc
                    .borrow()
                    .current_page()
                    .and_then(|p| p.layers.iter().find(|l| l.id == lid))
                    .map(|l| l.name.clone())
                {
                    self.layer_rename_text.set(TextEdit::new(&name));
                    self.renaming_layer.set(Some(lid));
                }
            }
            DockAction::RenameLayerTo(lid, new_name) => {
                self.renaming_layer.set(None);
                let _ = stencil_dock::rename_layer(&mut self.doc.borrow_mut(), lid, &new_name);
            }
            DockAction::CancelRenameLayer => {
                self.renaming_layer.set(None);
            }
            DockAction::DeleteLayer(lid) => {
                if self.renaming_layer.get() == Some(lid) {
                    self.renaming_layer.set(None);
                }
                let _ = stencil_dock::delete_layer(&mut self.doc.borrow_mut(), lid);
            }
            DockAction::ToggleLayerColor(lid) => {
                let _ = stencil_dock::toggle_layer_color(&mut self.doc.borrow_mut(), lid);
            }
            DockAction::ToggleLayerVisible(lid)
            | DockAction::ToggleLayerLock(lid)
            | DockAction::ToggleLayerPrint(lid)
            | DockAction::ToggleLayerActive(lid) => {
                let mut doc = self.doc.borrow_mut();
                if let Some(page) = doc.current_page().cloned() {
                    if let Some(mut layer) = page.layers.iter().find(|l| l.id == lid).cloned() {
                        match action {
                            DockAction::ToggleLayerVisible(_) => layer.visible = !layer.visible,
                            DockAction::ToggleLayerLock(_) => layer.lock = !layer.lock,
                            DockAction::ToggleLayerPrint(_) => layer.print = !layer.print,
                            DockAction::ToggleLayerActive(_) => layer.active = !layer.active,
                            _ => {}
                        }
                        doc.run(
                            "Toggle Layer",
                            vec![DiagramOp::SetLayer {
                                page_id: page.id,
                                layer,
                            }],
                        );
                    }
                }
            }
            DockAction::SelectPage(idx) => {
                self.doc.borrow_mut().select_page(idx);
                self.renaming_page.set(None);
                self.renaming_layer.set(None);
                self.inspector_state.borrow_mut().clear_edits();
                let mut cv = self.canvas.borrow_mut();
                cv.selected.clear();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.active_vertex = None;
                if cv.tool == Tool::VertexEdit {
                    cv.tool = Tool::Select;
                }
                if let Some(p) = self.doc.borrow().current_page() {
                    cv.camera.fit_page(p.width_in, p.height_in);
                }
            }
            DockAction::AddPage => {
                stencil_dock::add_page(&mut self.doc.borrow_mut());
                self.renaming_page.set(None);
                self.renaming_layer.set(None);
                self.inspector_state.borrow_mut().clear_edits();
                let mut cv = self.canvas.borrow_mut();
                cv.selected.clear();
                cv.active_vertex = None;
                if cv.tool == Tool::VertexEdit {
                    cv.tool = Tool::Select;
                }
            }
            DockAction::RenamePage(idx) => {
                let name = self
                    .doc
                    .borrow()
                    .diagram
                    .pages
                    .get(idx)
                    .map(|p| format!("{} (Renamed)", p.name));
                if let Some(new_name) = name {
                    let _ = stencil_dock::rename_page(&mut self.doc.borrow_mut(), idx, &new_name);
                }
            }
            DockAction::BeginRenamePage(idx) => {
                if let Some(name) = self
                    .doc
                    .borrow()
                    .diagram
                    .pages
                    .get(idx)
                    .map(|p| p.name.clone())
                {
                    self.page_rename_text.set(TextEdit::new(&name));
                    self.renaming_page.set(Some(idx));
                }
            }
            DockAction::RenamePageTo(idx, new_name) => {
                self.renaming_page.set(None);
                let _ = stencil_dock::rename_page(&mut self.doc.borrow_mut(), idx, &new_name);
            }
            DockAction::CancelRenamePage => {
                self.renaming_page.set(None);
            }
            DockAction::DuplicatePage(idx) => {
                self.renaming_page.set(None);
                if stencil_dock::duplicate_page(&mut self.doc.borrow_mut(), idx).is_some() {
                    let mut cv = self.canvas.borrow_mut();
                    cv.selected.clear();
                    cv.editing_group = None;
                    cv.text_edit = None;
                }
            }
            DockAction::DeletePage(idx) => {
                self.renaming_page.set(None);
                if stencil_dock::delete_page(&mut self.doc.borrow_mut(), idx) {
                    let mut cv = self.canvas.borrow_mut();
                    cv.selected.clear();
                    cv.editing_group = None;
                    cv.text_edit = None;
                    if let Some(p) = self.doc.borrow().current_page() {
                        cv.camera.fit_page(p.width_in, p.height_in);
                    }
                }
            }
            DockAction::MovePageLeft(idx) => {
                let mut doc = self.doc.borrow_mut();
                if idx > 0 && idx < doc.diagram.pages.len() {
                    let moved = doc.diagram.pages[idx].clone();
                    doc.run(
                        "Reorder Page",
                        vec![
                            DiagramOp::RemovePage { index: idx },
                            DiagramOp::AddPage {
                                index: idx - 1,
                                page: Box::new(moved),
                            },
                        ],
                    );
                    doc.select_page(idx - 1);
                }
            }
            DockAction::MovePageRight(idx) => {
                let mut doc = self.doc.borrow_mut();
                if idx + 1 < doc.diagram.pages.len() {
                    let moved = doc.diagram.pages[idx].clone();
                    doc.run(
                        "Reorder Page",
                        vec![
                            DiagramOp::RemovePage { index: idx },
                            DiagramOp::AddPage {
                                index: idx + 1,
                                page: Box::new(moved),
                            },
                        ],
                    );
                    doc.select_page(idx + 1);
                }
            }
            DockAction::TogglePageBackground(idx) => {
                let mut doc = self.doc.borrow_mut();
                if let Some(p) = doc.diagram.pages.get(idx).cloned() {
                    doc.run(
                        "Toggle Background Page",
                        vec![DiagramOp::SetPageMeta {
                            page_id: p.id,
                            name: p.name,
                            width_in: p.width_in,
                            height_in: p.height_in,
                            is_background: !p.is_background,
                            back_page: p.back_page,
                            auto_expand: p.auto_expand,
                            grid_spacing_in: p.grid_spacing_in,
                            routing: p.routing,
                        }],
                    );
                }
            }
            DockAction::AssignBackPage(idx) => {
                let mut doc = self.doc.borrow_mut();
                let bg_id = doc
                    .diagram
                    .pages
                    .iter()
                    .find(|p| p.is_background)
                    .map(|p| p.id);
                if let Some(p) = doc.diagram.pages.get(idx).cloned() {
                    if !p.is_background {
                        let next_bg = if p.back_page == bg_id { None } else { bg_id };
                        doc.run(
                            "Assign Background Page",
                            vec![DiagramOp::SetPageMeta {
                                page_id: p.id,
                                name: p.name,
                                width_in: p.width_in,
                                height_in: p.height_in,
                                is_background: p.is_background,
                                back_page: next_bg,
                                auto_expand: p.auto_expand,
                                grid_spacing_in: p.grid_spacing_in,
                                routing: p.routing,
                            }],
                        );
                    }
                }
            }
        }
        self.changed();
    }

    pub fn run_inspector_action(&self, action: InspectorAction) {
        if let InspectorAction::Boolean(op) = action {
            self.run_boolean(op);
            return;
        }
        if matches!(action, InspectorAction::JumpHyperlink) {
            self.follow_selected_hyperlink();
            return;
        }
        match action {
            InspectorAction::AddHorizontalGuide => {
                self.add_default_guide(GuideAxis::Horizontal);
                return;
            }
            InspectorAction::AddVerticalGuide => {
                self.add_default_guide(GuideAxis::Vertical);
                return;
            }
            InspectorAction::ClearGuides => {
                let _ = self.clear_page_guides();
                return;
            }
            InspectorAction::SaveSelectionAsMaster => {
                let _ = self.save_selection_as_master(None);
                return;
            }
            InspectorAction::PropagateMasterStyle => {
                let _ = self.propagate_selected_master_style();
                return;
            }
            InspectorAction::InsertLegend => {
                let _ = self.insert_legend();
                return;
            }
            InspectorAction::InsertBomTable => {
                let _ = self.insert_bom_table();
                return;
            }
            InspectorAction::InsertMindMap => {
                let _ = self.insert_mind_map();
                return;
            }
            InspectorAction::AddMindMapChild => {
                let _ = self.add_mind_map_child();
                return;
            }
            InspectorAction::AddMindMapSibling => {
                let _ = self.add_mind_map_sibling();
                return;
            }
            InspectorAction::InsertTimeline => {
                let _ = self.insert_timeline();
                return;
            }
            InspectorAction::AddTimelineMilestone => {
                let _ = self.add_timeline_milestone();
                return;
            }
            InspectorAction::InsertTable => {
                let _ = self.insert_table();
                return;
            }
            InspectorAction::AddTableRow => {
                let _ = self.add_table_row();
                return;
            }
            InspectorAction::AddTableCol => {
                let _ = self.add_table_col();
                return;
            }
            _ => {}
        }
        let is_fit_page = matches!(action, InspectorAction::FitPageToContent);
        let sel = self.canvas.borrow().selected.clone();
        let mut ss = self.shapesheet_open.get();
        let mut ist = self.inspector_state.borrow_mut();
        let changed =
            inspector::apply_action(&mut self.doc.borrow_mut(), &sel, action, &mut ss, Some(&mut ist));
        drop(ist);
        self.shapesheet_open.set(ss);
        if changed {
            if is_fit_page {
                if let Some(p) = self.doc.borrow().current_page() {
                    self.canvas.borrow_mut().camera.fit_page(p.width_in, p.height_in);
                }
            }
            self.changed();
        }
    }

    /// Runs the Visio Diagram Validation Engine across all pages and opens the Validation panel.
    pub fn check_diagram(&self) {
        let issues = {
            let mut doc = self.doc.borrow_mut();
            let found = validate_diagram(&doc.diagram, RuleSet::All);
            doc.status = if found.is_empty() {
                "Diagram check passed: 0 issues.".into()
            } else {
                format!("Diagram check found {} issue(s).", found.len())
            };
            found
        };
        *self.validation_issues.borrow_mut() = issues;
        self.validation_open.set(true);
        self.changed();
    }

    /// Switches to the page of `validation_issues[idx]`, selects & centers its shape (if any),
    /// and opens the Comments panel if it references a review comment.
    pub fn jump_to_validation_issue(&self, idx: usize) -> bool {
        let Some(issue) = self.validation_issues.borrow().get(idx).cloned() else {
            return false;
        };
        let switched = self.jump_to_page(issue.page_idx);
        if !switched && self.doc.borrow().page_idx != issue.page_idx {
            return false;
        }
        if let Some(sid) = issue.shape_id {
            let doc = self.doc.borrow();
            let mut cv = self.canvas.borrow_mut();
            cv.editing_group = None;
            cv.text_edit = None;
            cv.selected = vec![sid];
            if let Some(page) = doc.current_page() {
                if let Some((cx, cy)) = shape_center_in(page, sid) {
                    cv.camera.center_on_in(page.height_in, cx, cy);
                }
            }
        }
        if issue.comment_id.is_some() {
            self.comments_open.set(true);
        }
        self.changed();
        true
    }

    /// Runs the atomic undoable off-page auto-fixer and refreshes the Validation panel issues.
    pub fn auto_fix_out_of_bounds(&self) -> usize {
        let count = self.doc.borrow_mut().auto_fix_out_of_bounds();
        let refreshed = validate_diagram(&self.doc.borrow().diagram, RuleSet::All);
        *self.validation_issues.borrow_mut() = refreshed;
        self.changed();
        count
    }

    /// Switches the active page to `page_idx`, clearing transient edits and fitting/refreshing view.
    pub fn jump_to_page(&self, page_idx: usize) -> bool {
        let page_dims = {
            let mut doc = self.doc.borrow_mut();
            if page_idx >= doc.diagram.pages.len() {
                return false;
            }
            if doc.page_idx != page_idx {
                doc.select_page(page_idx);
            }
            let name = doc.diagram.pages[page_idx].name.clone();
            let dims = (
                doc.diagram.pages[page_idx].width_in,
                doc.diagram.pages[page_idx].height_in,
            );
            doc.status = format!("Jumped to page “{name}”.");
            dims
        };
        self.renaming_page.set(None);
        self.inspector_state.borrow_mut().clear_edits();
        let mut cv = self.canvas.borrow_mut();
        cv.editing_group = None;
        cv.text_edit = None;
        cv.selected.clear();
        if self.presentation_mode.get() {
            let (win_w, win_h) = self.size.get();
            cv.camera.viewport = Rect::new(0.0, 0.0, win_w.max(64.0), win_h.max(64.0));
            cv.camera.fit_page(page_dims.0, page_dims.1);
        }
        drop(cv);
        self.changed();
        true
    }

    /// Adds a persistent horizontal or vertical page guide on the active page atomically.
    pub fn add_default_guide(&self, axis: GuideAxis) {
        let res = self.doc.borrow_mut().add_default_guide(axis);
        if let Err(msg) = res {
            self.doc.borrow_mut().status = format!("Couldn't add guide: {msg}");
        }
        self.changed();
    }

    /// Clears all persistent guides on the active page atomically.
    pub fn clear_page_guides(&self) -> usize {
        let count = self.doc.borrow_mut().clear_guides();
        self.changed();
        count
    }

    /// Saves the current canvas selection as a custom Master in `doc.diagram.masters`
    /// and switches the Stencil Dock to `My Masters`.
    pub fn save_selection_as_master(
        &self,
        name: Option<&str>,
    ) -> Option<officina_diagram::model::MasterId> {
        let sel = self.canvas.borrow().selected.clone();
        match self.doc.borrow_mut().save_selection_as_master(&sel, name) {
            Ok(mid) => {
                self.dock_tab.set(DockTab::Stencils);
                self.active_pack.set(MY_MASTERS_PACK);
                self.changed();
                Some(mid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Save Master failed: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Propagates the first selected shape's style back to its linked Master and all
    /// non-overridden instances across all pages.
    pub fn propagate_selected_master_style(&self) -> usize {
        let sel = self.canvas.borrow().selected.clone();
        let Some(&sid) = sel.first() else {
            self.doc.borrow_mut().status = "Select a shape linked to a master first.".into();
            self.changed();
            return 0;
        };
        match self.doc.borrow_mut().propagate_selected_master_style(sid) {
            Ok(count) => {
                self.changed();
                count
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Sync Master failed: {msg}");
                self.changed();
                0
            }
        }
    }

    /// Auto-generates a grouped Visio Legend Card on the active page as an atomic undoable edit.
    pub fn insert_legend(&self) -> Option<ShapeId> {
        match self.doc.borrow_mut().insert_legend(None) {
            Ok(gid) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![gid];
                drop(cv);
                self.changed();
                Some(gid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Legend card unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Auto-generates a native vector Bill-of-Materials (BOM) Summary Table on the active page
    /// as an atomic undoable edit.
    pub fn insert_bom_table(&self) -> Option<ShapeId> {
        match self.doc.borrow_mut().insert_bom_table(None) {
            Ok(gid) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![gid];
                drop(cv);
                self.changed();
                Some(gid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("BOM table unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Inserts a balanced radial Mind Map on the active page and selects its central topic.
    pub fn insert_mind_map(&self) -> Option<ShapeId> {
        match self.doc.borrow_mut().insert_mind_map(None) {
            Ok(root_id) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![root_id];
                drop(cv);
                self.changed();
                Some(root_id)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Mind Map unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Adds a child topic under the selected Mind Map node (or the active page's Mind Map root).
    pub fn add_mind_map_child(&self) -> Option<ShapeId> {
        let target = {
            let sel = self.canvas.borrow().selected.first().copied();
            let d = self.doc.borrow();
            let page = d.current_page()?;
            sel.filter(|&id| page.shape(id).is_some_and(officina_diagram::mindmap::is_mind_map_shape))
                .or_else(|| {
                    page.shapes
                        .iter()
                        .find(|s| officina_diagram::mindmap::is_mind_map_shape(s))
                        .map(|s| s.id)
                })
        };
        let Some(parent_id) = target else {
            self.doc.borrow_mut().status = "Select a Mind Map node first.".into();
            self.changed();
            return None;
        };
        match self.doc.borrow_mut().add_mind_map_child(parent_id, None) {
            Ok(cid) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![cid];
                drop(cv);
                self.changed();
                Some(cid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Mind Map child unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Adds a sibling topic beside the selected Mind Map node (falling back to child on root).
    pub fn add_mind_map_sibling(&self) -> Option<ShapeId> {
        let target = {
            let sel = self.canvas.borrow().selected.first().copied();
            let d = self.doc.borrow();
            let page = d.current_page()?;
            sel.filter(|&id| page.shape(id).is_some_and(officina_diagram::mindmap::is_mind_map_shape))
                .or_else(|| {
                    page.shapes
                        .iter()
                        .find(|s| officina_diagram::mindmap::is_mind_map_shape(s))
                        .map(|s| s.id)
                })
        };
        let Some(node_id) = target else {
            self.doc.borrow_mut().status = "Select a Mind Map node first.".into();
            self.changed();
            return None;
        };
        match self.doc.borrow_mut().add_mind_map_sibling(node_id, None) {
            Ok(sid) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![sid];
                drop(cv);
                self.changed();
                Some(sid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Mind Map sibling unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Inserts a horizontal Project Timeline on the active page and selects its bar.
    pub fn insert_timeline(&self) -> Option<ShapeId> {
        match self.doc.borrow_mut().insert_timeline(None, None) {
            Ok(bar_id) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![bar_id];
                drop(cv);
                self.changed();
                Some(bar_id)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Timeline unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Appends a milestone to the selected Timeline (or the first Timeline bar on the page)
    /// and evenly redistributes all milestones.
    pub fn add_timeline_milestone(&self) -> Option<ShapeId> {
        let target = {
            let sel = self.canvas.borrow().selected.first().copied();
            let d = self.doc.borrow();
            let page = d.current_page()?;
            sel.and_then(|id| officina_diagram::timeline::find_timeline_bar_for_shape(page, id))
                .or_else(|| {
                    page.shapes
                        .iter()
                        .find_map(|s| officina_diagram::timeline::find_timeline_bar_for_shape(page, s.id))
                })
        };
        let Some(bar_id) = target else {
            self.doc.borrow_mut().status = "Select a Timeline shape first.".into();
            self.changed();
            return None;
        };
        match self
            .doc
            .borrow_mut()
            .add_timeline_milestone(bar_id, None, None)
        {
            Ok(mid) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![mid];
                drop(cv);
                self.changed();
                Some(mid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Timeline milestone unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Applies `patch` to every currently selected shape in one atomic undoable transaction.
    pub fn apply_rich_text_style(&self, patch: &RichTextPatch) -> bool {
        let sel = self.canvas.borrow().selected.clone();
        if sel.is_empty() {
            return false;
        }
        let mut doc = self.doc.borrow_mut();
        let mut ops = Vec::new();
        for sid in sel {
            match officina_diagram::richtext::apply_rich_text_style_ops(
                &doc.diagram,
                doc.page_idx,
                sid,
                patch,
            ) {
                Ok(mut shape_ops) => ops.append(&mut shape_ops),
                Err(msg) => {
                    doc.status = format!("Text format error: {msg}");
                    drop(doc);
                    self.changed();
                    return false;
                }
            }
        }
        if ops.is_empty() {
            return false;
        }
        doc.run("Format Rich Text", ops);
        doc.status = "Updated text formatting.".into();
        drop(doc);
        self.changed();
        true
    }

    /// Parses inline rich-text markup onto `shape_id` in one atomic undoable transaction.
    pub fn set_shape_rich_text(&self, shape_id: ShapeId, markup: &str) -> bool {
        let res = self.doc.borrow_mut().set_shape_rich_text(shape_id, markup);
        match res {
            Ok(changed) => {
                if changed {
                    self.changed();
                }
                changed
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Text update error: {msg}");
                self.changed();
                false
            }
        }
    }

    /// Inserts a crisp 3x3 native vector Table on the active page and selects it.
    pub fn insert_table(&self) -> Option<ShapeId> {
        self.insert_table_sized(3, 3)
    }

    /// Inserts a native vector Table of `rows × cols` dimensions on the active page.
    pub fn insert_table_sized(&self, rows: usize, cols: usize) -> Option<ShapeId> {
        let r = rows.clamp(1, 16);
        let c = cols.clamp(1, 16);
        let default_headers: Vec<String> = if c == 3 {
            vec!["Name".into(), "Details".into(), "Status".into()]
        } else {
            (1..=c).map(|i| format!("Col {i}")).collect()
        };
        let header_refs: Vec<&str> = default_headers.iter().map(String::as_str).collect();
        match self.doc.borrow_mut().insert_table(r, c, &header_refs) {
            Ok(tid) => {
                let mut cv = self.canvas.borrow_mut();
                cv.editing_group = None;
                cv.text_edit = None;
                cv.selected = vec![tid];
                drop(cv);
                self.changed();
                Some(tid)
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Table unavailable: {msg}");
                self.changed();
                None
            }
        }
    }

    /// Updates the active page's physical dimensions in inches as a single undoable op.
    pub fn set_page_size(&self, width_in: f64, height_in: f64) {
        if !(width_in.is_finite() && height_in.is_finite() && width_in >= 1.0 && height_in >= 1.0) {
            return;
        }
        let mut doc = self.doc.borrow_mut();
        let Some(p) = doc.current_page().cloned() else {
            return;
        };
        doc.run(
            "Page Setup",
            vec![DiagramOp::SetPageMeta {
                page_id: p.id,
                name: p.name,
                width_in,
                height_in,
                is_background: p.is_background,
                back_page: p.back_page,
                auto_expand: p.auto_expand,
                grid_spacing_in: p.grid_spacing_in,
                routing: p.routing,
            }],
        );
        doc.status = format!("Page size set to {width_in:.2} × {height_in:.2} in.");
        drop(doc);
        if let Some(p) = self.doc.borrow().current_page() {
            self.canvas
                .borrow_mut()
                .camera
                .fit_page(p.width_in, p.height_in);
        }
        self.changed();
    }

    /// Updates a single cell `(row, col)` of `table_id` (supporting inline rich-text markup).
    pub fn set_table_cell(
        &self,
        table_id: ShapeId,
        row: usize,
        col: usize,
        text: &str,
    ) -> bool {
        match self.doc.borrow_mut().set_table_cell(table_id, row, col, text) {
            Ok(changed) => {
                if changed {
                    self.changed();
                }
                changed
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Table cell error: {msg}");
                self.changed();
                false
            }
        }
    }

    fn resolve_target_table(&self) -> Option<ShapeId> {
        let sel = self.canvas.borrow().selected.first().copied();
        let d = self.doc.borrow();
        let page = d.current_page()?;
        sel.and_then(|id| find_table_for_shape(page, id).map(|(tid, _)| tid))
            .or_else(|| {
                page.shapes
                    .iter()
                    .find_map(|s| find_table_for_shape(page, s.id).map(|(tid, _)| tid))
            })
    }

    /// Appends one row to the selected Table (or the first Table on the active page).
    pub fn add_table_row(&self) -> bool {
        let Some(table_id) = self.resolve_target_table() else {
            self.doc.borrow_mut().status = "Select a table first.".into();
            self.changed();
            return false;
        };
        match self.doc.borrow_mut().add_table_row(table_id) {
            Ok(changed) => {
                if changed {
                    self.changed();
                }
                changed
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Add table row failed: {msg}");
                self.changed();
                false
            }
        }
    }

    /// Appends one column to the selected Table (or the first Table on the active page).
    pub fn add_table_col(&self) -> bool {
        let Some(table_id) = self.resolve_target_table() else {
            self.doc.borrow_mut().status = "Select a table first.".into();
            self.changed();
            return false;
        };
        match self.doc.borrow_mut().add_table_col(table_id) {
            Ok(changed) => {
                if changed {
                    self.changed();
                }
                changed
            }
            Err(msg) => {
                self.doc.borrow_mut().status = format!("Add table column failed: {msg}");
                self.changed();
                false
            }
        }
    }

    /// Compares the current diagram against its open-time baseline snapshot and opens the
    /// floating Diff Summary Panel + visual canvas overlays.
    pub fn compare_with_baseline(&self) {
        let base = self.doc.borrow().baseline.clone();
        self.compare_with_diagram("Baseline", &base);
    }

    /// Compares the current diagram against an external `base` diagram and opens the
    /// floating Diff Summary Panel + visual canvas overlays.
    pub fn compare_with_diagram(&self, source_label: &str, base: &Diagram) {
        let diff = {
            let mut doc = self.doc.borrow_mut();
            let d = diff_diagrams(base, &doc.diagram);
            let added: usize = d
                .pages
                .iter()
                .fold(0usize, |acc, p| acc.saturating_add(p.added));
            let modified: usize = d
                .pages
                .iter()
                .fold(0usize, |acc, p| acc.saturating_add(p.modified));
            let removed: usize = d
                .pages
                .iter()
                .fold(0usize, |acc, p| acc.saturating_add(p.removed));
            doc.status = if d.pages.is_empty() && d.shape_diffs.is_empty() {
                format!("Diff vs {source_label}: no changes detected.")
            } else {
                format!("Diff vs {source_label}: +{added} added, ~{modified} modified, -{removed} removed.")
            };
            d
        };
        *self.active_diff.borrow_mut() = Some(diff);
        *self.diff_source_label.borrow_mut() = source_label.to_string();
        self.diff_open.set(true);
        self.changed();
    }

    /// Clears any active diagram diff overlay and closes the Diff Summary Panel.
    pub fn clear_diff(&self) {
        *self.active_diff.borrow_mut() = None;
        self.diff_source_label.borrow_mut().clear();
        self.diff_open.set(false);
        self.doc.borrow_mut().status = "Cleared diagram diff overlay.".into();
        self.changed();
    }

    /// Jumps to `active_diff.shape_diffs[idx]`, switching pages, centering the camera on
    /// its bounding box (including removed red ghost boxes), and selecting live shapes.
    pub fn jump_to_diff_entry(&self, idx: usize) -> bool {
        let Some(sd) = self
            .active_diff
            .borrow()
            .as_ref()
            .and_then(|d| d.shape_diffs.get(idx).cloned())
        else {
            return false;
        };
        if sd.page_idx < self.doc.borrow().diagram.pages.len() {
            let _ = self.jump_to_page(sd.page_idx);
        }
        let doc = self.doc.borrow();
        let mut cv = self.canvas.borrow_mut();
        cv.editing_group = None;
        cv.text_edit = None;
        if let Some(page) = doc.current_page() {
            if sd.kind != ChangeKind::Removed && page.shape(sd.shape_id).is_some() {
                cv.selected = vec![sd.shape_id];
            } else {
                cv.selected.clear();
            }
            if let Some(bb) = sd.bbox_in {
                let cx = (bb[0] + bb[2]) * 0.5;
                let cy = (bb[1] + bb[3]) * 0.5;
                if cx.is_finite() && cy.is_finite() {
                    cv.camera.center_on_in(page.height_in, cx, cy);
                }
            } else if let Some((cx, cy)) = shape_center_in(page, sd.shape_id) {
                cv.camera.center_on_in(page.height_in, cx, cy);
            }
        }
        drop(cv);
        drop(doc);
        self.changed();
        true
    }

    /// Renders a bounded Markdown changelog for the active diff (or baseline diff if none active).
    pub fn diff_markdown(&self) -> String {
        if let Some(ref d) = *self.active_diff.borrow() {
            return diff_summary_markdown(d);
        }
        let d = self.doc.borrow().diff_against_baseline();
        diff_summary_markdown(&d)
    }

    /// Enters full-window Presentation Mode (`F5`), hiding editing chrome and fitting the active page.
    pub fn enter_presentation_mode(&self) {
        self.palette.borrow_mut().close();
        self.find.borrow_mut().close();
        self.templates_open.set(false);
        self.comments_open.set(false);
        self.validation_open.set(false);
        self.diff_open.set(false);
        self.history_open.set(false);
        self.shortcuts_open.set(false);
        self.format_painter_armed.set(false);
        self.renaming_page.set(None);
        self.renaming_layer.set(None);
        self.inspector_state.borrow_mut().clear_edits();

        self.presentation_mode.set(true);
        let (win_w, win_h) = self.size.get();
        let page_dims = {
            let mut doc = self.doc.borrow_mut();
            let mut cv = self.canvas.borrow_mut();
            let _ = cv.cancel_active(&mut doc);
            cv.selected.clear();
            cv.editing_group = None;
            cv.text_edit = None;
            cv.camera.viewport = Rect::new(0.0, 0.0, win_w.max(64.0), win_h.max(64.0));
            let dims = doc.current_page().map(|p| (p.width_in, p.height_in));
            if let Some((w, h)) = dims {
                cv.camera.fit_page(w, h);
            }
            doc.status = "Presentation Mode (Left/Right/Space to navigate, Esc to exit).".into();
            dims
        };
        let _ = page_dims;
        self.changed();
    }

    /// Exits Presentation Mode (`Esc` / `F5`), restoring normal workspace viewport and chrome.
    pub fn exit_presentation_mode(&self) {
        if !self.presentation_mode.replace(false) {
            return;
        }
        let has_notes = {
            let d = self.doc.borrow();
            !d.notes.is_empty() && !self.notes_dismissed.get()
        };
        let vp = compute_canvas_viewport(
            self.size.get(),
            self.ribbon_state.ribbon.height(),
            self.dock_open.get(),
            self.inspector_open.get(),
            self.rulers_open.get(),
            has_notes,
        );
        let mut cv = self.canvas.borrow_mut();
        cv.camera.viewport = vp;
        if let Some(p) = self.doc.borrow().current_page() {
            cv.camera.fit_page(p.width_in, p.height_in);
        }
        drop(cv);
        self.doc.borrow_mut().status = "Exited Presentation Mode.".into();
        self.changed();
    }

    /// Toggles Presentation Mode (`F5`).
    pub fn toggle_presentation_mode(&self) {
        if self.presentation_mode.get() {
            self.exit_presentation_mode();
        } else {
            self.enter_presentation_mode();
        }
    }

    /// Steps forward (`delta > 0`) or backward (`delta < 0`) across foreground pages in Presentation Mode.
    pub fn presentation_step(&self, delta: isize) -> bool {
        let target_idx = {
            let doc = self.doc.borrow();
            let fg_indices: Vec<usize> = doc
                .diagram
                .pages
                .iter()
                .enumerate()
                .filter(|(_, p)| !p.is_background)
                .map(|(i, _)| i)
                .collect();
            let list: Vec<usize> = if fg_indices.is_empty() {
                (0..doc.diagram.pages.len()).collect()
            } else {
                fg_indices
            };
            if list.is_empty() {
                return false;
            }
            let cur_pos = list.iter().position(|&i| i == doc.page_idx).unwrap_or(0);
            let next_pos = if delta > 0 {
                (cur_pos + delta as usize).min(list.len().saturating_sub(1))
            } else {
                cur_pos.saturating_sub(delta.unsigned_abs())
            };
            if next_pos == cur_pos {
                return false;
            }
            list[next_pos]
        };
        self.jump_to_page(target_idx)
    }

    /// Returns `(current_1based, total)` foreground page indices for the Presentation Mode HUD.
    fn presentation_page_counter(&self) -> (usize, usize) {
        let doc = self.doc.borrow();
        let fg_indices: Vec<usize> = doc
            .diagram
            .pages
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.is_background)
            .map(|(i, _)| i)
            .collect();
        if fg_indices.is_empty() {
            (doc.page_idx + 1, doc.diagram.pages.len().max(1))
        } else {
            let pos = fg_indices
                .iter()
                .position(|&i| i == doc.page_idx)
                .map(|i| i + 1)
                .unwrap_or(1);
            (pos, fg_indices.len())
        }
    }

    /// Follows the first valid resolved hyperlink on the currently selected shape.
    pub fn follow_selected_hyperlink(&self) -> bool {
        let target = {
            let sel = self.canvas.borrow().selected.clone();
            let Some(&sid) = sel.first() else {
                return false;
            };
            let doc = self.doc.borrow();
            let Some(shape) = doc.current_page().and_then(|p| p.shape(sid)) else {
                return false;
            };
            shape
                .hyperlinks
                .iter()
                .find_map(|h| resolve_hyperlink(&doc.diagram, h))
        };
        match target {
            Some(HyperlinkTarget::InternalPage { page_idx, .. }) => self.jump_to_page(page_idx),
            Some(HyperlinkTarget::ExternalUrl(url)) => {
                self.open_uri(&url);
                true
            }
            None => {
                self.doc.borrow_mut().status = "No valid hyperlink on selected shape.".into();
                self.changed();
                false
            }
        }
    }

    /// Opens a shape hyperlink via Monstrator spending the click's Fresco activation token.
    fn open_uri(&self, url: &str) {
        let Some(token) = pergola::clipboard::current_activation() else {
            self.doc.borrow_mut().status =
                "Hyperlink requires a direct user press (no activation token).".into();
            self.changed();
            return;
        };
        let url_owned = url.to_string();
        let sock = monstrator::socket();
        let res = monstrator::open_link(&sock, &url_owned, token, std::time::Duration::from_secs(5));
        self.doc.borrow_mut().status = match res {
            Ok(Ok(())) => format!("Opened link “{url_owned}”."),
            Ok(Err(why)) => format!("Link declined: {why}."),
            Err(e) => format!("Couldn't open link “{url_owned}”: {e}."),
        };
        self.changed();
    }

    /// Sets the Smart Find query string, opens the Find bar, refreshes matches, and focuses the first match.
    pub fn set_find_query(&self, query: &str) {
        let first = {
            let mut f = self.find.borrow_mut();
            f.open();
            f.query.set(TextEdit::new(query));
            f.active_idx = 0;
            let doc = self.doc.borrow();
            f.force_refresh(&doc.diagram, doc.page_idx, doc.generation);
            f.active_match()
        };
        if let Some(m) = first {
            self.focus_find_match(m);
        } else {
            self.changed();
        }
    }

    /// Sets the Smart Find replacement text.
    pub fn set_find_replacement(&self, replacement: &str) {
        self.find.borrow().replacement.set(TextEdit::new(replacement));
        self.changed();
    }

    /// Sets whether Smart Find searches all pages (`true`) or only the active page (`false`).
    pub fn set_find_all_pages(&self, all_pages: bool) {
        let mut f = self.find.borrow_mut();
        f.all_pages = all_pages;
        f.active_idx = 0;
        let doc = self.doc.borrow();
        f.force_refresh(&doc.diagram, doc.page_idx, doc.generation);
        drop(doc);
        drop(f);
        self.changed();
    }

    /// Refreshes Smart Find matches against the current document state.
    pub fn sync_find_matches(&self) {
        let doc = self.doc.borrow();
        self.find
            .borrow_mut()
            .sync_matches(&doc.diagram, doc.page_idx, doc.generation);
    }

    /// Advances to the next Smart Find match, switching pages if needed and centering the viewport.
    pub fn find_next(&self) -> Option<FindMatch> {
        let m = {
            let mut f = self.find.borrow_mut();
            let doc = self.doc.borrow();
            f.sync_matches(&doc.diagram, doc.page_idx, doc.generation);
            f.step_next()
        };
        if let Some(hit) = m {
            self.focus_find_match(hit);
        } else {
            self.changed();
        }
        m
    }

    /// Steps to the previous Smart Find match, switching pages if needed and centering the viewport.
    pub fn find_prev(&self) -> Option<FindMatch> {
        let m = {
            let mut f = self.find.borrow_mut();
            let doc = self.doc.borrow();
            f.sync_matches(&doc.diagram, doc.page_idx, doc.generation);
            f.step_prev()
        };
        if let Some(hit) = m {
            self.focus_find_match(hit);
        } else {
            self.changed();
        }
        m
    }

    /// Switches to `hit.page_idx` if needed, selects `hit.shape_id`, and centers the camera on it.
    fn focus_find_match(&self, hit: FindMatch) {
        let page_changed = {
            let mut doc = self.doc.borrow_mut();
            if doc.page_idx != hit.page_idx && hit.page_idx < doc.diagram.pages.len() {
                doc.select_page(hit.page_idx);
                true
            } else {
                false
            }
        };
        if page_changed {
            self.renaming_page.set(None);
            self.inspector_state.borrow_mut().clear_edits();
        }
        let doc = self.doc.borrow();
        let mut cv = self.canvas.borrow_mut();
        cv.editing_group = None;
        cv.text_edit = None;
        cv.selected = vec![hit.shape_id];
        if let Some(page) = doc.current_page() {
            if let Some((cx, cy)) = shape_center_in(page, hit.shape_id) {
                cv.camera.center_on_in(page.height_in, cx, cy);
            }
        }
        drop(cv);
        drop(doc);
        self.changed();
    }

    /// Replaces the currently active Find match's shape text in a single atomic undoable transaction.
    pub fn find_replace_current(&self) -> bool {
        let (query, replacement, active) = {
            let mut f = self.find.borrow_mut();
            let doc = self.doc.borrow();
            f.sync_matches(&doc.diagram, doc.page_idx, doc.generation);
            (f.query_text(), f.replacement_text(), f.active_match())
        };
        let Some(hit) = active else {
            return false;
        };
        if query.is_empty() {
            return false;
        }
        let mut doc = self.doc.borrow_mut();
        let updated = doc
            .diagram
            .page(hit.page_id)
            .and_then(|p| p.shape(hit.shape_id))
            .map(|sh| find::replace_in_shape_text(&sh.text, &query, &replacement));
        match updated {
            Some(Ok(Some(new_text))) => {
                doc.run(
                    "Replace",
                    vec![DiagramOp::SetShapeText {
                        page_id: hit.page_id,
                        shape_id: hit.shape_id,
                        text: Box::new(new_text),
                    }],
                );
                doc.status = "Replaced 1 match.".into();
                let page_idx = doc.page_idx;
                let gen = doc.generation;
                self.find.borrow_mut().force_refresh(&doc.diagram, page_idx, gen);
                let next_hit = self.find.borrow().active_match();
                drop(doc);
                if let Some(nh) = next_hit {
                    self.focus_find_match(nh);
                } else {
                    self.changed();
                }
                true
            }
            Some(Err(())) => {
                doc.status = "Replacement skipped: text exceeds maximum shape text size.".into();
                drop(doc);
                self.changed();
                false
            }
            _ => false,
        }
    }

    /// Replaces ALL matching shape text across the current Find scope in a SINGLE
    /// atomic undoable/journaled `Doc` transaction.
    pub fn find_replace_all(&self) -> usize {
        let (query, replacement, matches) = {
            let mut f = self.find.borrow_mut();
            let doc = self.doc.borrow();
            f.sync_matches(&doc.diagram, doc.page_idx, doc.generation);
            (f.query_text(), f.replacement_text(), f.matches.clone())
        };
        if query.is_empty() || matches.is_empty() {
            return 0;
        }
        let mut ops = Vec::new();
        let mut skipped_limit = 0usize;
        {
            let doc = self.doc.borrow();
            for m in &matches {
                let Some(sh) = doc.diagram.page(m.page_id).and_then(|p| p.shape(m.shape_id)) else {
                    continue;
                };
                match find::replace_in_shape_text(&sh.text, &query, &replacement) {
                    Ok(Some(new_text)) => {
                        ops.push(DiagramOp::SetShapeText {
                            page_id: m.page_id,
                            shape_id: m.shape_id,
                            text: Box::new(new_text),
                        });
                    }
                    Ok(None) => {}
                    Err(()) => {
                        skipped_limit = skipped_limit.saturating_add(1);
                    }
                }
            }
        }
        let count = ops.len();
        if count > 0 {
            let mut doc = self.doc.borrow_mut();
            doc.run("Replace All", ops);
            doc.status = if skipped_limit > 0 {
                format!("Replaced text in {count} shape(s) ({skipped_limit} skipped over limit).")
            } else {
                format!("Replaced text in {count} shape(s).")
            };
            let page_idx = doc.page_idx;
            let gen = doc.generation;
            self.find.borrow_mut().force_refresh(&doc.diagram, page_idx, gen);
            drop(doc);
            self.changed();
        } else if skipped_limit > 0 {
            self.doc.borrow_mut().status =
                "Replacement skipped: text exceeds maximum shape text size.".into();
            self.changed();
        }
        count
    }

    pub fn run_find_action(&self, action: FindAction) {
        match action {
            FindAction::Next => {
                let _ = self.find_next();
            }
            FindAction::Prev => {
                let _ = self.find_prev();
            }
            FindAction::Replace => {
                let _ = self.find_replace_current();
            }
            FindAction::ReplaceAll => {
                let _ = self.find_replace_all();
            }
            FindAction::ToggleScope => {
                let cur = self.find.borrow().all_pages;
                self.set_find_all_pages(!cur);
            }
            FindAction::Close => {
                self.find.borrow_mut().close();
                self.changed();
            }
        }
    }

    /// Captures Fill, Stroke (incl. Dash & Begin/End Arrows), Shadow, Opacity,
    /// text halo, and base Character style from the primary selected shape.
    pub fn copy_format(&self) -> bool {
        let sel = self.canvas.borrow().selected.clone();
        let Some(&sid) = sel.first() else {
            self.doc.borrow_mut().status = "Select a shape first to copy its style.".into();
            self.changed();
            return false;
        };
        let captured = {
            let doc = self.doc.borrow();
            doc.current_page().and_then(|p| p.shape(sid)).map(|sh| {
                (
                    sh.name.clone(),
                    CopiedFormat {
                        fill: sh.style.fill.clone(),
                        stroke: sh.style.stroke.clone(),
                        shadow: sh.style.shadow,
                        opacity: sh.style.opacity,
                        text_bkgnd: sh.style.text_bkgnd,
                        base_char_style: sh.text.char_styles.first().cloned(),
                    },
                )
            })
        };
        if let Some((name, fmt)) = captured {
            *self.copied_format.borrow_mut() = Some(fmt);
            self.doc.borrow_mut().status =
                format!("Copied style from “{name}” (Ctrl+Shift+V to apply).");
            self.changed();
            true
        } else {
            false
        }
    }

    /// Applies the captured Format Painter style to all unlocked selected shapes
    /// in a single atomic undoable/journaled transaction.
    pub fn paste_format(&self) -> bool {
        let Some(fmt) = self.copied_format.borrow().clone() else {
            self.doc.borrow_mut().status =
                "No copied style yet — press Ctrl+Shift+C on a shape first.".into();
            self.changed();
            return false;
        };
        let sel = self.canvas.borrow().selected.clone();
        if sel.is_empty() {
            return false;
        }
        let mut doc = self.doc.borrow_mut();
        let Some(page_id) = doc.current_page_id() else {
            return false;
        };
        let mut ops = Vec::new();
        let mut applied = 0usize;
        if let Some(page) = doc.current_page() {
            for &sid in &sel {
                let Some(sh) = page.shape(sid) else {
                    continue;
                };
                let (_, _, _, _, locked, _) = page.effective_layer_state(&sh.layer_members);
                if locked {
                    continue;
                }
                let mut next_style = sh.style.clone();
                if !sh.is_1d {
                    next_style.fill = fmt.fill.clone();
                } else if matches!(fmt.fill, Some(Fill::None)) {
                    next_style.fill = Some(Fill::None);
                }
                next_style.stroke = fmt.stroke.clone();
                next_style.shadow = fmt.shadow;
                next_style.opacity = fmt.opacity;
                if fmt.text_bkgnd.is_some() {
                    next_style.text_bkgnd = fmt.text_bkgnd;
                }
                ops.push(DiagramOp::SetShapeStyle {
                    page_id,
                    shape_id: sid,
                    style: Box::new(next_style),
                });
                if let Some(ref base_cs) = fmt.base_char_style {
                    let mut next_text = sh.text.clone();
                    let mut cs = base_cs.clone();
                    if let Some(existing) = next_text.char_styles.first_mut() {
                        cs.ix = existing.ix;
                        *existing = cs;
                    } else {
                        cs.ix = 0;
                        next_text.char_styles.push(cs);
                    }
                    ops.push(DiagramOp::SetShapeText {
                        page_id,
                        shape_id: sid,
                        text: Box::new(next_text),
                    });
                }
                applied = applied.saturating_add(1);
            }
        }
        if ops.is_empty() {
            return false;
        }
        doc.run("Apply Format", ops);
        doc.status = format!("Applied copied style to {applied} shape(s).");
        drop(doc);
        self.changed();
        true
    }

    /// Dispatches keyboard events for palette, inline text editing, and canvas shortcuts.
    pub fn handle_key_event(&self, ev: &Event) {
        let Event::Key {
            kind,
            key,
            modifiers,
            chars,
        } = ev
        else {
            return;
        };
        self.last_mods.set(*modifiers);
        if !kind.pressed() {
            return;
        }
        let cmd = modifiers.ctrl || modifiers.meta;

        // 0. Presentation Mode (`F5`) shortcut and presentation-only navigation keys.
        if !cmd && *key == Key::F(5) {
            self.run_cmd(Cmd::TogglePresentation);
            return;
        }
        if self.presentation_mode.get() {
            match key {
                Key::Escape => self.exit_presentation_mode(),
                Key::Right | Key::PageDown | Key::Enter => {
                    let _ = self.presentation_step(1);
                }
                Key::Left | Key::PageUp | Key::Backspace => {
                    let _ = self.presentation_step(-1);
                }
                Key::Char if !cmd && chars == " " => {
                    let _ = self.presentation_step(1);
                }
                _ => {}
            }
            return;
        }

        // 0b. Ribbon fold (`Ctrl+F1`) and Inspector toggle (`Ctrl+Alt+I`).
        if self.ribbon_state.ribbon.handle_shortcut(ev) {
            self.changed();
            return;
        }
        if cmd && modifiers.alt && !modifiers.shift && *key == Key::Char && chars.eq_ignore_ascii_case("i") {
            self.run_cmd(Cmd::ToggleInspector);
            return;
        }

        // 1. Command Palette (`Ctrl+Shift+P` universal, BEFORE `Ctrl+P` Print, plus Diagram
        //    alias `Ctrl+K`/`Cmd+K`) and Smart Find & Replace (`Ctrl+F`/`Cmd+F`).
        if CommandPaletteState::is_trigger_shortcut(ev) {
            self.run_cmd(Cmd::TogglePalette);
            return;
        }
        if cmd && !modifiers.alt && *key == Key::Char && chars.eq_ignore_ascii_case("k") {
            self.run_cmd(Cmd::TogglePalette);
            return;
        }
        if cmd && !modifiers.alt && *key == Key::Char && chars.eq_ignore_ascii_case("f") {
            self.run_cmd(Cmd::ToggleFind);
            return;
        }

        // 2. If Command Palette is open, route keys there first.
        if self.palette.borrow().open {
            if let Some(choice) = self.palette.borrow_mut().handle_key(ev) {
                if let Some(c) = choice {
                    self.run_cmd(c);
                } else {
                    self.changed();
                }
                return;
            }
        }

        // 3. If inline text editor is active, route keys to `FrameEdit`.
        let has_edit = self.canvas.borrow().text_edit.is_some();
        if has_edit {
            let outcome = {
                let mut cv = self.canvas.borrow_mut();
                let mut doc = self.doc.borrow_mut();
                cv.text_edit
                    .as_mut()
                    .map(|ed| ed.handle_key(&mut doc, ev))
            };
            match outcome {
                Some(Ok(true)) => {
                    self.changed();
                    return;
                }
                Some(Err(commit)) => {
                    let edit = self.canvas.borrow_mut().text_edit.take();
                    if let Some(ed) = edit {
                        if commit {
                            ed.finish(&mut self.doc.borrow_mut());
                        } else {
                            ed.cancel(&mut self.doc.borrow_mut());
                        }
                    }
                    self.changed();
                    return;
                }
                _ => {}
            }
        }

        // 4. Global diagram shortcuts.
        match key {
            Key::Escape => {
                if self.shortcuts_open.replace(false) {
                    self.changed();
                } else if self.templates_open.replace(false) {
                    self.changed();
                } else if self.find.borrow().open {
                    self.find.borrow_mut().close();
                    self.changed();
                } else if self.format_painter_armed.replace(false) {
                    self.changed();
                } else if self.renaming_page.take().is_some() {
                    self.changed();
                } else if self.renaming_layer.take().is_some() {
                    self.changed();
                } else if self.inspector_state.borrow().is_editing() {
                    self.inspector_state.borrow_mut().clear_edits();
                    self.changed();
                } else if self.history_open.replace(false) {
                    self.changed();
                } else if self.diff_open.replace(false) {
                    self.changed();
                } else if self.validation_open.replace(false) {
                    self.changed();
                } else if self.comments_open.replace(false) {
                    self.changed();
                } else if self.canvas.borrow_mut().cancel_active(&mut self.doc.borrow_mut()) {
                    self.changed();
                }
            }
            Key::Delete | Key::Backspace => {
                let in_vertex_with_active = {
                    let cv = self.canvas.borrow();
                    cv.tool == Tool::VertexEdit && cv.active_vertex.is_some()
                };
                if in_vertex_with_active {
                    let res = self
                        .canvas
                        .borrow_mut()
                        .delete_active_vertex(&mut self.doc.borrow_mut());
                    match res {
                        Ok(true) => self.changed(),
                        Ok(false) => {}
                        Err(msg) => {
                            self.doc.borrow_mut().status = format!("Cannot delete vertex: {msg}");
                            self.changed();
                        }
                    }
                } else {
                    self.run_cmd(Cmd::DeleteSelected);
                }
            }
            Key::Enter => {
                let sel = self.canvas.borrow().selected.clone();
                if sel.len() == 1 {
                    let sid = sel[0];
                    let is_group = self
                        .doc
                        .borrow()
                        .current_page()
                        .and_then(|p| p.shape(sid))
                        .is_some_and(|s| s.kind == officina_diagram::model::ShapeKind::Group);
                    if is_group {
                        let mut cv = self.canvas.borrow_mut();
                        cv.editing_group = Some(sid);
                        cv.selected.clear();
                        drop(cv);
                        self.changed();
                    } else if let Some(pid) = self.doc.borrow().current_page_id() {
                        let ed = FrameEdit::begin(&self.doc.borrow(), pid, sid);
                        self.canvas.borrow_mut().text_edit = Some(ed);
                        self.changed();
                    }
                }
            }
            Key::Char if cmd => match chars.to_ascii_lowercase().as_str() {
                "z" if modifiers.shift => self.run_cmd(Cmd::Redo),
                "z" => self.run_cmd(Cmd::Undo),
                "y" => self.run_cmd(Cmd::Redo),
                "b" => self.run_cmd(Cmd::RichTextBold),
                "i" => self.run_cmd(Cmd::RichTextItalic),
                "u" => self.run_cmd(Cmd::RichTextUnderline),
                "c" if modifiers.shift => self.run_cmd(Cmd::CopyFormat),
                "c" => self.run_cmd(Cmd::Copy),
                "x" => self.run_cmd(Cmd::Cut),
                "v" if modifiers.shift => self.run_cmd(Cmd::PasteFormat),
                "v" => self.run_cmd(Cmd::Paste),
                "d" => self.run_cmd(Cmd::Duplicate),
                "a" => self.run_cmd(Cmd::SelectAll),
                "g" if modifiers.shift => self.run_cmd(Cmd::Ungroup),
                "g" => self.run_cmd(Cmd::Group),
                "s" if modifiers.shift => self.run_cmd(Cmd::SaveAs),
                "s" => self.run_cmd(Cmd::Save),
                "o" => self.run_cmd(Cmd::Open),
                "p" if !modifiers.shift => self.run_cmd(Cmd::Print),
                "0" => self.run_cmd(Cmd::ZoomFit),
                "1" => self.run_cmd(Cmd::ZoomReset),
                "+" | "=" => self.run_cmd(Cmd::ZoomIn),
                "-" => self.run_cmd(Cmd::ZoomOut),
                _ => {}
            },
            Key::Char if !cmd => match chars.to_ascii_lowercase().as_str() {
                "v" => {
                    let (tool, sel_len) = {
                        let cv = self.canvas.borrow();
                        (cv.tool, cv.selected.len())
                    };
                    if tool == Tool::VertexEdit {
                        self.run_cmd(Cmd::ToolSelect);
                    } else if tool == Tool::Select && sel_len == 1 {
                        self.run_cmd(Cmd::ToggleVertexEdit);
                    } else {
                        self.run_cmd(Cmd::ToolSelect);
                    }
                }
                "c" => self.run_cmd(Cmd::ToolConnectorOrtho),
                "p" => self.run_cmd(Cmd::ToolPen),
                "d" => self.run_cmd(Cmd::ToolDimension),
                "t" => self.run_cmd(Cmd::ToolText),
                "h" => self.run_cmd(Cmd::ToolPan),
                "m" => self.run_cmd(Cmd::ToggleMinimap),
                "?" => self.run_cmd(Cmd::ToggleShortcuts),
                _ => {}
            },
            _ => {}
        }
    }
}

pub fn compute_canvas_viewport(
    size: (f32, f32),
    ribbon_h: f32,
    dock_open: bool,
    inspector_open: bool,
    rulers_open: bool,
    show_banner: bool,
) -> Rect {
    let (w, h) = size;
    let left = if dock_open { DOCK_W } else { 0.0 };
    let right = if inspector_open { INSPECTOR_W } else { 0.0 };
    let top = ribbon_h + if show_banner { BANNER_H } else { 0.0 };
    let bottom = STATUS_H;
    let ruler = if rulers_open { RULER_SIZE } else { 0.0 };
    Rect::new(
        left + ruler,
        top + ruler,
        (w - left - right - ruler).max(64.0),
        (h - top - bottom - ruler).max(64.0),
    )
}

impl View for DiagramApp {
    fn render(&self, ctx: &mut Ctx) {
        // Execute any queued button/menu actions before building the new frame.
        self.drain_actions();

        if self.find.borrow().open {
            self.sync_find_matches();
        }

        let _ = self.rev.get();
        let ui = self.ui.get();
        let (win_w, win_h) = self.size.get();
        let t = ctx.theme;

        // Full-window Presentation Mode (`F5`): hides all editing chrome, fits page,
        // supports single-click internal/external hyperlinks, and floats a minimal bottom HUD.
        if self.presentation_mode.get() {
            let viewport = Rect::new(0.0, 0.0, win_w.max(64.0), win_h.max(64.0));
            ctx.add(Node::Rect {
                rect: viewport,
                fill: crate::render::rgb(0x111827),
                radius: 0.0,
            });
            {
                let mut cv = self.canvas.borrow_mut();
                if cv.camera.viewport != viewport {
                    cv.camera.viewport = viewport;
                    if let Some(page) = self.doc.borrow().current_page() {
                        cv.camera.fit_page(page.width_in, page.height_in);
                    }
                }
            }
            let frame_stats = {
                let doc_ref = self.doc.borrow();
                let cam = self.canvas.borrow().camera;
                if let Some(page) = doc_ref.current_page() {
                    render_page_paper(ctx, page, &cam);
                }
                let mut cache = self.display_cache.borrow_mut();
                let (items, aabbs, cache_hit) = cache.get_or_build(
                    self.doc_key.get(),
                    &doc_ref.diagram,
                    doc_ref.page_idx,
                    doc_ref.generation,
                    self.fonts.as_ref(),
                );
                let mut stats = render_display_list_cached(
                    ctx,
                    &doc_ref.diagram,
                    self.doc_key.get(),
                    items,
                    aabbs,
                    &cam,
                );
                stats.cache_hit = cache_hit;
                stats
            };
            self.last_stats.set(frame_stats);

            // Full-window hit-catcher: single-click follows hyperlinks; keys navigate/exit.
            ctx.key(0xD1A6_0001);
            let canvas_node = ctx.add(Node::Rect {
                rect: viewport,
                fill: pergola::Color::TRANSPARENT,
                radius: 0.0,
            });
            ctx.focusable(canvas_node);
            ctx.autofocus(canvas_node);
            {
                let app_click = self.clone();
                ctx.on_drag_local(canvas_node, move |phase, local_pt| {
                    if !matches!(phase, pergola::interaction::DragPhase::Start) {
                        return;
                    }
                    let pt = Point::new(local_pt.x + viewport.x(), local_pt.y + viewport.y());
                    let outcome = app_click
                        .canvas
                        .borrow()
                        .click_presentation_hyperlink(&app_click.doc.borrow(), pt);
                    match outcome {
                        CanvasOutcome::JumpToPage(page_idx) => {
                            let _ = app_click.jump_to_page(page_idx);
                        }
                        CanvasOutcome::OpenUri(url) => app_click.open_uri(&url),
                        CanvasOutcome::Changed => app_click.changed(),
                        CanvasOutcome::None => {}
                    }
                });
                let app_key = self.clone();
                ctx.on_key(canvas_node, move |ev| {
                    app_key.handle_key_event(ev);
                });
            }

            // Minimal floating HUD (`Prev` | `Page N / M` | `Next` | `Exit`).
            let (cur_num, total_num) = self.presentation_page_counter();
            let hud_w = 312.0_f32.min((win_w - 24.0).max(220.0));
            let hud_h = 38.0_f32;
            let hud_x = ((win_w - hud_w) * 0.5).max(12.0);
            let hud_y = (win_h - hud_h - 14.0).max(8.0);
            let hud_r = Rect::new(hud_x, hud_y, hud_w, hud_h);
            ctx.add(Node::Rect {
                rect: hud_r,
                fill: pergola::Color::rgba(0.06, 0.09, 0.14, 0.88),
                radius: radius::MD,
            });
            let mut hx = hud_x + 8.0;
            let hy = hud_y + 5.0;
            let a_prev = self.ui_actions.clone();
            let d_prev = self.dirty_flag.clone();
            Button::secondary("Prev")
                .at(hx, hy)
                .width(56.0)
                .on_click(move || {
                    a_prev
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::PresentationPrev));
                    d_prev.store(true, Ordering::Release);
                })
                .render(ctx);
            hx += 62.0;

            let label_w = (hud_w - 196.0).max(60.0);
            ctx.add(Node::Text {
                rect: Rect::new(hx, hud_y + 11.0, label_w, 16.0),
                content: format!("Page {cur_num} / {total_num}"),
                style: TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Semibold,
                    color: pergola::Color::rgba(1.0, 1.0, 1.0, 0.95),
                },
            });
            hx += label_w + 6.0;

            let a_next = self.ui_actions.clone();
            let d_next = self.dirty_flag.clone();
            Button::secondary("Next")
                .at(hx, hy)
                .width(56.0)
                .on_click(move || {
                    a_next
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::PresentationNext));
                    d_next.store(true, Ordering::Release);
                })
                .render(ctx);
            hx += 62.0;

            let a_exit = self.ui_actions.clone();
            let d_exit = self.dirty_flag.clone();
            Button::primary("Exit")
                .tooltip("Exit Presentation Mode (Esc)")
                .at(hx, hy)
                .width(52.0)
                .on_click(move || {
                    a_exit
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::ExitPresentation));
                    d_exit.store(true, Ordering::Release);
                })
                .render(ctx);
            return;
        }

        let dock_open = self.dock_open.get();
        let inspector_open = self.inspector_open.get();
        let rulers_open = self.rulers_open.get();
        let ribbon_h = self.ribbon_state.ribbon.height();
        let has_notes = {
            let d = self.doc.borrow();
            !d.notes.is_empty() && !self.notes_dismissed.get()
        };

        // 1. Root background.
        ctx.add(Node::Rect {
            rect: Rect::new(0.0, 0.0, win_w, win_h),
            fill: t.bg_canvas(),
            radius: 0.0,
        });

        // 2. Top 5-Tab Compact `OfficinaRibbon` (`72 px` expanded / `32 px` folded).
        {
            let snap = {
                let d = self.doc.borrow();
                let cv = self.canvas.borrow();
                let page = d.current_page();
                let first_sh = cv.selected.first().and_then(|&id| page.and_then(|p| p.shape(id)));
                let has_table = first_sh
                    .and_then(|sh| page.and_then(|p| find_table_for_shape(p, sh.id)))
                    .is_some();
                let base = RibbonSnapshot {
                    doc_title: d.name.clone(),
                    doc_dirty: d.dirty,
                    can_undo: d.can_undo(),
                    can_redo: d.can_redo(),
                    undo_label: d.undo_labels().last().cloned(),
                    active_tool: cv.tool,
                    format_painter_armed: self.format_painter_armed.get(),
                    dock_open,
                    inspector_open,
                    show_grid: cv.show_grid,
                    snap_to_grid: cv.snap_to_grid,
                    rulers_open,
                    minimap_open: self.minimap_open.get(),
                    find_open: self.find.borrow().open,
                    comments_open: self.comments_open.get(),
                    validation_open: self.validation_open.get(),
                    validation_count: self.validation_issues.borrow().len(),
                    diff_open: self.diff_open.get(),
                    history_open: self.history_open.get(),
                    shortcuts_open: self.shortcuts_open.get(),
                    templates_open: self.templates_open.get(),
                    active_theme_name: d.diagram.theme.name.clone(),
                    page_jump_code: page.map_or(1, |p| p.routing.line_jump_code),
                    page_is_landscape: page.is_none_or(|p| p.width_in >= p.height_in),
                    sel_count: cv.selected.len(),
                    has_table_selected: has_table,
                    is_connector_selected: false,
                    fill_mode: officina_chrome::FillMode::Solid,
                    fill_color: None,
                    stroke_color: None,
                    stroke_width_pt: 0.75,
                    dash_style: officina_chrome::DashStyle::Solid,
                    begin_arrow: officina_chrome::ArrowheadKind::None,
                    end_arrow: officina_chrome::ArrowheadKind::None,
                    opacity: 1.0,
                    font_format: officina_chrome::FontFormat::default(),
                    conn_route_idx: 0,
                    conn_waypoints: 0,
                };
                RibbonSnapshot::from_shape(first_sh, base)
            };
            let actions = self.ui_actions.clone();
            let dirty = self.dirty_flag.clone();
            ribbon::render_ribbon(ctx, win_w, &self.ribbon_state, &snap, move |rd| {
                actions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(UiAction::Ribbon(rd));
                dirty.store(true, Ordering::Release);
            });
        }

        // 3. Import Notes / Inert Macros Banner.
        let mut content_top = ribbon_h;
        if has_notes {
            let banner = Rect::new(0.0, content_top, win_w, BANNER_H);
            ctx.add(Node::Rect {
                rect: banner,
                fill: crate::render::rgb(0xFEF3C7),
                radius: 0.0,
            });
            let note_text = {
                let d = self.doc.borrow();
                if d.notes.len() == 1 {
                    format!("Import Note: {}", d.notes[0])
                } else {
                    format!("Import Notes ({}): {}", d.notes.len(), d.notes[0])
                }
            };
            ctx.add(Node::Text {
                rect: Rect::new(10.0, content_top + 6.0, (win_w - 90.0).max(80.0), 18.0),
                content: note_text,
                style: TextStyle {
                    family: font::SANS.into(),
                    size: type_size::SM,
                    weight: Weight::Medium,
                    color: crate::render::rgb(0x92400E),
                },
            });
            let actions = self.ui_actions.clone();
            let dirty = self.dirty_flag.clone();
            Button::ghost("Dismiss")
                .at((win_w - 76.0).max(10.0), content_top + 2.0)
                .width(68.0)
                .on_click(move || {
                    actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::DismissNotes));
                    dirty.store(true, Ordering::Release);
                })
                .render(ctx);
            content_top += BANNER_H;
        }

        let content_h = (win_h - content_top - STATUS_H).max(80.0);
        let left_w = if dock_open { DOCK_W } else { 0.0 };
        let right_w = if inspector_open { INSPECTOR_W } else { 0.0 };

        // 4. Collapsible left Visual Stencil & Layer Dock (`164 px`).
        if dock_open {
            let dock_rect = Rect::new(0.0, content_top, DOCK_W, content_h);
            let packs = self.stencils.borrow();
            let doc_ref = self.doc.borrow();
            let actions = self.ui_actions.clone();
            let dirty = self.dirty_flag.clone();
            let renaming_layer = self
                .renaming_layer
                .get()
                .map(|lid| (lid, self.layer_rename_text.clone()));
            stencil_dock::render_dock(
                ctx,
                dock_rect,
                self.dock_tab.get(),
                &packs,
                &doc_ref.diagram.masters,
                self.active_pack.get(),
                self.stencil_search.clone(),
                doc_ref.current_page(),
                renaming_layer,
                &self.dock_ui,
                move |da| {
                    actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Dock(da));
                    dirty.store(true, Ordering::Release);
                },
            );
        }

        // 5. Center Canvas Area (Optional Rulers + Vector Viewport).
        let canvas_outer = Rect::new(
            left_w,
            content_top,
            (win_w - left_w - right_w).max(80.0),
            content_h,
        );
        let ruler_pad = if rulers_open { RULER_SIZE } else { 0.0 };
        let viewport = Rect::new(
            canvas_outer.x() + ruler_pad,
            canvas_outer.y() + ruler_pad,
            (canvas_outer.w() - ruler_pad).max(48.0),
            (canvas_outer.h() - ruler_pad).max(48.0),
        );
        {
            self.canvas.borrow_mut().camera.viewport = viewport;
        }

        // Canvas backdrop (drawn underneath page content).
        ctx.add(Node::Rect {
            rect: viewport,
            fill: crate::render::rgb(0xE5E7EB),
            radius: 0.0,
        });

        // Render in strict z-order: page paper -> snap grid -> cached/culled diagram shapes -> overlays -> rulers.
        let (editing_group_info, mut frame_stats) = {
            let doc_ref = self.doc.borrow();
            let cv = self.canvas.borrow();
            let cam = cv.camera;
            let mut grid_stats = RenderStats::default();
            if let Some(page) = doc_ref.current_page() {
                render_page_paper(ctx, page, &cam);
                if cv.show_grid {
                    render_snap_grid(ctx, page, &cam, &mut grid_stats);
                }
            }
            let mut cache = self.display_cache.borrow_mut();
            let (items, aabbs, cache_hit) = cache.get_or_build(
                self.doc_key.get(),
                &doc_ref.diagram,
                doc_ref.page_idx,
                doc_ref.generation,
                self.fonts.as_ref(),
            );
            let mut stats = render_display_list_cached(
                ctx,
                &doc_ref.diagram,
                self.doc_key.get(),
                items,
                aabbs,
                &cam,
            );
            drop(cache);
            stats.cache_hit = cache_hit;
            stats.grid_fills = grid_stats.grid_fills;
            stats.fills_emitted = stats.fills_emitted.saturating_add(grid_stats.fills_emitted);
            stats.canvas_ops_emitted = stats
                .canvas_ops_emitted
                .saturating_add(grid_stats.fills_emitted);
            let mut group_info = None;
            if let Some(page) = doc_ref.current_page() {
                let caret_screen = cv.text_edit.as_ref().and_then(|ed| ed.caret_screen(page, &cam));
                let mut ov = cv.overlay_state(caret_screen);
                let (fm, fa) = self.find.borrow().page_highlights(page.id);
                ov.find_matches = fm;
                ov.find_active = fa;
                if self.diff_open.get() {
                    if let Some(ref diff) = *self.active_diff.borrow() {
                        ov.diff_highlights = page_diff_highlights(diff, doc_ref.page_idx);
                    }
                }
                render_overlays(ctx, page, &cam, &ov);
                if rulers_open {
                    render_rulers(ctx, page, &cam, canvas_outer);
                }
                if let Some(gid) = cv.editing_group {
                    let gname = page
                        .shape(gid)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| format!("Group.{gid}"));
                    group_info = Some((page.name.clone(), gname));
                }
            }
            (group_info, stats)
        };

        // Transparent interactive hit-catcher above canvas content with a stable key so
        // focus/drag survive scene changes and pointer events always reach the canvas.
        ctx.key(0xD1A6_0001);
        let canvas_node = ctx.add(Node::Rect {
            rect: viewport,
            fill: pergola::Color::TRANSPARENT,
            radius: 0.0,
        });
        ctx.focusable(canvas_node);
        let modal_or_inline_editing = self.palette.borrow().open
            || self.templates_open.get()
            || self.find.borrow().open
            || self.password.get_cloned().open
            || ui.asking
            || self.renaming_page.get().is_some()
            || self.renaming_layer.get().is_some()
            || self.inspector_state.borrow().is_editing();
        if !modal_or_inline_editing {
            ctx.autofocus(canvas_node);
        }
        {
            let app_drag = self.clone();
            ctx.on_drag_local(canvas_node, move |phase, local_pt| {
                let mut cleared_inline = false;
                if matches!(phase, pergola::interaction::DragPhase::Start) {
                    if app_drag.renaming_page.take().is_some() {
                        cleared_inline = true;
                    }
                    if app_drag.renaming_layer.take().is_some() {
                        cleared_inline = true;
                    }
                    let mut ist = app_drag.inspector_state.borrow_mut();
                    if ist.is_editing() {
                        ist.clear_edits();
                        cleared_inline = true;
                    }
                }
                let pt = Point::new(local_pt.x + viewport.x(), local_pt.y + viewport.y());
                let mods = app_drag.last_mods.get();
                let outcome = app_drag
                    .canvas
                    .borrow_mut()
                    .on_drag(&mut app_drag.doc.borrow_mut(), phase, pt, mods);
                match outcome {
                    CanvasOutcome::OpenUri(url) => app_drag.open_uri(&url),
                    CanvasOutcome::JumpToPage(page_idx) => {
                        let _ = app_drag.jump_to_page(page_idx);
                    }
                    CanvasOutcome::Changed => app_drag.changed(),
                    CanvasOutcome::None if cleared_inline => app_drag.changed(),
                    CanvasOutcome::None => {}
                }
            });
            let app_ptr = self.clone();
            ctx.on_pointer_local(canvas_node, move |opt| {
                let abs = opt.map(|p| Point::new(p.x + viewport.x(), p.y + viewport.y()));
                let changed = app_ptr.canvas.borrow_mut().on_hover(&app_ptr.doc.borrow(), abs);
                if changed {
                    app_ptr.changed();
                }
            });
            let app_scroll = self.clone();
            ctx.on_scroll(canvas_node, move |si| {
                match si.kind {
                    ScrollKind::Wheel {
                        at,
                        dx,
                        dy,
                        modifiers,
                        ..
                    } => {
                        let mut cv = app_scroll.canvas.borrow_mut();
                        if modifiers.ctrl || modifiers.meta {
                            let pivot = at.unwrap_or_else(|| {
                                Point::new(
                                    cv.camera.viewport.x() + cv.camera.viewport.w() * 0.5,
                                    cv.camera.viewport.y() + cv.camera.viewport.h() * 0.5,
                                )
                            });
                            let factor = if dy < 0.0 { 1.15 } else { 1.0 / 1.15 };
                            let next = cv.camera.zoom * factor;
                            cv.camera.zoom_at(next, pivot);
                        } else {
                            cv.camera.origin_x -= dx as f64;
                            cv.camera.origin_y -= dy as f64;
                        }
                        drop(cv);
                        app_scroll.changed();
                    }
                    ScrollKind::Magnify { at, scale, .. } => {
                        let mut cv = app_scroll.canvas.borrow_mut();
                        let next = cv.camera.zoom * scale as f64;
                        cv.camera.zoom_at(next, at);
                        drop(cv);
                        app_scroll.changed();
                    }
                    _ => {}
                }
            });
            let app_key = self.clone();
            ctx.on_key(canvas_node, move |ev| {
                app_key.handle_key_event(ev);
            });
        }

        // 5b. In-group editing breadcrumb bar (above canvas hit-catcher so Exit button is clickable).
        if let Some((page_name, group_name)) = editing_group_info {
            let bar_w = (viewport.w() - 24.0).min(380.0).max(180.0);
            let bar_r = Rect::new(viewport.x() + 12.0, viewport.y() + 8.0, bar_w, 28.0);
            ctx.add(Node::Rect {
                rect: bar_r,
                fill: t.bg_elevated(),
                radius: radius::MD,
            });
            ctx.add(Node::Text {
                rect: Rect::new(bar_r.x() + 10.0, bar_r.y() + 6.0, (bar_w - 118.0).max(60.0), 16.0),
                content: format!("{page_name} > {group_name}"),
                style: TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Semibold,
                    color: crate::render::rgb(0x7C3AED),
                },
            });
            let actions = self.ui_actions.clone();
            let dirty = self.dirty_flag.clone();
            Button::secondary("Exit Group (Esc)")
                .at(bar_r.x() + bar_w - 106.0, bar_r.y() + 2.0)
                .width(102.0)
                .on_click(move || {
                    actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::ExitGroupEdit));
                    dirty.store(true, Ordering::Release);
                })
                .render(ctx);
        }

        // 5c. Canvas Mini-map / Overview Navigator (bottom-right of canvas viewport, < 120 ops).
        if self.minimap_open.get() {
            let mm_layout = {
                let doc_ref = self.doc.borrow();
                let cv = self.canvas.borrow();
                doc_ref.current_page().and_then(|page| {
                    let layout = compute_minimap_layout(viewport, page)?;
                    let ops = render_minimap(
                        ctx,
                        &doc_ref.diagram,
                        page,
                        &cv.camera,
                        &cv.selected,
                        &layout,
                    );
                    frame_stats.minimap_ops_emitted = ops;
                    Some(layout)
                })
            };
            if let Some(layout) = mm_layout {
                ctx.key(0xD1A6_0002);
                let mm_node = ctx.add(Node::Rect {
                    rect: layout.box_rect,
                    fill: pergola::Color::TRANSPARENT,
                    radius: 6.0,
                });
                let app_mm = self.clone();
                ctx.on_drag_local(mm_node, move |phase, local_pt| {
                    if matches!(
                        phase,
                        pergola::interaction::DragPhase::Start
                            | pergola::interaction::DragPhase::Move
                    ) {
                        let abs = Point::new(
                            local_pt.x + layout.box_rect.x(),
                            local_pt.y + layout.box_rect.y(),
                        );
                        let (tx, ty) = layout.screen_to_in(abs);
                        let page_h = app_mm
                            .doc
                            .borrow()
                            .current_page()
                            .map_or(layout.page_h_in, |p| p.height_in);
                        app_mm.canvas.borrow_mut().camera.center_on_in(page_h, tx, ty);
                        app_mm.changed();
                    }
                });
            }
        }
        self.last_stats.set(frame_stats);

        // 5d. Floating Smart Find & Replace bar (`Cmd+F` / `Ctrl+F`).
        {
            let fstate = self.find.borrow().clone();
            if fstate.open {
                let actions = self.ui_actions.clone();
                let dirty = self.dirty_flag.clone();
                find::render_find_bar(ctx, viewport, &fstate, move |fa| {
                    actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Find(fa));
                    dirty.store(true, Ordering::Release);
                });
            }
        }

        // 6. Right-hand Scrollable Tabbed Contextual Inspector Panel (`248 px`, hidden by default).
        if inspector_open {
            let insp_rect = Rect::new(win_w - INSPECTOR_W, content_top, INSPECTOR_W, content_h);
            let doc_ref = self.doc.borrow();
            let sel = self.canvas.borrow().selected.clone();
            let ist = self.inspector_state.borrow().clone();
            let actions = self.ui_actions.clone();
            let dirty = self.dirty_flag.clone();
            let a_cls = self.ui_actions.clone();
            let d_cls = self.dirty_flag.clone();
            inspector::render_inspector(
                ctx,
                insp_rect,
                doc_ref.current_page(),
                &doc_ref.diagram.theme.name,
                &sel,
                self.shapesheet_open.get(),
                &ist,
                move |ia| {
                    actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Inspector(ia));
                    dirty.store(true, Ordering::Release);
                },
                move || {
                    a_cls
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::CloseInspector);
                    d_cls.store(true, Ordering::Release);
                },
            );
        }

        // 7. Unified Bottom `28 px` `ZoomStatusBar` (Compact Page Tabs + `+` + `⋯` + Quiet Status + View Toggles + Zoom HUD).
        let status_y = (win_h - STATUS_H).max(0.0);
        let status_rect = Rect::new(0.0, status_y, win_w, STATUS_H);
        let (cam_zoom, show_grid, snap_to_grid, quiet_status, pages_snap, active_page_idx) = {
            let d = self.doc.borrow();
            let cv = self.canvas.borrow();
            let shape_count = d.current_page().map_or(0, |p| p.shapes.len());
            let sel_count = cv.selected.len();
            let summary = if d.status.is_empty() {
                format!(
                    "Shapes: {shape_count} · Sel: {sel_count} · {:.2}, {:.2} in",
                    cv.cursor_in.0, cv.cursor_in.1
                )
            } else {
                format!(
                    "Shapes: {shape_count} · Sel: {sel_count} · {}",
                    d.status
                )
            };
            (
                cv.camera.zoom,
                cv.show_grid,
                cv.snap_to_grid,
                summary,
                d.diagram.pages.clone(),
                d.page_idx,
            )
        };
        let clamped_zoom = cam_zoom.clamp(self.zoom_state.min, self.zoom_state.max);
        if (self.zoom_state.zoom.get() - clamped_zoom).abs() > 1e-4 {
            self.zoom_state.zoom.set(clamped_zoom);
        }

        let renaming_page = self
            .renaming_page
            .get()
            .map(|idx| (idx, self.page_rename_text.clone()));
        let page_ops_menu = self.dock_ui.page_ops_menu.clone();
        let a_dock = self.ui_actions.clone();
        let d_dock = self.dirty_flag.clone();

        let a_gr = self.ui_actions.clone();
        let d_gr = self.dirty_flag.clone();
        let a_sn = self.ui_actions.clone();
        let d_sn = self.dirty_flag.clone();
        let a_rl = self.ui_actions.clone();
        let d_rl = self.dirty_flag.clone();
        let a_mm = self.ui_actions.clone();
        let d_mm = self.dirty_flag.clone();
        let a_zm = self.ui_actions.clone();
        let d_zm = self.dirty_flag.clone();

        ZoomStatusBar::new(status_rect, self.zoom_state.clone(), move |za| {
            a_zm.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(UiAction::Zoom(za));
            d_zm.store(true, Ordering::Release);
        })
        .left_slot(move |ctx, left_r| {
            let actions = a_dock.clone();
            let dirty = d_dock.clone();
            stencil_dock::render_page_tabs_inline(
                ctx,
                left_r,
                &pages_snap,
                active_page_idx,
                renaming_page.clone(),
                page_ops_menu.clone(),
                &quiet_status,
                move |da| {
                    actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Dock(da));
                    dirty.store(true, Ordering::Release);
                },
            );
        })
        .toggles(vec![
            StatusToggle::new("Grid", phosphor::GRID_NINE, "Toggle Snap Grid", show_grid, move || {
                a_gr.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(UiAction::Cmd(Cmd::ToggleGrid));
                d_gr.store(true, Ordering::Release);
            }),
            StatusToggle::new("Snap", phosphor::MAGNET, "Toggle Snap to Grid", snap_to_grid, move || {
                a_sn.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(UiAction::Cmd(Cmd::ToggleSnap));
                d_sn.store(true, Ordering::Release);
            }),
            StatusToggle::new("Rulers", phosphor::RULER, "Toggle Rulers", rulers_open, move || {
                a_rl.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(UiAction::Cmd(Cmd::ToggleRulers));
                d_rl.store(true, Ordering::Release);
            }),
            StatusToggle::new("Map", phosphor::MAP_TRIFOLD, "Toggle Mini-map  M", self.minimap_open.get(), move || {
                a_mm.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(UiAction::Cmd(Cmd::ToggleMinimap));
                d_mm.store(true, Ordering::Release);
            }),
        ])
        .render(ctx);

        // 9. Command Palette Overlay (`Cmd+K` / `Ctrl+K`).
        {
            let pal = self.palette.borrow().clone();
            if pal.open {
                let a_pick = self.ui_actions.clone();
                let d_pick = self.dirty_flag.clone();
                let a_close = self.ui_actions.clone();
                let d_close = self.dirty_flag.clone();
                palette::render_palette(
                    ctx,
                    win_w,
                    win_h,
                    &pal,
                    move |c| {
                        let mut g = a_pick.lock().unwrap_or_else(|e| e.into_inner());
                        g.push(UiAction::ClosePalette);
                        g.push(UiAction::Cmd(c));
                        d_pick.store(true, Ordering::Release);
                    },
                    move || {
                        a_close
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::ClosePalette);
                        d_close.store(true, Ordering::Release);
                    },
                );
            }
        }

        // 9b. Comments Review Panel overlay (when toggled open).
        if self.comments_open.get() {
            let doc_ref = self.doc.borrow();
            if let Some(pid) = doc_ref.current_page_id() {
                let panel_w = 280.0_f32.min((viewport.w() - 24.0).max(200.0));
                let panel_h = (content_h - 24.0).clamp(160.0, 440.0);
                let panel_x = (viewport.x() + viewport.w() - panel_w - 12.0).max(12.0);
                let panel_y = content_top + 12.0;
                let panel_r = Rect::new(panel_x, panel_y, panel_w, panel_h);
                let ist = self.inspector_state.borrow().clone();
                let a_act = self.ui_actions.clone();
                let d_act = self.dirty_flag.clone();
                let a_cls = self.ui_actions.clone();
                let d_cls = self.dirty_flag.clone();
                inspector::render_comments_panel(
                    ctx,
                    panel_r,
                    &doc_ref.diagram,
                    pid,
                    &ist,
                    move |ia| {
                        a_act
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Inspector(ia));
                        d_act.store(true, Ordering::Release);
                    },
                    move || {
                        a_cls
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::ToggleComments));
                        d_cls.store(true, Ordering::Release);
                    },
                );
            }
        }

        // 9b2. Check Diagram / Validation Panel overlay (when toggled open).
        if self.validation_open.get() {
            let panel_w = 320.0_f32.min((viewport.w() - 24.0).max(220.0));
            let panel_h = (content_h - 24.0).clamp(160.0, 460.0);
            let panel_x = (viewport.x() + 12.0).max(12.0);
            let panel_y = content_top + 12.0;
            let panel_r = Rect::new(panel_x, panel_y, panel_w, panel_h);
            let issues = self.validation_issues.borrow().clone();
            let a_chk = self.ui_actions.clone();
            let d_chk = self.dirty_flag.clone();
            let a_fix = self.ui_actions.clone();
            let d_fix = self.dirty_flag.clone();
            let a_jmp = self.ui_actions.clone();
            let d_jmp = self.dirty_flag.clone();
            let a_cls = self.ui_actions.clone();
            let d_cls = self.dirty_flag.clone();
            inspector::render_validation_panel(
                ctx,
                panel_r,
                &issues,
                move || {
                    a_chk
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::CheckDiagram));
                    d_chk.store(true, Ordering::Release);
                },
                move || {
                    a_fix
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::AutoFixOutOfBounds));
                    d_fix.store(true, Ordering::Release);
                },
                move |idx| {
                    a_jmp
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::JumpToIssue(idx));
                    d_jmp.store(true, Ordering::Release);
                },
                move || {
                    a_cls
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::CloseValidation);
                    d_cls.store(true, Ordering::Release);
                },
            );
        }

        // 9b3. Diagram Diff Summary Panel overlay (when toggled open).
        if self.diff_open.get() {
            if let Some(diff_snap) = self.active_diff.borrow().clone() {
                let panel_w = 328.0_f32.min((viewport.w() - 24.0).max(220.0));
                let panel_h = (content_h - 24.0).clamp(180.0, 460.0);
                let panel_x = if self.validation_open.get() {
                    (viewport.x() + viewport.w() - panel_w - 12.0).max(viewport.x() + 12.0)
                } else {
                    (viewport.x() + 12.0).max(12.0)
                };
                let panel_y = content_top + 12.0;
                let panel_r = Rect::new(panel_x, panel_y, panel_w, panel_h);
                let src_label = self.diff_source_label.borrow().clone();
                let a_file = self.ui_actions.clone();
                let d_file = self.dirty_flag.clone();
                let a_md = self.ui_actions.clone();
                let d_md = self.dirty_flag.clone();
                let a_clr = self.ui_actions.clone();
                let d_clr = self.dirty_flag.clone();
                let a_jmp = self.ui_actions.clone();
                let d_jmp = self.dirty_flag.clone();
                let a_cls = self.ui_actions.clone();
                let d_cls = self.dirty_flag.clone();
                inspector::render_diff_panel(
                    ctx,
                    panel_r,
                    &src_label,
                    &diff_snap,
                    move || {
                        a_file
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::CompareWithFile));
                        d_file.store(true, Ordering::Release);
                    },
                    move || {
                        a_md.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::ExportDiffMarkdown));
                        d_md.store(true, Ordering::Release);
                    },
                    move || {
                        a_clr
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::ClearDiff));
                        d_clr.store(true, Ordering::Release);
                    },
                    move |idx| {
                        a_jmp
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::JumpToDiff(idx));
                        d_jmp.store(true, Ordering::Release);
                    },
                    move || {
                        a_cls
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::CloseDiff);
                        d_cls.store(true, Ordering::Release);
                    },
                );
            }
        }

        // 9b4. Floating Undo History panel overlay (when toggled open).
        if self.history_open.get() {
            let panel_w = 296.0_f32.min((viewport.w() - 24.0).max(200.0));
            let panel_h = (content_h - 24.0).clamp(180.0, 420.0);
            let panel_x = (viewport.x() + viewport.w() - panel_w - 12.0).max(viewport.x() + 12.0);
            let panel_y = content_top + 12.0;
            let panel_r = Rect::new(panel_x, panel_y, panel_w, panel_h);
            let (undo_labels, redo_labels) = {
                let d = self.doc.borrow();
                (d.undo_labels().to_vec(), d.redo_labels().to_vec())
            };
            let a_undo = self.ui_actions.clone();
            let d_undo = self.dirty_flag.clone();
            let a_redo = self.ui_actions.clone();
            let d_redo = self.dirty_flag.clone();
            let a_cls = self.ui_actions.clone();
            let d_cls = self.dirty_flag.clone();
            inspector::render_history_panel(
                ctx,
                panel_r,
                &undo_labels,
                &redo_labels,
                move || {
                    a_undo
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::Undo));
                    d_undo.store(true, Ordering::Release);
                },
                move || {
                    a_redo
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::Redo));
                    d_redo.store(true, Ordering::Release);
                },
                move || {
                    a_cls
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::CloseHistory);
                    d_cls.store(true, Ordering::Release);
                },
            );
        }

        // 9b5. Centered Keyboard Shortcuts overlay (`?`, `Esc` to close).
        if self.shortcuts_open.get() {
            let a_cls = self.ui_actions.clone();
            let d_cls = self.dirty_flag.clone();
            inspector::render_shortcuts_panel(ctx, win_w, win_h, move || {
                a_cls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(UiAction::CloseShortcuts);
                d_cls.store(true, Ordering::Release);
            });
        }

        // 9c. New-from-Template Gallery modal dialog (all 6 built-in templates).
        if self.templates_open.get() {
            let a_pick = self.ui_actions.clone();
            let d_pick = self.dirty_flag.clone();
            let a_close = self.ui_actions.clone();
            let d_close = self.dirty_flag.clone();
            ctx.overlay(move |ctx| {
                let scrim = ctx.add(Node::Rect {
                    rect: Rect::new(0.0, 0.0, win_w, win_h),
                    fill: pergola::Color::rgba(0.0, 0.0, 0.0, 0.28),
                    radius: 0.0,
                });
                let ac = a_close.clone();
                let dc = d_close.clone();
                ctx.on_click(scrim, move || {
                    ac.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(UiAction::Cmd(Cmd::ToggleTemplates));
                    dc.store(true, Ordering::Release);
                });

                let w = 520.0_f32.min((win_w - 40.0).max(300.0));
                let h = 396.0_f32.min((win_h - 80.0).max(320.0));
                let x = ((win_w - w) * 0.5).max(16.0);
                let y = ((win_h - h) * 0.40).max(48.0);
                let panel = Rect::new(x, y, w, h);
                ctx.add(Node::Rect {
                    rect: panel,
                    fill: t.border_default(),
                    radius: radius::MD,
                });
                ctx.add(Node::Rect {
                    rect: Rect::new(x + 1.0, y + 1.0, w - 2.0, h - 2.0),
                    fill: t.bg_elevated(),
                    radius: radius::MD,
                });
                ctx.add(Node::Text {
                    rect: Rect::new(x + 14.0, y + 12.0, w - 80.0, 20.0),
                    content: "New from Template Gallery".into(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::MD,
                        weight: Weight::Semibold,
                        color: t.text_primary(),
                    },
                });
                let ac2 = a_close.clone();
                let dc2 = d_close.clone();
                Button::ghost("Close")
                    .at(x + w - 68.0, y + 8.0)
                    .width(56.0)
                    .on_click(move || {
                        ac2.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::ToggleTemplates));
                        dc2.store(true, Ordering::Release);
                    })
                    .render(ctx);

                let pad = 14.0;
                let col_w = (w - pad * 3.0) * 0.5;
                let card_h = 76.0;
                let cmds = [
                    Cmd::NewTemplateSystemArch,
                    Cmd::NewTemplateMicroservices,
                    Cmd::NewTemplateBpmn,
                    Cmd::NewTemplateOrgChart,
                    Cmd::NewTemplateErSchema,
                    Cmd::NewTemplateFloorPlan,
                    Cmd::NewTemplateMindMap,
                    Cmd::NewTemplateTimeline,
                ];
                for (idx, info) in builtin_templates().iter().enumerate() {
                    let col = (idx % 2) as f32;
                    let row = (idx / 2) as f32;
                    let cx = x + pad + col * (col_w + pad);
                    let cy = y + 44.0 + row * (card_h + 8.0);
                    let cmd = cmds.get(idx).copied().unwrap_or(Cmd::NewTemplateSystemArch);
                    let ap = a_pick.clone();
                    let dp = d_pick.clone();
                    Button::secondary(format!("{} [{}]", info.name, info.category))
                        .tooltip(info.description)
                        .at(cx, cy)
                        .width(col_w)
                        .on_click(move || {
                            ap.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(UiAction::Cmd(cmd));
                            dp.store(true, Ordering::Release);
                        })
                        .render(ctx);
                    ctx.add(Node::Text {
                        rect: Rect::new(cx + 4.0, cy + 32.0, col_w - 8.0, 40.0),
                        content: info.description.into(),
                        style: TextStyle {
                            family: font::SANS.into(),
                            size: type_size::XS,
                            weight: Weight::Regular,
                            color: t.text_secondary(),
                        },
                    });
                }
            });
        }

        // 10. Password Bar Overlay.
        let pw_bar = self.password.get_cloned();
        if pw_bar.open {
            let pw_state = self.password_text.clone();
            let a_ok = self.ui_actions.clone();
            let d_ok = self.dirty_flag.clone();
            let a_cancel = self.ui_actions.clone();
            let d_cancel = self.dirty_flag.clone();
            ctx.overlay(move |ctx| {
                let box_r = Rect::new(((win_w - 380.0) * 0.5).max(16.0), 64.0, 380.0, 108.0);
                ctx.add(Node::Rect {
                    rect: box_r,
                    fill: t.bg_elevated(),
                    radius: radius::MD,
                });
                ctx.add(Node::Text {
                    rect: Rect::new(box_r.x() + 12.0, box_r.y() + 10.0, 356.0, 18.0),
                    content: pw_bar.prompt.clone(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::SM,
                        weight: Weight::Medium,
                        color: t.text_primary(),
                    },
                });
                let a_sub = a_ok.clone();
                let d_sub = d_ok.clone();
                TextField::new(pw_state)
                    .placeholder("Password")
                    .autofocus(true)
                    .at(box_r.x() + 12.0, box_r.y() + 34.0)
                    .width(356.0)
                    .on_submit(move |_| {
                        a_sub
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::PasswordDone));
                        d_sub.store(true, Ordering::Release);
                    })
                    .render(ctx);
                Button::primary("Unlock")
                    .at(box_r.x() + 200.0, box_r.y() + 72.0)
                    .width(80.0)
                    .on_click(move || {
                        a_ok.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::PasswordDone));
                        d_ok.store(true, Ordering::Release);
                    })
                    .render(ctx);
                Button::secondary("Cancel")
                    .at(box_r.x() + 288.0, box_r.y() + 72.0)
                    .width(80.0)
                    .on_click(move || {
                        a_cancel
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::PasswordClose));
                        d_cancel.store(true, Ordering::Release);
                    })
                    .render(ctx);
            });
        }

        // 11. Unsaved-changes close prompt.
        if self.closing.get() {
            let a1 = self.ui_actions.clone();
            let d1 = self.dirty_flag.clone();
            let a2 = self.ui_actions.clone();
            let d2 = self.dirty_flag.clone();
            let a3 = self.ui_actions.clone();
            let d3 = self.dirty_flag.clone();
            ctx.overlay(move |ctx| {
                let box_r = Rect::new(((win_w - 360.0) * 0.5).max(16.0), 80.0, 360.0, 96.0);
                ctx.add(Node::Rect {
                    rect: box_r,
                    fill: t.bg_elevated(),
                    radius: radius::MD,
                });
                ctx.add(Node::Text {
                    rect: Rect::new(box_r.x() + 14.0, box_r.y() + 14.0, 332.0, 20.0),
                    content: "Save changes before closing?".into(),
                    style: TextStyle {
                        family: font::SANS.into(),
                        size: type_size::MD,
                        weight: Weight::Medium,
                        color: t.text_primary(),
                    },
                });
                Button::primary("Save")
                    .at(box_r.x() + 14.0, box_r.y() + 52.0)
                    .width(96.0)
                    .on_click(move || {
                        a1.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::CloseSave));
                        d1.store(true, Ordering::Release);
                    })
                    .render(ctx);
                Button::destructive("Don't Save")
                    .at(box_r.x() + 120.0, box_r.y() + 52.0)
                    .width(104.0)
                    .on_click(move || {
                        a2.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::CloseDiscard));
                        d2.store(true, Ordering::Release);
                    })
                    .render(ctx);
                Button::secondary("Cancel")
                    .at(box_r.x() + 234.0, box_r.y() + 52.0)
                    .width(110.0)
                    .on_click(move || {
                        a3.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(UiAction::Cmd(Cmd::CloseCancel));
                        d3.store(true, Ordering::Release);
                    })
                    .render(ctx);
            });
        }

        // 12. Limen Picker / Print Sheet embed slot when active.
        if ui.asking {
            let slot_r = Rect::new(0.0, 0.0, win_w, win_h);
            ctx.overlay(move |ctx| {
                let id = ctx.add(Node::Rect {
                    rect: slot_r,
                    fill: pergola::Color::rgba(0.0, 0.0, 0.0, 0.15),
                    radius: 0.0,
                });
                ctx.slot(id, PICKER_SLOT);
            });
        }
    }
}
