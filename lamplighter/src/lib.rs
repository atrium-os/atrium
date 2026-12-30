//! What Lamplighter does (docs/spec/ludus.md §9.47): `rules`, given a game
//! whose level is open, makes it this one.

mod figure;
mod rules;
mod sounds;

pub use rules::{rules, Course, State};
