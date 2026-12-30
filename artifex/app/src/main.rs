//! Artifex: the window and the loop. Acts from the window go to the
//! engine; between frames the engine follows edits and reads what runs in
//! the workspace.
//!
//! Environment: `ARTIFEX_SIZE` (1280x720); `ARTIFEX_LOCAL_WORK=<dir>` runs
//! off Atrium with each folder of `<dir>` as a workspace and commands run
//! locally (for working on Artifex itself); `ARTIFEX_TRACE` (or a `/.trace`
//! file in its bundle) prints the state on each change, and `/.at` (`x,y`)
//! places the window, for checks.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use artifex::engine::Engine;
use artifex::exec::{Exec, Local, Portcullis};
use artifex::ui::{editor_rect, Act, ArtifexView, State};
use pergola::text_edit::TextEdit;
use pergola::window::StepResult;
use fresco_protocol::WindowHints;
use pergola::{App, Mutable, SizeSpec, Window, WindowDesc};

fn main() {
    let (w, h) = std::env::var("ARTIFEX_SIZE").ok()
        .and_then(|s| s.split_once('x').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))))
        .unwrap_or((1280, 720));
    let at: Option<(i32, i32)> = std::fs::read_to_string("/.at").ok()
        .and_then(|s| s.trim().split_once(',').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))));
    let exec: Box<dyn Exec> = match std::env::var_os("ARTIFEX_LOCAL_WORK") {
        Some(d) => Box::new(Local { root: d.into() }),
        None => Box::new(Portcullis),
    };
    let mut desc = WindowDesc::new("Artifex", SizeSpec::Fixed(w, h));
    if let Some(p) = at {
        desc.hints = WindowHints { initial_position: Some(p), ..desc.hints };
    }
    let mut win = match Window::open(&desc) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("artifex: frescod: {e}");
            std::process::exit(1);
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let state = Mutable::with_dirty(State::default(), dirty.clone());
    let doc = Mutable::with_dirty(None, dirty.clone());
    let size = Mutable::with_dirty((win.width, win.height), dirty.clone());
    let queue = Arc::new(Mutex::new(Vec::new()));
    let new_name = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
    let eval_field = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
    let rename_field = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
    let palette_field = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
    let level_field = Mutable::with_dirty(TextEdit::new(""), dirty.clone());
    let palette_selected = Mutable::with_dirty(0usize, dirty.clone());
    let view = ArtifexView { state: state.clone(), new_name: new_name.clone(), doc: doc.clone(), size: size.clone(), queue: queue.clone(),
        eval_field: eval_field.clone(), cond_field: Mutable::with_dirty(TextEdit::new(""), dirty.clone()),
        bp_chosen: Mutable::with_dirty(None, dirty.clone()), rename_field: rename_field.clone(),
        palette_field: palette_field.clone(), level_field: level_field.clone(), palette_selected: palette_selected.clone() };
    let mut app = App::new_with_flag(view, dirty.clone());
    let mut engine = Engine::new(exec);
    engine.set_dirty_flag(dirty);
    // Which plugins are on where: in Artifex's own home (its overlay).
    if let Some(home) = std::env::var_os("HOME") {
        engine.plugins.set_store(std::path::PathBuf::from(home).join(".config/artifex/plugins"));
    }

    let mut s = State::default();
    engine.list(&mut s);
    // The workspace picked last time comes back; one picked is opened.
    if let [only] = s.picked.as_slice() {
        let only = only.clone();
        engine.act(Act::Use(only), &mut s);
    }
    state.set(s);
    let trace = std::env::var_os("ARTIFEX_TRACE").is_some() || std::path::Path::new("/.trace").exists();
    let mut traced = String::new();
    let mut failed = false;
    let mut limen_tried = false;
    loop {
        match win.step_with(&mut app, Some(Duration::from_millis(30)), |ev| {
            pergola::input::translate(ev)
                .is_some_and(|pev| artifex::ui::handle_window_key(&pev, &state, &palette_selected, &queue))
        }) {
            Ok(StepResult::Closed) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("artifex: frescod: {e}");
                failed = true;
                break;
            }
        }
        if size.get() != (win.width, win.height) {
            size.set((win.width, win.height));
        }
        let mut s = state.get_cloned();
        let before = s.clone();
        // Rows the editor shows, for highlighting what's visible.
        let er = editor_rect(win.width, win.height, artifex::ui::panel_of(&s));
        engine.rows = (er.h() / 17.0).ceil().max(1.0) as usize;
        let acts: Vec<Act> = std::mem::take(&mut *queue.lock().unwrap_or_else(|p| p.into_inner()));
        let mut swap = false;
        let was_renaming = s.renaming.is_some();
        let typing = |v: &artifex::level::LevelView| (v.editing.clone(), v.naming.is_some());
        let was_typing = s.level.as_ref().map(typing).unwrap_or_default();
        // Whatever ends the typing in a row takes what stands there.
        if let Some(v) = s.level.as_mut().filter(|v| v.editing.is_some()) {
            v.typed = level_field.get_cloned().text().to_string();
        }
        for a in acts {
            // The form's name goes with Create.
            let a = match a {
                Act::Create(_) => {
                    let name = new_name.get_cloned().text().trim().to_string();
                    if engine.new_problem(&name).is_none() {
                        new_name.set(TextEdit::new(""));
                    }
                    Act::Create(name)
                }
                Act::Evaluate(e) => {
                    eval_field.set(TextEdit::new(""));
                    Act::Evaluate(e)
                }
                a => a,
            };
            swap |= engine.act(a, &mut s);
        }
        // The palette follows what's typed in it; it opens empty.
        if let Some((query, _)) = &s.palette {
            let typed = palette_field.get_cloned().text().to_string();
            if *query != typed {
                palette_selected.set(0);
                engine.act(Act::PaletteQuery(typed), &mut s);
            }
        } else {
            if !palette_field.get_cloned().text().is_empty() {
                palette_field.set(TextEdit::new(""));
            }
            if palette_selected.get() != 0 {
                palette_selected.set(0);
            }
        }
        if !was_renaming {
            if let Some(old) = &s.renaming {
                rename_field.set(TextEdit::new(old));
            }
        }
        if let Some(v) = s.level.as_ref().filter(|v| typing(v) != Default::default() && typing(v) != was_typing) {
            let mut field = TextEdit::new(&v.typed);
            field.select_all();
            level_field.set(field);
        }
        // Plugins reach limend once frescod has named the window (its
        // embed token).
        if !limen_tried {
            if let Some(token) = win.embed_token() {
                limen_tried = true;
                let mut slots = artifex::level::Slots { plugins: None, level: None };
                match artifex::plugins::LimenLink::connect(token) {
                    Ok((link, binder)) => {
                        slots.plugins = Some(binder);
                        engine.set_plugin_link(Box::new(link));
                    }
                    Err(e) => eprintln!("artifex: plugins: limend: {e}"),
                }
                // Levels taken out of workspaces are kept in Artifex's own
                // home; without one there is no Level picture.
                let own = std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".cache/artifex/level"));
                match own.map(|own| artifex::level::Link::start(token, own)) {
                    Some(Ok(link)) => {
                        slots.level = Some(link.tell.clone());
                        engine.set_level_link(link);
                    }
                    Some(Err(e)) => eprintln!("artifex: level: {e}"),
                    None => eprintln!("artifex: level: no HOME"),
                }
                win.set_slot_binder(Box::new(slots));
            }
        }
        engine.tick(&mut s);
        let active = engine.active_doc();
        if swap || active.as_ref().map(|d| &d.path) != doc.get_cloned().as_ref().map(|d| &d.path) {
            doc.set(active);
        }
        if s != before {
            state.set(s.clone());
        }
        if trace {
            let strip: Vec<&str> = artifex::ui::strip(&s).into_iter().map(|v| v.0).collect();
            let line = format!("choose={} [{}] ws={:?} rows=[{}] tabs=[{}] active={:?} caret={:?} running={:?} problems={} git={:?} lsp={:?} diags={} note={:?} ask={:?} comp={:?} templates={} dbg={:?} bps={:?} fuzz={:?} moving={} panel={:?} view={:?} assets={:?} icon={:?} inspect={:?} menu={:?} tip={:?} refs={} rename={:?} palette={:?} strip=[{}] plugins=[{}] ptops=[{}] ppanels=[{}] pkg={:?} dmsgs=[{}] ladd={:?} lgame={:?} lpanel=[{}] level={:?}",
                s.choosing || (s.ws.is_none() && s.listed), s.workspaces.iter().map(|w| w.name.as_str()).collect::<Vec<_>>().join(","),
                s.ws, s.rows.iter().map(|r| r.rel.as_str()).collect::<Vec<_>>().join(","), s.tabs.iter().map(|t| format!("{}{}", t.rel, if t.dirty { "*" } else { "" })).collect::<Vec<_>>().join(","),
                s.active, s.caret, s.running, s.problems.len(), s.git.as_ref().and_then(|g| g.branch.clone()), s.lsp, s.diags.len(),
                s.note.as_ref().map(|n| &n.0), s.ask,
                s.composition.as_ref().map(|c| (&c.id, c.workers.len(), c.checked, c.check_error.is_none())), s.templates.len(),
                s.debug.as_ref().map(|d| (&d.run, d.stopped, d.frames.iter().find(|f| f.1.is_some()).map(|f| format!("{}:{}", f.1.as_deref().unwrap_or(""), f.2)))),
                s.breakpoints,
                s.fuzz.as_ref().map(|f| (f.on, f.targets.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join("+"), f.crashes.len(), f.crashes.iter().any(|c| c.in_core))),
                s.moving.is_some(), s.panel_open.then_some(s.panel), s.view,
                // (files, shown, decoded previews, uses, icon check ok, import)
                s.assets.as_ref().map(|a| (a.files.len(), a.selected().map(|f| f.rel.clone()).unwrap_or_default(),
                    a.preview.as_ref().map(|p| p.images.iter().filter(|i| i.is_ok()).count()).unwrap_or(0),
                    a.preview.as_ref().and_then(|p| p.uses.as_ref().map(Vec::len)),
                    a.check.as_ref().map(|(_, r)| r.as_ref().map(|r| r.ok).unwrap_or(false)),
                    match &a.importing {
                        None => "none".to_string(),
                        Some(artifex::assets::Importing::Choosing(l)) => format!("choosing {}", l.len()),
                        Some(artifex::assets::Importing::Asking(_)) => "asking".into(),
                        Some(artifex::assets::Importing::Planned(p)) => format!("planned {} ok={} dropped={} preview={}", p.path, p.report.ok, p.dropped.len(),
                            a.import_preview.as_ref().map(|v| v.iter().filter(|i| i.is_ok()).count()).unwrap_or(0)),
                        Some(artifex::assets::Importing::Failed(e)) => format!("failed {e}"),
                    })),
                // The icon editor: (file, tool, shapes, kinds, fills, pen points, changed, note)
                s.assets.as_ref().and_then(|a| a.editing.as_ref()).map(|e| (&e.rel, e.tool, e.shapes.len(),
                    e.shapes.iter().map(|s| match s.kind {
                        artifex::iconedit::Kind::Rect { .. } => 'r', artifex::iconedit::Kind::Ellipse { .. } => 'e',
                        artifex::iconedit::Kind::Line { .. } => 'l', artifex::iconedit::Kind::Poly { .. } => 'p',
                    }).collect::<String>(),
                    e.shapes.iter().map(|s| match s.fill {
                        artifex::iconedit::Fill::None => 'n', artifex::iconedit::Fill::Solid(_) => 's',
                        artifex::iconedit::Fill::Linear(..) => 'l', artifex::iconedit::Fill::Radial(..) => 'r',
                    }).collect::<String>(),
                    e.pen.len(), e.changed, e.note.as_deref())),
                // The inspector: (app, live, answers, rows, picking, bounds,
                // chosen kind and its line, the strip entry's place)
                s.inspect.as_ref().map(|v| (&v.app, v.live, v.answers, v.rows.len(), v.picking, v.bounds,
                    v.chosen_row().map(|r| r.kind.clone()),
                    v.chosen_row().and_then(|r| r.site.as_ref()).map(|(f, l, local)| format!("{}:{l}", local.as_deref().unwrap_or(f))),
                    strip.iter().position(|l| *l == "Inspect").unwrap_or(strip.len()))),
                s.menu, s.tip, s.refs.len(), s.renaming,
                s.palette.as_ref().map(|p| (p.1.len(), p.1.first().map(|r| r.0.clone()))),
                strip.join(","),
                // The Plugins view's rows: (app, on, running or why stopped).
                s.plugin_rows.iter().map(|r| format!("{}:{}:{}", r.app, if r.on { "on" } else { "off" }, r.state)).collect::<Vec<_>>().join("|"),
                // Each row's top in the view, for a check's presses.
                artifex::views::plugin_row_tops(&s.plugin_rows).iter().map(|t| format!("{:.0}", t.0)).collect::<Vec<_>>().join(","),
                s.plugin_panels.iter().map(|p| p.1.as_str()).collect::<Vec<_>>().join(","),
                // The Package view: (key, bundle, tried), short.
                s.package.as_ref().map(|p| (
                    match &p.key { artifex::package::Key::None => "none".to_string(), artifex::package::Key::Making => "making".into(),
                        artifex::package::Key::Found(k) => format!("found {k}"), artifex::package::Key::Failed(e) => format!("failed {e}") },
                    match &p.build { artifex::package::Build::Idle => "idle".to_string(), artifex::package::Build::Running => "running".into(),
                        artifex::package::Build::Done(b) => format!("done {} {} signed={} files={}", b.insula.rsplit('/').next().unwrap_or(""), b.bytes, b.signed, b.files),
                        artifex::package::Build::Failed(e) => format!("failed {e}") },
                    format!("{:?}", p.tried))),
                // The active file's marks: line and message.
                s.diags.iter().map(|d| format!("{}:{}", d.0 + 1, d.2.chars().take(80).collect::<String>())).collect::<Vec<_>>().join("|"),
                // The Level view: (level, how many are chosen, new level's
                // form, what art there is to place).
                s.level.as_ref().map(|v| (&v.at, v.chosen.len(), v.naming, v.art.as_ref().map(|art| art.rows.len()))),
                // The Level view's running game: is the picture showing it?
                s.level.as_ref().and_then(|v| v.game),
                // The Level view's panel, for a check's presses: each row in
                // view, what stands there, and how far down its middle is.
                s.level.as_ref().map(|v| {
                    let area = artifex::ui::view_area(win.width, win.height, artifex::ui::panel_of(&s));
                    let (_, rows) = artifex::views::level_panel(v, area);
                    rows.iter().filter_map(|(i, at)| v.panel.get(*i).and_then(|e| e.row()).map(|r| (r, at))).map(|(r, at)| {
                        let said = match &r.show {
                            _ if v.editing.as_ref() == Some(&r.key) => "typing".to_string(),
                            artifex::properties::Show::Typed { value, .. } => value.clone(),
                            artifex::properties::Show::Switch { options, on } => options.get(*on).unwrap_or(&"").to_string(),
                            artifex::properties::Show::Press { label, .. } => label.to_string(),
                        };
                        format!("{}:{said}:{:.0}", r.key.path.join("."), at.y() + at.h() / 2.0)
                    }).collect::<Vec<_>>().join("|")
                }).unwrap_or_default(),
                // The Level view: (things, cooking, picture, chosen, error),
                // and where the chosen one stands.
                s.level.as_ref().map(|v| (v.things.len(), v.cooking, &v.picture, v.leads(), &v.error,
                    v.panel.iter().filter_map(|e| e.row()).find(|r| r.key.path == ["at"] && v.leads().is_some()).and_then(|r| match &r.show {
                        artifex::properties::Show::Typed { value, .. } => Some(format!("At {value}")),
                        _ => None,
                    }))));
            if line != traced {
                eprintln!("artifex: {line}");
                traced = line;
            }
        }
    }
    engine.shutdown();
    if failed {
        std::process::exit(1);
    }
}
