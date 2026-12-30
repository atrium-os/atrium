//! `forum-ctl` — a command line for the forum-ctl intent wire, for tests and
//! for switching display modes by hand until a settings panel exists.
//!
//!   forum-ctl surfaces            list the session's surfaces
//!   forum-ctl focus ID            focus a surface
//!   forum-ctl modes               list the monitor's modes (`*` = lit)
//!   forum-ctl mode WxH[@Hz]       switch the display mode (Hz may be 59.94)
//!   forum-ctl outputs             list the monitors and where they sit
//!   forum-ctl arrange A SIDE B    put output A right-of / left-of / above / below output B
//!   forum-ctl move-monitor        send the focused window to the next monitor
//!   forum-ctl text-size P         system text size P% (85 100 115 130 150 175 200)
//!   forum-ctl ui-size N S         show output N at UI size S: smaller, default, larger,
//!                                 or 0.875 1 1.125 1.25 1.5 2 (a multiplier on its automatic scale)
//!   forum-ctl mirror A B|off      show output B's picture on output A too, or stop
//!   forum-ctl zoom                zoom the focused window, or un-zoom it
//!   forum-ctl span A B.. [gap PX | bezel MM] make outputs A B.. a span group (a zoom covers them all);
//!                               bezel: millimetres between the pictures, as a ruler measures them
//!   forum-ctl span A              take output A out of its span group
//!   forum-ctl spans               list the span groups and what spans
//!   forum-ctl span-app APP on|off let an app's zoom span a group, or not
//!   forum-ctl pads                list the gamepads and which app holds each
//!   forum-ctl take-back [ID]      take pad ID (default: every held pad) back from its app
//!   forum-ctl status              the apps' bar items and their menus
//!   forum-ctl status-pick APP I   pick entry I of APP's bar menu
//!   forum-ctl status-press APP ID press button ID of APP's bar panel
//!   forum-ctl app-menu            show the focused app's top-bar menus
//!   forum-ctl app-menu-pick APP M I  pick entry I of APP's top-bar menu M
//!   forum-ctl game-mode [on|off|status] toggle, set, or query Game Mode

use forum_ctl::{default_socket_path, encode, read_frame, request, status_socket_path, write_frame, AppMenuSection, DockMode, GameModeCommand, Intent, Reply, StatusEntry, ToStatus};

fn usage() -> ! {
    eprintln!("usage: forum-ctl surfaces | focus ID | modes | mode WxH[@Hz] | outputs \
               | arrange A right-of|left-of|above|below B | move-monitor | ui-size N smaller|default|larger|F | text-size 85..200 | appearance [light|dark] | dock-size [8|10|12|15] | dock-mode [auto|always] | dock-reveal on|off | mirror A B|off \
               | zoom | span A [B..] [gap PX | bezel MM] | spans | span-app APP on|off \
               | pads | take-back [ID] | status | status-pick APP I | status-press APP ID | app-menu | app-menu-pick APP M I | demo-app-menu NAME | game-mode [on|off|status]");
    std::process::exit(2)
}

fn parse_mode(s: &str) -> Option<(u32, u32, u32)> {
    let (size, hz) = match s.split_once('@') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let (w, h) = size.split_once('x')?;
    let mhz = match hz {
        Some(h) => (h.parse::<f64>().ok()? * 1000.0).round() as u32,
        None => 0,
    };
    Some((w.parse().ok()?, h.parse().ok()?, mhz))
}

fn run_demo_app_menu(app_name: &str) -> ! {
    let sock = status_socket_path();
    let mut s = std::os::unix::net::UnixStream::connect(&sock).unwrap_or_else(|e| {
        eprintln!("forum-ctl: {}: {e}", sock.display());
        std::process::exit(1);
    });
    let act = |l: &str| StatusEntry::Action { label: l.into(), enabled: true };
    let menus = vec![
        AppMenuSection { title: "File".into(), items: vec![act("New"), act("Open…"), act("Save"), StatusEntry::Separator, act("Close")] },
        AppMenuSection { title: "Edit".into(), items: vec![act("Undo"), act("Redo"), StatusEntry::Separator, act("Copy"), act("Paste")] },
        AppMenuSection { title: "Format".into(), items: vec![act("Bold"), act("Italic"), act("Heading")] },
        AppMenuSection { title: "View".into(), items: vec![act("Zoom In"), act("Zoom Out"), act("Sidebar")] },
        AppMenuSection { title: "Window".into(), items: vec![act("Minimize"), act("Zoom")] },
        AppMenuSection { title: "Help".into(), items: vec![act("Documentation"), act("About")] },
    ];
    let payload = encode(&ToStatus::SetAppMenu { app_name: app_name.into(), menus }).expect("encode SetAppMenu");
    write_frame(&mut s, &payload).unwrap_or_else(|e| {
        eprintln!("forum-ctl: send SetAppMenu: {e}");
        std::process::exit(1);
    });
    println!("READY");
    // Drain replies cleanly until the daemon shuts down or we receive SIGTERM.
    while read_frame(&mut s).is_ok() {}
    std::process::exit(0);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [cmd, name] = args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        if *cmd == "demo-app-menu" {
            run_demo_app_menu(name);
        }
    }
    let intent = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["surfaces"] => Intent::ListSurfaces,
        ["focus", id] => Intent::Focus { surface_id: id.parse().unwrap_or_else(|_| usage()) },
        ["modes"] => Intent::ListDisplayModes,
        ["mode", m] => {
            let (width, height, refresh_mhz) = parse_mode(m).unwrap_or_else(|| usage());
            Intent::SetDisplayMode { width, height, refresh_mhz }
        }
        ["outputs"] => Intent::ListOutputs,
        ["arrange", a, side, b] => Intent::PlaceOutput {
            output: a.parse().unwrap_or_else(|_| usage()),
            side: side.parse().unwrap_or_else(|e| { eprintln!("forum-ctl: {e}"); usage() }),
            of: b.parse().unwrap_or_else(|_| usage()),
        },
        ["move-monitor"] => Intent::MoveToNextMonitor,
        ["mirror", a, b] => Intent::MirrorOutput {
            output: a.parse().unwrap_or_else(|_| usage()),
            of: if *b == "off" { None } else { Some(b.parse().unwrap_or_else(|_| usage())) },
        },
        ["ui-size", n, f] => Intent::SetOutputUiSize {
            output: n.parse().unwrap_or_else(|_| usage()),
            ui_size_milli: match *f {
                "default" => 0,
                "smaller" => 875,
                "larger" => 1125,
                f => (f.parse::<f64>().unwrap_or_else(|_| usage()) * 1000.0).round() as u32,
            },
        },
        ["text-size", p] => Intent::SetTextSize {
            text_size_milli: p.trim_end_matches('%').parse::<u32>().map(|p| p * 10).unwrap_or_else(|_| usage()),
        },
        ["appearance"] => Intent::GetAppearance,
        ["appearance", "dark"] => Intent::SetAppearance { dark: true },
        ["appearance", "light"] => Intent::SetAppearance { dark: false },
        ["dock-size"] => Intent::GetDockSize,
        ["dock-size", p] => Intent::SetDockSize {
            pct: p.trim_end_matches('%').parse::<u32>().unwrap_or_else(|_| usage()),
        },
        ["dock-mode"] => Intent::GetDockMode,
        ["dock-mode", "auto"] => Intent::SetDockMode { mode: DockMode::AutoHide },
        ["dock-mode", "always"] => Intent::SetDockMode { mode: DockMode::Always },
        ["dock-reveal", "on"] => Intent::DockReveal { show: true },
        ["dock-reveal", "off"] => Intent::DockReveal { show: false },
        ["zoom"] => Intent::ToggleZoom,
        ["spans"] => Intent::ListSpanGroups,
        ["span-app", app, on] => Intent::SetAppSpans {
            app: app.to_string(),
            spans: match *on { "on" => true, "off" => false, _ => usage() },
        },
        ["span", rest @ ..] if !rest.is_empty() => {
            let (outs, gap, gap_mm) = match rest {
                [o @ .., "gap", g] => (o, g.parse().unwrap_or_else(|_| usage()), 0),
                [o @ .., "bezel", g] => (o, 0, g.parse().ok().filter(|&m| m > 0).unwrap_or_else(|| usage())),
                o => (o, 0, 0),
            };
            Intent::SetSpanGroup { outputs: outs.iter().map(|n| n.parse().unwrap_or_else(|_| usage())).collect(), gap, gap_mm }
        }
        ["pads"] => Intent::ListPads,
        ["status"] => Intent::ListStatusItems,
        ["status-pick", app, i] => Intent::StatusPick { app_id: app.to_string(), index: i.parse().unwrap_or_else(|_| usage()) },
        ["status-press", app, id] => Intent::StatusInput {
            app_id: app.to_string(),
            id: id.parse().unwrap_or_else(|_| usage()),
            value: forum_ctl::StatusValue::Pressed,
        },
        ["take-back"] => Intent::TakeBackPad { device_id: 0 },
        ["take-back", id] => Intent::TakeBackPad { device_id: id.parse().ok().filter(|&d| d != 0).unwrap_or_else(|| usage()) },
        ["app-menu"] => Intent::GetAppMenu,
        ["app-menu-pick", app, m, i] => Intent::PickAppMenu {
            app_id: app.to_string(),
            menu: m.parse().unwrap_or_else(|_| usage()),
            index: i.parse().unwrap_or_else(|_| usage()),
        },
        ["game-mode"] => Intent::GameMode { action: GameModeCommand::Toggle },
        ["game-mode", "on"] => Intent::GameMode { action: GameModeCommand::On },
        ["game-mode", "off"] => Intent::GameMode { action: GameModeCommand::Off },
        ["game-mode", "status"] => Intent::GameMode { action: GameModeCommand::Status },
        _ => usage(),
    };
    let sock = default_socket_path();
    match request(&sock, &intent) {
        Ok(Reply::Ack) => println!("ok"),
        Ok(Reply::Surfaces { surfaces, focus }) => {
            for s in surfaces {
                let mark = if s.surface_id == focus { '*' } else { ' ' };
                println!("{mark} {:>4} {:?} {} {}x{}+{}+{} min {}x{}pt", s.surface_id, s.role, s.owner_app,
                         s.rect.w, s.rect.h, s.rect.x, s.rect.y, s.min_size.0, s.min_size.1);
            }
        }
        Ok(Reply::DisplayModes { modes, current }) => {
            if modes.is_empty() { println!("no monitor connected"); }
            for (i, m) in modes.iter().enumerate() {
                let mark = if i as u32 == current { '*' } else { ' ' };
                let pref = if m.preferred { " (preferred)" } else { "" };
                println!("{mark} {}x{}@{:.2}{pref}", m.width, m.height, m.refresh_mhz as f64 / 1000.0);
            }
        }
        Ok(Reply::Outputs { outputs }) => {
            if outputs.is_empty() { println!("no monitor"); }
            for o in outputs {
                println!("output {} {}x{}@{:.2} at {},{} scale {:.3} (auto {:.3} x UI size {:.3}{}){} monitor {:016x}{}", o.output, o.rect.w, o.rect.h,
                         o.refresh_mhz as f64 / 1000.0, o.rect.x, o.rect.y,
                         o.scale_milli as f64 / 1000.0, o.auto_scale_milli as f64 / 1000.0, o.ui_size_milli as f64 / 1000.0,
                         if o.ui_size_set { ", set" } else { "" }, if o.internal { " laptop panel" } else { "" }, o.identity,
                         if o.present { "" } else { " (gone, place kept)" });
                if o.width_mm != 0 {
                    println!("  {}x{} mm", o.width_mm, o.height_mm);
                }
                if o.mirror_of != 0 {
                    println!("  mirrors monitor {:016x}", o.mirror_of);
                }
            }
        }
        Ok(Reply::SpanGroups { groups, spanning, no_span }) => {
            if groups.is_empty() { println!("no span groups"); }
            for g in groups {
                let ids: Vec<String> = g.members.iter().map(|m| format!("{m:016x}")).collect();
                if g.gap_mm != 0 {
                    println!("span {} bezel {} mm", ids.join(" "), g.gap_mm);
                } else {
                    println!("span {} gap {}", ids.join(" "), g.gap);
                }
            }
            if spanning != 0 { println!("window {spanning} spans"); }
            for a in no_span { println!("app {a} does not span"); }
        }
        Ok(Reply::Appearance { dark, text_size_milli }) => {
            println!("{} text {}%", if dark { "dark" } else { "light" }, text_size_milli / 10);
        }
        Ok(Reply::DockSize { pct }) => {
            println!("dock {pct}%");
        }
        Ok(Reply::DockMode { mode }) => {
            println!("dock {}", match mode { DockMode::AutoHide => "auto", DockMode::Always => "always" });
        }
        Ok(Reply::AppMenu { menu: None }) => {
            println!("none");
        }
        Ok(Reply::AppMenu { menu: Some(m) }) => {
            let titles: Vec<&str> = m.menus.iter().map(|s| s.title.as_str()).collect();
            println!("{} ({}): {}", m.app_name, m.app_id, titles.join(" "));
        }
        Ok(Reply::GameMode { active, manual, surface_id, output_id }) => {
            if active {
                let mode = if manual { "manual" } else { "auto" };
                println!("game-mode active ({mode}) surface {surface_id} output {output_id}");
            } else {
                println!("game-mode inactive");
            }
        }
        Ok(Reply::StatusItems { items }) => {
            if items.is_empty() { println!("no status items"); }
            for it in items {
                println!("{} {:?} {:?}", it.app_id, it.glyph, it.tooltip);
                match it.content {
                    forum_ctl::StatusContent::Menu(menu) => {
                        for (i, e) in menu.iter().enumerate() {
                            println!("  {i}: {e:?}");
                        }
                    }
                    forum_ctl::StatusContent::Drawn { width, height } => println!("  its own panel, {width}x{height}"),
                    forum_ctl::StatusContent::Panel(p) => {
                        println!("  panel {} px wide", p.width);
                        for n in &p.nodes {
                            println!("  {n:?}");
                        }
                    }
                }
            }
        }
        Ok(Reply::Pads { pads }) => {
            if pads.is_empty() { println!("no gamepads"); }
            for p in pads {
                let to = if p.pad.window_id == 0 { "no window".to_string() } else { format!("window {}", p.pad.window_id) };
                let held = if p.pad.held_by == 0 { String::new() } else { format!(", held by {} (window {})", p.held_by_app, p.pad.held_by) };
                println!("pad {} {:?} {:04x}:{:04x} -> {to}{held}", p.pad.device_id, p.pad.name, p.pad.vendor, p.pad.product);
            }
        }
        Ok(Reply::Err { message }) => { eprintln!("forum-ctl: {message}"); std::process::exit(1) }
        Err(e) => { eprintln!("forum-ctl: {}: {e}", sock.display()); std::process::exit(1) }
    }
}
