//! Lamplighter: light the island's five lanterns and go home through the
//! gate, against the clock. The engine opens the window, starts the level
//! and runs the clock; what the game does is in rules.rs.

use std::process::ExitCode;

use ludus::play::{play, Settings};
use ludus::save::Saves;

fn main() -> ExitCode {
    let settings = Settings { title: "Lamplighter", line: true, sound: true, ..Settings::default() };
    match play(&settings, |game| lamplighter::rules(game, Saves::of_this_game())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("lamplighter: {e}");
            ExitCode::FAILURE
        }
    }
}
