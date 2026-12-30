//! A game's levels, one after another in the same window
//! (docs/spec/ludus.md §9.51).
//!
//! The first is the project's `level.toml`; the further ones are its
//! `levels/NAME.toml`, in the order of their names. Each is a [`Game`] of
//! its own, begun from nothing: a system asks for another with
//! [`Levels::go`], [`crate::play::play`] opens that one behind the one on
//! show, calls the game's rules for it and then lets go of the old. What is
//! to outlast a level is kept in a save, or carried ([`Levels::carry`]).
//!
//! [`Game`]: crate::Game

use std::any::Any;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bevy_ecs::prelude::Resource;
use ludus_scene::index::Setting;

use crate::Index;

/// Where in a game's bundle its first level is: `ludus-cook`'s
/// `scene.ludus` and `assets/`, as `cargo atrium` puts them there.
pub const FIRST: &str = "assets/level";
/// Where the further ones are, in the first's folder.
const MORE: &str = "more";
/// The most levels a game has.
pub const MOST: usize = 32;
/// The value a level says its title with.
const TITLE: &str = "title";
/// The longest title that is shown, in characters.
const LONGEST: usize = 28;
/// How long after a level that did not open none is asked for: a game that
/// asks in every step would have the system start one after the other.
const PAUSE: Duration = Duration::from_secs(5);
/// The largest scene index a game reads.
const MAX_INDEX: u64 = 16 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
struct One {
    name: String,
    title: String,
    dir: PathBuf,
}

/// The game's levels, which of them is open, and which is asked for.
#[derive(Resource)]
pub struct Levels {
    all: Vec<One>,
    open: usize,
    asked: Option<usize>,
    carried: Option<Box<dyn Any + Send + Sync>>,
    /// When one did not open.
    refused: Option<Instant>,
}

impl Default for Levels {
    /// The one level of a game that was opened by itself.
    fn default() -> Self {
        let one = One { name: String::new(), title: "Level 1".into(), dir: PathBuf::new() };
        Self { all: vec![one], open: 0, asked: None, carried: None, refused: None }
    }
}

/// The scene index of the cooked level in `dir`.
pub(crate) fn index(dir: &Path) -> Result<Index, String> {
    let path = dir.join("scene.ludus");
    let say = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut bytes = Vec::new();
    let file = std::fs::File::open(&path).map_err(|e| say(&e))?;
    file.take(MAX_INDEX + 1).read_to_end(&mut bytes).map_err(|e| say(&e))?;
    if bytes.len() as u64 > MAX_INDEX {
        return Err(say(&"too large"));
    }
    Index::decode(&bytes).map_err(|e| say(&e))
}

impl Levels {
    /// The levels cooked into `first`, a bundle's [`FIRST`], with the first
    /// of them open. Every one is read, so that a game with a broken level
    /// says so before it is played and not in the middle.
    pub fn read(first: &Path) -> Result<Self, String> {
        let more = first.join(MORE);
        let mut dirs = vec![(String::new(), first.to_path_buf())];
        match std::fs::read_dir(&more) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", more.display())),
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|e| format!("{}: {e}", more.display()))?;
                    let name = entry.file_name().into_string().map_err(|_| format!("{}: a level has no name", more.display()))?;
                    dirs.push((name, entry.path()));
                    if dirs.len() > MOST {
                        return Err(format!("{}: more than {MOST} levels", first.display()));
                    }
                }
            }
        }
        // The first has no name, so it stays the first.
        dirs.sort();
        let mut all = Vec::new();
        for (n, (name, dir)) in dirs.into_iter().enumerate() {
            let index = index(&dir)?;
            let titled = index.settings.iter().find(|(name, _)| name == TITLE);
            let title = match titled {
                Some((_, Setting::Text(title))) => title.chars().filter(|c| !c.is_control()).take(LONGEST).collect(),
                _ => format!("Level {}", n + 1),
            };
            all.push(One { name, title, dir });
        }
        Ok(Self { all, ..Self::default() })
    }

    /// How many there are: at least one.
    pub fn count(&self) -> usize {
        self.all.len()
    }
    /// Which is open, from nought.
    pub fn open(&self) -> usize {
        self.open
    }
    /// The name of the open one: its file's, without `.toml`, and nothing
    /// for the first. A save for each level has it in its own name.
    pub fn name(&self) -> &str {
        self.all.get(self.open).map_or("", |one| &one.name)
    }
    /// What the open one is called: the value `title` of its text, or
    /// "Level" and its number.
    pub fn title(&self) -> &str {
        self.title_of(self.open)
    }
    /// What level `at` is called.
    pub fn title_of(&self, at: usize) -> &str {
        self.all.get(at).map_or("", |one| &one.title)
    }
    pub(crate) fn titles(&self) -> Vec<String> {
        self.all.iter().map(|one| one.title.clone()).collect()
    }
    /// Which of them has that name.
    pub(crate) fn named(&self, name: &str) -> Option<usize> {
        self.all.iter().position(|one| one.name == name)
    }
    /// The one after the open one, if that is not the last.
    pub fn after(&self) -> Option<usize> {
        Some(self.open + 1).filter(|next| *next < self.all.len())
    }

    /// Ask for level `to`, which may be the open one again. The game goes
    /// on as it is until that is ready, a second or so. False, and nothing
    /// is asked, if there is none, one is asked for already, or one did not
    /// open a moment ago: then the game goes on in the level it is in.
    pub fn go(&mut self, to: usize) -> bool {
        let rests = self.refused.is_some_and(|at| at.elapsed() < PAUSE);
        let may = !rests && self.asked.is_none() && to < self.all.len();
        if may {
            self.asked = Some(to);
        }
        may
    }
    /// The one asked for, until it is open.
    pub fn asked(&self) -> Option<usize> {
        self.asked
    }

    /// Give the next level something: a score, what the player holds.
    pub fn carry<T: Any + Send + Sync>(&mut self, what: T) {
        self.carried = Some(Box::new(what));
    }
    /// What the level before this one gave, once, if it was a `T`.
    pub fn carried<T: Any + Send + Sync>(&mut self) -> Option<T> {
        let what = self.carried.take()?;
        match what.downcast() {
            Ok(what) => Some(*what),
            Err(other) => {
                self.carried = Some(other);
                None
            }
        }
    }

    /// Where the level `at` is.
    pub(crate) fn dir(&self, at: usize) -> Option<&Path> {
        self.all.get(at).map(|one| one.dir.as_path())
    }
    /// These levels for a game with level `at` open, and what was carried.
    pub fn at(self, at: usize) -> Self {
        Self { open: at.min(self.all.len().saturating_sub(1)), asked: None, refused: None, ..self }
    }
    /// The same for the next level's game, while this one stays.
    pub(crate) fn next(&mut self, at: usize) -> Self {
        Self { all: self.all.clone(), carried: self.carried.take(), ..Self::default() }.at(at)
    }
    /// The one asked for did not open.
    pub(crate) fn refuse(&mut self) {
        (self.asked, self.refused) = (None, Some(Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cooked(dir: &Path, title: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        let settings = title.map(|title| (TITLE.to_owned(), Setting::Text(title.into())));
        let index = Index { settings: settings.into_iter().collect(), ..Index::default() };
        std::fs::write(dir.join("scene.ludus"), index.encode().unwrap()).unwrap();
    }

    #[test]
    fn levels_are_in_the_order_of_their_names_and_a_broken_one_is_said_at_once() {
        let dir = std::env::temp_dir().join(format!("ludus-levels-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        cooked(&dir, None);
        assert_eq!(Levels::read(&dir).unwrap().titles(), ["Level 1"]);
        cooked(&dir.join("more/3-top"), None);
        cooked(&dir.join("more/2-marsh"), Some("The marsh"));
        let mut levels = Levels::read(&dir).unwrap();
        assert_eq!(levels.titles(), ["Level 1", "The marsh", "Level 3"]);
        assert_eq!((levels.open(), levels.name(), levels.after()), (0, "", Some(1)));
        assert_eq!(["", "3-top", "2-marsh", "The marsh"].map(|name| levels.named(name)), [Some(0), Some(2), Some(1), None]);

        // One is asked for at a time, and only one there is.
        assert!(!levels.go(3) && levels.asked().is_none());
        assert!(levels.go(2) && !levels.go(1));
        levels.carry(7u32);
        let to = levels.asked().unwrap();
        let mut old = levels;
        let mut levels = old.next(to);
        assert_eq!((levels.name(), levels.title(), levels.after(), levels.asked()), ("3-top", "Level 3", None, None));
        assert_eq!(levels.dir(2), Some(&*dir.join("more/3-top")));
        // What was carried is taken once, by who knows what it is.
        assert_eq!((levels.carried::<String>(), levels.carried::<u32>(), levels.carried::<u32>()), (None, Some(7), None));

        // It did not open: the old one stays, and may ask again in a while.
        old.refuse();
        assert_eq!((old.open(), old.asked(), old.go(2)), (0, None, false));
        old.refused = Instant::now().checked_sub(PAUSE);
        assert!(old.go(2));

        std::fs::write(dir.join("more/3-top/scene.ludus"), b"not a scene").unwrap();
        assert!(Levels::read(&dir).err().unwrap().contains("3-top/scene.ludus"));
        std::fs::remove_dir_all(dir.join("more")).unwrap();
        std::fs::remove_file(dir.join("scene.ludus")).unwrap();
        assert!(Levels::read(&dir).err().unwrap().contains("scene.ludus"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
