//! A game followed by the editor that started it (docs/spec/ludus.md
//! §9.41): a value of the level that changes there changes here, and the
//! editor is told where things are.
//!
//! The editor's end is the socket portcullisd puts at a dev app's
//! `ATRIUM_INSPECT_FD` for a Run from Artifex (`atrium-inspect`), and only
//! a dev build looks for it: a released game has no such door. The editor
//! is a peer: what it sends is bounded, a value must be of the kind the
//! level's own is, and a broken frame ends the link and not the game.

use std::time::{Duration, Instant};

use atrium_inspect::{Ask, Link, Place, Tell, Value, MAX_FRAME};
use bevy_ecs::prelude::*;
use bevy_transform::components::Transform;
use ludus_scene::index::{self, Setting};

use crate::{Drawn, Game, Levels, Rig, Values};

/// Between two tellings of where things are.
const PACE: Duration = Duration::from_millis(33);
/// How long a game waits for its editor to say which level it begins with.
/// One that shows a level says so before anything else.
const FIRST: Duration = Duration::from_millis(500);

// Everything a level can hold goes in one frame, however long its names: a
// place is 40 bytes of numbers and at most 5 that say whose, a value at
// most its text and a few bytes, and a length at most 5.
const _: () = {
    let things = index::MAX_ENTRIES as usize;
    assert!(things * (40 + 5) + 16 <= MAX_FRAME);
    assert!(things * (index::MAX_NAME + 5) + index::MAX_SETTINGS * (index::MAX_NAME + index::MAX_TEXT + 16) + 16 <= MAX_FRAME);
};

/// The game's side of the link.
pub struct Live {
    link: Link,
    /// The level's named things, in the order they were told in.
    things: Vec<Entity>,
    /// Where each was when last told, while the editor follows.
    told: Option<Vec<Option<Transform>>>,
    due: Instant,
}

fn value(setting: &Setting) -> Value {
    match setting.clone() {
        Setting::Number(x) => Value::Number(x),
        Setting::Flag(x) => Value::Flag(x),
        Setting::Text(x) => Value::Text(x),
        Setting::Numbers(x) => Value::Numbers(x),
    }
}

fn setting(value: Value) -> Setting {
    match value {
        Value::Number(x) => Setting::Number(x),
        Value::Flag(x) => Setting::Flag(x),
        Value::Text(x) => Setting::Text(x),
        Value::Numbers(x) => Setting::Numbers(x),
    }
}

impl Live {
    /// The link to the editor that started this program, if one did and
    /// this is a dev build.
    pub fn link() -> Option<Link> {
        if cfg!(debug_assertions) { Link::from_env() } else { None }
    }

    /// The name of the level the editor behind `link` would have the game
    /// begin with, if it says one. Nothing else it says so early means
    /// anything to a game that has no level open.
    pub fn first(link: &mut Link) -> Option<String> {
        let until = Instant::now() + FIRST;
        loop {
            // One that is gone is noticed again once the game plays.
            let asked = link.poll().ok()?.into_iter().find_map(|ask| if let Ask::Level(name) = ask { Some(name) } else { None });
            if asked.is_some() || Instant::now() >= until {
                return asked;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Tell the editor behind `link` of the level just opened, before the
    /// game adds things of its own.
    pub fn over(mut link: Link, game: &mut Game) -> Self {
        let world = game.app.world_mut();
        let mut named = world.query_filtered::<(Entity, &Name), Or<(With<Drawn>, With<Rig>)>>();
        let mut things: Vec<(Entity, String)> = named.iter(world).map(|(entity, name)| (entity, name.as_str().to_owned())).collect();
        // The order they were made in, which is the level's.
        things.sort_by_key(|(entity, _)| *entity);
        let (things, names) = things.into_iter().unzip();
        let values = game.values().all().map(|(name, is)| (name.clone(), value(is))).collect();
        let level = game.app.world().resource::<Levels>().name().to_owned();
        link.send(&Tell::Game { level, values, things: names });
        Self { link, things, told: None, due: Instant::now() }
    }

    /// The link again, for the next level.
    pub fn into_link(self) -> Link {
        self.link
    }

    /// Take what the editor asked for since the last frame, without
    /// waiting. Call it before each frame: the systems of that frame read
    /// the new values. `Err` once the editor is gone or broke the wire.
    pub fn hear(&mut self, game: &mut Game) -> Result<(), String> {
        for ask in self.link.poll()? {
            match ask {
                Ask::Value { name, value } => {
                    let given = game.app.world_mut().resource_mut::<Values>().give(&name, setting(value));
                    if let Err(why) = given {
                        self.link.send(&Tell::Kept { name, why });
                    }
                }
                Ask::Follow(on) => {
                    self.told = on.then(|| vec![None; self.things.len()]);
                    self.due = Instant::now();
                }
                Ask::Level(name) => {
                    let mut levels = game.app.world_mut().resource_mut::<Levels>();
                    match levels.named(&name) {
                        Some(at) if at == levels.open() => {}
                        // One that is on its way comes first.
                        Some(at) => drop(levels.go(at)),
                        None => self.link.send(&Tell::Kept { name: "level".into(), why: "the one on show is newer than this Run".into() }),
                    }
                }
                // Of an app's own nodes, which a game has none of.
                Ask::Tree | Ask::Pick(_) | Ask::Highlight(_) | Ask::Bounds(_) => {}
            }
        }
        Ok(())
    }

    /// Tell a following editor what moved. An editor that has not taken
    /// the last telling is told later, of where things are then.
    pub fn tell(&mut self, game: &mut Game) {
        let Some(told) = &mut self.told else { return };
        let now = Instant::now();
        if now < self.due || self.link.waiting() != 0 {
            return;
        }
        self.due = now + PACE;
        let world = game.app.world();
        let mut places = Vec::new();
        for ((thing, entity), told) in (0u32..).zip(&self.things).zip(told) {
            let Some(is) = world.get::<Transform>(*entity) else { continue };
            if told.as_ref() != Some(is) {
                *told = Some(*is);
                places.push(Place { thing, at: is.translation.into(), turn: is.rotation.into(), size: is.scale.into() });
            }
        }
        if !places.is_empty() {
            self.link.send(&Tell::Places(places));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn an_editor_says_where_the_game_begins_or_is_not_waited_for() {
        let pair = || {
            let (ours, theirs) = UnixStream::pair().unwrap();
            (ours, Link::new(theirs).unwrap())
        };
        // Said late, and after something that means nothing yet.
        let (mut editor, mut link) = pair();
        let saying = std::thread::spawn(move || {
            editor.write_all(&atrium_inspect::encode(&Ask::Tree).unwrap()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            editor.write_all(&atrium_inspect::encode(&Ask::Level("2-marsh".into())).unwrap()).unwrap();
            editor
        });
        assert_eq!(Live::first(&mut link).as_deref(), Some("2-marsh"));
        drop(saying.join().unwrap());
        // Gone, it is not waited for; silent, not for long.
        let since = Instant::now();
        assert_eq!(Live::first(&mut link), None);
        assert!(since.elapsed() < FIRST);
        let (_editor, mut link) = pair();
        assert_eq!(Live::first(&mut link), None);
        assert!(since.elapsed() < FIRST * 4);
    }
}
