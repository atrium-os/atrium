//! {{title}}, made by `cargo atrium new` (template: game). The engine opens
//! the window, starts the level and runs the clock; what the game does is
//! in rules.rs.

mod rules;

use std::process::ExitCode;

use ludus::play::{play, Settings};

fn main() -> ExitCode {
    match play(&Settings { title: "{{title}}", ..Settings::default() }, rules::rules) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{{name}}: {e}");
            ExitCode::FAILURE
        }
    }
}
