//! What the level gives the game's code by name (`[values]` of a
//! `level.toml`): speeds, times, a title, a place to start.

use std::collections::BTreeMap;

use bevy_ecs::prelude::Resource;
use ludus_scene::index::Setting;

/// The level's values. A game reads one by its name and what it takes it
/// for; one that is not there, or is something else, is an error that says
/// so, never a number made up in its place.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct Values(BTreeMap<String, Setting>);

impl Values {
    pub(crate) fn new(settings: &[(String, Setting)]) -> Self {
        Self(settings.iter().cloned().collect())
    }

    /// Whether the level has a value of that name, for a game that does
    /// without.
    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
    pub fn number(&self, name: &str) -> Result<f64, String> {
        match self.get(name)? {
            Setting::Number(x) => Ok(*x),
            other => Err(not(name, "a number", other)),
        }
    }
    pub fn flag(&self, name: &str) -> Result<bool, String> {
        match self.get(name)? {
            Setting::Flag(x) => Ok(*x),
            other => Err(not(name, "true or false", other)),
        }
    }
    pub fn text(&self, name: &str) -> Result<&str, String> {
        match self.get(name)? {
            Setting::Text(x) => Ok(x),
            other => Err(not(name, "text", other)),
        }
    }
    /// So many numbers: `[x, y, z]` for a place.
    pub fn numbers<const N: usize>(&self, name: &str) -> Result<[f64; N], String> {
        match self.get(name)? {
            Setting::Numbers(x) => {
                x.as_slice().try_into().map_err(|_| format!("the level's value \"{name}\" is {} numbers, not {N}", x.len()))
            }
            other => Err(not(name, &format!("{N} numbers"), other)),
        }
    }

    fn get(&self, name: &str) -> Result<&Setting, String> {
        self.0.get(name).ok_or_else(|| format!("the level has no value \"{name}\""))
    }
}

fn not(name: &str, wanted: &str, is: &Setting) -> String {
    let is = match is {
        Setting::Number(_) => "a number",
        Setting::Flag(_) => "true or false",
        Setting::Text(_) => "text",
        Setting::Numbers(_) => "a row of numbers",
    };
    format!("the level's value \"{name}\" is {is}, not {wanted}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_read_as_what_it_is_and_as_nothing_else() {
        let values = Values::new(&[
            ("night".into(), Setting::Flag(true)),
            ("push".into(), Setting::Number(6.5)),
            ("start".into(), Setting::Numbers(vec![0.0, 3.0, 1.0])),
            ("title".into(), Setting::Text("The yard".into())),
        ]);
        assert_eq!(values.number("push"), Ok(6.5));
        assert_eq!(values.flag("night"), Ok(true));
        assert_eq!(values.text("title"), Ok("The yard"));
        assert_eq!(values.numbers("start"), Ok([0.0, 3.0, 1.0]));
        assert!(values.has("push") && !values.has("pull"));
        assert_eq!(values.number("pull").unwrap_err(), "the level has no value \"pull\"");
        assert_eq!(values.number("title").unwrap_err(), "the level's value \"title\" is text, not a number");
        assert_eq!(values.flag("push").unwrap_err(), "the level's value \"push\" is a number, not true or false");
        assert_eq!(values.text("night").unwrap_err(), "the level's value \"night\" is true or false, not text");
        assert_eq!(values.numbers::<2>("start").unwrap_err(), "the level's value \"start\" is 3 numbers, not 2");
        assert_eq!(values.numbers::<2>("push").unwrap_err(), "the level's value \"push\" is a number, not 2 numbers");
    }
}
