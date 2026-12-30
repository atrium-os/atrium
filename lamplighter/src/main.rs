//! Lamplighter: light the island's five lanterns and go home through the
//! gate, against the clock. The engine opens the window, starts the level
//! and runs the clock; what the game does is in rules.rs.

use std::process::ExitCode;

use ludus::menu::Menu;
use ludus::play::{play, Settings};
use ludus::prelude::Button;
use ludus::save::Saves;

const MENU: Menu = Menu {
    about: "Light the five lanterns and go home through the gate.",
    actions: &[
        (Button::UP, "Walk on"),
        (Button::DOWN, "Walk back"),
        (Button::LEFT, "Walk left"),
        (Button::RIGHT, "Walk right"),
        (Button::ACTION, "Jump"),
        (Button::AGAIN, "Start again"),
    ],
};

fn main() -> ExitCode {
    let settings = Settings { title: "Lamplighter", line: true, sound: true, menu: Some(MENU), ..Settings::default() };
    match play(&settings, |game| lamplighter::rules(game, Saves::of_this_game())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lamplighter: {e}");
            ExitCode::FAILURE
        }
    }
}
