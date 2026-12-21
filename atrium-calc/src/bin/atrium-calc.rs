//! atrium-calc: Calculator (docs/spec/calculator.md).
//!
//! A window and nothing else: no files, no network, no workers. The same
//! engine is the `calc` command.
//!
//!   atrium-calc [--dark] [--scientific|--programmer]

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use atrium_calc::session::Mode;
use atrium_calc::ui::{Action, CalcView};
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};

const TICK: Duration = Duration::from_millis(16);
const W: u32 = 720;
const H: u32 = 520;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-calc: {msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dark = args.iter().any(|a| a == "--dark");
    let mut window = Window::open(&WindowDesc::new("Calculator", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let dirty = Arc::new(AtomicBool::new(true));
    let view = CalcView::new((window.width, window.height), dirty.clone());
    if args.iter().any(|a| a == "--scientific") {
        view.act(Action::Mode(Mode::Scientific));
    } else if args.iter().any(|a| a == "--programmer") {
        view.act(Action::Mode(Mode::Programmer));
    }
    let mut app = App::new_with_flag(view.clone(), dirty);
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    loop {
        let keys = view.clone();
        match window.step_with(&mut app, Some(TICK), |ev| pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev))) {
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        if view.size.get() != (window.width, window.height) {
            view.size.set((window.width, window.height));
        }
        view.settle();
    }
}
