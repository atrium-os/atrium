//! Comprehensive headless integration tests for `officina-chrome`
//! (`docs/spec/officina-ui.md` §5, §7, §8).

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use officina_chrome::*;
use officina_core::history::{History, Op};
use pergola::app::App;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::{Point, Rect, Size};
use pergola::node::{Node, NodeTree};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, type_size, Semantic};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::{phosphor, MenuState};
use pergola::Color;

fn click(app: &mut App<impl View>, x: f32, y: f32) {
    app.handle_event(Event::PointerDown {
        at: Point::new(x, y),
    });
    app.handle_event(Event::PointerUp {
        at: Point::new(x, y),
    });
    app.tick();
}

fn key_down(app: &mut App<impl View>, key: Key, chars: &str, modifiers: Modifiers) {
    app.handle_event(Event::Key {
        kind: KeyEventKind::Down,
        key,
        modifiers,
        chars: chars.to_string(),
    });
    app.tick();
}

/// Verifies every `Node::Text` in `tree` strictly obeys the `<= 7` chrome atlas
/// page contract (`ICONS` 14/16/20, `SANS` 11/13/15, `MONO` 13 — ZERO 10 pt!).
fn assert_atlas_budget(tree: &NodeTree, context: &str) {
    let mut pages: BTreeSet<(String, i32)> = BTreeSet::new();
    for (_, node) in tree.iter() {
        if let Node::Text { style, content, .. } = node {
            let sz_q = (style.size * 10.0).round() as i32;
            match style.family.as_str() {
                font::ICONS => {
                    assert!(
                        matches!(sz_q, 140 | 160 | 200),
                        "{context}: ICONS text {content:?} uses unpinned size {}",
                        style.size
                    );
                }
                font::SANS => {
                    assert!(
                        matches!(sz_q, 110 | 130 | 150),
                        "{context}: SANS text {content:?} uses unpinned size {} (10 pt banned!)",
                        style.size
                    );
                }
                font::MONO => {
                    assert_eq!(
                        sz_q, 130,
                        "{context}: MONO text {content:?} uses unpinned size {}",
                        style.size
                    );
                }
                other => panic!("{context}: unexpected chrome font family {other:?}"),
            }
            pages.insert((style.family.clone(), sz_q));
        }
    }
    assert!(
        pages.len() <= 7,
        "{context}: exceeded 7 chrome atlas pages: {pages:?}"
    );
}

/// Counts `Node::Rect`s painted with solid `accent_fill()` in `tree`.
fn count_accent_fill_nodes(tree: &NodeTree, theme: Semantic) -> usize {
    let accent = theme.accent_fill();
    tree.iter()
        .filter(|(_, n)| match n {
            Node::Rect { fill, rect, .. } => {
                rect.w() > 0.0
                    && rect.h() > 0.0
                    && (fill.r - accent.r).abs() < 0.005
                    && (fill.g - accent.g).abs() < 0.005
                    && (fill.b - accent.b).abs() < 0.005
                    && (fill.a - accent.a).abs() < 0.005
            }
            _ => false,
        })
        .count()
}

// ── 1. Persistent Chrome Op-Budget, Layout Bounds & Light/Dark Theme Flip ───

struct FullChromeShell {
    ribbon: RibbonState,
    font_st: FontClusterState,
    para_st: ParagraphClusterState,
    zoom_st: ZoomState,
    insp_st: InspectorState,
    sec1_collapsed: Mutable<bool>,
    sec2_collapsed: Mutable<bool>,
    palette_st: CommandPaletteState,
    entries: Vec<PaletteEntry<&'static str>>,
}

impl View for FullChromeShell {
    fn render(&self, ctx: &mut Ctx) {
        let win_w = 1280.0;
        let win_h = 720.0;

        let font_cluster = FontCluster::new(FontFormat::default(), self.font_st.clone(), |_| {});
        let fc_w = font_cluster.natural_width();
        let para_cluster =
            ParagraphCluster::new(ParagraphFormat::default(), self.para_st.clone(), |_| {});
        let pc_w = para_cluster.natural_width();

        let font_st = self.font_st.clone();
        let para_st = self.para_st.clone();

        let home_groups = vec![
            RibbonGroup::custom("font", fc_w, move |ctx, r| {
                FontCluster::new(FontFormat::default(), font_st.clone(), |_| {})
                    .at(r.x(), r.y())
                    .render(ctx);
            })
            .priority(10),
            RibbonGroup::custom("paragraph", pc_w, move |ctx, r| {
                ParagraphCluster::new(ParagraphFormat::default(), para_st.clone(), |_| {})
                    .at(r.x(), r.y())
                    .render(ctx);
            })
            .priority(8),
            RibbonGroup::controls(
                "clipboard",
                vec![
                    RibbonControl::icon("Copy", phosphor::COPY, "Copy  Ctrl+C", || {}),
                    RibbonControl::icon("Paste", phosphor::CLIPBOARD_TEXT, "Paste  Ctrl+V", || {}),
                ],
            )
            .priority(5),
        ];

        let tabs = vec![
            RibbonTab::new("Format", home_groups),
            RibbonTab::new("Insert", vec![]),
            RibbonTab::new("Page", vec![]),
            RibbonTab::new("Cite", vec![]),
            RibbonTab::new("Review", vec![]),
            RibbonTab::new("View", vec![]),
            RibbonTab::contextual("Table", vec![]).icon(phosphor::TABLE),
        ];

        let qa = QuickAccessBar::new()
            .open(|| {})
            .save(true, || {})
            .undo(true, Some("Typing"), || {})
            .redo(false, || {});

        let pal_open = self.palette_st.clone();
        let insp_toggle = self.insp_st.clone();
        let ribbon = OfficinaRibbon::new(self.ribbon.clone(), win_w, tabs)
            .app_mark(AppMark::new(phosphor::FILE_TEXT, "Officina Write"))
            .quick_access(qa)
            .title("Quarterly Report.odoc", true)
            .on_command_palette(move || pal_open.open())
            .inspector_toggle(self.insp_st.is_open(), move || insp_toggle.toggle());
        let top_h = ribbon.height();
        ribbon.render(ctx);

        let bottom_y = win_h - STATUS_BAR_H;
        let insp_h = (bottom_y - top_h).max(0.0);

        let s1 = self.sec1_collapsed.clone();
        let s2 = self.sec2_collapsed.clone();
        InspectorTabs::new(
            self.insp_st.clone(),
            Rect::new(win_w - INSPECTOR_WIDTH, top_h, INSPECTOR_WIDTH, insp_h),
            vec![
                InspectorTab::new("Style", move |ctx, w| {
                    InspectorSection::new("Typography", w)
                        .collapsible(s1.clone())
                        .show(ctx, |ctx| {
                            ctx.add(Node::Rect {
                                rect: Rect::new(0.0, 0.0, w, 24.0),
                                fill: ctx.theme.bg_elevated(),
                                radius: 4.0,
                            });
                        });
                    InspectorSection::new("Borders", w)
                        .collapsible(s2.clone())
                        .show(ctx, |ctx| {
                            ctx.add(Node::Rect {
                                rect: Rect::new(0.0, 0.0, w, 24.0),
                                fill: ctx.theme.bg_elevated(),
                                radius: 4.0,
                            });
                        });
                }),
                InspectorTab::new("Arrange", |ctx, w| {
                    InspectorSection::new("Align", w).show(ctx, |ctx| {
                        AlignDistributeGrid::new(|_| {}).render(ctx);
                    });
                }),
                InspectorTab::new("Data", |_, _| {}),
            ],
        )
        .render(ctx);

        ZoomStatusBar::new(
            Rect::new(0.0, bottom_y, win_w, STATUS_BAR_H),
            self.zoom_st.clone(),
            |_| {},
        )
        .status_text("Page 1 of 4 · 1,240 words")
        .toggle(StatusToggle::new(
            "Grid",
            phosphor::GRID_NINE,
            "Toggle Grid",
            true,
            || {},
        ))
        .toggle(StatusToggle::new(
            "Rulers",
            phosphor::RULER,
            "Toggle Rulers",
            false,
            || {},
        ))
        .render(ctx);

        CommandPalette::new(
            self.palette_st.clone(),
            &self.entries,
            win_w,
            win_h,
            |_| {},
        )
        .render(ctx);
    }
}

#[test]
fn persistent_chrome_stays_well_under_600_ops_and_obeys_atlas_and_accent_budgets() {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = FullChromeShell {
        ribbon: RibbonState::with_dirty(dirty.clone()),
        font_st: FontClusterState::with_dirty(dirty.clone()),
        para_st: ParagraphClusterState::with_dirty(dirty.clone()),
        zoom_st: ZoomState::with_dirty(1.0, dirty.clone()),
        insp_st: InspectorState::with_dirty(true, dirty.clone()),
        sec1_collapsed: Mutable::with_dirty(false, dirty.clone()),
        sec2_collapsed: Mutable::with_dirty(false, dirty.clone()),
        palette_st: CommandPaletteState::with_dirty(dirty.clone()),
        entries: vec![PaletteEntry::new("Save", "save").shortcut("Ctrl+S")],
    };
    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();

    let op_count = app.tree().len();
    assert!(
        op_count < 600,
        "Full persistent chrome (Ribbon + Inspector + ZoomStatusBar) emitted {op_count} ops (must be < 600)"
    );
    assert_atlas_budget(app.tree(), "FullChromeShell Light");
    assert_eq!(
        count_accent_fill_nodes(app.tree(), Semantic::LIGHT),
        0,
        "Default chrome without primary CTA must have 0 solid accent_fill controls"
    );

    // Light -> Dark theme flip updates surface tokens cleanly.
    let light_bg = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. } if rect.w() == 1280.0 && rect.h() == RIBBON_TIER1_H => {
                Some(*fill)
            }
            _ => None,
        })
        .expect("Tier 1 surface rect");
    assert_eq!(light_bg, Semantic::LIGHT.bg_surface());

    app.set_theme(Semantic::DARK);
    app.tick();
    let dark_bg = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. } if rect.w() == 1280.0 && rect.h() == RIBBON_TIER1_H => {
                Some(*fill)
            }
            _ => None,
        })
        .expect("Tier 1 surface rect in dark mode");
    assert_eq!(dark_bg, Semantic::DARK.bg_surface());
    assert_ne!(light_bg, dark_bg);
    assert_atlas_budget(app.tree(), "FullChromeShell Dark");
}

// ── 2. OfficinaRibbon: 72 <-> 32 px Fold (Ctrl+F1, Chevron, Tab Double-Click) & Overflow ──

struct ToyOp;
impl Op<()> for ToyOp {
    fn apply(self, _: &mut ()) -> Self {
        ToyOp
    }
}

#[test]
fn ribbon_folds_72_to_32_via_shortcut_chevron_and_double_click_and_overflows_by_priority() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = RibbonState::with_dirty(dirty.clone());
    let width = Mutable::with_dirty(1280.0_f32, dirty.clone());
    let low_hits = Arc::new(AtomicUsize::new(0));
    let low_hits_clone = low_hits.clone();

    let st_v = state.clone();
    let w_v = width.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let mut hist = History::new();
        let mut doc = ();
        hist.run(&mut doc, "Insert Table", vec![ToyOp]);

        let lh = low_hits_clone.clone();
        let groups = vec![
            RibbonGroup::controls(
                "high",
                vec![
                    RibbonControl::icon_label("Bold", phosphor::TEXT_B, "Bold", || {}),
                    RibbonControl::icon_label("Italic", phosphor::TEXT_ITALIC, "Italic", || {}),
                ],
            )
            .priority(10),
            RibbonGroup::controls(
                "mid",
                vec![
                    RibbonControl::icon_label("Align", phosphor::TEXT_ALIGN_LEFT, "Align", || {}),
                    RibbonControl::icon_label("Bullets", phosphor::LIST_BULLETS, "Bullets", || {}),
                ],
            )
            .priority(5),
            RibbonGroup::controls(
                "low",
                vec![RibbonControl::icon_label(
                    "RareAction",
                    phosphor::SPARKLE,
                    "Rare Action",
                    move || {
                        lh.fetch_add(1, Ordering::Relaxed);
                    },
                )],
            )
            .priority(1),
        ];

        OfficinaRibbon::new(
            st_v.clone(),
            w_v.get(),
            vec![
                RibbonTab::new("Home", groups),
                RibbonTab::new("Insert", vec![]),
            ],
        )
        .quick_access(QuickAccessBar::new().undo_redo_from_history(&hist, || {}, || {}))
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();

    assert_eq!(state.height(), 72.0);
    // At 1280 px, all 3 groups are visible and "More" DOTS_THREE is absent.
    let texts = |a: &App<_>| -> Vec<String> {
        a.tree()
            .iter()
            .filter_map(|(_, n)| match n {
                Node::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    };
    let t0 = texts(&app);
    assert!(t0.contains(&"RareAction".to_string()));
    assert!(!t0.contains(&phosphor::DOTS_THREE.to_string()));

    // Ctrl+F1 toggles collapsed 72 -> 32 px (Tier 2 disappears).
    let ctrl = Modifiers {
        ctrl: true,
        ..Default::default()
    };
    let fold_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::F(1),
        modifiers: ctrl,
        chars: String::new(),
    };
    assert!(state.handle_shortcut(&fold_ev));
    app.tick();
    assert_eq!(state.height(), 32.0);
    assert!(!texts(&app).contains(&"Bold".to_string()));

    // Double-click the "Home" tab to unfold back to 72 px.
    let home_rect = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Home" => Some(*rect),
            _ => None,
        })
        .expect("Home tab text");
    let hx = home_rect.x() + home_rect.w() * 0.5;
    let hy = home_rect.y() + home_rect.h() * 0.5;
    app.set_time(100.0);
    click(&mut app, hx, hy);
    app.set_time(220.0);
    click(&mut app, hx, hy);
    assert!(!state.is_collapsed(), "double-click on tab must unfold ribbon");
    assert_eq!(state.height(), 72.0);

    // Shrink window width so lowest-priority group overflows into DOTS_THREE "More".
    width.set(220.0);
    app.tick();
    let t_narrow = texts(&app);
    assert!(t_narrow.contains(&"Bold".to_string()), "high priority stays");
    assert!(
        !t_narrow.contains(&"RareAction".to_string()),
        "low priority moved to overflow"
    );
    assert!(
        t_narrow.contains(&phosphor::DOTS_THREE.to_string()),
        "More trigger must appear"
    );

    // Open overflow menu and verify hidden item is listed and invokable.
    state.overflow_menu.set(MenuState::opened(None));
    app.tick();
    let rare_rect = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "RareAction" => Some(*rect),
            _ => None,
        })
        .expect("RareAction in overflow menu");
    click(
        &mut app,
        rare_rect.x() + rare_rect.w() * 0.5,
        rare_rect.y() + rare_rect.h() * 0.5,
    );
    assert_eq!(low_hits.load(Ordering::Relaxed), 1);
}

// ── 3. FontCluster & ParagraphCluster Actions ───────────────────────────────

#[test]
fn font_and_paragraph_clusters_emit_generic_actions() {
    let dirty = Arc::new(AtomicBool::new(true));
    let font_st = FontClusterState::with_dirty(dirty.clone());
    let para_st = ParagraphClusterState::with_dirty(dirty.clone());
    let font_log: Rc<RefCell<Vec<FontAction>>> = Rc::new(RefCell::new(Vec::new()));
    let para_log: Rc<RefCell<Vec<ParagraphAction>>> = Rc::new(RefCell::new(Vec::new()));

    let fs = font_st.clone();
    let ps = para_st.clone();
    let fl = font_log.clone();
    let pl = para_log.clone();

    let view = Draw(move |ctx: &mut Ctx| {
        let fl_cb = fl.clone();
        FontCluster::new(FontFormat::default(), fs.clone(), move |act| {
            fl_cb.borrow_mut().push(act);
        })
        .at(8.0, 8.0)
        .render(ctx);

        let pl_cb = pl.clone();
        ParagraphCluster::new(ParagraphFormat::default(), ps.clone(), move |act| {
            pl_cb.borrow_mut().push(act);
        })
        .at(8.0, 48.0)
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    assert_atlas_budget(app.tree(), "Font+Paragraph clusters");

    // Click Bold icon in FontCluster's B|I|U|S Segmented::multi.
    let bold_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if *content == phosphor::TEXT_B.to_string() => {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Bold icon");
    click(&mut app, bold_r.x() + bold_r.w() * 0.5, bold_r.y() + bold_r.h() * 0.5);
    assert!(font_log.borrow().contains(&FontAction::ToggleBold(true)));

    // Click Align Center in ParagraphCluster.
    let center_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. }
                if *content == phosphor::TEXT_ALIGN_CENTER.to_string() =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Align Center icon");
    click(
        &mut app,
        center_r.x() + center_r.w() * 0.5,
        center_r.y() + center_r.h() * 0.5,
    );
    assert!(para_log
        .borrow()
        .contains(&ParagraphAction::SetAlign(TextAlign::Center)));
}

// ── 4. Drawing Pickers: FillStrokePopover, Arrowhead Cache, Stroke/Dash, AlignDistribute ──

#[test]
fn arrowhead_picker_caches_fill_params_by_arc_ptr_eq_and_has_no_numeric_labels() {
    let dirty = Arc::new(AtomicBool::new(true));
    let cursor = Mutable::with_dirty(0usize, dirty.clone());
    let picked = Rc::new(RefCell::new(None));
    let picked_cb = picked.clone();

    let cur_v = cursor.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let cb = picked_cb.clone();
        ArrowheadPicker::new(ArrowEnd::End, ArrowheadKind::SolidTriangle, cur_v.clone(), move |k| {
            *cb.borrow_mut() = Some(k);
        })
        .at(12.0, 12.0)
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();

    // Zero numeric text labels (no "BegArrow: 0" anywhere).
    let text_count = app
        .tree()
        .iter()
        .filter(|(_, n)| matches!(n, Node::Text { .. }))
        .count();
    assert_eq!(text_count, 0, "ArrowheadPicker is purely graphical");

    // Capture raw Arc pointers to Node::Fill payloads on frame 1.
    let fills_frame1: Vec<*const ()> = app
        .tree()
        .iter()
        .filter_map(|(_, n)| match n {
            Node::Fill(arc) => Some(Arc::as_ptr(arc) as *const ()),
            _ => None,
        })
        .collect();
    assert!(
        fills_frame1.len() >= 4,
        "SolidTriangle, Stealth, Diamond, Circle emit cached Node::Fill paths"
    );

    // Re-render frame 2 and assert 100% Arc::ptr_eq reuse (zero re-tessellation).
    app.invalidate();
    app.tick();
    let fills_frame2: Vec<*const ()> = app
        .tree()
        .iter()
        .filter_map(|(_, n)| match n {
            Node::Fill(arc) => Some(Arc::as_ptr(arc) as *const ()),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills_frame1, fills_frame2,
        "Cached Node::Fill Arc pointers must be identical across frames"
    );
}

#[test]
fn fill_stroke_popover_and_stroke_dash_align_border_pickers_render_cleanly() {
    let dirty = Arc::new(AtomicBool::new(true));
    let fs_state = FillStrokeState::with_dirty(0.8, dirty.clone());
    fs_state.open.set(MenuState::opened(None));
    let wt_cur = Mutable::with_dirty(0usize, dirty.clone());
    let dash_cur = Mutable::with_dirty(0usize, dirty.clone());
    let bdr_cur = Mutable::with_dirty(0usize, dirty.clone());
    let aligned = Rc::new(RefCell::new(None));
    let aligned_cb = aligned.clone();

    let picked_color: Rc<RefCell<Option<Option<Color>>>> = Rc::new(RefCell::new(None));
    let picked_color_cb = picked_color.clone();
    let picked_mode: Rc<RefCell<Option<FillMode>>> = Rc::new(RefCell::new(None));
    let picked_mode_cb = picked_mode.clone();
    let picked_weight: Rc<RefCell<Option<f32>>> = Rc::new(RefCell::new(None));
    let picked_weight_cb = picked_weight.clone();
    let picked_dash: Rc<RefCell<Option<DashStyle>>> = Rc::new(RefCell::new(None));
    let picked_dash_cb = picked_dash.clone();
    let picked_border: Rc<RefCell<Option<BorderPreset>>> = Rc::new(RefCell::new(None));
    let picked_border_cb = picked_border.clone();

    let fs_v = fs_state.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let pc = picked_color_cb.clone();
        let pm = picked_mode_cb.clone();
        FillStrokePopover::new("Fill", Some(Color::from_hex("#9E6628")), fs_v.clone(), move |c| {
            *pc.borrow_mut() = Some(c);
        })
        .on_mode(move |m| *pm.borrow_mut() = Some(m))
        .at(12.0, 12.0)
        .render(ctx);
        let pw = picked_weight_cb.clone();
        StrokeWeightPicker::new(1.5, wt_cur.clone(), move |w| *pw.borrow_mut() = Some(w))
            .at(240.0, 12.0)
            .render(ctx);
        let pd = picked_dash_cb.clone();
        DashPatternPicker::new(DashStyle::Dash, dash_cur.clone(), move |d| {
            *pd.borrow_mut() = Some(d);
        })
        .at(440.0, 12.0)
        .render(ctx);
        let a_cb = aligned_cb.clone();
        AlignDistributeGrid::new(move |a| *a_cb.borrow_mut() = Some(a))
            .at(620.0, 12.0)
            .render(ctx);
        let pb = picked_border_cb.clone();
        BorderZonePicker::new(Some(BorderPreset::Outer), bdr_cur.clone(), move |b| {
            *pb.borrow_mut() = Some(b);
        })
        .at(780.0, 12.0)
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1000.0, 600.0));
    app.tick();
    assert_atlas_budget(app.tree(), "Drawing pickers suite");
    assert_eq!(officina_palette().len(), 48, "8x6 curated palette");
    assert_eq!(officina_palette()[0].color, None, "first swatch is None");

    // Click "Linear" tab inside open FillStrokePopover.
    let lin_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Linear" => Some(*rect),
            _ => None,
        })
        .expect("Linear mode tab in FillStrokePopover");
    click(&mut app, lin_r.x() + lin_r.w() * 0.5, lin_r.y() + lin_r.h() * 0.5);
    assert_eq!(*picked_mode.borrow(), Some(FillMode::Linear));

    // Close FillStrokePopover (dismiss overlay) before clicking background pickers.
    fs_state.open.set(MenuState::default());
    app.tick();

    // Click Align Top icon in AlignDistributeGrid.
    let top_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if *content == phosphor::ALIGN_TOP.to_string() => {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Align Top icon");
    click(&mut app, top_r.x() + top_r.w() * 0.5, top_r.y() + top_r.h() * 0.5);
    assert_eq!(*aligned.borrow(), Some(AlignAction::Top));

    // Click "3 pt" row in StrokeWeightPicker.
    let wt_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "3 pt" => Some(*rect),
            _ => None,
        })
        .expect("3 pt stroke weight");
    click(&mut app, wt_r.x() + wt_r.w() * 0.5, wt_r.y() + wt_r.h() * 0.5);
    assert_eq!(*picked_weight.borrow(), Some(3.0));

    // Click first item in DashPatternPicker (Solid) and first item in BorderZonePicker (All).
    click(&mut app, 460.0, 22.0);
    assert_eq!(*picked_dash.borrow(), Some(DashStyle::Solid));
    click(&mut app, 795.0, 26.0);
    assert_eq!(*picked_border.borrow(), Some(BorderPreset::All));
    assert!(picked_color.borrow().is_none());
}

// ── 5. Galleries: GridSizePicker (1 op/cell, hover, keyboard) & ThemePaletteCard ──

#[test]
fn grid_size_picker_is_one_op_per_cell_and_supports_hover_and_keyboard() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = GridSizeState::with_dirty(dirty.clone());
    let picked: Rc<RefCell<Option<(usize, usize)>>> = Rc::new(RefCell::new(None));
    let picked_cb = picked.clone();

    let st_v = state.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let cb = picked_cb.clone();
        GridSizePicker::new(st_v.clone(), move |cols, rows| {
            *cb.borrow_mut() = Some((cols, rows));
        })
        .at(10.0, 10.0)
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();

    // 8×8 grid must stay <= 70 ops (1 container + 1 backdrop + 64 cells + 1 readout = 67!).
    assert!(
        app.tree().len() <= 70,
        "8×8 GridSizePicker emitted {} ops (must be <= 70, 1 op/cell)",
        app.tree().len()
    );
    assert_atlas_budget(app.tree(), "GridSizePicker");

    // Hover cell (col=3, row=2) -> live readout "4 × 3 Table".
    let cell_x = 10.0 + 2.0 + 3.0 * (GRID_CELL_SIZE + GRID_CELL_GAP) + 8.0;
    let cell_y = 10.0 + 2.0 + 2.0 * (GRID_CELL_SIZE + GRID_CELL_GAP) + 8.0;
    app.handle_event(Event::PointerMove {
        at: Point::new(cell_x, cell_y),
    });
    app.tick();
    let has_4x3 = app.tree().iter().any(|(_, n)| match n {
        Node::Text { content, .. } => content == "4 × 3 Table",
        _ => false,
    });
    assert!(has_4x3, "Hovering (3, 2) must display '4 × 3 Table'");

    // Clicking that cell picks (4, 3).
    click(&mut app, cell_x, cell_y);
    assert_eq!(*picked.borrow(), Some((4, 3)));

    // Move pointer away and test keyboard arrows + Enter across re-render.
    app.handle_event(Event::PointerMove {
        at: Point::new(500.0, 500.0),
    });
    app.tick();
    // Focus container via Tab.
    key_down(&mut app, Key::Tab, "", Modifiers::default());
    key_down(&mut app, Key::Right, "", Modifiers::default());
    app.invalidate();
    app.tick();
    key_down(&mut app, Key::Down, "", Modifiers::default());
    key_down(&mut app, Key::Enter, "", Modifiers::default());
    assert_eq!(
        *picked.borrow(),
        Some((5, 4)),
        "Keyboard Right+Down from (4,3) -> (5,4)"
    );
}

#[test]
fn theme_palette_card_chip_and_card_variants_use_xs_labels_and_selection_ring() {
    let presets = officina_theme_presets();
    assert_eq!(presets.len(), 6);

    let dirty = Arc::new(AtomicBool::new(true));
    let clicked = Rc::new(RefCell::new(0usize));
    let clicked_cb = clicked.clone();

    let p0 = presets[0].clone();
    let p1 = presets[1].clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let c0 = clicked_cb.clone();
        ThemePaletteCard::chip(p0.clone())
            .at(8.0, 8.0)
            .selected(true)
            .on_click(move || *c0.borrow_mut() += 1)
            .render(ctx);
        ThemePaletteCard::card(p1.clone())
            .at(8.0, 48.0)
            .selected(false)
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    assert_atlas_budget(app.tree(), "ThemePaletteCard chip + card");

    // Verify chip height is exactly 28 px and label uses type_size::XS (11 pt).
    let has_28px_chip = app.tree().iter().any(|(_, n)| match n {
        Node::Rect { rect, .. } => (rect.h() - THEME_CHIP_H).abs() < 0.1 && rect.y() == 8.0,
        _ => false,
    });
    assert!(has_28px_chip);
    let label_sz = app.tree().iter().find_map(|(_, n)| match n {
        Node::Text { content, style, .. } if content == "Atrium Classic" => Some(style.size),
        _ => None,
    });
    assert_eq!(label_sz, Some(type_size::XS));

    click(&mut app, 24.0, 20.0);
    assert_eq!(*clicked.borrow(), 1);
}

// ── 6. ZoomStatusBar: Side::Above Popup & Zoom Actions ──────────────────────

#[test]
fn zoom_status_bar_opens_presets_above_bar_and_emits_actions() {
    let dirty = Arc::new(AtomicBool::new(true));
    let zstate = ZoomState::with_dirty(1.0, dirty.clone());
    let log: Rc<RefCell<Vec<ZoomAction>>> = Rc::new(RefCell::new(Vec::new()));
    let log_cb = log.clone();

    let zs = zstate.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let cb = log_cb.clone();
        ZoomStatusBar::new(Rect::new(0.0, 692.0, 1280.0, STATUS_BAR_H), zs.clone(), move |a| {
            cb.borrow_mut().push(a);
        })
        .status_text("Ready")
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();
    assert_atlas_budget(app.tree(), "ZoomStatusBar");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Open the 100% menu and verify its items sit ABOVE y = 692.0!
    zstate.menu.set(MenuState::opened(None));
    app.tick();

    let fit_page_rect = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Fit Page" => Some(*rect),
            _ => None,
        })
        .expect("Fit Page menu item");
    assert!(
        fit_page_rect.y() + fit_page_rect.h() <= 692.0,
        "Zoom presets popup must open Side::Above status bar (got y={})",
        fit_page_rect.y()
    );

    click(
        &mut app,
        fit_page_rect.x() + fit_page_rect.w() * 0.5,
        fit_page_rect.y() + fit_page_rect.h() * 0.5,
    );
    assert!(log.borrow().contains(&ZoomAction::FitPage));

    // NaN safety check on zoom state
    zstate.zoom.set(f64::NAN);
    app.tick();
    assert!((zstate.current_clamped() - 1.0).abs() < 1e-6);
}

// ── 7. CommandPalette: Fuzzy Search, Shortcuts, Edge-Case Safety ────────────

#[test]
fn command_palette_fuzzy_search_keyboard_nav_and_hostile_query_safety() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = CommandPaletteState::with_dirty(dirty.clone());

    // Ctrl+Shift+P triggers palette; plain Ctrl+P does NOT.
    let trigger_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        },
        chars: "P".into(),
    };
    let print_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers {
            ctrl: true,
            shift: false,
            ..Default::default()
        },
        chars: "p".into(),
    };
    assert!(CommandPaletteState::is_trigger_shortcut(&trigger_ev));
    assert!(!CommandPaletteState::is_trigger_shortcut(&print_ev));

    let entries = vec![
        PaletteEntry::new("Insert Table", "ins_tbl")
            .category("Insert")
            .shortcut("Ctrl+T"),
        PaletteEntry::new("Toggle Bold", "bold")
            .category("Format")
            .shortcut("Ctrl+B"),
        PaletteEntry::new("Export PDF", "pdf").category("File"),
    ];

    // Empty entries never panic.
    state.open();
    let empty: Vec<PaletteEntry<&str>> = Vec::new();
    assert!(state.matches(&empty).is_empty());
    let enter_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Enter,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    assert_eq!(state.handle_key(&enter_ev, &empty), Some(None));

    // Very long non-ASCII query never panics.
    state.open();
    let huge = "表".repeat(5000);
    state.query.set(TextEdit::new(&huge));
    assert!(state.matches(&entries).is_empty());

    // Fuzzy query + Up/Down/Enter navigation: "tbl" matches "Insert Table" best
    // (smaller subsequence gap than "Toggle Bold" -> t..b..l).
    state.query.set(TextEdit::new("tbl"));
    let m = state.matches(&entries);
    assert!(!m.is_empty());
    assert_eq!(m[0].cmd, "ins_tbl");
    state.query.set(TextEdit::new("table"));
    let m2 = state.matches(&entries);
    assert_eq!(m2.len(), 1);
    assert_eq!(m2[0].cmd, "ins_tbl");

    state.query.set(TextEdit::new(""));
    let down_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Down,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    assert_eq!(state.handle_key(&down_ev, &entries), Some(None));
    assert_eq!(state.selected.get(), 1);
    assert_eq!(state.handle_key(&enter_ev, &entries), Some(Some("bold")));
    assert!(!state.is_open());

    // Render open palette and verify zero solid accent_fill + atlas compliance.
    state.open();
    let st_v = state.clone();
    let ents_v = entries.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        CommandPalette::new(st_v.clone(), &ents_v, 1280.0, 720.0, |_| {}).render(ctx);
    });
    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    assert_atlas_budget(app.tree(), "CommandPalette open");
    assert_eq!(
        count_accent_fill_nodes(app.tree(), Semantic::LIGHT),
        0,
        "CommandPalette must use accent_bg/accent_mark, never solid accent_fill"
    );
}

// ── 8. InspectorTabs: Tab Switch, Collapsible Section & Close ───────────────

#[test]
fn inspector_tabs_collapses_sections_switches_tabs_and_closes() {
    let dirty = Arc::new(AtomicBool::new(true));
    let insp = InspectorState::with_dirty(true, dirty.clone());
    let sec_col = Mutable::with_dirty(false, dirty.clone());

    let insp_v = insp.clone();
    let sc_v = sec_col.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let sc = sc_v.clone();
        InspectorTabs::new(
            insp_v.clone(),
            Rect::new(1032.0, 72.0, INSPECTOR_WIDTH, 620.0),
            vec![
                InspectorTab::new("Style", move |ctx, w| {
                    InspectorSection::new("Fill", w)
                        .collapsible(sc.clone())
                        .show(ctx, |ctx| {
                            ctx.add(Node::Text {
                                rect: Rect::new(0.0, 0.0, w, 16.0),
                                content: "FillBodyMarker".into(),
                                style: pergola::node::TextStyle {
                                    family: font::SANS.into(),
                                    size: type_size::SM,
                                    weight: pergola::theme::Weight::Regular,
                                    color: ctx.theme.text_primary(),
                                },
                            });
                        });
                    InspectorSection::new("Stroke", w).show(ctx, |ctx| {
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, 0.0, w, 16.0),
                            content: "StrokeBodyMarker".into(),
                            style: pergola::node::TextStyle {
                                family: font::SANS.into(),
                                size: type_size::SM,
                                weight: pergola::theme::Weight::Regular,
                                color: ctx.theme.text_primary(),
                            },
                        });
                    });
                }),
                InspectorTab::new("Arrange", |ctx, w| {
                    InspectorSection::new("Position", w).show(ctx, |ctx| {
                        ctx.add(Node::Text {
                            rect: Rect::new(0.0, 0.0, w, 16.0),
                            content: "ArrangeBodyMarker".into(),
                            style: pergola::node::TextStyle {
                                family: font::SANS.into(),
                                size: type_size::SM,
                                weight: pergola::theme::Weight::Regular,
                                color: ctx.theme.text_primary(),
                            },
                        });
                    });
                }),
            ],
        )
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    assert_atlas_budget(app.tree(), "InspectorTabs");

    let has_text = |a: &App<_>, needle: &str| {
        a.tree().iter().any(|(_, n)| match n {
            Node::Text { content, .. } => content == needle,
            _ => false,
        })
    };
    assert!(has_text(&app, "FillBodyMarker"));
    assert!(has_text(&app, "StrokeBodyMarker"));
    assert!(!has_text(&app, "ArrangeBodyMarker"));

    // Section headers ("FILL", "STROKE") must be laid out inside the inspector's scrollable body,
    // NOT stuck at (0, 0) outside the inspector clip rect.
    let find_text_rect = |a: &App<_>, needle: &str| {
        a.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == needle => Some(*rect),
            _ => None,
        })
    };
    let fill_hdr = find_text_rect(&app, "FILL").expect("FILL section header");
    let stroke_hdr = find_text_rect(&app, "STROKE").expect("STROKE section header");
    assert!(
        fill_hdr.x() >= 1032.0 && fill_hdr.x() + fill_hdr.w() <= 1032.0 + INSPECTOR_WIDTH,
        "FILL header {fill_hdr:?} must lie inside inspector X bounds"
    );
    assert!(
        fill_hdr.y() >= 72.0 + 32.0,
        "FILL header {fill_hdr:?} must lie below the 32px tab strip"
    );
    assert!(
        stroke_hdr.x() >= 1032.0 && stroke_hdr.x() + stroke_hdr.w() <= 1032.0 + INSPECTOR_WIDTH,
        "STROKE header {stroke_hdr:?} must lie inside inspector X bounds"
    );
    assert!(
        stroke_hdr.y() > fill_hdr.y() + 20.0,
        "STROKE header {stroke_hdr:?} must lay out below FILL header {fill_hdr:?}"
    );

    // Collapse "FILL" section.
    sec_col.set(true);
    app.tick();
    assert!(!has_text(&app, "FillBodyMarker"));

    // Switch to "Arrange" tab.
    let arr_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Arrange" => Some(*rect),
            _ => None,
        })
        .expect("Arrange tab");
    click(&mut app, arr_r.x() + arr_r.w() * 0.5, arr_r.y() + arr_r.h() * 0.5);
    assert_eq!(insp.active_tab.get(), 1);
    assert!(has_text(&app, "ArrangeBodyMarker"));

    // Click Close "×" button.
    let close_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if *content == phosphor::X.to_string() => Some(*rect),
            _ => None,
        })
        .expect("Close button");
    click(
        &mut app,
        close_r.x() + close_r.w() * 0.5,
        close_r.y() + close_r.h() * 0.5,
    );
    assert!(!insp.is_open());
    assert_eq!(app.tree().len(), 0);
}

// ── 9. Regression Tests for Reviewer Findings ───────────────────────────────

#[test]
fn font_cluster_long_family_name_does_not_overlap_stepper() {
    let dirty = Arc::new(AtomicBool::new(true));
    let font_st = FontClusterState::with_dirty(dirty.clone());
    let view = Draw(move |ctx: &mut Ctx| {
        FontCluster::new(
            FontFormat {
                family: "Times New Roman".into(),
                size: 12.0,
                ..FontFormat::default()
            },
            font_st.clone(),
            |_| {},
        )
        .at(10.0, 10.0)
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    assert_atlas_budget(app.tree(), "FontCluster long family");

    // MenuButton outer rect at x = 10.0 must stay <= family_width (112.0),
    // leaving a clean 4 px gap before Stepper at x = 126.0.
    let menu_edge = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, .. }
                if (rect.x() - 10.0).abs() < 0.5 && (rect.h() - RIBBON_CONTROL_H).abs() < 0.5 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Font family MenuButton rect");
    let stepper_edge = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, .. }
                if (rect.x() - 126.0).abs() < 0.5 && (rect.h() - RIBBON_CONTROL_H).abs() < 0.5 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Font size Stepper rect");

    assert!(
        menu_edge.x() + menu_edge.w() <= stepper_edge.x(),
        "MenuButton right edge ({}) overlapped Stepper left edge ({})",
        menu_edge.x() + menu_edge.w(),
        stepper_edge.x()
    );
}

#[test]
fn command_palette_scrolls_visible_window_and_keeps_stable_row_ids() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = CommandPaletteState::with_dirty(dirty.clone());
    state.open();

    let entries: Vec<PaletteEntry<usize>> = (0..12)
        .map(|i| PaletteEntry::new(format!("Command {:02}", i), i))
        .collect();

    let st_v = state.clone();
    let ents_v = entries.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        CommandPalette::new(st_v.clone(), &ents_v, 1280.0, 720.0, |_| {})
            .max_visible(8)
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    let initial_node_count = app.tree().len();

    let down_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Down,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    for _ in 0..9 {
        assert_eq!(state.handle_key(&down_ev, &entries), Some(None));
    }
    assert_eq!(state.selected.get(), 9);
    app.tick();

    // Node count must be identical (stable row structure: pre-inserted accent bar).
    assert_eq!(
        app.tree().len(),
        initial_node_count,
        "Row NodeIds/count must stay stable across selection moves"
    );

    // Visible window scrolled to [2..10], so "Command 09" is visible and highlighted.
    let cmd09_color = app.tree().iter().find_map(|(_, n)| match n {
        Node::Text { content, style, .. } if content == "Command 09" => Some(style.color),
        _ => None,
    });
    assert_eq!(
        cmd09_color,
        Some(Semantic::LIGHT.accent_fg()),
        "Command 09 must be scrolled into view and highlighted"
    );
    assert!(
        !app.tree().iter().any(|(_, n)| match n {
            Node::Text { content, .. } => content == "Command 00",
            _ => false,
        }),
        "Command 00 should have scrolled out of the 8-row window"
    );

    let enter_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Enter,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    assert_eq!(state.handle_key(&enter_ev, &entries), Some(Some(9)));
}

#[test]
fn fill_stroke_panel_respects_explicit_mode_override() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = FillStrokeState::with_dirty(1.0, dirty.clone());
    // Note: state.mode_tab is still 0 (Solid), while caller explicitly passes Linear!
    let view = Draw(move |ctx: &mut Ctx| {
        FillStrokePanel::new(Some(Color::from_hex("#9E6628")), state.clone(), |_| {})
            .mode(FillMode::Linear)
            .at(12.0, 12.0)
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();

    let color_of = |lbl: &str| {
        app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { content, style, .. } if content == lbl => Some(style.color),
            _ => None,
        })
    };
    assert_eq!(
        color_of("Linear"),
        Some(Semantic::LIGHT.text_primary()),
        "Explicit .mode(FillMode::Linear) must highlight Linear"
    );
    assert_eq!(
        color_of("Solid"),
        Some(Semantic::LIGHT.text_secondary()),
        "Solid must be inactive when Linear is overridden"
    );
}

#[test]
fn ribbon_switching_to_different_tab_while_collapsed_unfolds_tier2() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = RibbonState::with_dirty(dirty.clone());
    state.set_collapsed(true);

    let st_v = state.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        OfficinaRibbon::new(
            st_v.clone(),
            1280.0,
            vec![
                RibbonTab::new("Home", vec![]),
                RibbonTab::new(
                    "Insert",
                    vec![RibbonGroup::controls(
                        "ins",
                        vec![RibbonControl::icon_label(
                            "Table",
                            phosphor::TABLE,
                            "Insert Table",
                            || {},
                        )],
                    )],
                ),
            ],
        )
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    assert!(state.is_collapsed());

    let ins_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Insert" => Some(*rect),
            _ => None,
        })
        .expect("Insert tab");
    click(&mut app, ins_r.x() + ins_r.w() * 0.5, ins_r.y() + ins_r.h() * 0.5);
    assert_eq!(state.active_tab.get(), 1);
    assert!(
        !state.is_collapsed(),
        "Clicking a different tab while collapsed must unfold Tier 2"
    );
}

#[test]
fn app_mark_and_stone_capsule_are_centered_without_overlap_at_1280_and_1024() {
    let dirty = Arc::new(AtomicBool::new(true));
    let state = RibbonState::with_dirty(dirty.clone());
    let file_menu = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let win_w = Mutable::with_dirty(1280.0_f32, dirty.clone());
    let with_cta = Mutable::with_dirty(false, dirty.clone());

    let st_v = state.clone();
    let fm_v = file_menu.clone();
    let w_v = win_w.clone();
    let cta_v = with_cta.clone();

    let view = Draw(move |ctx: &mut Ctx| {
        let w = w_v.get();
        let qa = QuickAccessBar::new()
            .file_menu(
                fm_v.clone(),
                vec![pergola::widgets::MenuItem::new("New")],
                |_| {},
            )
            .save(true, || {})
            .undo(true, Some("Edit"), || {})
            .redo(false, || {});
        let tabs = vec![
            RibbonTab::new("Format", vec![]),
            RibbonTab::new("Insert", vec![]),
            RibbonTab::new("Page", vec![]),
            RibbonTab::new("Cite", vec![]),
            RibbonTab::new("Review", vec![]),
            RibbonTab::new("View", vec![]),
            RibbonTab::contextual("Table", vec![]).icon(phosphor::TABLE),
        ];
        let mut r = OfficinaRibbon::new(st_v.clone(), w, tabs)
            .app_mark(AppMark::new(phosphor::FILE_TEXT, "Officina Write"))
            .quick_access(qa)
            .title("Quarterly Financial Summary.odoc", true)
            .on_command_palette(|| {})
            .inspector_toggle(false, || {});
        if cta_v.get() {
            r = r.primary_cta(PrimaryCta::new("Present", Some(phosphor::PLAY), || {}));
        }
        r.render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);

    let approx_color = |a: Color, b: Color| -> bool {
        (a.r - b.r).abs() < 0.005
            && (a.g - b.g).abs() < 0.005
            && (a.b - b.b).abs() < 0.005
            && (a.a - b.a).abs() < 0.005
    };

    for &(width, cta) in &[(1280.0_f32, false), (1024.0_f32, false), (1280.0_f32, true), (1024.0_f32, true)] {
        win_w.set(width);
        with_cta.set(cta);
        app.set_viewport(Size::new(width, 720.0));
        app.set_theme(Semantic::LIGHT);
        app.tick();

        let t = Semantic::LIGHT;
        assert_atlas_budget(app.tree(), &format!("Capsule w={width} cta={cta}"));
        if !cta {
            assert_eq!(count_accent_fill_nodes(app.tree(), t), 0);
        }

        // 1. AppMark renders 22x22 badge with brand_border, brand_bg, and brand_fg icon+bar.
        let mark_outer = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Rect { rect, fill, radius }
                    if (rect.w() - 22.0).abs() < 0.5
                        && (rect.h() - 22.0).abs() < 0.5
                        && (*radius - 5.0).abs() < 0.1
                        && approx_color(*fill, t.brand_border()) =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("AppMark 22x22 brand_border outer rect");
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Rect { rect, fill, .. }
                    if (rect.w() - 20.0).abs() < 0.5
                        && (rect.h() - 20.0).abs() < 0.5
                        && approx_color(*fill, t.brand_bg())
            )),
            "AppMark inner brand_bg fill"
        );
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, style, .. }
                    if *content == phosphor::FILE_TEXT.to_string()
                        && approx_color(style.color, t.brand_fg())
            )),
            "AppMark icon in brand_fg"
        );

        // 2. Capsule track (h = 24.0, radius = 6.0, w > 120) is centered with zero overlap.
        let capsule = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Rect { rect, fill, radius }
                    if (rect.h() - 24.0).abs() < 0.5
                        && rect.w() > 120.0
                        && (*radius - 6.0).abs() < 0.1
                        && approx_color(*fill, t.border_default()) =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("Stone Capsule track rect");

        let capsule_center = capsule.x() + capsule.w() * 0.5;
        if width >= 1280.0 {
            assert!(
                (capsule_center - width * 0.5).abs() <= 1.5,
                "At {width}px (cta={cta}), capsule center {capsule_center} must be centered at {}",
                width * 0.5
            );
        }

        // Verify zero overlap between left cluster, capsule, and right cluster in Tier 1.
        // Left cluster items sit left of capsule; right cluster items sit right of capsule.
        let mut left_max_x = mark_outer.x() + mark_outer.w();
        let mut right_min_x = width;
        for (_, n) in app.tree().iter() {
            let r = match n {
                Node::Rect { rect, fill, .. } if fill.a > 0.001 => *rect,
                Node::Text { rect, style, .. } if style.color.a > 0.001 => *rect,
                _ => continue,
            };
            // Skip full-width Tier 1 background/hairline and Tier 2 nodes
            if r.y() >= RIBBON_TIER1_H - 0.5 || r.w() >= width - 1.0 {
                continue;
            }
            // Skip capsule itself and anything strictly inside the capsule bounds
            if r.x() >= capsule.x() - 0.5 && (r.x() + r.w()) <= capsule.x() + capsule.w() + 0.5 {
                continue;
            }
            let cx_item = r.x() + r.w() * 0.5;
            if cx_item < capsule_center {
                left_max_x = left_max_x.max(r.x() + r.w());
            } else {
                right_min_x = right_min_x.min(r.x());
            }
        }
        assert!(
            left_max_x + 7.5 <= capsule.x(),
            "At {width}px (cta={cta}), left cluster ({left_max_x}) must not overlap capsule ({})",
            capsule.x()
        );
        assert!(
            capsule.x() + capsule.w() + 7.5 <= right_min_x,
            "At {width}px (cta={cta}), capsule right ({}) must not overlap right cluster ({right_min_x})",
            capsule.x() + capsule.w()
        );

        // 3. Active tab pill has bg_elevated fill, accent_fg label, and 14x2 accent_mark micro-bar.
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Text { content, style, .. }
                    if content == "Format" && approx_color(style.color, t.accent_fg())
            )),
            "Active capsule tab text must use accent_fg"
        );
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Rect { rect, fill, .. }
                    if (rect.w() - 14.0).abs() < 0.5
                        && (rect.h() - 2.0).abs() < 0.5
                        && approx_color(*fill, t.accent_mark())
            )),
            "Active capsule pill must show 14x2 accent_mark micro-bar"
        );
        // Contextual inactive tab ("Table") uses accent_bg + accent_fg.
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Rect { rect, fill, .. }
                    if rect.y() < RIBBON_TIER1_H
                        && (rect.h() - 20.0).abs() < 0.5
                        && approx_color(*fill, t.accent_bg())
            )),
            "Contextual tab must render with accent_bg tint"
        );
    }

    // Dark theme flip updates AppMark to Dark brand tokens.
    app.set_theme(Semantic::DARK);
    app.tick();
    assert!(
        app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Rect { rect, fill, .. }
                if (rect.w() - 20.0).abs() < 0.5
                    && (rect.h() - 20.0).abs() < 0.5
                    && approx_color(*fill, Semantic::DARK.brand_bg())
        )),
        "Dark mode AppMark must use Semantic::DARK.brand_bg()"
    );
    assert!(
        app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, style, .. }
                if *content == phosphor::FILE_TEXT.to_string()
                    && approx_color(style.color, Semantic::DARK.brand_fg())
        )),
        "Dark mode AppMark icon must use Semantic::DARK.brand_fg()"
    );
}
