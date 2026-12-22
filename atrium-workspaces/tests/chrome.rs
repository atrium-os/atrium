//! Headless Atrium Signature Chrome tests for `atrium-workspaces` per
//! `docs/design/atrium-visual-language.md` §17.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_chrome::{CAPSULE_H, HEADER_BAR_H, STATUS_BAR_H};
use atrium_workspaces::{
    handle_key_event, row_rect, Act, Queue, State, WorkspacesChrome, WorkspacesView,
    DEFAULT_WINDOW_SIZE, DETAIL_TABS, TAB_NETWORK, TAB_OVERVIEW, TAB_RUN,
};
use pergola::geom::{Point, Rect};
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, Semantic};
use pergola::widgets::phosphor;
use pergola::{App, Event, Key, KeyEventKind, Modifiers, Mutable};
use portcullis_ipc::{Toolchain, WorkspaceInfo};

fn ws(name: &str, network: &str, running: bool, uses: &[&str]) -> WorkspaceInfo {
    WorkspaceInfo {
        name: name.into(),
        toolchain: "c".into(),
        persona: "personal".into(),
        network: network.into(),
        uses: uses.iter().map(|s| s.to_string()).collect(),
        running,
        object_cache: false,
        hosts: if network == "registries" {
            vec![
                "crates.io".into(),
                "static.crates.io".into(),
                "index.crates.io".into(),
                "proxy.golang.org".into(),
            ]
        } else {
            vec![]
        },
        hosts_default: true,
        screenshots: false,
    }
}

fn sample_state() -> State {
    let mut s = State::default();
    s.take_list(
        vec![
            ws("scratch", "outbound", true, &[]),
            ws("netbox", "registries", false, &[]),
            ws("liba", "none", false, &[]),
            ws("appb", "outbound", false, &["liba"]),
        ],
        vec![
            Toolchain {
                id: "c".into(),
                name: "C".into(),
                available: true,
            },
            Toolchain {
                id: "rust".into(),
                name: "Rust".into(),
                available: false,
            },
        ],
    );
    s
}

struct Harness {
    app: App<WorkspacesView>,
    dirty: Arc<AtomicBool>,
    state: Mutable<State>,
    name: Mutable<TextEdit>,
    project: Mutable<TextEdit>,
    host: Mutable<TextEdit>,
    size: Mutable<(f32, f32)>,
    queue: Queue,
    chrome: WorkspacesChrome,
}

impl Harness {
    fn new(w: f32, h: f32) -> Self {
        let dirty = Arc::new(AtomicBool::new(true));
        let state = Mutable::with_dirty(sample_state(), dirty.clone());
        let name = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let project = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let host = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
        let size = Mutable::with_dirty((w, h), dirty.clone());
        let queue: Queue = Arc::new(Mutex::new(Vec::new()));
        let chrome = WorkspacesChrome::with_dirty(dirty.clone());
        let view = WorkspacesView::new(
            state.clone(),
            name.clone(),
            project.clone(),
            host.clone(),
            size.clone(),
            queue.clone(),
            chrome.clone(),
        );
        let app = App::new_with_flag(view, dirty.clone());
        Self {
            app,
            dirty,
            state,
            name,
            project,
            host,
            size,
            queue,
            chrome,
        }
    }

    fn drain_acts(&self) -> Vec<Act> {
        std::mem::take(&mut *self.queue.lock().unwrap())
    }

    fn click_activated(&mut self, pt: Point, token: [u8; 16]) {
        self.app
            .handle_event_activated(Event::PointerDown { at: pt }, Some(token));
        self.app
            .handle_event_activated(Event::PointerUp { at: pt }, Some(token));
        self.app.tick();
    }
}

fn texts<V: pergola::view::View>(app: &App<V>) -> Vec<String> {
    app.tree()
        .iter()
        .filter_map(|(_, n)| match n {
            Node::Text { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

fn text_center<V: pergola::view::View>(app: &App<V>, needle: &str) -> Point {
    app.tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if content == needle => Some(Point::new(
                rect.x() + rect.w() * 0.5,
                rect.y() + rect.h() * 0.5,
            )),
            _ => None,
        })
        .unwrap_or_else(|| panic!("text {needle:?} not found in {:?}", texts(app)))
}

fn assert_no_missing_unicode_ui_glyphs<V: pergola::view::View>(app: &App<V>, label: &str) {
    const FORBIDDEN: &[char] = &[
        '\u{2304}', '\u{25B8}', '\u{25BE}', '\u{25C2}', '\u{2261}', '\u{2715}',
    ];
    for (_, n) in app.tree().iter() {
        if let Node::Text { content, .. } = n {
            for &ch in FORBIDDEN {
                assert!(
                    !content.contains(ch),
                    "{label}: Node::Text {content:?} contains U+{:04X} (missing from IBMPlexSans.ttf)",
                    ch as u32
                );
            }
        }
    }
}

fn count_accent_fill_ctas<V: pergola::view::View>(app: &App<V>, theme: Semantic) -> usize {
    let af = theme.accent_fill();
    app.tree()
        .iter()
        .filter(|(_, n)| match n {
            Node::Rect { rect, fill, .. } => *fill == af && rect.w() >= 20.0 && rect.h() >= 16.0,
            _ => false,
        })
        .count()
}

fn assert_no_accent_fg_fill_misuse<V: pergola::view::View>(
    app: &App<V>,
    theme: Semantic,
    label: &str,
) {
    let afg = theme.accent_fg();
    for (_, node) in app.tree().iter() {
        if let Node::Rect { rect, fill, .. } = node {
            if *fill == afg && rect.w() > 2.0 {
                let is_dark_mark =
                    theme.mode == pergola::theme::Mode::Dark && *fill == theme.accent_mark();
                let is_one_px_border = app.tree().iter().any(|(_, other)| {
                    matches!(
                        other,
                        Node::Rect { rect: ir, fill: ifill, .. }
                            if *ifill != afg
                                && (ir.x() - (rect.x() + 1.0)).abs() <= 0.5
                                && (ir.y() - (rect.y() + 1.0)).abs() <= 0.5
                                && (rect.w() - ir.w() - 2.0).abs() <= 0.5
                                && (rect.h() - ir.h() - 2.0).abs() <= 0.5
                    )
                });
                let is_tiny_mark = (rect.w() <= 16.0 && rect.h() <= 16.0)
                    || rect.w() <= 4.0
                    || rect.h() <= 3.0;
                if !(is_dark_mark && (is_one_px_border || is_tiny_mark)) {
                    panic!("{label}: misused theme.accent_fg() as a rect fill at {rect:?}");
                }
            }
        }
    }
}

fn header_text_center<V: pergola::view::View>(app: &App<V>, needle: &str) -> Point {
    app.tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. }
                if content == needle && rect.y() >= 0.0 && rect.y() + rect.h() <= HEADER_BAR_H =>
            {
                Some(Point::new(
                    rect.x() + rect.w() * 0.5,
                    rect.y() + rect.h() * 0.5,
                ))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("header text {needle:?} not found in {:?}", texts(app)))
}

fn assert_header_zero_overlap<V: pergola::view::View>(
    app: &App<V>,
    theme: Semantic,
    w: f32,
    center_labels: &[&str],
    right_cta_label: Option<&str>,
) {
    let first_tab = header_text_center(app, center_labels[0]);
    let capsule_track: Rect = app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Rect { rect, fill, .. }
                if rect.y() >= 0.0
                    && rect.y() + rect.h() <= HEADER_BAR_H
                    && (rect.h() - CAPSULE_H).abs() < 0.5
                    && *fill == theme.border_default()
                    && first_tab.x >= rect.x()
                    && first_tab.x <= rect.x() + rect.w() =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("CapsuleTabs track rect inside HeaderBar");

    for lbl in center_labels {
        let p = header_text_center(app, lbl);
        assert!(
            p.x >= capsule_track.x() && p.x <= capsule_track.x() + capsule_track.w(),
            "tab {lbl:?} at x={} outside capsule {capsule_track:?}",
            p.x
        );
    }

    let mut left_max = 0.0_f32;
    let mut right_min = w;
    for (_, n) in app.tree().iter() {
        if let Node::Text { rect, content, .. } = n {
            if rect.y() < 0.0 || rect.y() + rect.h() > HEADER_BAR_H || content.is_empty() {
                continue;
            }
            let cx = rect.x() + rect.w() * 0.5;
            if cx >= capsule_track.x() && cx <= capsule_track.x() + capsule_track.w() {
                continue;
            }
            if cx < capsule_track.x() {
                left_max = left_max.max(rect.x() + rect.w());
            } else {
                right_min = right_min.min(rect.x());
            }
        }
    }
    assert!(
        left_max < capsule_track.x(),
        "HeaderBar left cluster ({left_max}) overlaps CapsuleTabs ({capsule_track:?}) at w={w}"
    );
    assert!(
        capsule_track.x() + capsule_track.w() < right_min,
        "HeaderBar CapsuleTabs ({capsule_track:?}) overlaps right cluster ({right_min}) at w={w}"
    );

    if let Some(cta_lbl) = right_cta_label {
        let cta_pt = header_text_center(app, cta_lbl);
        assert!(
            cta_pt.y < HEADER_BAR_H && cta_pt.x > capsule_track.x() + capsule_track.w(),
            "PrimaryCta {cta_lbl:?} at {cta_pt:?} should sit right of capsule in HeaderBar"
        );
    }

    if (w - 1280.0).abs() < 1.0 {
        let cap_mid = capsule_track.x() + capsule_track.w() * 0.5;
        assert!(
            (cap_mid - w * 0.5).abs() <= 4.0,
            "CapsuleTabs should be centered at 1280 px, got mid={cap_mid}"
        );
    }
}

fn assert_chrome_budgets<V: pergola::view::View>(app: &App<V>, w: f32, h: f32) {
    let status_y = h - STATUS_BAR_H;
    let chrome_ops = app
        .tree()
        .iter()
        .filter(|(_, n)| match n {
            Node::Rect { rect, .. } | Node::Text { rect, .. } => {
                rect.y() < HEADER_BAR_H || rect.y() >= status_y
            }
            _ => false,
        })
        .count();
    assert!(
        chrome_ops < 600,
        "persistent chrome ops {chrome_ops} exceeded 600 at {w}x{h}"
    );

    let mut atlas_pages: BTreeSet<(String, u32)> = BTreeSet::new();
    for (_, n) in app.tree().iter() {
        if let Node::Text { rect, style, .. } = n {
            let q = (style.size * 2.0).round() as u32;
            if (rect.y() < HEADER_BAR_H || rect.y() >= status_y) && style.family == font::SANS {
                assert_ne!(q, 20, "10 pt chrome Sans is disallowed by §17");
            }
            atlas_pages.insert((style.family.clone(), q));
        }
    }
    assert!(
        atlas_pages.len() <= 7,
        "font atlas pages {atlas_pages:?} exceeded 7 at {w}x{h}"
    );
}

#[test]
fn header_capsule_zero_overlap_and_budgets_at_1280_and_900() {
    assert_eq!(DEFAULT_WINDOW_SIZE, (1280, 720));
    let mut h = Harness::new(1280.0, 720.0);

    for (w, ht) in [(1280.0, 720.0), (900.0, 600.0)] {
        h.size.set((w, ht));
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            h.app.set_theme(theme);
            h.app.tick();

            assert_header_zero_overlap(&h.app, theme, w, &DETAIL_TABS, Some("New workspace"));
            assert_eq!(
                count_accent_fill_ctas(&h.app, theme),
                1,
                "Detail Overview must have strictly 1 accent_fill CTA at {w}x{ht} ({:?})",
                theme.mode
            );
            assert_no_accent_fg_fill_misuse(&h.app, theme, "Detail Overview");
            assert_no_missing_unicode_ui_glyphs(&h.app, "Detail Overview");
            assert_chrome_budgets(&h.app, w, ht);

            // Verify key Phosphor icons in HeaderBar + Sidebar + Overview.
            let t = texts(&h.app);
            for ic in [
                phosphor::STACK_SIMPLE,
                phosphor::TERMINAL_WINDOW,
                phosphor::STOP,
                phosphor::ARROWS_CLOCKWISE,
                phosphor::TRASH_SIMPLE,
                phosphor::PLUS,
                phosphor::CUBE,
                phosphor::GLOBE,
                phosphor::PLAY,
                phosphor::LINK,
                phosphor::SLIDERS,
                phosphor::COPY,
            ] {
                assert!(
                    t.iter().any(|x| x == &ic.to_string()),
                    "icon U+{:04X} missing at {w}x{ht}",
                    ic as u32
                );
            }

            // StatusBar sits at bottom and shows workspace count + active state badge.
            let status_y = ht - STATUS_BAR_H;
            assert!(
                h.app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { rect, content, .. }
                        if rect.y() >= status_y && content.contains("4 workspaces · 1 running")
                )),
                "StatusBar left count missing at y >= {status_y}: {t:?}"
            );
            assert!(
                h.app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { rect, content, .. }
                        if rect.y() >= status_y && content.contains("Running · Outbound")
                )),
                "StatusBar right state badge missing at y >= {status_y}: {t:?}"
            );
        }
    }
}

#[test]
fn single_accent_cta_invariant_across_all_views_light_and_dark() {
    let mut h = Harness::new(1280.0, 720.0);

    for (w, ht) in [(1280.0, 720.0), (900.0, 600.0)] {
        h.size.set((w, ht));

        // 1. Overview, Network, Run tabs
        for tab in [TAB_OVERVIEW, TAB_NETWORK, TAB_RUN] {
            h.chrome.active_tab.set(tab);
            for theme in [Semantic::LIGHT, Semantic::DARK] {
                h.app.set_theme(theme);
                h.app.tick();
                assert_eq!(
                    count_accent_fill_ctas(&h.app, theme),
                    1,
                    "tab {tab} must have 1 accent_fill CTA at {w}x{ht} ({:?})",
                    theme.mode
                );
                assert_no_accent_fg_fill_misuse(&h.app, theme, &format!("tab {tab}"));
                assert_no_missing_unicode_ui_glyphs(&h.app, &format!("tab {tab}"));
                assert_chrome_budgets(&h.app, w, ht);
            }
        }

        // 2. Network tab -> Registries workspace + Edit hosts open
        {
            let mut s = h.state.get_cloned();
            s.selected = Some("netbox".into());
            s.editing_hosts = true;
            h.state.set(s);
            h.chrome.active_tab.set(TAB_NETWORK);
        }
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            h.app.set_theme(theme);
            h.app.tick();
            assert_eq!(
                count_accent_fill_ctas(&h.app, theme),
                1,
                "Edit hosts must keep strictly 1 accent_fill CTA at {w}x{ht} ({:?})",
                theme.mode
            );
            assert_no_accent_fg_fill_misuse(&h.app, theme, "Edit hosts");
            let t = texts(&h.app);
            assert!(t.iter().any(|x| x == "crates.io"));
            assert!(t.iter().any(|x| x == &phosphor::CHECK.to_string()));
        }

        // 3. Delete confirmation banner open (destructive uses danger_500, NOT accent_fill)
        {
            let mut s = h.state.get_cloned();
            s.selected = Some("scratch".into());
            s.editing_hosts = false;
            s.confirm_delete = true;
            h.state.set(s);
            h.chrome.active_tab.set(TAB_OVERVIEW);
        }
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            h.app.set_theme(theme);
            h.app.tick();
            assert_eq!(
                count_accent_fill_ctas(&h.app, theme),
                1,
                "Delete confirm must keep strictly 1 accent_fill CTA at {w}x{ht} ({:?})",
                theme.mode
            );
            assert_no_accent_fg_fill_misuse(&h.app, theme, "Delete confirm");
        }

        // 4. New workspace form: empty name (0 CTAs) -> valid name (1 CTA, HeaderBar CTA omitted)
        {
            let mut s = h.state.get_cloned();
            s.confirm_delete = false;
            s.creating = true;
            s.dup_from = None;
            h.state.set(s);
            h.name.set(TextEdit::new(""));
        }
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            h.app.set_theme(theme);
            h.app.tick();
            assert_eq!(
                count_accent_fill_ctas(&h.app, theme),
                0,
                "New form with empty name must have 0 accent_fill CTAs at {w}x{ht} ({:?})",
                theme.mode
            );
            assert_header_zero_overlap(&h.app, theme, w, &DETAIL_TABS, None);
            assert_no_accent_fg_fill_misuse(&h.app, theme, "New form empty");
        }
        h.name.set(TextEdit::new("web-app"));
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            h.app.set_theme(theme);
            h.app.tick();
            assert_eq!(
                count_accent_fill_ctas(&h.app, theme),
                1,
                "New form with valid name must have 1 accent_fill CTA at {w}x{ht} ({:?})",
                theme.mode
            );
            assert_header_zero_overlap(&h.app, theme, w, &DETAIL_TABS, None);
            assert_no_accent_fg_fill_misuse(&h.app, theme, "New form valid");
        }

        // 5. Duplicate form: valid name -> 1 CTA
        {
            let mut s = h.state.get_cloned();
            s.creating = true;
            s.dup_from = Some("scratch".into());
            h.state.set(s);
            h.name.set(TextEdit::new("scratch-copy"));
        }
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            h.app.set_theme(theme);
            h.app.tick();
            assert_eq!(
                count_accent_fill_ctas(&h.app, theme),
                1,
                "Duplicate form with valid name must have 1 accent_fill CTA at {w}x{ht} ({:?})",
                theme.mode
            );
            assert_no_accent_fg_fill_misuse(&h.app, theme, "Duplicate form");
        }

        // Reset back to detail for next size
        let mut s = h.state.get_cloned();
        s.creating = false;
        s.dup_from = None;
        h.state.set(s);
    }
}

#[test]
fn dirty_flag_status_bar_notes_and_command_palette_wiring() {
    let mut h = Harness::new(1280.0, 720.0);
    h.app.tick();
    assert!(!h.dirty.load(Ordering::Relaxed), "dirty clears after tick");

    // Mutating active_tab, project, and host all mark dirty.
    h.chrome.active_tab.set(TAB_RUN);
    assert!(
        h.dirty.load(Ordering::Relaxed),
        "active_tab must be wired to shared dirty flag"
    );
    h.app.tick();
    assert!(!h.dirty.load(Ordering::Relaxed));

    h.project.set(TextEdit::new("my-app"));
    assert!(h.dirty.load(Ordering::Relaxed), "project field must trip dirty flag");
    h.app.tick();
    assert!(!h.dirty.load(Ordering::Relaxed));

    h.host.set(TextEdit::new("pypi.org"));
    assert!(h.dirty.load(Ordering::Relaxed), "host field must trip dirty flag");
    h.app.tick();
    assert!(!h.dirty.load(Ordering::Relaxed));

    // Ctrl+Shift+P opens CommandPalette and marks dirty.
    let open_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
            meta: false,
        },
        chars: "P".into(),
    };
    assert!(handle_key_event(
        &h.state,
        &h.chrome,
        &h.queue,
        &open_ev,
        [0; 16]
    ));
    assert!(h.chrome.palette.is_open());
    assert!(
        h.dirty.load(Ordering::Relaxed),
        "CommandPalette open must trip dirty flag"
    );
    h.app.tick();
    assert!(
        texts(&h.app)
            .iter()
            .any(|t| t.contains("Open terminal — Scratch")),
        "CommandPalette entries must render when open"
    );

    // Up/Down/Esc intercepted by handle_key_event before TextField swallows keys.
    let down_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Down,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    let up_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Up,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    let esc_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Escape,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    assert!(handle_key_event(&h.state, &h.chrome, &h.queue, &down_ev, [0; 16]));
    assert_eq!(h.chrome.palette.selected.get(), 1);
    assert!(handle_key_event(&h.state, &h.chrome, &h.queue, &up_ev, [0; 16]));
    assert_eq!(h.chrome.palette.selected.get(), 0);
    assert!(handle_key_event(&h.state, &h.chrome, &h.queue, &esc_ev, [0; 16]));
    assert!(!h.chrome.palette.is_open());

    // Reopen, filter to "Open terminal", and press Enter with an activation token.
    assert!(handle_key_event(&h.state, &h.chrome, &h.queue, &open_ev, [0; 16]));
    h.chrome.palette.query.set(TextEdit::new("open terminal"));
    assert!(
        h.dirty.load(Ordering::Relaxed),
        "CommandPalette query edit must trip dirty flag"
    );
    h.app.tick();

    let enter_ev = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Enter,
        modifiers: Modifiers::default(),
        chars: String::new(),
    };
    let tok = [0xAB; 16];
    assert!(handle_key_event(
        &h.state,
        &h.chrome,
        &h.queue,
        &enter_ev,
        tok
    ));
    assert!(!h.chrome.palette.is_open());
    assert_eq!(
        h.drain_acts(),
        vec![Act::Open("scratch".into(), tok)],
        "CommandPalette Enter must carry activation token for Open"
    );

    // StatusBar shows error note when s.note is set.
    {
        let mut s = h.state.get_cloned();
        s.note = Some(("portcullisd unreachable".into(), true));
        h.state.set(s);
    }
    h.app.tick();
    let status_y = 720.0 - STATUS_BAR_H;
    assert!(
        h.app.tree().iter().any(|(_, n)| matches!(
            n,
            Node::Text { rect, content, style }
                if rect.y() >= status_y
                    && content.contains("portcullisd unreachable")
                    && style.color == Semantic::LIGHT.danger_fg()
        )),
        "StatusBar must surface error notes in danger_fg"
    );
}

#[test]
fn row_rect_selection_capsule_click_and_activation_tokens_preserved() {
    let mut h = Harness::new(1280.0, 720.0);
    h.app.tick();

    // 1. Clicking row_rect(1) selects "netbox".
    let r1 = row_rect(1);
    let r1_mid = Point::new(r1.x() + r1.w() * 0.5, r1.y() + r1.h() * 0.5);
    h.click_activated(r1_mid, [1; 16]);
    assert_eq!(h.drain_acts(), vec![Act::Select("netbox".into())]);

    // 2. Clicking "Open terminal" button in detail carries the exact activation token.
    let open_pt = text_center(&h.app, "Open terminal");
    h.click_activated(open_pt, [0x42; 16]);
    assert_eq!(
        h.drain_acts(),
        vec![Act::Open("scratch".into(), [0x42; 16])]
    );

    // 3. Clicking "Run" tab in CapsuleTabs switches active_tab and clicking "Run" carries token.
    let run_tab_pt = text_center(&h.app, "Run");
    h.click_activated(run_tab_pt, [0x11; 16]);
    assert_eq!(h.chrome.active_tab.get(), TAB_RUN);
    // Find the "Run" button inside the detail body (below HeaderBar).
    let run_btn_pt = h
        .app
        .tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if content == "Run" && rect.y() > HEADER_BAR_H => {
                Some(Point::new(
                    rect.x() + rect.w() * 0.5,
                    rect.y() + rect.h() * 0.5,
                ))
            }
            _ => None,
        })
        .expect("Run button in Run tab");
    h.click_activated(run_btn_pt, [0x55; 16]);
    assert_eq!(h.drain_acts(), vec![Act::Run("scratch".into(), [0x55; 16])]);

    // 4. Delete confirmation button carries the exact activation token.
    {
        let mut s = h.state.get_cloned();
        s.confirm_delete = true;
        h.state.set(s);
    }
    h.app.tick();
    let del_btn_pt = text_center(&h.app, "Delete");
    h.click_activated(del_btn_pt, [0x77; 16]);
    assert_eq!(
        h.drain_acts(),
        vec![Act::Delete("scratch".into(), [0x77; 16])]
    );

    // 5. Create form submit button carries the exact activation token.
    {
        let mut s = h.state.get_cloned();
        s.confirm_delete = false;
        s.creating = true;
        s.dup_from = None;
        h.state.set(s);
        h.name.set(TextEdit::new("fresh-ws"));
    }
    h.app.tick();
    let create_pt = text_center(&h.app, "Create and open");
    h.click_activated(create_pt, [0x99; 16]);
    assert_eq!(h.drain_acts(), vec![Act::Create([0x99; 16])]);
}
