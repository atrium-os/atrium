//! Comprehensive headless integration tests for `atrium-chrome`.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use atrium_chrome::*;
use pergola::app::App;
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::{Point, Rect, Size};
use pergola::node::{Node, NodeTree};
use pergola::reactive::Mutable;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, radius, Semantic};
use pergola::view::{Ctx, Draw, View};
use pergola::widgets::{phosphor, MenuItem, MenuState};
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

fn approx_color(a: Color, b: Color) -> bool {
    (a.r - b.r).abs() < 0.005
        && (a.g - b.g).abs() < 0.005
        && (a.b - b.b).abs() < 0.005
        && (a.a - b.a).abs() < 0.005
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
                rect.w() > 0.0 && rect.h() > 0.0 && approx_color(*fill, accent)
            }
            _ => false,
        })
        .count()
}

// ── 1. HeaderBar + CapsuleTabs Centering, Zero Overlap & Light/Dark Flip ────

#[test]
fn header_bar_capsule_is_centered_with_zero_overlap_at_1280_and_1024() {
    let dirty = Arc::new(AtomicBool::new(true));
    let active_tab = Mutable::with_dirty(1_usize, dirty.clone());
    let win_w = Mutable::with_dirty(1280.0_f32, dirty.clone());
    let with_cta = Mutable::with_dirty(false, dirty.clone());
    let compact = Mutable::with_dirty(false, dirty.clone());
    let file_menu = Mutable::with_dirty(MenuState::default(), dirty.clone());
    let tab_changes = Arc::new(AtomicUsize::new(0));

    let at_v = active_tab.clone();
    let w_v = win_w.clone();
    let cta_v = with_cta.clone();
    let cmp_v = compact.clone();
    let fm_v = file_menu.clone();
    let tc_v = tab_changes.clone();

    let view = Draw(move |ctx: &mut Ctx| {
        let w = w_v.get();
        let qa = QuickAccessBar::new()
            .file_menu(fm_v.clone(), vec![MenuItem::new("Import…")], |_| {})
            .back(true, || {})
            .forward(false, || {})
            .refresh(|| {});
        let tabs = vec![
            CapsuleTab::new("Day"),
            CapsuleTab::new("Week"),
            CapsuleTab::new("Month"),
            CapsuleTab::new("Agenda"),
            CapsuleTab::contextual("Invites").icon(phosphor::BELL),
        ];
        let tc = tc_v.clone();
        let mut hdr = HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::CLOCK, "Atrium Calendar"))
            .title("December 2026 — Work Schedule", true)
            .quick_access(qa)
            .capsule_tabs(at_v.clone(), tabs)
            .on_tab_change(move |_| {
                tc.fetch_add(1, Ordering::Relaxed);
            })
            .on_command_palette(|| {})
            .inspector_toggle(false, || {})
            .right_action(QuickAction::new("Settings", phosphor::GEAR, "Settings", || {}));
        if cmp_v.get() {
            hdr = hdr.compact();
        }
        if cta_v.get() {
            hdr = hdr.primary_cta(PrimaryCta::new("New Event", Some(phosphor::PLUS), || {}));
        }
        hdr.render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);

    for &(width, cta, is_compact) in &[
        (1280.0_f32, false, false),
        (1024.0_f32, false, false),
        (1280.0_f32, true, false),
        (1024.0_f32, true, true),
    ] {
        win_w.set(width);
        with_cta.set(cta);
        compact.set(is_compact);
        app.set_viewport(Size::new(width, 720.0));
        app.set_theme(Semantic::LIGHT);
        app.tick();

        let expected_h = if is_compact {
            HEADER_BAR_COMPACT_H
        } else {
            HEADER_BAR_H
        };
        let t = Semantic::LIGHT;
        assert_atlas_budget(
            app.tree(),
            &format!("HeaderBar w={width} cta={cta} compact={is_compact}"),
        );
        if !cta {
            assert_eq!(count_accent_fill_nodes(app.tree(), t), 0);
        } else {
            assert_eq!(
                count_accent_fill_nodes(app.tree(), t),
                1,
                "At most 1 solid accent_fill CTA allowed"
            );
        }

        // Verify header bar surface height (38 px default, 36 px compact).
        assert!(
            app.tree().iter().any(|(_, n)| matches!(
                n,
                Node::Rect { rect, fill, .. }
                    if (rect.w() - width).abs() < 0.5
                        && (rect.h() - expected_h).abs() < 0.5
                        && approx_color(*fill, t.bg_surface())
            )),
            "HeaderBar surface rect with height {expected_h}"
        );

        // Verify 22x22 AppMark.
        let mark_outer = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Rect { rect, fill, radius: r }
                    if (rect.w() - APP_MARK_SIZE).abs() < 0.5
                        && (rect.h() - APP_MARK_SIZE).abs() < 0.5
                        && (*r - APP_MARK_RADIUS).abs() < 0.1
                        && approx_color(*fill, t.brand_border()) =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("AppMark 22x22 brand_border outer rect");

        // Verify 24 px Stone Capsule track.
        let capsule = app
            .tree()
            .iter()
            .find_map(|(_, n)| match n {
                Node::Rect { rect, fill, radius: r }
                    if (rect.h() - CAPSULE_H).abs() < 0.5
                        && rect.w() > 120.0
                        && (*r - radius::SM).abs() < 0.1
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

        // Verify zero horizontal overlap between left cluster, capsule, and right cluster.
        let mut left_max_x = mark_outer.x() + mark_outer.w();
        let mut right_min_x = width;
        for (_, n) in app.tree().iter() {
            let r = match n {
                Node::Rect { rect, fill, .. } if fill.a > 0.001 => *rect,
                Node::Text { rect, style, .. } if style.color.a > 0.001 => *rect,
                _ => continue,
            };
            if r.w() >= width - 1.0 {
                continue;
            }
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
            "At {width}px (cta={cta}), left cluster ({left_max_x}) overlapped capsule ({})",
            capsule.x()
        );
        assert!(
            capsule.x() + capsule.w() + 7.5 <= right_min_x,
            "At {width}px (cta={cta}), capsule right ({}) overlapped right cluster ({right_min_x})",
            capsule.x() + capsule.w()
        );
    }

    // Click "Month" tab and verify active_tab updates + on_tab_change fires.
    win_w.set(1280.0);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();
    let month_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Month" => Some(*rect),
            _ => None,
        })
        .expect("Month tab text");
    click(&mut app, month_r.x() + month_r.w() * 0.5, month_r.y() + month_r.h() * 0.5);
    assert_eq!(active_tab.get(), 2);
    assert_eq!(tab_changes.load(Ordering::Relaxed), 1);

    // Light -> Dark flip updates AppMark and HeaderBar tokens cleanly.
    app.set_theme(Semantic::DARK);
    app.tick();
    assert!(app.tree().iter().any(|(_, n)| matches!(
        n,
        Node::Rect { rect, fill, .. }
            if (rect.w() - 20.0).abs() < 0.5
                && (rect.h() - 20.0).abs() < 0.5
                && approx_color(*fill, Semantic::DARK.brand_bg())
    )));
    assert_atlas_budget(app.tree(), "HeaderBar Dark");
}

// ── 2. HeaderBar Custom Center Slot (Breadcrumbs / Address / Search) ────────

#[test]
fn header_bar_custom_center_slot_centers_at_1280_and_clamps_without_overlap_at_1024() {
    let dirty = Arc::new(AtomicBool::new(true));
    let win_w = Mutable::with_dirty(1280.0_f32, dirty.clone());
    let slot_rect: Rc<RefCell<Option<Rect>>> = Rc::new(RefCell::new(None));

    let w_v = win_w.clone();
    let sr_v = slot_rect.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let w = w_v.get();
        let sr = sr_v.clone();
        let qa = QuickAccessBar::new()
            .back(true, || {})
            .forward(true, || {})
            .refresh(|| {});
        HeaderBar::new(w)
            .app_mark(AppMark::new(phosphor::FILES, "Scrinium"))
            .title("Documents", false)
            .quick_access(qa)
            .center_slot(420.0, 180.0, move |ctx, r| {
                *sr.borrow_mut() = Some(r);
                ctx.add(Node::Rect {
                    rect: r,
                    fill: ctx.theme.bg_canvas(),
                    radius: radius::SM,
                });
            })
            .on_command_palette(|| {})
            .inspector_toggle(true, || {})
            .primary_cta(PrimaryCta::new("New Folder", Some(phosphor::PLUS), || {}))
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);

    for &width in &[1280.0_f32, 1024.0_f32] {
        win_w.set(width);
        app.set_viewport(Size::new(width, 720.0));
        app.tick();

        let r = slot_rect.borrow().expect("custom center slot rect");
        assert!(r.w() >= 180.0, "center slot must stay readable at {width}px");
        let center = r.x() + r.w() * 0.5;
        if width >= 1280.0 {
            assert!(
                (center - width * 0.5).abs() <= 1.5,
                "At 1280 px, custom center slot center {center} must be centered at 640"
            );
        }

        // Verify zero horizontal overlap with left and right items.
        for (_, n) in app.tree().iter() {
            let nr = match n {
                Node::Rect { rect, fill, .. } if fill.a > 0.001 => *rect,
                Node::Text { rect, style, .. } if style.color.a > 0.001 => *rect,
                _ => continue,
            };
            if nr.w() >= width - 1.0 {
                continue;
            }
            if (nr.x() - r.x()).abs() < 0.5 && (nr.w() - r.w()).abs() < 0.5 {
                continue;
            }
            let overlap_x = nr.x() < r.x() + r.w() && (nr.x() + nr.w()) > r.x();
            assert!(
                !overlap_x,
                "At {width}px, header node {nr:?} overlapped custom center slot {r:?}"
            );
        }
    }

    // Narrow window where avail_between < min_w (180 px): center slot must be
    // cleanly omitted rather than crushed below min_w.
    *slot_rect.borrow_mut() = None;
    win_w.set(420.0);
    app.set_viewport(Size::new(420.0, 720.0));
    app.tick();
    assert!(
        slot_rect.borrow().is_none(),
        "Custom center slot must be omitted when avail_between < min_w"
    );
}

#[test]
fn header_bar_without_center_keeps_search_pill_when_right_cluster_exceeds_half_width() {
    let dirty = Arc::new(AtomicBool::new(true));
    let view = Draw(|ctx: &mut Ctx| {
        // Width 460 px, minimal left (AppMark only ~30 px), right cluster
        // (~260 px > 460/2 - 8 = 222 px) still has plenty of room on the left
        // because there is no center slot!
        HeaderBar::new(460.0)
            .app_mark(AppMark::new(phosphor::GEAR, "Settings"))
            .on_command_palette(|| {})
            .inspector_toggle(false, || {})
            .right_action(QuickAction::new("Refresh", phosphor::ARROWS_CLOCKWISE, "Refresh", || {}))
            .primary_cta(PrimaryCta::new("Apply Changes", None, || {}))
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(460.0, 720.0));
    app.tick();

    assert!(
        app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { content, .. } if content == "Search…"
        )),
        "Search… pill should stay expanded when HeaderCenter::None leaves enough horizontal room"
    );
}

// ── 3. Full Desktop App Shell Op-Budget (< 600), Atlas (<= 7), 0 Accent ─────

struct DesktopAppShell {
    tab: Mutable<usize>,
    insp: InspectorState,
    sec1: Mutable<bool>,
    sec2: Mutable<bool>,
    zoom: ZoomState,
    palette: CommandPaletteState,
    use_zoom_bar: Mutable<bool>,
    entries: Vec<PaletteEntry<&'static str>>,
}

impl View for DesktopAppShell {
    fn render(&self, ctx: &mut Ctx) {
        let win_w = 1280.0;
        let win_h = 720.0;

        let pal = self.palette.clone();
        let insp_t = self.insp.clone();
        let hdr = HeaderBar::new(win_w)
            .app_mark(AppMark::new(phosphor::FILE_PDF, "Atrium PDF"))
            .title("Architecture Spec.pdf", false)
            .quick_access(
                QuickAccessBar::new()
                    .print(|| {})
                    .action(QuickAction::new(
                        "Rotate",
                        phosphor::ARROW_CLOCKWISE,
                        "Rotate CW",
                        || {},
                    )),
            )
            .capsule_tabs(
                self.tab.clone(),
                vec![CapsuleTab::new("Single"), CapsuleTab::new("Continuous")],
            )
            .on_command_palette(move || pal.open())
            .inspector_toggle(self.insp.is_open(), move || insp_t.toggle());
        let top_h = hdr.height_px();
        hdr.render(ctx);

        let bottom_y = win_h - STATUS_BAR_H;
        let insp_h = (bottom_y - top_h).max(0.0);

        let s1 = self.sec1.clone();
        let s2 = self.sec2.clone();
        InspectorShell::new(
            self.insp.clone(),
            Rect::new(win_w - INSPECTOR_WIDTH, top_h, INSPECTOR_WIDTH, insp_h),
            vec![
                InspectorTab::new("Outline", move |ctx, w| {
                    InspectorSection::new("Bookmarks", w)
                        .collapsible(s1.clone())
                        .show(ctx, |ctx| {
                            ctx.add(Node::Rect {
                                rect: Rect::new(0.0, 0.0, w, 24.0),
                                fill: ctx.theme.bg_elevated(),
                                radius: 4.0,
                            });
                        });
                    InspectorSection::new("Metadata", w)
                        .collapsible(s2.clone())
                        .show(ctx, |ctx| {
                            ctx.add(Node::Rect {
                                rect: Rect::new(0.0, 0.0, w, 24.0),
                                fill: ctx.theme.bg_elevated(),
                                radius: 4.0,
                            });
                        });
                }),
                InspectorTab::new("Info", |_, _| {}),
            ],
        )
        .render(ctx);

        if self.use_zoom_bar.get() {
            ZoomStatusBar::new(
                Rect::new(0.0, bottom_y, win_w, STATUS_BAR_H),
                self.zoom.clone(),
                |_| {},
            )
            .status_text("Page 1 of 24 · 612×792 pt")
            .toggle(StatusToggle::new(
                "Bookmarks",
                phosphor::BOOKMARK_SIMPLE,
                "Toggle Bookmarks",
                true,
                || {},
            ))
            .render(ctx);
        } else {
            StatusBar::new(Rect::new(0.0, bottom_y, win_w, STATUS_BAR_H))
                .status_text("42 messages · 3 unread")
                .right_text("Synced just now")
                .toggle(StatusToggle::new(
                    "Filter",
                    phosphor::FUNNEL,
                    "Unread only",
                    false,
                    || {},
                ))
                .render(ctx);
        }

        CommandPalette::new(
            self.palette.clone(),
            &self.entries,
            win_w,
            win_h,
            |_| {},
        )
        .render(ctx);
    }
}

#[test]
fn desktop_chrome_obeys_op_atlas_accent_and_light_dark_budgets() {
    let dirty = Arc::new(AtomicBool::new(true));
    let use_zoom = Mutable::with_dirty(false, dirty.clone());
    let shell = DesktopAppShell {
        tab: Mutable::with_dirty(0, dirty.clone()),
        insp: InspectorState::with_dirty(true, dirty.clone()),
        sec1: Mutable::with_dirty(false, dirty.clone()),
        sec2: Mutable::with_dirty(false, dirty.clone()),
        zoom: ZoomState::with_dirty(1.0, dirty.clone()),
        palette: CommandPaletteState::with_dirty(dirty.clone()),
        use_zoom_bar: use_zoom.clone(),
        entries: vec![PaletteEntry::new("Print", "print").shortcut("Ctrl+P")],
    };
    let mut app = App::new_with_flag(shell, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));

    for &zoom_mode in &[false, true] {
        use_zoom.set(zoom_mode);
        for &theme in &[Semantic::LIGHT, Semantic::DARK] {
            app.set_theme(theme);
            app.tick();

            let ops = app.tree().len();
            assert!(
                ops < 600,
                "Persistent desktop chrome (zoom={zoom_mode}) emitted {ops} ops (must be < 600)"
            );
            assert_atlas_budget(app.tree(), &format!("DesktopAppShell zoom={zoom_mode}"));
            assert_eq!(
                count_accent_fill_nodes(app.tree(), theme),
                0,
                "Chrome without PrimaryCta must have 0 solid accent_fill nodes"
            );
        }
    }
}

// ── 4. StatusBar & ZoomStatusBar Interactions ───────────────────────────────

#[test]
fn status_bar_renders_left_right_toggles_without_overlap_or_accent_fill() {
    let dirty = Arc::new(AtomicBool::new(true));
    let toggled = Arc::new(AtomicUsize::new(0));
    let tog_v = toggled.clone();

    let view = Draw(move |ctx: &mut Ctx| {
        let t = tog_v.clone();
        StatusBar::new(Rect::new(0.0, 692.0, 640.0, STATUS_BAR_H))
            .status_text("A very long status message describing background synchronization progress across multiple folders")
            .right_text("UTC+05:30 · Connected")
            .toggle(StatusToggle::new(
                "Unread",
                phosphor::FUNNEL,
                "Filter unread",
                true,
                move || {
                    t.fetch_add(1, Ordering::Relaxed);
                },
            ))
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(640.0, 720.0));
    app.tick();

    assert_atlas_budget(app.tree(), "StatusBar");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Click the funnel StatusToggle.
    let funnel_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if *content == phosphor::FUNNEL.to_string() => {
                Some(*rect)
            }
            _ => None,
        })
        .expect("StatusBar funnel toggle");
    let right_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content.contains("UTC") => Some(*rect),
            _ => None,
        })
        .expect("StatusBar right_text");
    let left_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content.starts_with("A very long") => Some(*rect),
            _ => None,
        })
        .expect("StatusBar left status_text");

    assert!(
        left_r.x() + left_r.w() < funnel_r.x(),
        "Left status text ({}) must not overlap toggle ({})",
        left_r.x() + left_r.w(),
        funnel_r.x()
    );
    assert!(
        funnel_r.x() + funnel_r.w() < right_r.x(),
        "Toggle ({}) must sit left of right_text ({})",
        funnel_r.x() + funnel_r.w(),
        right_r.x()
    );

    click(&mut app, funnel_r.x() + funnel_r.w() * 0.5, funnel_r.y() + funnel_r.h() * 0.5);
    assert_eq!(toggled.load(Ordering::Relaxed), 1);
}

#[test]
fn zoom_status_bar_handles_zoom_controls_and_presets() {
    let dirty = Arc::new(AtomicBool::new(true));
    let zoom_st = ZoomState::with_dirty(1.0, dirty.clone());
    let log: Rc<RefCell<Vec<ZoomAction>>> = Rc::new(RefCell::new(Vec::new()));

    let zs = zoom_st.clone();
    let lg = log.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let l = lg.clone();
        ZoomStatusBar::new(Rect::new(0.0, 692.0, 1280.0, STATUS_BAR_H), zs.clone(), move |a| {
            l.borrow_mut().push(a);
        })
        .status_text("Page 1 of 3")
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();
    assert_atlas_budget(app.tree(), "ZoomStatusBar");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

    // Click "+" Zoom In button.
    let plus_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if *content == phosphor::PLUS.to_string() => {
                Some(*rect)
            }
            _ => None,
        })
        .expect("Zoom In icon");
    click(&mut app, plus_r.x() + plus_r.w() * 0.5, plus_r.y() + plus_r.h() * 0.5);
    assert!((zoom_st.zoom.get() - 1.05).abs() < 1e-6);
    assert_eq!(log.borrow().last(), Some(&ZoomAction::ZoomIn));

    // Open preset menu and pick "150%".
    zoom_st.menu.set(MenuState::opened(None));
    app.tick();
    let p150_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "150%" => Some(*rect),
            _ => None,
        })
        .expect("150% menu item");
    click(&mut app, p150_r.x() + p150_r.w() * 0.5, p150_r.y() + p150_r.h() * 0.5);
    assert!((zoom_st.zoom.get() - 1.50).abs() < 1e-6);
    assert_eq!(log.borrow().last(), Some(&ZoomAction::SetZoom(1.50)));
}

// ── 5. InspectorShell & InspectorSection (FlexStyle { free: true } fix) ─────

#[test]
fn inspector_shell_section_headers_track_flex_positions_and_collapse() {
    let dirty = Arc::new(AtomicBool::new(true));
    let insp = InspectorState::with_dirty(true, dirty.clone());
    let sec1 = Mutable::with_dirty(false, dirty.clone());
    let sec2 = Mutable::with_dirty(false, dirty.clone());

    let iv = insp.clone();
    let s1 = sec1.clone();
    let s2 = sec2.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let s1c = s1.clone();
        let s2c = s2.clone();
        InspectorShell::single(
            iv.clone(),
            Rect::new(1032.0, 38.0, INSPECTOR_WIDTH, 654.0),
            "Details",
            move |ctx, w| {
                InspectorSection::new("General", w)
                    .collapsible(s1c.clone())
                    .show(ctx, |ctx| {
                        ctx.add(Node::Rect {
                            rect: Rect::new(0.0, 0.0, w, 40.0),
                            fill: ctx.theme.bg_elevated(),
                            radius: 4.0,
                        });
                    });
                InspectorSection::new("Permissions", w)
                    .collapsible(s2c.clone())
                    .show(ctx, |ctx| {
                        ctx.add(Node::Rect {
                            rect: Rect::new(0.0, 0.0, w, 40.0),
                            fill: ctx.theme.bg_elevated(),
                            radius: 4.0,
                        });
                    });
            },
        )
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();
    assert_atlas_budget(app.tree(), "InspectorShell");

    // Verify "PERMISSIONS" header sits strictly below "GENERAL" (not pinned at y=0!).
    let gen_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "GENERAL" => Some(*rect),
            _ => None,
        })
        .expect("GENERAL section header");
    let perm_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "PERMISSIONS" => Some(*rect),
            _ => None,
        })
        .expect("PERMISSIONS section header");
    assert!(
        perm_r.y() > gen_r.y() + 50.0,
        "Second section header ({}) must be laid out below first section ({})",
        perm_r.y(),
        gen_r.y()
    );

    // Click GENERAL header to collapse it and verify PERMISSIONS moves up.
    click(&mut app, gen_r.x() + 10.0, gen_r.y() + gen_r.h() * 0.5);
    assert!(sec1.get());
    let perm_after = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "PERMISSIONS" => Some(*rect),
            _ => None,
        })
        .expect("PERMISSIONS after collapse");
    assert!(perm_after.y() < perm_r.y() - 30.0);

    // Click Close "×" button to hide inspector.
    let close_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if *content == phosphor::X.to_string() => Some(*rect),
            _ => None,
        })
        .expect("Close inspector icon");
    click(&mut app, close_r.x() + close_r.w() * 0.5, close_r.y() + close_r.h() * 0.5);
    assert!(!insp.is_open());
    assert_eq!(app.tree().len(), 0);
}

// ── 6. CommandPalette: Trigger, Fuzzy Score, Scroll Window & Stable IDs ─────

#[test]
fn command_palette_trigger_scroll_window_and_stable_row_ids() {
    // Ctrl+Shift+P triggers; plain Ctrl+P does NOT.
    let ctrl_shift_p = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        },
        chars: "P".into(),
    };
    let ctrl_p = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers {
            ctrl: true,
            ..Default::default()
        },
        chars: "p".into(),
    };
    assert!(palette_trigger_hit(&ctrl_shift_p));
    assert!(!palette_trigger_hit(&ctrl_p));

    // Deterministic fuzzy ranking: prefix < substring < subsequence.
    let s_prefix = fuzzy_score("print document", "pri").unwrap();
    let s_sub = fuzzy_score("open print dialog", "pri").unwrap();
    let s_seq = fuzzy_score("page range info", "pri").unwrap();
    assert!(s_prefix < s_sub && s_sub < s_seq);

    let dirty = Arc::new(AtomicBool::new(true));
    let state = CommandPaletteState::with_dirty(dirty.clone());
    state.open();

    let entries: Vec<PaletteEntry<usize>> = (0..12)
        .map(|i| {
            PaletteEntry::new(format!("Command {:02}", i), i)
                .category("View")
                .shortcut(format!("Ctrl+{i}"))
        })
        .collect();

    let st_v = state.clone();
    let ents_v = entries.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        CommandPalette::new(st_v.clone(), &ents_v, 1280.0, 720.0, |_| {})
            .max_visible(8)
            .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.set_viewport(Size::new(1280.0, 720.0));
    app.tick();
    assert_atlas_budget(app.tree(), "CommandPalette");
    assert_eq!(count_accent_fill_nodes(app.tree(), Semantic::LIGHT), 0);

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

    assert_eq!(
        app.tree().len(),
        initial_node_count,
        "Row NodeIds/count must stay stable across selection moves"
    );
    let cmd09_color = app.tree().iter().find_map(|(_, n)| match n {
        Node::Text { content, style, .. } if content == "Command 09" => Some(style.color),
        _ => None,
    });
    assert_eq!(cmd09_color, Some(Semantic::LIGHT.accent_fg()));

    // KeyEventKind::Repeat on Enter must be swallowed (Some(None)) so it never
    // leaks to TextField::on_submit.
    let enter_repeat = Event::Key {
        kind: KeyEventKind::Repeat,
        key: Key::Enter,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    assert_eq!(state.handle_key(&enter_repeat, &entries), Some(None));
    assert!(state.is_open(), "Repeat Enter must not close or fire a command");

    // Bounded query scoring on huge non-ASCII input never panics.
    state.query.set(TextEdit::new(&"é".repeat(4096)));
    assert!(state.matches(&entries).is_empty());
}

// ── 7. Standalone CapsuleTabs: Double-Click & Keyboard Wrap ─────────────────

#[test]
fn capsule_tabs_click_double_click_and_keyboard_navigation() {
    let dirty = Arc::new(AtomicBool::new(true));
    let active = Mutable::with_dirty(0_usize, dirty.clone());
    let dbl_hits = Arc::new(AtomicUsize::new(0));

    let act_v = active.clone();
    let dbl_v = dbl_hits.clone();
    let view = Draw(move |ctx: &mut Ctx| {
        let d = dbl_v.clone();
        CapsuleTabs::new(
            act_v.clone(),
            vec![
                CapsuleTab::new("List").icon(phosphor::LIST_BULLETS),
                CapsuleTab::new("Grid").icon(phosphor::SQUARES_FOUR),
                CapsuleTab::new("Columns").icon(phosphor::COLUMNS),
            ],
        )
        .at(20.0, 12.0)
        .on_double_click(move || {
            d.fetch_add(1, Ordering::Relaxed);
        })
        .render(ctx);
    });

    let mut app = App::new_with_flag(view, dirty);
    app.tick();
    let initial_nodes = app.tree().len();

    let grid_r = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { content, rect, .. } if content == "Grid" => Some(*rect),
            _ => None,
        })
        .expect("Grid tab");
    let gx = grid_r.x() + grid_r.w() * 0.5;
    let gy = grid_r.y() + grid_r.h() * 0.5;

    app.set_time(100.0);
    click(&mut app, gx, gy);
    assert_eq!(active.get(), 1);
    assert_eq!(
        app.tree().len(),
        initial_nodes,
        "Per-tab NodeIds must stay invariant across active-tab switches"
    );

    // Second click within double-click window fires on_double_click.
    app.set_time(220.0);
    click(&mut app, gx, gy);
    assert_eq!(dbl_hits.load(Ordering::Relaxed), 1);

    // Tab focus onto track and press Left/Right arrow keys.
    key_down(&mut app, Key::Tab, "", Modifiers::default());
    key_down(&mut app, Key::Right, "", Modifiers::default());
    assert_eq!(active.get(), 2);
    key_down(&mut app, Key::Right, "", Modifiers::default());
    assert_eq!(active.get(), 0, "Right from last tab wraps to 0");
    key_down(&mut app, Key::Left, "", Modifiers::default());
    assert_eq!(active.get(), 2, "Left from 0 wraps to last tab");
}
