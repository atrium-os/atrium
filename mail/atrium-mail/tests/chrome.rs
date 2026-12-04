//! Headless Atrium Signature Chrome tests for `atrium-mail` (Main, Compose,
//! and Settings windows) per `docs/design/atrium-visual-language.md` §17.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use atrium_chrome::{CAPSULE_H, HEADER_BAR_H, STATUS_BAR_H};
use atrium_mail::compose::{ComposeView, Composer, Done, Format};
use atrium_mail::settings::{Settings, SettingsView};
use atrium_mail::MailView;
use mail_engine::{Engine, Parser};
use mail_store::{Identity, Store};
use mail_sync::{Fetched, RemoteFolder, Role, Sink};
use pergola::geom::{Point, Rect};
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::theme::{font, Semantic};
use pergola::widgets::phosphor;
use pergola::{App, Event, Key, KeyEventKind, Modifiers};

const NOW: i64 = 1_795_425_660;

fn jail() -> PathBuf {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        if let Some(parser) = std::env::var_os("MAIL_PARSE_JAIL") {
            return PathBuf::from(parser);
        }
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../mail-parse/Cargo.toml");
        let st = Command::new(env!("CARGO"))
            .args(["build", "-q", "--bin", "mail-parse-jail", "--manifest-path"])
            .arg(&manifest)
            .status()
            .unwrap();
        assert!(st.success());
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../mail-parse/target/debug/mail-parse-jail")
    })
    .clone()
}

fn sample_msg(uid: u32, from: &str, subject: &str, body: &str, date: i64) -> Fetched {
    let s = date.rem_euclid(86_400);
    let date_s = format!("Mon, 23 Nov 2026 {:02}:{:02}:{:02} +0000", s / 3600, s % 3600 / 60, s % 60);
    let bytes = format!(
        "From: {from}\r\nTo: Priya <priya@example.org>\r\nSubject: {subject}\r\nDate: {date_s}\r\nMessage-ID: <c{uid}@example.org>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
    )
    .into_bytes();
    Fetched {
        uid,
        flags: vec![],
        size: bytes.len() as u64,
        internal_date: Some(date),
        server_id: None,
        bytes,
        full: true,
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

/// Verifies no `Node::Text` contains Unicode UI symbols missing from `IBMPlexSans.ttf`
/// (`⌄` U+2304, `▸`/`▾`/`◂`, `≡`, `✕`), which would render as `.notdef` tofu boxes.
fn assert_no_missing_unicode_ui_glyphs<V: pergola::view::View>(app: &App<V>, label: &str) {
    const FORBIDDEN: &[char] = &['\u{2304}', '\u{25B8}', '\u{25BE}', '\u{25C2}', '\u{2261}', '\u{2715}'];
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

/// Counts solid `accent_fill` CTA rects in the scene (ignoring 1px hairline or tiny dots).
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

/// Asserts ZERO non-caret leaf/body `Node::Rect`s misuse `theme.accent_fg()` as a fill.
/// Note: on Dark theme `theme.accent_mark() == theme.accent_fg()`, so 1 px border
/// rects covered by an inset `(x+1, y+1, w-2, h-2)` inner face are permitted on Dark,
/// while Light theme (`accent_fg != accent_mark`) rejects EVERY non-caret `accent_fg` rect.
fn assert_no_accent_fg_fill_misuse<V: pergola::view::View>(app: &App<V>, theme: Semantic, label: &str) {
    let afg = theme.accent_fg();
    for (_, node) in app.tree().iter() {
        if let Node::Rect { rect, fill, .. } = node {
            if *fill == afg && rect.w() > 2.0 {
                let is_dark_mark = theme.mode == pergola::theme::Mode::Dark && *fill == theme.accent_mark();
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
                let is_tiny_mark = (rect.w() <= 16.0 && rect.h() <= 16.0) || rect.w() <= 4.0 || rect.h() <= 3.0;
                if !(is_dark_mark && (is_one_px_border || is_tiny_mark)) {
                    panic!("{label}: misused theme.accent_fg() as a rect fill at {rect:?}");
                }
            }
        }
    }
}

/// Finds the center of the first text node matching `needle`.
fn text_center<V: pergola::view::View>(app: &App<V>, needle: &str) -> Point {
    app.tree()
        .iter()
        .find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if content == needle => {
                Some(Point::new(rect.x() + rect.w() / 2.0, rect.y() + rect.h() / 2.0))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("text {needle:?} not found in {:?}", texts(app)))
}

/// Verifies HeaderBar's Left cluster, Center CapsuleTabs, and Right cluster have
/// strictly zero horizontal overlap at `(w, h)`.
fn assert_header_zero_overlap<V: pergola::view::View>(
    app: &App<V>,
    theme: Semantic,
    w: f32,
    center_labels: &[&str],
    right_cta_label: &str,
) {
    // Locate the CapsuleTabs outer track rect (`h == CAPSULE_H`, `fill == border_default`,
    // containing the first center tab label — distinct from the right-side `Search…` pill).
    let first_tab = text_center(app, center_labels[0]);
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

    // Verify all center tab labels lie strictly inside the capsule track.
    for lbl in center_labels {
        let p = text_center(app, lbl);
        assert!(
            p.x >= capsule_track.x() && p.x <= capsule_track.x() + capsule_track.w(),
            "tab {lbl:?} at x={} outside capsule {capsule_track:?}",
            p.x
        );
    }

    // Left cluster right-most edge (every HeaderBar text/icon strictly left of capsule).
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

    // Primary CTA is in the right cluster inside HeaderBar.
    let cta_pt = text_center(app, right_cta_label);
    assert!(
        cta_pt.y < HEADER_BAR_H && cta_pt.x > capsule_track.x() + capsule_track.w(),
        "PrimaryCta {right_cta_label:?} at {cta_pt:?} should sit right of capsule in HeaderBar"
    );

    // At 1280 px, CapsuleTabs is truly centered within 4 px.
    if (w - 1280.0).abs() < 1.0 {
        let cap_mid = capsule_track.x() + capsule_track.w() * 0.5;
        assert!(
            (cap_mid - w * 0.5).abs() <= 4.0,
            "CapsuleTabs should be centered at 1280 px, got mid={cap_mid}"
        );
    }
}

#[test]
fn main_window_header_capsule_zero_overlap_and_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Rc::new(Engine::new(Store::open(dir.path()).unwrap(), Parser { program: jail() }));
    let account = engine.store.add_account("priya@example.org").unwrap();
    {
        let mut sink = engine.sink(account);
        sink.folders(&[
            RemoteFolder { name: "INBOX".into(), role: Role::Inbox, selectable: true },
            RemoteFolder { name: "Archive".into(), role: Role::Archive, selectable: true },
            RemoteFolder { name: "Junk".into(), role: Role::Junk, selectable: true },
            RemoteFolder { name: "Trash".into(), role: Role::Trash, selectable: true },
        ])
        .unwrap();
        sink.messages(
            "INBOX",
            vec![
                sample_msg(1, "Arun <arun@acme.example>", "Q4 Plan", "See https://acme.example/q4.", NOW - 600),
                sample_msg(2, "Lena <lena@partner.example>", "Design sync", "Tomorrow at 10?", NOW - 120),
            ],
        )
        .unwrap();
    }

    let dirty = Arc::new(AtomicBool::new(true));
    let view = MailView::new(engine, dirty.clone(), (1280.0, 720.0), || NOW);
    let mail = view.mail.clone();
    let mut app = App::new_with_flag(view, dirty);
    mail.open(0);

    for (w, h) in [(1280.0, 720.0), (1024.0, 720.0)] {
        mail.set_size(w, h);
        for theme in [Semantic::LIGHT, Semantic::DARK] {
            app.set_theme(theme);
            app.tick();

            assert_header_zero_overlap(&app, theme, w, &["Conversations", "Messages"], "Write");
            assert_eq!(
                count_accent_fill_ctas(&app, theme),
                1,
                "Main window must have strictly 1 accent_fill CTA at {w}x{h} ({:?})",
                theme.mode
            );
            assert_no_accent_fg_fill_misuse(&app, theme, "Main window");
            assert_no_missing_unicode_ui_glyphs(&app, "Main window");

            // All 9 Phosphor QuickAccessBar icons + AppMark + Settings gear + Write icon + grouping caret present.
            let t = texts(&app);
            for ic in [
                phosphor::ENVELOPE,
                phosphor::ARROWS_CLOCKWISE,
                phosphor::ARROW_BEND_UP_LEFT,
                phosphor::ARROW_BEND_DOUBLE_UP_LEFT,
                phosphor::ARROW_BEND_UP_RIGHT,
                phosphor::ARCHIVE,
                phosphor::CLOCK_COUNTDOWN,
                phosphor::SHIELD_WARNING,
                phosphor::TRASH,
                phosphor::PRINTER,
                phosphor::GEAR,
                phosphor::NOTE_PENCIL,
                phosphor::CARET_DOWN,
            ] {
                assert!(t.iter().any(|x| x == &ic.to_string()), "icon U+{:04X} missing at {w}x{h}", ic as u32);
            }

            // StatusBar at bottom renders folder summary & at-rest status inside [h - STATUS_BAR_H, h].
            let status_y = h - STATUS_BAR_H;
            assert!(
                app.tree().iter().any(|(_, n)| matches!(
                    n,
                    Node::Text { rect, content, .. }
                        if rect.y() >= status_y && content.contains("Inbox · 2 conversations")
                )),
                "StatusBar folder summary missing at y >= {status_y}: {t:?}"
            );

            // Persistent chrome op budget (< 600 ops) & font atlas budget (<= 7 pages, zero 10pt Sans).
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
            assert!(chrome_ops < 600, "persistent chrome ops {chrome_ops} exceeded 600 at {w}x{h}");

            let mut atlas_pages: BTreeSet<(String, u32)> = BTreeSet::new();
            for (_, n) in app.tree().iter() {
                if let Node::Text { rect, style, .. } = n {
                    if rect.y() < HEADER_BAR_H || rect.y() >= status_y {
                        let q = (style.size * 2.0).round() as u32;
                        if style.family == font::SANS {
                            assert_ne!(q, 20, "10 pt chrome Sans is disallowed by §17");
                        }
                        atlas_pages.insert((style.family.clone(), q));
                    }
                }
            }
            assert!(
                atlas_pages.len() <= 7,
                "chrome font atlas pages {:?} exceeded 7",
                atlas_pages
            );
        }
    }

    // Even with LinkBar open and an active quick-filter chip, accent_fill stays == 1 and accent_fg fill == 0.
    mail.set_size(1280.0, 720.0);
    mail.link("https://acme.example/q4");
    mail.toggle_quick(mail_engine::quick::UNREAD);
    for theme in [Semantic::LIGHT, Semantic::DARK] {
        app.set_theme(theme);
        app.tick();
        assert_eq!(count_accent_fill_ctas(&app, theme), 1, "LinkBar + active chip must keep <= 1 accent_fill CTA");
        assert_no_accent_fg_fill_misuse(&app, theme, "Main window with LinkBar + active chip");
        assert_no_missing_unicode_ui_glyphs(&app, "Main window with LinkBar + active chip");
    }
}

#[test]
fn main_window_dirty_flag_and_shortcuts_ctrl_k_shift_p_vs_ctrl_p() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Rc::new(Engine::new(Store::open(dir.path()).unwrap(), Parser { program: jail() }));
    let account = engine.store.add_account("priya@example.org").unwrap();
    {
        let mut sink = engine.sink(account);
        sink.folders(&[
            RemoteFolder { name: "INBOX".into(), role: Role::Inbox, selectable: true },
            RemoteFolder { name: "Archive".into(), role: Role::Archive, selectable: true },
        ])
        .unwrap();
        sink.messages(
            "INBOX",
            vec![sample_msg(1, "Arun <arun@acme.example>", "Budget", "Numbers inside.", NOW - 60)],
        )
        .unwrap();
    }

    let dirty = Arc::new(AtomicBool::new(true));
    let view = MailView::new(engine, dirty.clone(), (1280.0, 720.0), || NOW);
    let mail = view.mail.clone();
    let mut app = App::new_with_flag(view, dirty.clone());
    mail.open(0);
    app.tick();
    assert!(!dirty.load(Ordering::Relaxed), "dirty clears after tick");

    // Ctrl+Shift+P opens CommandPalette and MUST NOT trigger Print!
    let ctrl_shift_p = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers { ctrl: true, shift: true, ..Modifiers::default() },
        chars: "P".into(),
    };
    assert!(mail.key(&ctrl_shift_p, None));
    assert!(dirty.load(Ordering::Relaxed), "opening palette via Ctrl+Shift+P must set dirty");
    assert!(mail.palette_state.is_open());
    assert!(mail.take_print().is_none(), "Ctrl+Shift+P must NEVER trigger Print");
    app.tick();

    // Up/Down/Esc inside open CommandPalette are intercepted before TextField.
    let down = Event::Key { kind: KeyEventKind::Down, key: Key::Down, modifiers: Modifiers::default(), chars: String::new() };
    let esc = Event::Key { kind: KeyEventKind::Down, key: Key::Escape, modifiers: Modifiers::default(), chars: String::new() };
    assert!(mail.key(&down, None));
    assert_eq!(mail.palette_state.selected.get(), 1);
    assert!(mail.key(&esc, None));
    assert!(!mail.palette_state.is_open());
    app.tick();

    // Ctrl+P (without Shift) triggers Print, NOT CommandPalette.
    let ctrl_p = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers { ctrl: true, ..Modifiers::default() },
        chars: "p".into(),
    };
    assert!(mail.key(&ctrl_p, None));
    assert!(!mail.palette_state.is_open());
    assert_eq!(mail.take_print().unwrap().subject, "Budget");

    // Clicking CapsuleTabs ("Messages") switches mode and sets dirty.
    app.tick();
    assert!(!dirty.load(Ordering::Relaxed));
    let msg_tab = text_center(&app, "Messages");
    app.handle_event(Event::PointerDown { at: msg_tab });
    app.handle_event(Event::PointerUp { at: msg_tab });
    assert!(dirty.load(Ordering::Relaxed), "CapsuleTabs click must set dirty");
    app.tick();
    assert!(!mail.ui.get_cloned().conversations);

    // Clicking HeaderBar Write PrimaryCta captures hardware activation token and opens a compose draft!
    let write_pt = text_center(&app, "Write");
    let tok = [42u8; 16];
    app.handle_event_activated(Event::PointerDown { at: write_pt }, Some(tok));
    app.handle_event_activated(Event::PointerUp { at: write_pt }, Some(tok));
    assert!(dirty.load(Ordering::Relaxed), "Write CTA click must set dirty");
    assert_eq!(mail.take_composes().len(), 1);
    assert_eq!(*mail.last_write_activation.borrow(), Some(tok));
}

#[test]
fn compose_window_header_icon_format_bar_capsule_and_activation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Rc::new(Engine::new(Store::open(dir.path()).unwrap(), Parser { program: "/nonexistent".into() }));
    let account = engine.store.add_account("priya@example.org").unwrap();
    engine
        .store
        .set_identities(
            account,
            &[
                Identity { name: "Priya".into(), addr: "priya@example.org".into(), signature: String::new() },
                Identity { name: "Priya Work".into(), addr: "priya@acme.example".into(), signature: String::new() },
            ],
        )
        .unwrap();

    let c = engine.compose_new(account, 0).unwrap();
    let dirty = Arc::new(AtomicBool::new(true));
    let k = Composer::new(engine.clone(), c, None, dirty.clone(), || NOW);
    let mut app = App::new_with_flag(ComposeView::new(k.clone(), (760.0, 640.0)), dirty.clone());

    for theme in [Semantic::LIGHT, Semantic::DARK] {
        app.set_theme(theme);
        app.tick();
        assert_header_zero_overlap(&app, theme, 760.0, &["Rich", "Plain"], "Send");
        assert_eq!(count_accent_fill_ctas(&app, theme), 1, "Compose must have strictly 1 accent_fill CTA");
        assert_no_accent_fg_fill_misuse(&app, theme, "Compose window");
        assert_no_missing_unicode_ui_glyphs(&app, "Compose window");

        let t = texts(&app);
        for ic in [
            phosphor::NOTE_PENCIL,
            phosphor::PAPERCLIP,
            phosphor::LOCK_SIMPLE,
            phosphor::CLOCK_COUNTDOWN,
            phosphor::CLOCK,
            phosphor::TRASH,
            phosphor::PAPER_PLANE_TILT,
            phosphor::CARET_DOWN,
            phosphor::TEXT_B,
            phosphor::TEXT_ITALIC,
            phosphor::TEXT_UNDERLINE,
            phosphor::TEXT_STRIKETHROUGH,
            phosphor::TEXT_H_ONE,
            phosphor::CHAT_TEXT,
            phosphor::LIST_BULLETS,
            phosphor::LIST_NUMBERS,
            phosphor::LINK,
        ] {
            assert!(t.iter().any(|x| x == &ic.to_string()), "compose icon U+{:04X} missing", ic as u32);
        }
    }

    // Verify rich.rs profile formatting: Strike, Heading, Quote, Link!
    {
        let r = k.rich.borrow();
        let mut e = r.as_ref().unwrap().editor.borrow_mut();
        e.set_caret(pergola_richtext::Pos::new(0, 0), false);
    }
    k.format(Format::Heading);
    {
        let r = k.rich.borrow();
        let mut e = r.as_ref().unwrap().editor.borrow_mut();
        e.insert("Title");
    }
    assert!(k.draft().html.unwrap().contains("<h1>Title</h1>"));
    k.format(Format::Heading);
    k.format(Format::Quote);
    assert!(k.draft().html.unwrap().contains("<blockquote>"));
    k.format(Format::Quote);
    k.format(Format::Strike);
    {
        let r = k.rich.borrow();
        let mut e = r.as_ref().unwrap().editor.borrow_mut();
        e.insert(" cut");
    }
    assert!(k.draft().html.unwrap().contains("<s> cut</s>"));
    assert!(k.insert_link("https://atrium.example"));
    assert!(k.draft().html.unwrap().contains("href=\"https://atrium.example\""));

    // Ctrl+Shift+P opens Compose CommandPalette too.
    let ctrl_shift_p = Event::Key {
        kind: KeyEventKind::Down,
        key: Key::Char,
        modifiers: Modifiers { ctrl: true, shift: true, ..Modifiers::default() },
        chars: "P".into(),
    };
    assert!(k.key(&ctrl_shift_p, None));
    assert!(k.palette_state.is_open());
    let esc = Event::Key { kind: KeyEventKind::Down, key: Key::Escape, modifiers: Modifiers::default(), chars: String::new() };
    assert!(k.key(&esc, None));
    assert!(!k.palette_state.is_open());

    // CapsuleTabs click switches Rich -> Plain and fires dirty.
    app.tick();
    assert!(!dirty.load(Ordering::Relaxed));
    let plain_pt = text_center(&app, "Plain");
    app.handle_event(Event::PointerDown { at: plain_pt });
    app.handle_event(Event::PointerUp { at: plain_pt });
    assert!(dirty.load(Ordering::Relaxed));
    app.tick();
    assert!(!k.is_rich());

    // Send PrimaryCta click strictly enforces hardware activation token!
    k.to.set(TextEdit::new("arun@acme.example"));
    app.tick();
    let send_pt = text_center(&app, "Send");
    app.handle_event(Event::PointerDown { at: send_pt });
    app.handle_event(Event::PointerUp { at: send_pt });
    assert!(k.done().is_none(), "Send without activation token must be refused");
    assert_eq!(k.ui.get_cloned().error.as_deref(), Some("Press Send to send"));
    app.tick();

    app.handle_event_activated(Event::PointerDown { at: send_pt }, Some([9u8; 16]));
    app.handle_event_activated(Event::PointerUp { at: send_pt }, Some([9u8; 16]));
    assert!(matches!(k.done(), Some(Done::Sent { .. })), "Send with hardware activation token must succeed");
}

#[test]
fn settings_window_header_and_accent_hygiene() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Rc::new(Engine::new(Store::open(dir.path()).unwrap(), Parser { program: "/nonexistent".into() }));
    let dirty = Arc::new(AtomicBool::new(true));
    let s = Settings::new(engine, dirty.clone(), dir.path().join("no-arcad.sock"));
    s.toggle_quiet(); // Ensure multiple switches are ON to verify zero accent_fg fill misuse.
    let mut app = App::new_with_flag(SettingsView::new(s.clone(), (1040.0, 720.0)), dirty.clone());

    for theme in [Semantic::LIGHT, Semantic::DARK] {
        app.set_theme(theme);
        app.tick();
        let t = texts(&app);
        assert!(t.iter().any(|x| x == "Mail Settings"));
        assert!(t.iter().any(|x| x == "Done"));
        assert!(t.iter().any(|x| x == &phosphor::GEAR.to_string()));
        assert_eq!(
            count_accent_fill_ctas(&app, theme),
            1,
            "Settings must have strictly 1 accent_fill CTA (Done) even with S/MIME button + active switches"
        );
        assert_no_accent_fg_fill_misuse(&app, theme, "Settings window");
        assert_no_missing_unicode_ui_glyphs(&app, "Settings window");
    }

    // Clicking Done sets dirty and closes Settings.
    assert!(!dirty.load(Ordering::Relaxed));
    let done_pt = text_center(&app, "Done");
    app.handle_event(Event::PointerDown { at: done_pt });
    app.handle_event(Event::PointerUp { at: done_pt });
    assert!(dirty.load(Ordering::Relaxed));
    assert!(s.closed());
}
