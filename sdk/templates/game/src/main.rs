//! {{title}}, made by `cargo atrium new` (template: game). The engine opens
//! the window, starts the level and runs the clock; what the game does is
//! in rules.rs.

mod rules;

use std::process::ExitCode;

use ludus::menu::Menu;
use ludus::play::{play, Settings};
use ludus::prelude::Button;

/// The title page's own line, and what the player may choose keys for.
const MENU: Menu = Menu {
    about: "Roll the ball. Mind the edge.",
    actions: &[
        (Button::UP, "Roll away"),
        (Button::DOWN, "Roll back"),
        (Button::LEFT, "Roll left"),
        (Button::RIGHT, "Roll right"),
        (Button::AGAIN, "Start again"),
    ],
};

fn main() -> ExitCode {
    match play(&Settings { title: "{{title}}", menu: Some(MENU), ..Settings::default() }, rules::rules) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{{name}}: {e}");
            ExitCode::FAILURE
        }
    }
}
