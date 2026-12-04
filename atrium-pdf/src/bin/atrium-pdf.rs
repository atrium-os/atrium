//! atrium-pdf: the `pdf-viewer` child (folium.md §8) and standalone Atrium PDF app.
//!
//! As a Limen child it is started by limend through portcullisd, jailed:
//! its stdin is the Limen channel and the first descriptor on it an
//! embed-only frescod connection. It opens one chromeless window there, waits
//! for `Load` with the PDF's descriptor, and shows the pages in a column that
//! scrolls and zooms with Pergola's `ScrollView`. Pages are drawn as tiles
//! at the painted size by the engine's workers (`atrium_pdf::Engine`).
//!
//! In standalone mode (`--file`), it opens a `1280×720` Atrium Signature window
//! with `atrium-chrome` `HeaderBar` + `CapsuleTabs`, collapsible `InspectorShell`,
//! `ZoomStatusBar`, and `CommandPalette`.
//!
//!   atrium-pdf                         # as a Limen child (chromeless)
//!   atrium-pdf --file doc.pdf [--dark] # standalone Atrium PDF window
//!   atrium-pdf --bench doc.pdf [WIDTH] # no window: time to open and
//!                                      # to draw the first screen

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_chrome::{
    truncate_to_width, AppMark, CapsuleTab, CommandPalette, CommandPaletteState, HeaderBar,
    InspectorSection, InspectorShell, InspectorState, InspectorTab, PaletteEntry, QuickAccessBar,
    QuickAction, ZoomAction, ZoomState, ZoomStatusBar, HEADER_BAR_H, INSPECTOR_WIDTH,
    STATUS_BAR_H,
};
use atrium_pdf::{
    normalize_rotation, rotated_size, Engine, Fit, Key, Layout, OpenError, OutlineItem,
    OutlineTarget, TileCache, TILE, TILE_CACHE_BYTES,
};
use limen::pdf_viewer::{cut, error, ToChild, ToParent, TITLE_MAX};
use limen::proto::{ChildEvent, EmbedId};
use pergola::event::{Event as PergolaEvent, Key as PergolaKey, KeyEventKind};
use pergola::geom::{Axis, Rect};
use pergola::layout::FlexStyle;
use pergola::node::{Image, Node};
use pergola::reactive::Mutable;
use pergola::theme::{font, radius, space, type_size, Semantic, Weight};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::scroll_view::{ScrollState, ScrollView};
use pergola::widgets::{phosphor, Button};
use pergola::window::StepResult;
use pergola::{App, Color, SizeSpec, TextStyle, Window, WindowDesc};

/// How long a step waits for frescod before the channel and the workers
/// are looked at.
const TICK: Duration = Duration::from_millis(16);

/// Standalone default window geometry (fits 1280×720 cleanly without clipping).
const STANDALONE_W: u32 = 1280;
const STANDALONE_H: u32 = 720;

/// Maximum flattened outline items rendered in the Inspector so hostile PDFs
/// cannot exceed the chrome op budget.
const MAX_OUTLINE_ITEMS: usize = 64;
/// Maximum page rows rendered at once in the Inspector Pages tab.
const MAX_PAGE_ROWS: usize = 32;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-pdf: {msg}");
    std::process::exit(1)
}

/// What the window shows instead of pages.
#[derive(Clone, PartialEq)]
enum Note {
    None,
    Opening,
    Says(String),
}

/// The tiles the last render wanted, for the engine.
#[derive(Default)]
struct Wants {
    keys: Vec<Key>,
    changed: bool,
}

/// One flattened outline/bookmark entry shown in the Inspector `Pages` tab.
#[derive(Clone, PartialEq)]
struct FlatOutline {
    title: String,
    depth: usize,
    page: Option<usize>,
}

/// Document metadata & structural summary displayed by standalone chrome.
#[derive(Clone, Default, PartialEq)]
struct DocMeta {
    file_name: String,
    title: Option<String>,
    author: Option<String>,
    subject: Option<String>,
    creator: Option<String>,
    producer: Option<String>,
    created: Option<String>,
    modified: Option<String>,
    pdf_version: Option<(u8, u8)>,
    encrypted: bool,
    locked: bool,
    repaired: bool,
    tree_damaged: bool,
    page_count: usize,
    page_labels: Vec<String>,
    outline: Vec<FlatOutline>,
}

impl DocMeta {
    fn header_title(&self) -> String {
        if !self.file_name.is_empty() {
            self.file_name.clone()
        } else if let Some(t) = &self.title {
            if !t.is_empty() {
                return t.clone();
            }
            "Atrium PDF".into()
        } else {
            "Atrium PDF".into()
        }
    }

    fn page_label(&self, index: usize) -> String {
        self.page_labels
            .get(index)
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| (index + 1).to_string())
    }
}

/// UI actions queued by chrome widgets, keyboard shortcuts, and Command Palette.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PdfAction {
    Print,
    RotateCw,
    RotateCcw,
    PrevPage,
    NextPage,
    FirstPage,
    LastPage,
    GoToPage(usize),
    FitWidth,
    FitPage,
    ActualSize,
    ZoomIn,
    ZoomOut,
    SetZoom(f64),
    ToggleInspector,
    Relayout,
}

fn flatten_outline(items: &[OutlineItem], depth: usize, out: &mut Vec<FlatOutline>) {
    for item in items {
        if out.len() >= MAX_OUTLINE_ITEMS {
            return;
        }
        let page = match &item.target {
            Some(OutlineTarget::Page { index, .. }) => Some(*index),
            _ => None,
        };
        let title = item.title.trim();
        if !title.is_empty() {
            out.push(FlatOutline {
                title: title.to_string(),
                depth: depth.min(4),
                page,
            });
        }
        if !item.children.is_empty() && depth < 4 {
            flatten_outline(&item.children, depth + 1, out);
        }
    }
}

fn build_palette_entries() -> Vec<PaletteEntry<PdfAction>> {
    vec![
        PaletteEntry::new("Print…", PdfAction::Print)
            .category("File")
            .shortcut("Ctrl+P"),
        PaletteEntry::new("Rotate Clockwise", PdfAction::RotateCw)
            .category("View")
            .shortcut("R"),
        PaletteEntry::new("Rotate Counterclockwise", PdfAction::RotateCcw)
            .category("View")
            .shortcut("Shift+R"),
        PaletteEntry::new("Next Page", PdfAction::NextPage)
            .category("Navigate")
            .shortcut("PgDn"),
        PaletteEntry::new("Previous Page", PdfAction::PrevPage)
            .category("Navigate")
            .shortcut("PgUp"),
        PaletteEntry::new("First Page", PdfAction::FirstPage)
            .category("Navigate")
            .shortcut("Home"),
        PaletteEntry::new("Last Page", PdfAction::LastPage)
            .category("Navigate")
            .shortcut("End"),
        PaletteEntry::new("Fit Width", PdfAction::FitWidth).category("Zoom"),
        PaletteEntry::new("Fit Page", PdfAction::FitPage).category("Zoom"),
        PaletteEntry::new("Actual Size (100%)", PdfAction::ActualSize)
            .category("Zoom")
            .shortcut("Ctrl+0"),
        PaletteEntry::new("Zoom In", PdfAction::ZoomIn)
            .category("Zoom")
            .shortcut("Ctrl+="),
        PaletteEntry::new("Zoom Out", PdfAction::ZoomOut)
            .category("Zoom")
            .shortcut("Ctrl+-"),
        PaletteEntry::new("Toggle Inspector", PdfAction::ToggleInspector)
            .category("View")
            .shortcut("Ctrl+Alt+I"),
    ]
}

#[derive(Clone)]
struct PdfView {
    show_chrome: bool,
    layout: Mutable<Option<Rc<Layout>>>,
    scroll: Mutable<ScrollState>,
    size: Mutable<(f32, f32)>,
    dark: Mutable<bool>,
    note: Mutable<Note>,
    /// Bumped when tiles arrive, so the window draws again.
    drawn: Mutable<u64>,
    /// Device pixels per window point.
    density: Rc<std::cell::Cell<f32>>,
    tiles: Rc<RefCell<TileCache<Image>>>,
    wants: Rc<RefCell<Wants>>,
    sizes: Rc<RefCell<Vec<(f64, f64)>>>,
    /// The print sheet is over the window (standalone only).
    printing: Mutable<bool>,

    // ── Standalone Atrium Signature chrome state (all dirty-wired) ──
    fit_tab: Mutable<usize>,
    current_page: Mutable<usize>,
    rotation: Mutable<u16>,
    doc_meta: Mutable<DocMeta>,
    inspector: InspectorState,
    sec_outline: Mutable<bool>,
    sec_pages: Mutable<bool>,
    sec_page_info: Mutable<bool>,
    sec_doc_info: Mutable<bool>,
    zoom_state: ZoomState,
    palette: CommandPaletteState,
    palette_entries: Rc<Vec<PaletteEntry<PdfAction>>>,
    actions: Arc<Mutex<Vec<PdfAction>>>,
    dirty: Arc<AtomicBool>,
}

/// The print sheet's slot, over the whole window.
const PRINT_SLOT: pergola::slot::SlotKey = 0x5052_4e54;

/// Ctrl+P (strictly without Shift/Alt/Meta), pressed — used in embedded mode.
fn ctrl_p(ev: &fresco_client::Event) -> bool {
    matches!(
        ev,
        fresco_client::Event::Key { hid_usage: 0x13, pressed: true, modifiers, repeat: false, .. }
            if modifiers & 0b0001_0001 != 0 && modifiers & 0b1110_1110 == 0
    )
}

/// Standalone keyboard router: checks `Ctrl+Shift+P` BEFORE `Ctrl+P`, routes
/// open-palette `Up`/`Down`/`Enter`/`Esc` BEFORE `TextField` swallows keys, and
/// dispatches PDF shortcuts. Returns `true` when the event was consumed.
fn handle_standalone_key(ev: &PergolaEvent, view: &PdfView) -> bool {
    // 1. Universal Command Palette trigger (`Ctrl+Shift+P` / `Cmd+Shift+P`)
    //    MUST run before `Ctrl+P` Print.
    if atrium_chrome::palette_trigger_hit(ev) {
        view.palette.toggle();
        return true;
    }

    // 2. While the Command Palette is open, intercept navigation/confirm/dismiss
    //    keys BEFORE `TextField` swallows them, and block unrelated shortcuts.
    if view.palette.is_open() {
        if let Some(chosen) = view.palette.handle_key(ev, &view.palette_entries) {
            if let Some(cmd) = chosen {
                view.push_action(cmd);
            }
            return true;
        }
        return false;
    }

    let PergolaEvent::Key {
        kind,
        key,
        modifiers,
        chars,
    } = ev
    else {
        return false;
    };
    if !kind.pressed() {
        return false;
    }

    let primary = modifiers.ctrl || modifiers.meta;

    // 3. Ctrl+P Print (strictly `!modifiers.shift` so Ctrl+Shift+P never prints).
    if *kind == KeyEventKind::Down
        && *key == PergolaKey::Char
        && modifiers.ctrl
        && !modifiers.shift
        && !modifiers.alt
        && !modifiers.meta
        && chars.eq_ignore_ascii_case("p")
    {
        view.push_action(PdfAction::Print);
        return true;
    }

    // 4. Ctrl+Alt+I Toggle Inspector.
    if *kind == KeyEventKind::Down
        && *key == PergolaKey::Char
        && primary
        && modifiers.alt
        && !modifiers.shift
        && chars.eq_ignore_ascii_case("i")
    {
        view.inspector.toggle();
        view.push_action(PdfAction::Relayout);
        return true;
    }

    // 5. Zoom shortcuts: Ctrl+= / Ctrl++ / Ctrl+- / Ctrl+0.
    if primary && !modifiers.alt && *key == PergolaKey::Char {
        if chars == "=" || chars == "+" {
            view.push_action(PdfAction::ZoomIn);
            return true;
        }
        if chars == "-" || chars == "_" {
            view.push_action(PdfAction::ZoomOut);
            return true;
        }
        if *kind == KeyEventKind::Down && !modifiers.shift && chars == "0" {
            view.push_action(PdfAction::ActualSize);
            return true;
        }
    }

    // 6. Page navigation: PgUp / PgDn / Home / End.
    if !modifiers.ctrl && !modifiers.alt && !modifiers.meta && !modifiers.shift {
        match key {
            PergolaKey::PageDown => {
                view.push_action(PdfAction::NextPage);
                return true;
            }
            PergolaKey::PageUp => {
                view.push_action(PdfAction::PrevPage);
                return true;
            }
            PergolaKey::Home => {
                view.push_action(PdfAction::FirstPage);
                return true;
            }
            PergolaKey::End => {
                view.push_action(PdfAction::LastPage);
                return true;
            }
            _ => {}
        }
    }

    // 7. Rotate: `r` CW, `Shift+R` CCW.
    if *kind == KeyEventKind::Down
        && *key == PergolaKey::Char
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.meta
    {
        if chars == "r" && !modifiers.shift {
            view.push_action(PdfAction::RotateCw);
            return true;
        }
        if chars == "R" && modifiers.shift {
            view.push_action(PdfAction::RotateCcw);
            return true;
        }
    }

    false
}

impl PdfView {
    fn push_action(&self, action: PdfAction) {
        if let Ok(mut q) = self.actions.lock() {
            q.push(action);
        }
        self.dirty.store(true, Ordering::Release);
    }

    fn action_sender(&self) -> Arc<dyn Fn(PdfAction) + Send + Sync> {
        let q = self.actions.clone();
        let d = self.dirty.clone();
        Arc::new(move |action| {
            if let Ok(mut lock) = q.lock() {
                lock.push(action);
            }
            d.store(true, Ordering::Release);
        })
    }

    fn take_actions(&self) -> Vec<PdfAction> {
        self.actions
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// Rect occupied by the scrollable PDF canvas.
    fn viewport_rect(&self) -> Rect {
        let (w, h) = self.size.get();
        if !self.show_chrome {
            return Rect::new(0.0, 0.0, w.max(1.0), h.max(1.0));
        }
        let top_h = HEADER_BAR_H;
        let bot_h = STATUS_BAR_H;
        let mid_h = (h - top_h - bot_h).max(1.0);
        let insp_w = if self.inspector.is_open() {
            INSPECTOR_WIDTH.min((w - 240.0).max(0.0))
        } else {
            0.0
        };
        Rect::new(0.0, top_h, (w - insp_w).max(1.0), mid_h)
    }

    /// Rect occupied by the collapsible right `InspectorShell` when open.
    fn inspector_rect(&self) -> Rect {
        let (w, h) = self.size.get();
        let top_h = HEADER_BAR_H;
        let bot_h = STATUS_BAR_H;
        let mid_h = (h - top_h - bot_h).max(1.0);
        let insp_w = INSPECTOR_WIDTH.min((w - 240.0).max(0.0));
        Rect::new(w - insp_w, top_h, insp_w, mid_h)
    }

    fn set_file_name(&self, name: impl Into<String>) {
        let mut meta = self.doc_meta.get_cloned();
        meta.file_name = name.into();
        self.doc_meta.set(meta);
    }
}

impl View for PdfView {
    fn render(&self, ctx: &mut Ctx) {
        self.render_pages(ctx);
        if self.show_chrome {
            self.render_chrome(ctx);
        }
        if self.printing.get() {
            let (w, h) = self.size.get();
            let id = ctx.add(Node::Rect {
                rect: Rect::new(0.0, 0.0, w, h),
                fill: Color::TRANSPARENT,
                radius: 0.0,
            });
            ctx.slot(id, PRINT_SLOT);
        }
    }
}

impl PdfView {
    fn render_pages(&self, ctx: &mut Ctx) {
        let _ = self.drawn.get();
        let vp = self.viewport_rect();
        let (w, h) = (vp.w(), vp.h());
        let canvas = ctx.theme.bg_canvas();
        let Some(layout) = self.layout.get_cloned() else {
            ctx.add(Node::Rect {
                rect: vp,
                fill: canvas,
                radius: 0.0,
            });
            self.note_node(ctx, vp);
            return;
        };
        let st = self.scroll.get();
        let zoom = st.zoom.settled.max(0.01) as f32;
        let ws = self.density.get();
        // What the viewport shows, in content points at zoom 1, and half a
        // screen more above and below to draw ahead.
        let (top, left) = (st.physics.y as f32, st.physics_x.y as f32);
        let (shown_w, shown_h) = (w / zoom, h / zoom);
        let (ay0, ay1) = (top - shown_h / 2.0, top + shown_h * 1.5);
        let dev = zoom * ws; // device px per content point
        let mut want = Vec::new();
        let mut items: Vec<(usize, [f32; 4], Vec<(Key, Image)>)> = Vec::new();
        {
            let mut tiles = self.tiles.borrow_mut();
            let sizes = self.sizes.borrow();
            for i in layout.visible(ay0, ay1) {
                let r = layout.rects[i];
                let on_screen = r[1] < top + shown_h && r[1] + r[3] > top;
                let scale = (layout.scale * dev) as f64;
                let area_y0 = ay0.max(r[1]) - r[1];
                let area_y1 = ay1.min(r[1] + r[3]) - r[1];
                let area_x0 = left.max(r[0]) - r[0];
                let area_x1 = (left + shown_w).min(r[0] + r[2]) - r[0];
                let area = [
                    (area_x0 * dev) as f64,
                    (area_y0 * dev) as f64,
                    ((area_x1 - area_x0) * dev) as f64,
                    ((area_y1 - area_y0) * dev) as f64,
                ];
                let keys = tiles_for(&sizes, i, scale, area);
                let mut shown = Vec::new();
                let mut missing = false;
                for k in &keys {
                    match tiles.get(k) {
                        Some(img) => shown.push((*k, img)),
                        None => missing = true,
                    }
                }
                if missing {
                    // Tiles at other scales stand in while these come.
                    let mut under =
                        tiles.stand_ins(i as u32, keys.first().map_or(0, |k| k.scale_256));
                    under.extend(shown);
                    shown = under;
                }
                // Pages on screen first, then those just off it.
                let missing_keys = keys.into_iter().filter(|k| !tiles.contains(k));
                if on_screen {
                    want.splice(0..0, missing_keys);
                } else {
                    want.extend(missing_keys);
                }
                items.push((i, r, shown));
            }
        }
        {
            let mut w = self.wants.borrow_mut();
            if w.keys != want {
                w.keys = want;
                w.changed = true;
            }
        }
        let content = Draw(move |ctx: &mut Ctx| {
            ctx.key(1);
            let col = ctx.push(Node::stack(
                Axis::Vertical,
                Rect::new(0.0, 0.0, layout.width, layout.height),
                0.0,
            ));
            ctx.set_flex(
                col,
                FlexStyle {
                    free: true,
                    ..FlexStyle::default()
                },
            );
            for (i, r, shown) in &items {
                ctx.key(2 + (*i as u64) * 2);
                ctx.add(Node::Rect {
                    rect: Rect::new(r[0], r[1], r[2], r[3]),
                    fill: Color::rgba(1.0, 1.0, 1.0, 1.0),
                    radius: 0.0,
                });
                for (k, img) in shown {
                    // A tile's place: device px of the page at its scale,
                    // back to content points.
                    let per = layout.scale / (k.scale_256 as f32 / 256.0);
                    let (iw, ih) = (img.data().width as f32, img.data().height as f32);
                    let x = r[0] + (k.col * TILE) as f32 * per;
                    let y = r[1] + (k.row * TILE) as f32 * per;
                    let (tw, th) = (
                        (iw * per).min(r[0] + r[2] - x),
                        (ih * per).min(r[1] + r[3] - y),
                    );
                    ctx.key(
                        1 << 40
                            | (k.page as u64) << 20
                            ^ (k.scale_256 as u64) << 8
                            ^ (k.col as u64) << 4
                            ^ k.row as u64,
                    );
                    ctx.add(Node::Image {
                        rect: Rect::new(x, y, tw, th),
                        image: img.clone(),
                    });
                }
            }
            ctx.pop();
        });
        ScrollView::new(self.scroll.clone(), vp, content)
            .backdrop(canvas)
            .key(7)
            .emit(ctx);
        self.note_node(ctx, vp);
    }

    /// Standalone Atrium Signature chrome (`HeaderBar` + `CapsuleTabs`,
    /// collapsible `InspectorShell`, `ZoomStatusBar`, `CommandPalette`).
    fn render_chrome(&self, ctx: &mut Ctx) {
        let (w, h) = self.size.get();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let meta = self.doc_meta.get_cloned();
        let cur_page = self.current_page.get();
        let rot = self.rotation.get();
        let sizes = self.sizes.borrow().clone();
        let page_count = sizes.len().max(meta.page_count);
        let has_doc = page_count > 0;
        let send = self.action_sender();

        // ── 1. Top HeaderBar (38 px) ────────────────────────────────────
        let s_print = send.clone();
        let s_ccw = send.clone();
        let s_cw = send.clone();
        let qa = QuickAccessBar::new()
            .action(
                QuickAction::new("Print", phosphor::PRINTER, "Print…  Ctrl+P", move || {
                    s_print(PdfAction::Print);
                })
                .enabled(has_doc),
            )
            .action(
                QuickAction::new(
                    "Rotate Left",
                    phosphor::ARROW_COUNTER_CLOCKWISE,
                    "Rotate Left  Shift+R",
                    move || s_ccw(PdfAction::RotateCcw),
                )
                .enabled(has_doc),
            )
            .action(
                QuickAction::new(
                    "Rotate Right",
                    phosphor::ARROW_CLOCKWISE,
                    "Rotate Right  R",
                    move || s_cw(PdfAction::RotateCw),
                )
                .enabled(has_doc),
            );

        let fit_tabs = vec![
            CapsuleTab::new("Fit Width").tooltip("Fit page width"),
            CapsuleTab::new("Fit Page").tooltip("Fit whole page"),
            CapsuleTab::new("Actual").tooltip("Actual size (100%)  Ctrl+0"),
        ];
        let s_tab = send.clone();
        let pal_open = self.palette.clone();
        let insp_toggle = self.inspector.clone();
        let s_insp = send.clone();
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::FILE_PDF, "Atrium PDF"))
            .title(meta.header_title(), false)
            .quick_access(qa)
            .capsule_tabs(self.fit_tab.clone(), fit_tabs)
            .on_tab_change(move |idx| match idx {
                0 => s_tab(PdfAction::FitWidth),
                1 => s_tab(PdfAction::FitPage),
                _ => s_tab(PdfAction::ActualSize),
            })
            .on_command_palette(move || pal_open.open())
            .inspector_toggle(self.inspector.is_open(), move || {
                insp_toggle.toggle();
                s_insp(PdfAction::Relayout);
            })
            .render(ctx);

        // ── 2. Collapsible Scrollable Right InspectorShell (248 px) ─────
        let insp_r = self.inspector_rect();
        let meta_pages = meta.clone();
        let sizes_pages = sizes.clone();
        let sec_outline = self.sec_outline.clone();
        let sec_pages = self.sec_pages.clone();
        let s_pages = send.clone();

        let meta_info = meta.clone();
        let sizes_info = sizes.clone();
        let sec_page_info = self.sec_page_info.clone();
        let sec_doc_info = self.sec_doc_info.clone();
        let s_close = send.clone();

        InspectorShell::new(
            self.inspector.clone(),
            insp_r,
            vec![
                InspectorTab::new("Pages", move |ctx, inner_w| {
                    render_inspector_pages_tab(
                        ctx,
                        inner_w,
                        &meta_pages,
                        &sizes_pages,
                        cur_page,
                        &sec_outline,
                        &sec_pages,
                        &s_pages,
                    );
                }),
                InspectorTab::new("Info", move |ctx, inner_w| {
                    render_inspector_info_tab(
                        ctx,
                        inner_w,
                        &meta_info,
                        &sizes_info,
                        cur_page,
                        rot,
                        &sec_page_info,
                        &sec_doc_info,
                    );
                }),
            ],
        )
        .on_close(move || s_close(PdfAction::Relayout))
        .render(ctx);

        // ── 3. Bottom ZoomStatusBar (28 px) ─────────────────────────────
        let bottom_y = (h - STATUS_BAR_H).max(HEADER_BAR_H);
        let cur_dims = sizes.get(cur_page).copied();
        let note_snap = self.note.get_cloned();
        let status_label = if page_count > 0 {
            let mut s = format!("Page {} of {page_count}", cur_page + 1);
            if let Some((pw, ph)) = cur_dims {
                s.push_str(&format!(" · {:.0}×{:.0} pt", pw, ph));
            }
            if rot != 0 {
                s.push_str(&format!(" · {rot}°"));
            }
            s
        } else if meta.locked {
            "Password protected".into()
        } else {
            match note_snap {
                Note::Opening => "Opening…".into(),
                Note::Says(msg) => msg,
                Note::None => "No document".into(),
            }
        };

        let s_prev = send.clone();
        let s_next = send.clone();
        let can_prev = page_count > 0 && cur_page > 0;
        let can_next = page_count > 0 && cur_page + 1 < page_count;

        let z_state_cb = self.zoom_state.clone();
        let s_zoom = send.clone();
        ZoomStatusBar::new(
            Rect::new(0.0, bottom_y, w, STATUS_BAR_H),
            self.zoom_state.clone(),
            move |act| match act {
                ZoomAction::SetZoom(z) => s_zoom(PdfAction::SetZoom(z)),
                ZoomAction::ZoomIn | ZoomAction::ZoomOut => {
                    s_zoom(PdfAction::SetZoom(z_state_cb.current_clamped()));
                }
                ZoomAction::FitPage => s_zoom(PdfAction::FitPage),
                ZoomAction::FitWidth => s_zoom(PdfAction::FitWidth),
            },
        )
        .left_slot(move |ctx, r| {
            let btn_sz = 22.0;
            let btn_y = r.y() + (r.h() - btn_sz) * 0.5;
            let mut x = r.x();
            let sp = s_prev.clone();
            Button::ghost("Previous Page")
                .icon(phosphor::CARET_LEFT)
                .icon_size(14.0)
                .at(x, btn_y)
                .width(btn_sz)
                .height(btn_sz)
                .enabled(can_prev)
                .tooltip("Previous Page  PgUp")
                .on_click(move || sp(PdfAction::PrevPage))
                .render(ctx);
            x += btn_sz + 2.0;

            let sn = s_next.clone();
            Button::ghost("Next Page")
                .icon(phosphor::CARET_RIGHT)
                .icon_size(14.0)
                .at(x, btn_y)
                .width(btn_sz)
                .height(btn_sz)
                .enabled(can_next)
                .tooltip("Next Page  PgDn")
                .on_click(move || sn(PdfAction::NextPage))
                .render(ctx);
            x += btn_sz + space::XS;

            let avail_w = (r.x() + r.w() - x).max(0.0);
            if avail_w > 12.0 {
                let st = TextStyle {
                    family: font::SANS.into(),
                    size: type_size::XS,
                    weight: Weight::Regular,
                    color: ctx.theme.text_secondary(),
                };
                let disp = truncate_to_width(&status_label, &st, avail_w);
                if !disp.is_empty() {
                    let m = Node::measure_text(&disp, &st);
                    ctx.add(Node::Text {
                        rect: Rect::new(x, r.y() + (r.h() - m.h) * 0.5, m.w.min(avail_w), m.h),
                        content: disp,
                        style: st,
                    });
                }
            }
        })
        .render(ctx);

        // ── 4. Command Palette overlay (`Ctrl+Shift+P`) ─────────────────
        let s_pal = send;
        CommandPalette::new(
            self.palette.clone(),
            &self.palette_entries,
            w,
            h,
            move |cmd| s_pal(cmd),
        )
        .placeholder("Search PDF commands…")
        .render(ctx);
    }

    /// The note ("Opening…", why it can't be shown), always the same keyed
    /// node, empty once pages show, so it is changed rather than removed.
    fn note_node(&self, ctx: &mut Ctx, vp: Rect) {
        let words = if self.layout.get_cloned().is_some() {
            String::new()
        } else {
            match self.note.get_cloned() {
                Note::Says(s) => s,
                Note::Opening => "Opening…".into(),
                Note::None => String::new(),
            }
        };
        let color = ctx.theme.text_secondary();
        ctx.key(9001);
        ctx.add(Node::Text {
            rect: Rect::new(
                vp.x() + 24.0,
                vp.y() + vp.h() / 2.0 - 12.0,
                (vp.w() - 48.0).max(0.0),
                24.0,
            ),
            content: words,
            style: TextStyle {
                family: font::SANS.into(),
                size: type_size::MD,
                weight: Weight::Regular,
                color,
            },
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_inspector_pages_tab(
    ctx: &mut Ctx,
    inner_w: f32,
    meta: &DocMeta,
    sizes: &[(f64, f64)],
    cur_page: usize,
    sec_outline: &Mutable<bool>,
    sec_pages: &Mutable<bool>,
    send: &Arc<dyn Fn(PdfAction) + Send + Sync>,
) {
    if !meta.outline.is_empty() {
        InspectorSection::new("Outline", inner_w)
            .collapsible(sec_outline.clone())
            .show(ctx, |ctx| {
                for entry in &meta.outline {
                    render_outline_row(ctx, inner_w, entry, cur_page, send);
                }
            });
    }

    let total = sizes.len().max(meta.page_count);
    InspectorSection::new("Pages", inner_w)
        .collapsible(sec_pages.clone())
        .show_divider(false)
        .show(ctx, |ctx| {
            if total == 0 {
                render_inspector_muted_line(ctx, inner_w, "No pages loaded");
                return;
            }
            let (start, end) = page_window(cur_page, total, MAX_PAGE_ROWS);
            if start > 0 {
                render_page_row(
                    ctx,
                    inner_w,
                    0,
                    &meta.page_label(0),
                    sizes.first().copied(),
                    cur_page == 0,
                    send,
                );
            }
            for idx in start..end {
                render_page_row(
                    ctx,
                    inner_w,
                    idx,
                    &meta.page_label(idx),
                    sizes.get(idx).copied(),
                    idx == cur_page,
                    send,
                );
            }
            if end < total {
                let last = total - 1;
                render_page_row(
                    ctx,
                    inner_w,
                    last,
                    &meta.page_label(last),
                    sizes.get(last).copied(),
                    cur_page == last,
                    send,
                );
            }
        });
}

fn page_window(cur: usize, total: usize, limit: usize) -> (usize, usize) {
    if total <= limit {
        return (0, total);
    }
    let half = limit / 2;
    let start = cur.saturating_sub(half).min(total - limit);
    (start, (start + limit).min(total))
}

fn render_outline_row(
    ctx: &mut Ctx,
    inner_w: f32,
    entry: &FlatOutline,
    cur_page: usize,
    send: &Arc<dyn Fn(PdfAction) + Send + Sync>,
) {
    let t = ctx.theme;
    let row_h = 24.0;
    let row_r = Rect::new(0.0, 0.0, inner_w, row_h);
    let is_active = entry.page == Some(cur_page);
    let hit = ctx.add(Node::Rect {
        rect: row_r,
        fill: Color::TRANSPARENT,
        radius: radius::XS,
    });
    ctx.set_flex(
        hit,
        FlexStyle {
            free: true,
            ..FlexStyle::default()
        },
    );
    let hov = entry.page.is_some() && ctx.is_hovered(hit);
    let bg = if is_active {
        t.accent_bg()
    } else if hov {
        t.state_hover()
    } else {
        Color::TRANSPARENT
    };
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
        *fill = bg;
    }

    let indent = 6.0 + (entry.depth as f32) * 10.0;
    let mut right_x = inner_w - 6.0;
    if let Some(p) = entry.page {
        let p_str = format!("{}", p + 1);
        let p_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: if is_active {
                t.accent_fg()
            } else {
                t.text_tertiary()
            },
        };
        let pm = Node::measure_text(&p_str, &p_st);
        right_x -= pm.w;
        ctx.tree.insert(
            Some(hit),
            Node::Text {
                rect: Rect::new(right_x, (row_h - pm.h) * 0.5, pm.w, pm.h),
                content: p_str,
                style: p_st,
            },
        );
        right_x -= space::XXS;

        let s = send.clone();
        ctx.on_click(hit, move || s(PdfAction::GoToPage(p)));
        ctx.focusable(hit);
    }

    let lbl_st = TextStyle {
        family: font::SANS.into(),
        size: type_size::SM,
        weight: if is_active {
            Weight::Medium
        } else {
            Weight::Regular
        },
        color: if is_active {
            t.accent_fg()
        } else {
            t.text_primary()
        },
    };
    let max_w = (right_x - indent).max(1.0);
    let disp = truncate_to_width(&entry.title, &lbl_st, max_w);
    let lm = Node::measure_text(&disp, &lbl_st);
    ctx.tree.insert(
        Some(hit),
        Node::Text {
            rect: Rect::new(indent, (row_h - lm.h) * 0.5, lm.w.min(max_w), lm.h),
            content: disp,
            style: lbl_st,
        },
    );
}

fn render_page_row(
    ctx: &mut Ctx,
    inner_w: f32,
    idx: usize,
    label: &str,
    dims: Option<(f64, f64)>,
    active: bool,
    send: &Arc<dyn Fn(PdfAction) + Send + Sync>,
) {
    let t = ctx.theme;
    let row_h = 26.0;
    let row_r = Rect::new(0.0, 0.0, inner_w, row_h);
    let hit = ctx.add(Node::Rect {
        rect: row_r,
        fill: Color::TRANSPARENT,
        radius: radius::XS,
    });
    ctx.set_flex(
        hit,
        FlexStyle {
            free: true,
            ..FlexStyle::default()
        },
    );
    let hov = ctx.is_hovered(hit);
    let bg = if active {
        t.accent_bg()
    } else if hov {
        t.state_hover()
    } else {
        Color::TRANSPARENT
    };
    if let Some(Node::Rect { fill, .. }) = ctx.tree.get_mut(hit) {
        *fill = bg;
    }

    // Active left micro-bar (transparent when inactive so NodeIds stay stable).
    ctx.tree.insert(
        Some(hit),
        Node::Rect {
            rect: Rect::new(2.0, 5.0, 2.0, row_h - 10.0),
            fill: if active {
                t.accent_mark()
            } else {
                Color::TRANSPARENT
            },
            radius: 1.0,
        },
    );

    let mut right_x = inner_w - 6.0;
    if let Some((pw, ph)) = dims {
        let d_str = format!("{:.0}×{:.0}", pw, ph);
        let d_st = TextStyle {
            family: font::SANS.into(),
            size: type_size::XS,
            weight: Weight::Regular,
            color: if active {
                t.accent_fg()
            } else {
                t.text_tertiary()
            },
        };
        let dm = Node::measure_text(&d_str, &d_st);
        right_x -= dm.w;
        ctx.tree.insert(
            Some(hit),
            Node::Text {
                rect: Rect::new(right_x, (row_h - dm.h) * 0.5, dm.w, dm.h),
                content: d_str,
                style: d_st,
            },
        );
        right_x -= space::XXS;
    }

    let lbl = format!("Page {label}");
    let lbl_st = TextStyle {
        family: font::SANS.into(),
        size: type_size::SM,
        weight: if active {
            Weight::Medium
        } else {
            Weight::Regular
        },
        color: if active {
            t.accent_fg()
        } else {
            t.text_primary()
        },
    };
    let lx = 10.0;
    let max_w = (right_x - lx).max(1.0);
    let disp = truncate_to_width(&lbl, &lbl_st, max_w);
    let lm = Node::measure_text(&disp, &lbl_st);
    ctx.tree.insert(
        Some(hit),
        Node::Text {
            rect: Rect::new(lx, (row_h - lm.h) * 0.5, lm.w.min(max_w), lm.h),
            content: disp,
            style: lbl_st,
        },
    );

    let s = send.clone();
    ctx.on_click(hit, move || s(PdfAction::GoToPage(idx)));
    ctx.focusable(hit);
}

#[allow(clippy::too_many_arguments)]
fn render_inspector_info_tab(
    ctx: &mut Ctx,
    inner_w: f32,
    meta: &DocMeta,
    sizes: &[(f64, f64)],
    cur_page: usize,
    rot: u16,
    sec_page_info: &Mutable<bool>,
    sec_doc_info: &Mutable<bool>,
) {
    let total = sizes.len().max(meta.page_count);
    let dims = sizes.get(cur_page).copied();

    InspectorSection::new("Page", inner_w)
        .collapsible(sec_page_info.clone())
        .show(ctx, |ctx| {
            render_kv_row(
                ctx,
                inner_w,
                "Pages",
                &if total > 0 {
                    total.to_string()
                } else {
                    "—".into()
                },
                None,
            );
            render_kv_row(
                ctx,
                inner_w,
                "Current",
                &if total > 0 {
                    format!("{} of {total}", cur_page + 1)
                } else {
                    "—".into()
                },
                None,
            );
            if let Some((pw, ph)) = dims {
                render_kv_row(ctx, inner_w, "Points", &format!("{pw:.0} × {ph:.0} pt"), None);
                render_kv_row(
                    ctx,
                    inner_w,
                    "Inches",
                    &format!("{:.2} × {:.2} in", pw / 72.0, ph / 72.0),
                    None,
                );
                let orient = if (pw - ph).abs() < 1.0 {
                    "Square"
                } else if pw > ph {
                    "Landscape"
                } else {
                    "Portrait"
                };
                render_kv_row(ctx, inner_w, "Orientation", orient, None);
            }
            render_kv_row(ctx, inner_w, "Rotation", &format!("{rot}°"), None);
        });

    InspectorSection::new("Document", inner_w)
        .collapsible(sec_doc_info.clone())
        .show_divider(false)
        .show(ctx, |ctx| {
            let file_disp = if meta.file_name.is_empty() {
                "—"
            } else {
                &meta.file_name
            };
            render_kv_row(ctx, inner_w, "File", file_disp, None);
            if let Some((maj, min)) = meta.pdf_version {
                render_kv_row(ctx, inner_w, "Format", &format!("PDF {maj}.{min}"), None);
            }
            let (sec_text, sec_icon) = if meta.locked {
                ("Locked", phosphor::LOCK)
            } else if meta.encrypted {
                ("Encrypted", phosphor::LOCK)
            } else {
                ("Unlocked", phosphor::LOCK_SIMPLE_OPEN)
            };
            render_kv_row(ctx, inner_w, "Security", sec_text, Some(sec_icon));

            if let Some(v) = &meta.title {
                render_kv_row(ctx, inner_w, "Title", v, None);
            }
            if let Some(v) = &meta.author {
                render_kv_row(ctx, inner_w, "Author", v, None);
            }
            if let Some(v) = &meta.subject {
                render_kv_row(ctx, inner_w, "Subject", v, None);
            }
            if let Some(v) = &meta.creator {
                render_kv_row(ctx, inner_w, "Creator", v, None);
            }
            if let Some(v) = &meta.producer {
                render_kv_row(ctx, inner_w, "Producer", v, None);
            }
            if let Some(v) = &meta.created {
                render_kv_row(ctx, inner_w, "Created", v, None);
            }
            if let Some(v) = &meta.modified {
                render_kv_row(ctx, inner_w, "Modified", v, None);
            }
            if meta.repaired || meta.tree_damaged {
                let status = if meta.repaired && meta.tree_damaged {
                    "Repaired · Partial"
                } else if meta.repaired {
                    "Repaired xref"
                } else {
                    "Damaged tree"
                };
                render_kv_row(ctx, inner_w, "Structure", status, None);
            }
        });
}

fn render_inspector_muted_line(ctx: &mut Ctx, inner_w: f32, text: &str) {
    let st = TextStyle {
        family: font::SANS.into(),
        size: type_size::SM,
        weight: Weight::Regular,
        color: ctx.theme.text_secondary(),
    };
    let disp = truncate_to_width(text, &st, inner_w);
    let m = Node::measure_text(&disp, &st);
    ctx.add(Node::Text {
        rect: Rect::new(0.0, 0.0, m.w.min(inner_w), m.h.max(20.0)),
        content: disp,
        style: st,
    });
}

fn render_kv_row(ctx: &mut Ctx, inner_w: f32, key: &str, value: &str, icon: Option<char>) {
    let t = ctx.theme;
    let row_h = 22.0;
    let row = ctx.add(Node::Rect {
        rect: Rect::new(0.0, 0.0, inner_w, row_h),
        fill: Color::TRANSPARENT,
        radius: 0.0,
    });
    ctx.set_flex(
        row,
        FlexStyle {
            free: true,
            ..FlexStyle::default()
        },
    );

    let key_st = TextStyle {
        family: font::SANS.into(),
        size: type_size::XS,
        weight: Weight::Regular,
        color: t.text_secondary(),
    };
    let km = Node::measure_text(key, &key_st);
    let key_col_w = (km.w.ceil() + space::XS).min(inner_w * 0.45);
    ctx.tree.insert(
        Some(row),
        Node::Text {
            rect: Rect::new(0.0, (row_h - km.h) * 0.5, km.w.min(key_col_w), km.h),
            content: key.to_string(),
            style: key_st,
        },
    );

    let val_st = TextStyle {
        family: font::SANS.into(),
        size: type_size::SM,
        weight: Weight::Regular,
        color: t.text_primary(),
    };
    let icon_w = icon.map_or(0.0, |_| 14.0 + space::XXS);
    let val_max_w = (inner_w - key_col_w - icon_w).max(1.0);
    let val_disp = truncate_to_width(value, &val_st, val_max_w);
    let vm = Node::measure_text(&val_disp, &val_st);
    let vx = (inner_w - vm.w).max(key_col_w + icon_w);

    if let Some(ch) = icon {
        let ic_st = TextStyle {
            family: font::ICONS.into(),
            size: 14.0,
            weight: Weight::Regular,
            color: t.text_secondary(),
        };
        let ic_s = ch.to_string();
        let im = Node::measure_text(&ic_s, &ic_st);
        let ix = (vx - im.w - space::XXS).max(key_col_w);
        ctx.tree.insert(
            Some(row),
            Node::Text {
                rect: Rect::new(ix, (row_h - im.h) * 0.5, im.w, im.h),
                content: ic_s,
                style: ic_st,
            },
        );
    }

    ctx.tree.insert(
        Some(row),
        Node::Text {
            rect: Rect::new(vx, (row_h - vm.h) * 0.5, vm.w.min(val_max_w), vm.h),
            content: val_disp,
            style: val_st,
        },
    );
}

/// `Engine::tiles_for` without the engine (the view holds only sizes).
fn tiles_for(sizes: &[(f64, f64)], page: usize, scale: f64, area: [f64; 4]) -> Vec<Key> {
    atrium_pdf::tiles_for(sizes, page, scale, area)
}

trait Out {
    fn send(&mut self, m: ToParent);
}

struct LogOut;
impl Out for LogOut {
    fn send(&mut self, m: ToParent) {
        eprintln!("atrium-pdf: to parent: {m:?}");
    }
}

struct LimenOut(limen::client::Child, EmbedId);
impl Out for LimenOut {
    fn send(&mut self, m: ToParent) {
        if let Err(e) = self.0.emit(self.1, m.encode()) {
            eprintln!("atrium-pdf: limend: {e:?}");
        }
    }
}

struct Run {
    view: PdfView,
    engine: Option<Engine>,
    base_sizes: Vec<(f64, f64)>,
    fit: Fit,
    at_page: Option<usize>,
    opened: Option<Instant>,
    first_shown: bool,
}

impl Run {
    fn new(view: PdfView) -> Run {
        Run {
            view,
            engine: None,
            base_sizes: Vec::new(),
            fit: Fit::Width,
            at_page: None,
            opened: None,
            first_shown: false,
        }
    }

    fn load(&mut self, out: &mut dyn Out, file: Option<std::fs::File>) {
        self.engine = None;
        self.base_sizes.clear();
        self.view.layout.set(None);
        self.view.note.set(Note::Opening);
        self.view.current_page.set(0);
        self.view.rotation.set(0);
        self.opened = Some(Instant::now());
        self.first_shown = false;

        let prev_name = self.view.doc_meta.get_cloned().file_name;
        let reset_meta = DocMeta {
            file_name: prev_name.clone(),
            ..DocMeta::default()
        };
        self.view.doc_meta.set(reset_meta);

        let Some(f) = file else {
            self.view.note.set(Note::Says("No document came".into()));
            return out.send(ToParent::Error {
                code: error::NO_DOCUMENT,
            });
        };
        match Engine::open(Box::new(f), b"") {
            Ok(e) => {
                let info = e.info();
                let title = cut(info.title.as_deref().unwrap_or(""), TITLE_MAX);
                eprintln!(
                    "atrium-pdf: {} pages, opened in {:.0} ms",
                    e.page_count(),
                    self.opened.unwrap().elapsed().as_secs_f64() * 1e3
                );
                out.send(ToParent::Loaded {
                    pages: e.page_count() as u32,
                    title,
                });
                let mut flat_outline = Vec::new();
                flatten_outline(&e.outline(), 0, &mut flat_outline);
                let meta = DocMeta {
                    file_name: prev_name,
                    title: info.title,
                    author: info.author,
                    subject: info.subject,
                    creator: info.creator,
                    producer: info.producer,
                    created: info.created,
                    modified: info.modified,
                    pdf_version: Some(e.pdf_version()),
                    encrypted: e.is_encrypted(),
                    locked: false,
                    repaired: e.is_repaired(),
                    tree_damaged: e.tree_damaged(),
                    page_count: e.page_count(),
                    page_labels: e.page_labels().unwrap_or_default(),
                    outline: flat_outline,
                };
                self.view.doc_meta.set(meta);
                self.base_sizes = e.sizes().to_vec();
                *self.view.sizes.borrow_mut() = self.base_sizes.clone();
                *self.view.tiles.borrow_mut() = TileCache::new(TILE_CACHE_BYTES);
                self.engine = Some(e);
                self.view.note.set(Note::None);
                self.relayout();
            }
            Err(OpenError::NeedsPassword) => {
                let meta = DocMeta {
                    file_name: prev_name,
                    encrypted: true,
                    locked: true,
                    ..DocMeta::default()
                };
                self.view.doc_meta.set(meta);
                // The password sheet is the app's (P3); until then, say so.
                self.view
                    .note
                    .set(Note::Says("This PDF is locked with a password".into()));
                out.send(ToParent::PasswordNeeded);
            }
            Err(OpenError::Unreadable(why)) => {
                eprintln!("atrium-pdf: {why}");
                self.view
                    .note
                    .set(Note::Says("This file can't be read as a PDF".into()));
                out.send(ToParent::Error {
                    code: error::UNREADABLE,
                });
            }
        }
    }

    fn effective_zoom(&self) -> f64 {
        let base = self
            .view
            .layout
            .get_cloned()
            .map_or(1.0, |l| l.scale as f64);
        let settled = self.view.scroll.get().zoom.settled.max(0.01);
        (base * settled).clamp(self.view.zoom_state.min, self.view.zoom_state.max)
    }

    fn set_fit(&mut self, fit: Fit) {
        self.fit = fit;
        let tab_idx = match fit {
            Fit::Width => 0,
            Fit::Page => 1,
            Fit::Percent { .. } => 2,
        };
        self.view.fit_tab.set(tab_idx);
        let mut st = self.view.scroll.get();
        st.zoom = Default::default();
        self.view.scroll.set(st);
        self.relayout();
    }

    fn set_rotation(&mut self, deg: u16) {
        let norm = normalize_rotation(deg);
        self.view.rotation.set(norm);
        if let Some(e) = self.engine.as_mut() {
            let rotated = e.set_rotation(norm);
            *self.view.sizes.borrow_mut() = rotated;
            *self.view.tiles.borrow_mut() = TileCache::new(TILE_CACHE_BYTES);
            let mut w = self.view.wants.borrow_mut();
            w.keys.clear();
            w.changed = true;
        } else if !self.base_sizes.is_empty() {
            *self.view.sizes.borrow_mut() = self
                .base_sizes
                .iter()
                .map(|&s| rotated_size(s, norm))
                .collect();
        }
        self.relayout();
    }

    /// Lay the pages out again for the viewport's size and the fit, keeping
    /// the page at the top where it was.
    fn relayout(&mut self) {
        let sizes = self.view.sizes.borrow().clone();
        if sizes.is_empty() {
            return;
        }
        let vp = self.view.viewport_rect();
        let old = self.view.layout.get_cloned();
        let mut st = self.view.scroll.get();
        let anchor = old.as_ref().map(|l| {
            let y = st.physics.y as f32;
            let p = l.page_at(y);
            (p, (y - l.rects[p][1]) / l.rects[p][3].max(1.0))
        });
        let l = Layout::new(&sizes, self.fit, (vp.w(), vp.h()));
        if let Some((p, f)) = anchor {
            if let Some(r) = l.rects.get(p) {
                st.physics.set_position((r[1] + f * r[3]) as f64);
                self.view.scroll.set(st);
            }
        }
        let scale = l.scale as f64;
        if old.as_deref() != Some(&l) {
            self.view.layout.set(Some(Rc::new(l)));
        }
        if self.view.show_chrome {
            let clamped = scale.clamp(self.view.zoom_state.min, self.view.zoom_state.max);
            if (self.view.zoom_state.zoom.get() - clamped).abs() > 0.005 {
                self.view.zoom_state.zoom.set(clamped);
            }
        }
    }

    fn go_to(&mut self, page: usize) {
        if let Some(l) = self.view.layout.get_cloned() {
            if let Some(r) = l.rects.get(page) {
                let mut st = self.view.scroll.get();
                st.physics
                    .set_position((r[1] - atrium_pdf::GAP / 2.0).max(0.0) as f64);
                self.view.scroll.set(st);
                self.at_page = Some(page);
                if self.view.current_page.get() != page {
                    self.view.current_page.set(page);
                }
            }
        }
    }

    /// Execute one queued chrome/shortcut action. Returns `true` if Print was requested.
    fn apply_action(&mut self, action: PdfAction) -> bool {
        let count = self.view.sizes.borrow().len();
        let cur = self.view.current_page.get().min(count.saturating_sub(1));
        match action {
            PdfAction::Print => return true,
            PdfAction::RotateCw => {
                let next = (self.view.rotation.get() + 90) % 360;
                self.set_rotation(next);
            }
            PdfAction::RotateCcw => {
                let next = (self.view.rotation.get() + 270) % 360;
                self.set_rotation(next);
            }
            PdfAction::PrevPage => {
                if cur > 0 {
                    self.go_to(cur - 1);
                }
            }
            PdfAction::NextPage => {
                if cur + 1 < count {
                    self.go_to(cur + 1);
                }
            }
            PdfAction::FirstPage => {
                if count > 0 {
                    self.go_to(0);
                }
            }
            PdfAction::LastPage => {
                if count > 0 {
                    self.go_to(count - 1);
                }
            }
            PdfAction::GoToPage(p) => {
                if p < count {
                    self.go_to(p);
                }
            }
            PdfAction::FitWidth => self.set_fit(Fit::Width),
            PdfAction::FitPage => self.set_fit(Fit::Page),
            PdfAction::ActualSize => {
                self.set_fit(Fit::Percent { zoom_64: 64 });
                if self.view.show_chrome {
                    self.view.zoom_state.zoom.set(1.0);
                }
            }
            PdfAction::SetZoom(z) => {
                let clamped = if z.is_finite() {
                    z.clamp(self.view.zoom_state.min, self.view.zoom_state.max)
                } else {
                    1.0
                };
                let zoom_64 = (clamped * 64.0).round().clamp(16.0, 256.0) as u16;
                self.set_fit(Fit::Percent { zoom_64 });
                if self.view.show_chrome {
                    self.view.zoom_state.zoom.set(zoom_64 as f64 / 64.0);
                }
            }
            PdfAction::ZoomIn => {
                let next = (self.effective_zoom() + self.view.zoom_state.step)
                    .clamp(self.view.zoom_state.min, self.view.zoom_state.max);
                return self.apply_action(PdfAction::SetZoom(next));
            }
            PdfAction::ZoomOut => {
                let next = (self.effective_zoom() - self.view.zoom_state.step)
                    .clamp(self.view.zoom_state.min, self.view.zoom_state.max);
                return self.apply_action(PdfAction::SetZoom(next));
            }
            PdfAction::ToggleInspector => {
                self.view.inspector.toggle();
                self.relayout();
            }
            PdfAction::Relayout => {
                self.relayout();
            }
        }
        false
    }

    /// Drain all queued UI actions. Returns `true` if any action requested Print.
    fn drain_actions(&mut self) -> bool {
        let mut print_asked = false;
        for act in self.view.take_actions() {
            print_asked |= self.apply_action(act);
        }
        print_asked
    }

    fn message(&mut self, app: &mut App<PdfView>, out: &mut dyn Out, m: ToChild) {
        match m {
            ToChild::SetTheme { dark } => {
                self.view.dark.set(dark);
                app.set_theme(if dark { Semantic::DARK } else { Semantic::LIGHT });
            }
            ToChild::GoTo { page } => self.go_to(page as usize),
            ToChild::SetZoom { fit } => self.set_fit(fit),
            // Finding text comes with the text layer (P3).
            ToChild::Find { .. } => out.send(ToParent::Found {
                count: 0,
                current: 0,
                page: None,
            }),
            ToChild::ExportImages | ToChild::Load { .. } => out.send(ToParent::Error {
                code: error::NO_DOCUMENT,
            }),
        }
    }

    /// Between window steps: hand the engine what the last render wanted,
    /// take what it drew, report the page at the top, and keep zoom HUD synced.
    fn tick(&mut self, out: &mut dyn Out) {
        if let Some(e) = self.engine.as_mut() {
            {
                let mut w = self.view.wants.borrow_mut();
                if w.changed {
                    w.changed = false;
                    e.want(&w.keys);
                }
            }
            let drawn = e.drawn();
            if !drawn.is_empty() {
                let mut tiles = self.view.tiles.borrow_mut();
                for t in drawn {
                    let bytes = t.rgba.len();
                    tiles.insert(t.key, Image::new(t.width, t.height, t.rgba), bytes);
                }
                drop(tiles);
                self.view.drawn.set(self.view.drawn.get().wrapping_add(1));
            }
            if !self.first_shown
                && !e.busy()
                && self.view.wants.borrow().keys.is_empty()
                && self.view.layout.get_cloned().is_some()
            {
                self.first_shown = true;
                if let Some(t) = self.opened {
                    eprintln!(
                        "atrium-pdf: first screen in {:.0} ms",
                        t.elapsed().as_secs_f64() * 1e3
                    );
                }
            }
        }
        if let Some(l) = self.view.layout.get_cloned() {
            let st = self.view.scroll.get();
            let p = l.page_at(st.physics.y as f32 + 1.0);
            if self.at_page != Some(p) {
                self.at_page = Some(p);
                if self.view.current_page.get() != p {
                    self.view.current_page.set(p);
                }
                out.send(ToParent::AtPage { page: p as u32 });
            }
            if self.view.show_chrome {
                let eff = (l.scale as f64 * st.zoom.settled.max(0.01))
                    .clamp(self.view.zoom_state.min, self.view.zoom_state.max);
                if (self.view.zoom_state.zoom.get() - eff).abs() > 0.005 {
                    self.view.zoom_state.zoom.set(eff);
                }
            }
        }
    }

    fn window_event(&mut self, ev: &fresco_client::Event) {
        if let fresco_client::Event::Resized { width, height, .. } = ev {
            self.view.size.set((*width as f32, *height as f32));
            self.relayout();
        }
    }
}

fn new_app(size: (f32, f32), density: f32, show_chrome: bool) -> (App<PdfView>, PdfView) {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = PdfView {
        show_chrome,
        layout: Mutable::with_dirty(None, dirty.clone()),
        scroll: Mutable::with_dirty(ScrollState::default(), dirty.clone()),
        size: Mutable::with_dirty(size, dirty.clone()),
        dark: Mutable::with_dirty(false, dirty.clone()),
        note: Mutable::with_dirty(Note::Opening, dirty.clone()),
        drawn: Mutable::with_dirty(0, dirty.clone()),
        density: Rc::new(std::cell::Cell::new(density.max(0.5))),
        tiles: Rc::new(RefCell::new(TileCache::new(TILE_CACHE_BYTES))),
        wants: Rc::new(RefCell::new(Wants::default())),
        sizes: Rc::new(RefCell::new(Vec::new())),
        printing: Mutable::with_dirty(false, dirty.clone()),
        fit_tab: Mutable::with_dirty(0, dirty.clone()),
        current_page: Mutable::with_dirty(0, dirty.clone()),
        rotation: Mutable::with_dirty(0, dirty.clone()),
        doc_meta: Mutable::with_dirty(DocMeta::default(), dirty.clone()),
        inspector: InspectorState::with_dirty(false, dirty.clone()),
        sec_outline: Mutable::with_dirty(false, dirty.clone()),
        sec_pages: Mutable::with_dirty(false, dirty.clone()),
        sec_page_info: Mutable::with_dirty(false, dirty.clone()),
        sec_doc_info: Mutable::with_dirty(false, dirty.clone()),
        zoom_state: ZoomState::with_dirty(1.0, dirty.clone()).bounds(0.25, 4.0, 0.10),
        palette: CommandPaletteState::with_dirty(dirty.clone()),
        palette_entries: Rc::new(build_palette_entries()),
        actions: Arc::new(Mutex::new(Vec::new())),
        dirty: dirty.clone(),
    };
    (App::new_with_flag(view.clone(), dirty), view)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--bench") {
        let path = args
            .get(i + 1)
            .unwrap_or_else(|| die("--bench FILE [WIDTH]"));
        let width: f32 = args
            .get(i + 2)
            .and_then(|w| w.parse().ok())
            .unwrap_or(1000.0);
        return bench(path, width);
    }
    if let Some(i) = args.iter().position(|a| a == "--file") {
        let path = args.get(i + 1).unwrap_or_else(|| die("--file PATH"));
        return standalone(path, args.iter().any(|a| a == "--dark"));
    }
    embedded();
}

/// No window: open, lay out for a window `width` points wide (at 1x), and
/// draw what that window shows of the first page.
fn bench(path: &str, width: f32) {
    let t = Instant::now();
    let f = std::fs::File::open(path).unwrap_or_else(|e| die(e));
    let mut e = Engine::open(Box::new(f), b"").unwrap_or_else(|e| die(format_args!("{e:?}")));
    let opened = t.elapsed();
    let l = Layout::new(e.sizes(), Fit::Width, (width, width * 0.75));
    let r = l.rects[0];
    let keys = e.tiles_for(
        0,
        l.scale as f64,
        [0.0, 0.0, r[2] as f64, (width * 0.75 - r[1]).min(r[3]) as f64],
    );
    e.want(&keys);
    let mut n = 0;
    while e.busy() {
        n += e.wait(Duration::from_secs(5)).len();
    }
    println!(
        "{} pages; open {:.0} ms; first screen ({n} tiles) {:.0} ms",
        e.page_count(),
        opened.as_secs_f64() * 1e3,
        t.elapsed().as_secs_f64() * 1e3
    );
}

/// Standalone Atrium PDF window with full Atrium Signature chrome.
fn standalone(path: &str, dark: bool) {
    let mut window =
        Window::open(&WindowDesc::new("Atrium PDF", SizeSpec::Fixed(STANDALONE_W, STANDALONE_H)))
            .unwrap_or_else(|e| die(e));
    let (mut app, view) = new_app((window.width, window.height), window.scale(), true);
    if dark {
        window.follow_appearance(false);
        view.dark.set(true);
        app.set_theme(Semantic::DARK);
    }
    let file_name = std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    view.set_file_name(file_name);

    let mut run = Run::new(view.clone());
    run.load(&mut LogOut, std::fs::File::open(path).ok());

    // Ctrl+P / Print button / Command Palette prints through the system print sheet.
    let embeds = pergola::embed::Embeds::connect()
        .map_err(|e| eprintln!("atrium-pdf: no limend ({e:?}); printing is off"))
        .ok();
    if let Some(e) = &embeds {
        window.set_slot_binder(pergola::embed::Embeds::binder(e));
    }
    let title = std::path::Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut printing: Option<pergola::print::Printing> = None;
    loop {
        let view_for_keys = run.view.clone();
        match window.step_with(&mut app, Some(TICK), |ev| {
            pergola::input::translate(ev)
                .is_some_and(|pev| handle_standalone_key(&pev, &view_for_keys))
        }) {
            Ok(StepResult::Event(ev)) => run.window_event(&ev),
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        let asked = run.drain_actions();
        if let (true, true, None, Some(e), Some(token)) = (
            asked,
            run.engine.is_some(),
            &printing,
            &embeds,
            window.embed_token(),
        ) {
            let started = std::fs::File::open(path)
                .map_err(|e| format!("{e}"))
                .and_then(|f| {
                    use std::os::fd::AsFd;
                    pergola::print::Printing::start(
                        e,
                        token,
                        PRINT_SLOT,
                        f.as_fd(),
                        &title,
                        false,
                        None,
                    )
                    .map_err(|e| format!("{e:?}"))
                });
            match started {
                Ok(p) => {
                    printing = Some(p);
                    run.view.printing.set(true);
                }
                Err(why) => eprintln!("atrium-pdf: print: the sheet didn't open: {why}"),
            }
        }
        if let (Some(p), Some(e)) = (printing.as_mut(), &embeds) {
            let ev = e.borrow_mut().poll(Duration::ZERO);
            match ev
                .as_ref()
                .ok()
                .and_then(|ev| ev.as_ref())
                .and_then(|ev| p.handle(e, ev))
            {
                Some(pergola::print::Step::Done(o)) => {
                    eprintln!("atrium-pdf: print: {o:?}");
                    printing = None;
                    run.view.printing.set(false);
                }
                _ => {}
            }
        }
        run.tick(&mut LogOut);
    }
}

/// Chromeless Limen embedded child (`pdf-viewer` / `pdf-sanitizer`).
fn embedded() {
    let (mut child, fresco) = limen::client::Child::embedded()
        .unwrap_or_else(|e| die(format_args!("no limend channel: {e:?}")));
    let (embed, sanitizer) = loop {
        match child.poll(Duration::from_secs(30)) {
            Ok(Some(ChildEvent::Attach { embed, role, .. }))
                if role == "pdf-viewer" || role == "pdf-sanitizer" =>
            {
                break (embed, role == "pdf-sanitizer")
            }
            Ok(Some(ChildEvent::Attach { role, .. })) => die(format_args!("asked to be {role}")),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => die("limend never attached us"),
        }
    };
    let conn = fresco_client::Connection::wrap(fresco)
        .unwrap_or_else(|e| die(format_args!("frescod: {e}")));
    let mut desc = WindowDesc::new("pdf", SizeSpec::Fixed(800, 600));
    desc.hints = fresco_protocol::WindowHints {
        embed_pending: true,
        server_decorations: Some(false),
        ..Default::default()
    };
    let mut window =
        Window::open_on(conn, &desc).unwrap_or_else(|e| die(format_args!("window: {e}")));
    window.follow_appearance(false);
    let (mut app, view) = new_app((window.width, window.height), window.scale(), false);
    let mut run = Run::new(view);
    // Resizes that come before the token are the slot's size.
    let until = Instant::now() + Duration::from_secs(10);
    let token = loop {
        if let Some(t) = window.embed_token() {
            break t;
        }
        match window.step(&mut app, Some(Duration::from_millis(100))) {
            Ok(StepResult::Event(ev)) => run.window_event(&ev),
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        if Instant::now() > until {
            die("no embed token from frescod");
        }
    };
    if child.ready(embed, token).is_err() {
        die("limend refused ready");
    }
    let mut out = LimenOut(child, embed);
    loop {
        loop {
            match out.0.poll(Duration::from_millis(1)) {
                Ok(Some(ChildEvent::Message { bytes, .. })) => match ToChild::decode(&bytes) {
                    Some(m) => run.message(&mut app, &mut out, m),
                    None => eprintln!("atrium-pdf: dropped a malformed message"),
                },
                Ok(Some(ChildEvent::MessageFd { bytes, .. })) => {
                    let fd = out.0.take_fd();
                    match ToChild::decode(&bytes) {
                        Some(ToChild::ExportImages) if sanitizer => {
                            use std::os::fd::AsFd;
                            let pdf = fd
                                .ok_or(folium_syntax::Error::Unreadable("missing PDF"))
                                .and_then(|fd| {
                                    atrium_pdf::sanitized::export(Box::new(std::fs::File::from(fd)))
                                })
                                .and_then(|bytes| {
                                    Ok(limen::fdpass::sealed_file("visual-copy.pdf", &bytes)?)
                                });
                            match pdf {
                                Ok(file) => {
                                    let _ = out.0.emit_fd(
                                        embed,
                                        ToParent::ImageCopy.encode(),
                                        file.as_fd(),
                                    );
                                }
                                Err(folium_syntax::Error::NeedsPassword) => {
                                    out.send(ToParent::PasswordNeeded)
                                }
                                Err(_) => out.send(ToParent::Error {
                                    code: error::UNREADABLE,
                                }),
                            }
                        }
                        Some(ToChild::Load { dark }) if !sanitizer => {
                            run.view.dark.set(dark);
                            app.set_theme(if dark {
                                Semantic::DARK
                            } else {
                                Semantic::LIGHT
                            });
                            run.load(&mut out, fd.map(std::fs::File::from));
                        }
                        _ => eprintln!("atrium-pdf: dropped a descriptor"),
                    }
                }
                Ok(Some(ChildEvent::Detaching { .. })) => return,
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => die(format_args!("limend: {e:?}")),
            }
        }
        let mut asked = false;
        match window.step_with(&mut app, Some(TICK), |ev| {
            let hit = ctrl_p(ev);
            asked |= hit;
            hit
        }) {
            Ok(StepResult::Event(ev)) => run.window_event(&ev),
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        // Ctrl+P: the parent prints the PDF it handed over.
        if asked && run.engine.is_some() {
            out.send(ToParent::PrintAsked);
        }
        run.tick(&mut out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_chrome::{APP_MARK_RADIUS, APP_MARK_SIZE, CAPSULE_H};
    use pergola::event::Modifiers;
    use pergola::geom::{Point, Size};
    use pergola::node::NodeTree;
    use pergola::text_edit::TextEdit;
    use std::collections::BTreeSet;

    struct CaptureOut(Vec<ToParent>);
    impl Out for CaptureOut {
        fn send(&mut self, m: ToParent) {
            self.0.push(m);
        }
    }

    fn approx_color(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() < 0.005
            && (a.g - b.g).abs() < 0.005
            && (a.b - b.b).abs() < 0.005
            && (a.a - b.a).abs() < 0.005
    }

    fn assert_atlas_budget(tree: &NodeTree, context: &str) {
        let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
        for (_, node) in tree.iter() {
            if let Node::Text { style, content, .. } = node {
                if content.is_empty() {
                    continue;
                }
                let sz_q = (style.size * 10.0).round() as i32;
                match style.family.as_str() {
                    font::ICONS => assert!(
                        matches!(sz_q, 140 | 160 | 200),
                        "{context}: ICONS {content:?} uses unpinned size {}",
                        style.size
                    ),
                    font::SANS => assert!(
                        matches!(sz_q, 110 | 130 | 150),
                        "{context}: SANS {content:?} uses unpinned size {} (10 pt banned)",
                        style.size
                    ),
                    font::MONO => assert_eq!(
                        sz_q, 130,
                        "{context}: MONO {content:?} uses unpinned size {}",
                        style.size
                    ),
                    other => panic!("{context}: unexpected font family {other:?}"),
                }
                pages.insert((style.family.clone(), sz_q));
            }
        }
        assert!(
            pages.len() <= 7,
            "{context}: exceeded 7 chrome atlas pages: {pages:?}"
        );
    }

    fn count_accent_fill_nodes(tree: &NodeTree, theme: Semantic) -> usize {
        let accent = theme.accent_fill();
        tree.iter()
            .filter(|(_, n)| match n {
                Node::Rect { fill, rect, .. } => {
                    rect.w() > 0.0 && rect.h() > 0.0 && approx_color(*fill, accent)
                }
                _ => false,
            })
            .count()
    }

    fn click(app: &mut App<PdfView>, x: f32, y: f32) {
        app.handle_event(PergolaEvent::PointerDown {
            at: Point::new(x, y),
        });
        app.handle_event(PergolaEvent::PointerUp {
            at: Point::new(x, y),
        });
        app.tick();
    }

    fn make_key(key: PergolaKey, chars: &str, modifiers: Modifiers) -> PergolaEvent {
        PergolaEvent::Key {
            kind: KeyEventKind::Down,
            key,
            modifiers,
            chars: chars.to_string(),
        }
    }

    fn setup_standalone_with_pages(size: (f32, f32)) -> (App<PdfView>, Run) {
        let (mut app, view) = new_app(size, 1.0, true);
        app.set_viewport(Size::new(size.0, size.1));
        let mut run = Run::new(view.clone());
        let sizes = vec![(612.0, 792.0), (792.0, 612.0), (612.0, 792.0)];
        run.base_sizes = sizes.clone();
        *view.sizes.borrow_mut() = sizes;
        view.note.set(Note::None);
        view.doc_meta.set(DocMeta {
            file_name: "Architecture-Spec-2026.pdf".into(),
            title: Some("Atrium Architecture Specification".into()),
            author: Some("Atrium Team".into()),
            pdf_version: Some((1, 7)),
            encrypted: false,
            locked: false,
            repaired: false,
            tree_damaged: false,
            page_count: 3,
            page_labels: vec!["i".into(), "1".into(), "2".into()],
            outline: vec![
                FlatOutline {
                    title: "Introduction".into(),
                    depth: 0,
                    page: Some(0),
                },
                FlatOutline {
                    title: "Architecture".into(),
                    depth: 1,
                    page: Some(1),
                },
            ],
            ..DocMeta::default()
        });
        run.relayout();
        app.tick();
        (app, run)
    }

    #[test]
    fn standalone_chrome_obeys_ops_atlas_accent_and_light_dark_budgets() {
        let (mut app, run) = setup_standalone_with_pages((1280.0, 720.0));

        for &(insp_open, insp_tab, pal_open) in &[
            (false, 0, false),
            (true, 0, false),
            (true, 1, false),
            (false, 0, true),
        ] {
            run.view.inspector.set_open(insp_open);
            run.view.inspector.active_tab.set(insp_tab);
            if pal_open {
                run.view.palette.open();
            } else {
                run.view.palette.close();
            }
            for &theme in &[Semantic::LIGHT, Semantic::DARK] {
                app.set_theme(theme);
                app.tick();

                let label = format!(
                    "insp={insp_open} tab={insp_tab} pal={pal_open} dark={}",
                    theme == Semantic::DARK
                );
                let ops = app.tree().len();
                assert!(
                    ops < 600,
                    "{label}: emitted {ops} ops (persistent chrome budget < 600)"
                );
                assert_atlas_budget(app.tree(), &label);
                assert_eq!(
                    count_accent_fill_nodes(app.tree(), theme),
                    0,
                    "{label}: standalone PDF chrome must have 0 solid accent_fill nodes"
                );

                // Verify semantic bg_surface (HeaderBar + ZoomStatusBar) and bg_canvas flip.
                assert!(
                    app.tree().iter().any(|(_, n)| matches!(
                        n,
                        Node::Rect { rect, fill, .. }
                            if (rect.w() - 1280.0).abs() < 0.5
                                && (rect.h() - HEADER_BAR_H).abs() < 0.5
                                && approx_color(*fill, theme.bg_surface())
                    )),
                    "{label}: HeaderBar must use semantic bg_surface"
                );
                assert!(
                    app.tree().iter().any(|(_, n)| matches!(
                        n,
                        Node::Scroll { rect, backdrop: Some(fill), .. }
                            if rect.y() >= HEADER_BAR_H - 0.5
                                && rect.h() > 200.0
                                && approx_color(*fill, theme.bg_canvas())
                    )),
                    "{label}: PDF ScrollView backdrop must use semantic bg_canvas"
                );
            }
        }
    }

    #[test]
    fn standalone_has_zero_overlap_at_1280_and_1024_with_centered_capsule() {
        for &(width, height) in &[(1280.0_f32, 720.0_f32), (1024.0_f32, 720.0_f32)] {
            let (mut app, mut run) = setup_standalone_with_pages((width, height));
            run.view.inspector.set_open(true);
            run.relayout();
            app.set_theme(Semantic::LIGHT);
            app.tick();

            let t = Semantic::LIGHT;

            // 1. HeaderBar 38 px with 22x22 AppMark and 24 px Stone Capsule.
            let mark = app
                .tree()
                .iter()
                .find_map(|(_, n)| match n {
                    Node::Rect { rect, fill, radius: r }
                        if rect.y() < HEADER_BAR_H
                            && (rect.w() - APP_MARK_SIZE).abs() < 0.5
                            && (rect.h() - APP_MARK_SIZE).abs() < 0.5
                            && (*r - APP_MARK_RADIUS).abs() < 0.1
                            && approx_color(*fill, t.brand_border()) =>
                    {
                        Some(*rect)
                    }
                    _ => None,
                })
                .expect("AppMark 22x22 rect");
            assert!(mark.x() >= 0.0 && mark.y() >= 0.0);

            let capsule = app
                .tree()
                .iter()
                .find_map(|(_, n)| match n {
                    Node::Rect { rect, fill, radius: r }
                        if rect.y() < HEADER_BAR_H
                            && (rect.h() - CAPSULE_H).abs() < 0.5
                            && rect.w() > 120.0
                            && (*r - radius::SM).abs() < 0.1
                            && approx_color(*fill, t.border_default()) =>
                    {
                        Some(*rect)
                    }
                    _ => None,
                })
                .expect("Stone Capsule track rect");

            let cap_center = capsule.x() + capsule.w() * 0.5;
            if width >= 1280.0 {
                assert!(
                    (cap_center - width * 0.5).abs() <= 1.5,
                    "At {width}px, CapsuleTabs center {cap_center} must be centered at {}",
                    width * 0.5
                );
            }

            // HeaderBar: zero horizontal overlap between left cluster, capsule, and right cluster.
            for (_, n) in app.tree().iter() {
                let nr = match n {
                    Node::Rect { rect, fill, .. } if fill.a > 0.001 => *rect,
                    Node::Text { rect, style, content }
                        if style.color.a > 0.001 && !content.is_empty() =>
                    {
                        *rect
                    }
                    _ => continue,
                };
                if nr.y() >= HEADER_BAR_H || nr.w() >= width - 1.0 {
                    continue;
                }
                let inside_capsule =
                    nr.x() >= capsule.x() - 0.5 && (nr.x() + nr.w()) <= capsule.x() + capsule.w() + 0.5;
                if inside_capsule {
                    continue;
                }
                let overlaps_capsule =
                    nr.x() < capsule.x() + capsule.w() && (nr.x() + nr.w()) > capsule.x();
                assert!(
                    !overlaps_capsule,
                    "At {width}px, header node {nr:?} overlaps CapsuleTabs {capsule:?}"
                );
            }

            // 2. Bottom ZoomStatusBar (28 px) sits cleanly at y = height - 28 without clipping.
            let bot_y = height - STATUS_BAR_H;
            assert!(
                app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Rect { rect, fill, .. }
                        if (rect.y() - bot_y).abs() < 0.5
                            && (rect.w() - width).abs() < 0.5
                            && (rect.h() - STATUS_BAR_H).abs() < 0.5
                            && approx_color(*fill, t.bg_surface())
                )),
                "At {width}×{height}, ZoomStatusBar must sit at y={bot_y}"
            );

            // Status readout does not overlap the right Zoom HUD ("−" button).
            let status_txt = app
                .tree()
                .iter()
                .find_map(|(_, n)| match n {
                    Node::Text { content, rect, .. }
                        if rect.y() >= bot_y && content.starts_with("Page ") =>
                    {
                        Some(*rect)
                    }
                    _ => None,
                })
                .expect("ZoomStatusBar page status text");
            let minus_icon = app
                .tree()
                .iter()
                .find_map(|(_, n)| match n {
                    Node::Text { content, rect, .. }
                        if rect.y() >= bot_y && *content == phosphor::MINUS.to_string() =>
                    {
                        Some(*rect)
                    }
                    _ => None,
                })
                .expect("ZoomStatusBar minus icon");
            assert!(
                status_txt.x() + status_txt.w() < minus_icon.x(),
                "At {width}px, status text {status_txt:?} must not overlap Zoom HUD {minus_icon:?}"
            );

            // 3. InspectorShell (248 px) sits cleanly between HeaderBar and ZoomStatusBar,
            //    and its Pages tab rows stack vertically without overlapping.
            let vp = run.view.viewport_rect();
            let insp = run.view.inspector_rect();
            assert!((insp.w() - INSPECTOR_WIDTH).abs() < 0.5);
            assert!(vp.x() + vp.w() <= insp.x() + 0.5);
            assert!(insp.y() >= HEADER_BAR_H - 0.5);
            assert!(insp.y() + insp.h() <= bot_y + 0.5);

            let mut page_ys: Vec<f32> = app
                .tree()
                .iter()
                .filter_map(|(_, n)| match n {
                    Node::Text { content, rect, .. }
                        if rect.x() >= insp.x() && content.starts_with("Page ") =>
                    {
                        Some(rect.y())
                    }
                    _ => None,
                })
                .collect();
            page_ys.sort_by(|a, b| a.total_cmp(b));
            assert_eq!(page_ys.len(), 3, "Inspector Pages tab should list all 3 pages");
            assert!(
                page_ys[1] > page_ys[0] + 15.0 && page_ys[2] > page_ys[1] + 15.0,
                "Inspector page rows must stack vertically without collapsing: {page_ys:?}"
            );

            // Verify Info tab also stacks cleanly.
            run.view.inspector.select_tab(1);
            app.tick();
            assert!(
                app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { content, rect, .. }
                        if rect.x() >= insp.x() && content == "612 × 792 pt"
                )),
                "Inspector Info tab must display page dimensions in pt"
            );
            assert!(
                app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { content, rect, .. }
                        if rect.x() >= insp.x() && content == "8.50 × 11.00 in"
                )),
                "Inspector Info tab must display page dimensions in inches"
            );
        }
    }

    #[test]
    fn every_chrome_mutable_triggers_dirty_flag() {
        let (mut app, view) = new_app((1280.0, 720.0), 1.0, true);
        app.tick();
        assert!(!app.is_dirty());

        let check_dirty = |app: &mut App<PdfView>, label: &str, f: &dyn Fn()| {
            // Drain any follow-up autofocus/menu-settle render before measuring.
            app.tick();
            app.tick();
            assert!(!app.is_dirty(), "clean before {label}");
            f();
            assert!(app.is_dirty(), "{label} must trip App dirty flag");
        };

        check_dirty(&mut app, "fit_tab", &|| view.fit_tab.set(1));
        check_dirty(&mut app, "current_page", &|| view.current_page.set(2));
        check_dirty(&mut app, "rotation", &|| view.rotation.set(90));
        check_dirty(&mut app, "doc_meta", &|| {
            view.set_file_name("report.pdf");
        });
        check_dirty(&mut app, "inspector.open", &|| view.inspector.set_open(true));
        check_dirty(&mut app, "inspector.active_tab", &|| {
            view.inspector.active_tab.set(1);
        });
        check_dirty(&mut app, "inspector.scroll", &|| {
            let mut s = view.inspector.scroll.get();
            s.physics.set_position(24.0);
            view.inspector.scroll.set(s);
        });
        check_dirty(&mut app, "sec_outline", &|| view.sec_outline.set(true));
        check_dirty(&mut app, "sec_pages", &|| view.sec_pages.set(true));
        check_dirty(&mut app, "sec_page_info", &|| view.sec_page_info.set(true));
        check_dirty(&mut app, "sec_doc_info", &|| view.sec_doc_info.set(true));
        check_dirty(&mut app, "zoom_state.zoom", &|| {
            view.zoom_state.zoom.set(1.5);
        });
        check_dirty(&mut app, "zoom_state.menu", &|| {
            let mut m = view.zoom_state.menu.get();
            m.open = true;
            view.zoom_state.menu.set(m);
        });
        check_dirty(&mut app, "palette.open", &|| view.palette.open());
        check_dirty(&mut app, "palette.query", &|| {
            view.palette.query.set(TextEdit::new("rot"));
        });
        check_dirty(&mut app, "palette.selected", &|| {
            view.palette.selected.set(1);
        });
    }

    #[test]
    fn ctrl_shift_p_opens_palette_without_printing_and_routes_navigation_before_textfield() {
        let (mut app, mut run) = setup_standalone_with_pages((1280.0, 720.0));

        // 1. Raw fresco Ctrl+Shift+P must NOT match embedded `ctrl_p()`.
        let raw_ctrl_shift_p = fresco_client::Event::Key {
            window_id: 1,
            hid_usage: 0x13,
            pressed: true,
            modifiers: 0b0000_0011, // Ctrl + Shift
            repeat: false,
            activation: [0; 16],
        };
        assert!(
            !ctrl_p(&raw_ctrl_shift_p),
            "Ctrl+Shift+P must never match Print's ctrl_p()"
        );
        let pev_csp = pergola::input::translate(&raw_ctrl_shift_p).unwrap();
        assert!(handle_standalone_key(&pev_csp, &run.view));
        assert!(run.view.palette.is_open(), "Ctrl+Shift+P must open Command Palette");
        assert!(
            !run.drain_actions(),
            "Ctrl+Shift+P must not trigger Print action"
        );
        app.tick();

        // 2. While palette is open, Down moves selection to "Rotate Clockwise" (index 1)
        //    and Enter executes it before TextField swallows keys.
        let down = make_key(PergolaKey::Down, "", Modifiers::default());
        assert!(handle_standalone_key(&down, &run.view));
        assert_eq!(run.view.palette.selected.get(), 1);

        let enter = make_key(PergolaKey::Enter, "", Modifiers::default());
        assert!(handle_standalone_key(&enter, &run.view));
        assert!(!run.view.palette.is_open(), "Enter must close Command Palette");
        assert!(!run.drain_actions());
        assert_eq!(
            run.view.rotation.get(),
            90,
            "Selecting Rotate Clockwise via palette must rotate 90°"
        );

        // 3. Re-open with Ctrl+Shift+P, then Esc dismisses cleanly.
        assert!(handle_standalone_key(&pev_csp, &run.view));
        assert!(run.view.palette.is_open());
        let esc = make_key(PergolaKey::Escape, "", Modifiers::default());
        assert!(handle_standalone_key(&esc, &run.view));
        assert!(!run.view.palette.is_open());

        // 4. Plain Ctrl+P (no Shift) triggers Print and does NOT open palette.
        let raw_ctrl_p = fresco_client::Event::Key {
            window_id: 1,
            hid_usage: 0x13,
            pressed: true,
            modifiers: 0b0000_0001, // Ctrl only
            repeat: false,
            activation: [0; 16],
        };
        assert!(ctrl_p(&raw_ctrl_p));
        let pev_cp = pergola::input::translate(&raw_ctrl_p).unwrap();
        assert!(handle_standalone_key(&pev_cp, &run.view));
        assert!(!run.view.palette.is_open());
        assert!(
            run.drain_actions(),
            "Ctrl+P must request Print"
        );
    }

    #[test]
    fn shortcuts_and_controls_drive_fit_zoom_pages_rotation_and_inspector() {
        let (mut app, mut run) = setup_standalone_with_pages((1280.0, 720.0));
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };

        // Click "Fit Page" in CapsuleTabs.
        let fit_page_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.y() < HEADER_BAR_H && content == "Fit Page" =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Fit Page capsule tab");
        click(&mut app, fit_page_r.x() + 8.0, fit_page_r.y() + 6.0);
        run.drain_actions();
        assert_eq!(run.fit, Fit::Page);
        assert_eq!(run.view.fit_tab.get(), 1);
        let fit_page_scale = run.view.layout.get_cloned().unwrap().scale;

        // Ctrl+0 -> Actual Size (100%).
        assert!(handle_standalone_key(
            &make_key(PergolaKey::Char, "0", ctrl),
            &run.view
        ));
        run.drain_actions();
        assert_eq!(run.fit, Fit::Percent { zoom_64: 64 });
        assert_eq!(run.view.fit_tab.get(), 2);
        assert!((run.view.layout.get_cloned().unwrap().scale - 1.0).abs() < 1e-4);
        assert!((fit_page_scale - 1.0).abs() > 0.05);

        // Ctrl+= Zoom In, Ctrl+- Zoom Out.
        assert!(handle_standalone_key(
            &make_key(PergolaKey::Char, "=", ctrl),
            &run.view
        ));
        run.drain_actions();
        let zoomed_in = run.view.layout.get_cloned().unwrap().scale;
        assert!(zoomed_in > 1.05, "Ctrl+= must zoom in, got {zoomed_in}");

        assert!(handle_standalone_key(
            &make_key(PergolaKey::Char, "-", ctrl),
            &run.view
        ));
        run.drain_actions();
        let zoomed_out = run.view.layout.get_cloned().unwrap().scale;
        assert!(zoomed_out < zoomed_in, "Ctrl+- must zoom out");

        // PgDn / PgUp page navigation.
        assert_eq!(run.view.current_page.get(), 0);
        assert!(handle_standalone_key(
            &make_key(PergolaKey::PageDown, "", Modifiers::default()),
            &run.view
        ));
        run.drain_actions();
        assert_eq!(run.view.current_page.get(), 1);

        assert!(handle_standalone_key(
            &make_key(PergolaKey::PageUp, "", Modifiers::default()),
            &run.view
        ));
        run.drain_actions();
        assert_eq!(run.view.current_page.get(), 0);

        // r (CW) and Shift+R (CCW) rotate sizes and re-layout.
        assert_eq!(run.view.sizes.borrow()[0], (612.0, 792.0));
        assert!(handle_standalone_key(
            &make_key(PergolaKey::Char, "r", Modifiers::default()),
            &run.view
        ));
        run.drain_actions();
        assert_eq!(run.view.rotation.get(), 90);
        assert_eq!(run.view.sizes.borrow()[0], (792.0, 612.0));

        assert!(handle_standalone_key(
            &make_key(PergolaKey::Char, "R", shift),
            &run.view
        ));
        run.drain_actions();
        assert_eq!(run.view.rotation.get(), 0);
        assert_eq!(run.view.sizes.borrow()[0], (612.0, 792.0));

        // Ctrl+Alt+I opens Inspector and re-lays out Fit::Width to the narrower canvas.
        run.apply_action(PdfAction::FitWidth);
        let wide_scale = run.view.layout.get_cloned().unwrap().scale;
        assert!(!run.view.inspector.is_open());
        assert!(handle_standalone_key(
            &make_key(PergolaKey::Char, "i", ctrl_alt),
            &run.view
        ));
        run.drain_actions();
        assert!(run.view.inspector.is_open());
        let narrow_scale = run.view.layout.get_cloned().unwrap().scale;
        assert!(
            narrow_scale < wide_scale,
            "Opening Inspector must re-layout Fit::Width smaller ({narrow_scale} < {wide_scale})"
        );
        app.tick();

        // Click "Page 2" (third page, index 2, label "2") in Inspector Pages tab.
        let insp = run.view.inspector_rect();
        let page2_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.x() >= insp.x() && content == "Page 2" =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Inspector Page 2 row");
        click(&mut app, page2_r.x() + 10.0, page2_r.y() + 6.0);
        run.drain_actions();
        assert_eq!(run.view.current_page.get(), 2);

        // Click "Introduction" outline row in Inspector Pages tab -> jumps back to page 0.
        let intro_r = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.x() >= insp.x() && content == "Introduction" =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Inspector Introduction outline row");
        click(&mut app, intro_r.x() + 10.0, intro_r.y() + 6.0);
        run.drain_actions();
        assert_eq!(run.view.current_page.get(), 0);
        app.tick();

        // Click Next Page (CARET_RIGHT) in ZoomStatusBar -> page 1.
        let bot_y = 720.0 - STATUS_BAR_H;
        let next_btn = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.y() >= bot_y && *content == phosphor::CARET_RIGHT.to_string() =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("ZoomStatusBar Next Page icon");
        click(&mut app, next_btn.x() + 4.0, next_btn.y() + 4.0);
        run.drain_actions();
        assert_eq!(run.view.current_page.get(), 1);

        // Click Zoom In (+) in ZoomStatusBar -> increases scale in Layout.
        let before_plus = run.view.layout.get_cloned().unwrap().scale;
        let plus_btn = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.y() >= bot_y && *content == phosphor::PLUS.to_string() =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("ZoomStatusBar Zoom In icon");
        click(&mut app, plus_btn.x() + 4.0, plus_btn.y() + 4.0);
        run.drain_actions();
        let after_plus = run.view.layout.get_cloned().unwrap().scale;
        assert!(
            after_plus > before_plus,
            "Clicking ZoomStatusBar + must increase layout scale ({after_plus} > {before_plus})"
        );

        // Click Fit (CORNERS_OUT) in ZoomStatusBar -> switches to Fit::Page.
        let fit_btn = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Text { content, rect, .. }
                    if rect.y() >= bot_y && *content == phosphor::CORNERS_OUT.to_string() =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("ZoomStatusBar Fit icon");
        click(&mut app, fit_btn.x() + 4.0, fit_btn.y() + 4.0);
        run.drain_actions();
        assert_eq!(run.fit, Fit::Page);
    }

    #[test]
    fn embedded_mode_stays_chromeless_and_uses_semantic_tokens() {
        let (mut app, view) = new_app((800.0, 600.0), 1.0, false);
        app.set_viewport(Size::new(800.0, 600.0));
        let mut run = Run::new(view.clone());
        let mut out = CaptureOut(Vec::new());

        // Initially Opening… with no layout: full-bleed bg_canvas + text_secondary note.
        for &dark in &[false, true] {
            run.message(&mut app, &mut out, ToChild::SetTheme { dark });
            app.tick();
            let theme = if dark { Semantic::DARK } else { Semantic::LIGHT };

            // Chromeless: zero HeaderBar/ZoomStatusBar/Inspector/AppMark nodes.
            assert!(
                !app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { content, .. }
                        if content == "Fit Width" || content == "Search…" || content == "Pages"
                )),
                "Embedded mode must not render standalone chrome"
            );
            assert!(
                app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Rect { rect, fill, .. }
                        if (rect.w() - 800.0).abs() < 0.5
                            && (rect.h() - 600.0).abs() < 0.5
                            && approx_color(*fill, theme.bg_canvas())
                )),
                "Embedded backdrop must fill 800×600 with semantic bg_canvas (dark={dark})"
            );
            assert!(
                app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { content, style, .. }
                        if content == "Opening…" && approx_color(style.color, theme.text_secondary())
                )),
                "Embedded note must use semantic text_secondary (dark={dark})"
            );
        }
    }
}
