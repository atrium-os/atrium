//! The game a Run started, as the Level view follows it (docs/spec/ludus.md
//! §9.41): what of the open `level.toml`'s `[values]` it has not got yet,
//! and where its things are.
//!
//! The game is the person's own code and still a peer (`ludus::live` at its
//! end of the inspector's socket): what it tells is bounded and checked
//! here.

use std::collections::BTreeMap;

use ludus::prelude::{Quat, Transform, Vec3};
use ludus_edit::Which;
use ludus_level::{Level, MAX_NUMBER};
use pergola::inspect::{Place, Value};

/// The most values and things a game may say it has, and the longest name:
/// what a cooked level may hold.
const MAX_VALUES: usize = 1024;
const MAX_THINGS: usize = 65_536;
const MAX_NAME: usize = 64;

/// A running game.
pub struct Live {
    /// Its project's folder in `work`.
    pub project: String,
    /// The one of its levels it plays, by name, as [`crate::level`] has it.
    pub level: String,
    /// The version of the open `level.toml` it was last given values from.
    pub read: Option<u64>,
    /// Is the picture showing it?
    pub follows: bool,
    /// Its values, or what it was last given for them. One it kept its own
    /// for stays here as given: it would keep it again, and any other value
    /// is still sent, its own included.
    given: BTreeMap<String, Value>,
    things: Vec<Which>,
}

fn value(level: &ludus_level::Value) -> Value {
    match level.clone() {
        ludus_level::Value::Number(x) => Value::Number(x),
        ludus_level::Value::Flag(x) => Value::Flag(x),
        ludus_level::Value::Text(x) => Value::Text(x),
        ludus_level::Value::Numbers(x) => Value::Numbers(x),
    }
}

impl Live {
    /// A game of `project` that told of itself; `None` for one that says
    /// more than a game can.
    pub fn new(project: &str, level: String, values: Vec<(String, Value)>, things: Vec<String>) -> Option<Self> {
        let long = |name: &String| name.len() > MAX_NAME;
        if long(&level) || values.len() > MAX_VALUES || things.len() > MAX_THINGS || things.iter().any(long) || values.iter().any(|(name, _)| long(name)) {
            return None;
        }
        let mut before: BTreeMap<String, u32> = BTreeMap::new();
        let things = things
            .into_iter()
            .map(|name| {
                let nth = before.entry(name.clone()).or_default();
                *nth += 1;
                (name, *nth - 1)
            })
            .collect();
        // A Run of the workspace's own folder calls it a dot.
        let project = if project == "." { "" } else { project.trim_matches('/') };
        Some(Self { project: project.into(), level, read: None, follows: false, given: values.into_iter().collect(), things })
    }

    /// The values `level` has otherwise than the game, which counts them as
    /// given. One the game was never given a value for is tried once too,
    /// for its answer to be shown; one that is gone from the level stays
    /// what it was.
    pub fn give(&mut self, level: &Level) -> Vec<(String, Value)> {
        let new: Vec<_> = level
            .values
            .iter()
            .map(|(name, is)| (name.clone(), value(is)))
            .filter(|(name, is)| self.given.get(name) != Some(is))
            .collect();
        self.given.extend(new.iter().cloned());
        new
    }

    /// Where the game says its things are, for the picture. One that is no
    /// place in a level is left out.
    pub fn places(&self, told: &[Place]) -> Vec<(Which, Transform)> {
        let within = |x: &f32| x.is_finite() && x.abs() <= MAX_NUMBER;
        told.iter()
            .filter_map(|place| {
                let which = self.things.get(usize::try_from(place.thing).ok()?)?;
                let turn = Quat::from_array(place.turn);
                let whole = place.at.iter().chain(&place.size).all(within) && turn.is_finite() && (turn.length() - 1.0).abs() < 0.01;
                let at = Transform { translation: Vec3::from(place.at), rotation: turn, scale: Vec3::from(place.size) };
                whole.then(|| (which.clone(), at))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(values: &str) -> Level {
        Level::parse(&format!("format = 1\n[values]\n{values}\n")).unwrap()
    }

    #[test]
    fn a_game_is_given_what_changed_and_each_change_once() {
        let mut live = Live::new("game", String::new(), vec![("push".into(), Value::Number(2.0)), ("title".into(), Value::Text("a".into()))], vec![]).unwrap();
        assert_eq!(live.give(&level("push = 2\ntitle = \"a\"")), []);
        assert_eq!(live.give(&level("push = 3\ntitle = \"a\"")), [("push".to_string(), Value::Number(3.0))]);
        assert_eq!(live.give(&level("push = 3\ntitle = \"a\"")), []);
        assert_eq!(live.give(&level("push = 2")), [("push".to_string(), Value::Number(2.0))], "undone, it goes back");
        assert_eq!(live.give(&level("push = 2\nwind = [1, 2]")), [("wind".to_string(), Value::Numbers(vec![1.0, 2.0]))]);
        assert_eq!(live.give(&level("push = 2\nwind = [1, 2]")), []);
    }

    #[test]
    fn a_value_the_game_kept_its_own_for_is_not_given_again_and_any_other_is() {
        let mut live = Live::new("game", String::new(), vec![("push".into(), Value::Number(2.0))], vec![]).unwrap();
        let text = [("push".to_string(), Value::Text("a".into()))];
        let number = |x| [("push".to_string(), Value::Number(x))];
        assert_eq!(live.give(&level("push = \"a\"")), text, "which it answers that it keeps 2");
        assert_eq!(live.give(&level("push = \"a\" # typing on")), []);
        assert_eq!(live.give(&level("push = 2")), number(2.0), "the one it has");
        assert_eq!(live.give(&level("push = \"a\"")), text, "said again when it is tried again");
        assert_eq!(live.give(&level("push = 3")), number(3.0));
    }

    #[test]
    fn what_a_game_tells_is_checked() {
        let live = Live::new("game", String::new(), vec![], vec!["ball".into(), "crate".into(), "crate".into()]).unwrap();
        let place = |thing, at, turn| Place { thing, at, turn, size: [1.0; 3] };
        let good = [0.0, 0.0, 0.0, 1.0];
        let told = [
            place(2, [1.0, 2.0, 3.0], good),
            place(3, [1.0; 3], good),
            place(0, [f32::NAN, 0.0, 0.0], good),
            place(0, [1e9, 0.0, 0.0], good),
            place(0, [0.0; 3], [0.0; 4]),
            place(1, [4.0; 3], good),
        ];
        let places = live.places(&told);
        assert_eq!(places.iter().map(|(which, at)| (which.clone(), at.translation.x)).collect::<Vec<_>>(), [(("crate".into(), 1), 1.0), (("crate".into(), 0), 4.0)]);
        assert_eq!((live.project.as_str(), Live::new(".", String::new(), vec![], vec![]).unwrap().project.as_str()), ("game", ""));
        assert!(Live::new("game", String::new(), vec![], vec!["x".repeat(MAX_NAME + 1)]).is_none());
        assert!(Live::new("game", String::new(), vec![(String::new(), Value::Flag(true)); MAX_VALUES + 1], vec![]).is_none());
    }
}
