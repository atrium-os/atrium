//! What a game has around its play: a title page, a pause, how loud it is
//! and which keys do what (docs/spec/ludus.md §9.49).
//!
//! The menu is the game window's own 2D, over the scene, which goes on
//! filling the window. Nothing here talks to a window: [`Front`] is told
//! what the player did and says what is to be seen.

use std::io;

use bevy_ecs::prelude::Resource;
use bevy_math::Vec2;
use pergola_gamepad::Button as PadButton;

use crate::save::Saves;
use crate::Button;

/// The most things a game may let its player choose keys for.
pub const MAX_ACTIONS: usize = 10;
/// The longest name on a page, in characters.
const MAX_NAME: usize = 28;
/// The loudest a player may choose, in steps from silence.
pub const LOUDEST: u8 = 10;
/// The save the player's choices are kept in.
const SAVE: &str = "settings";
/// The first byte of that save.
const VERSION: u8 = 1;
/// The save of how far the player came: a version, how many levels they may
/// open, and which they played last.
const REACHED: &str = "levels";

const ESCAPE: u16 = 0x29;
const ENTER: u16 = 0x28;
const SPACE: u16 = 0x2c;

/// A key by its USB HID usage, or a pad's button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressed {
    Key(u16),
    Pad(PadButton),
}

/// A game's menu.
#[derive(Clone, Copy, Debug, Default)]
pub struct Menu<'a> {
    /// A line under the title.
    pub about: &'a str,
    /// What the player may choose keys for, by the words the game has for
    /// it: at most [`MAX_ACTIONS`]. With [`Button::AGAIN`] among them the
    /// pause offers to start again.
    pub actions: &'a [(Button, &'a str)],
}

/// The keys a player can choose, and what each is called.
fn key_name(usage: u16) -> Option<String> {
    Some(match usage {
        // The letters lie together, and so do the digits, with 0 last.
        0x04..=0x1d => char::from(b'A' + u8::try_from(usage - 0x04).ok()?).to_string(),
        0x1e..=0x26 => (usage - 0x1d).to_string(),
        0x27 => "0".into(),
        ENTER => "Enter".into(),
        0x2a => "Backspace".into(),
        0x2b => "Tab".into(),
        SPACE => "Space".into(),
        0x2d => "-".into(),
        0x2e => "=".into(),
        0x2f => "[".into(),
        0x30 => "]".into(),
        0x33 => ";".into(),
        0x34 => "'".into(),
        0x36 => ",".into(),
        0x37 => ".".into(),
        0x38 => "/".into(),
        0x4f => "Right".into(),
        0x50 => "Left".into(),
        0x51 => "Down".into(),
        0x52 => "Up".into(),
        0xe0 | 0xe4 => "Ctrl".into(),
        0xe1 | 0xe5 => "Shift".into(),
        0xe2 | 0xe6 => "Alt".into(),
        _ => return None,
    })
}

/// The pad's buttons a player can choose, their number in the save, and
/// what each is called. Start opens the menu and Guide is the system's.
const PAD: [(PadButton, u8, &str); 15] = [
    (PadButton::South, 1, "A"),
    (PadButton::East, 2, "B"),
    (PadButton::West, 3, "X"),
    (PadButton::North, 4, "Y"),
    (PadButton::LeftShoulder, 5, "LB"),
    (PadButton::RightShoulder, 6, "RB"),
    (PadButton::LeftTrigger, 7, "LT"),
    (PadButton::RightTrigger, 8, "RT"),
    (PadButton::Back, 9, "View"),
    (PadButton::LeftStick, 10, "LS"),
    (PadButton::RightStick, 11, "RS"),
    (PadButton::DpadUp, 12, "Pad up"),
    (PadButton::DpadDown, 13, "Pad down"),
    (PadButton::DpadLeft, 14, "Pad left"),
    (PadButton::DpadRight, 15, "Pad right"),
];

/// Which keys and which of a pad's buttons do what. A system reads it to
/// tell the player what to press.
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct Controls {
    keys: Vec<(u16, Button)>,
    pad: Vec<(PadButton, Button)>,
}

impl Default for Controls {
    /// The arrow keys and W A S D or a pad's cross for the four directions,
    /// space or a pad's lower button for the action, and R or a pad's Start
    /// to start again.
    fn default() -> Self {
        Self {
            keys: vec![
                (0x50, Button::LEFT),
                (0x04, Button::LEFT),
                (0x4f, Button::RIGHT),
                (0x07, Button::RIGHT),
                (0x52, Button::UP),
                (0x1a, Button::UP),
                (0x51, Button::DOWN),
                (0x16, Button::DOWN),
                (SPACE, Button::ACTION),
                (0x15, Button::AGAIN),
            ],
            pad: vec![
                (PadButton::DpadLeft, Button::LEFT),
                (PadButton::DpadRight, Button::RIGHT),
                (PadButton::DpadUp, Button::UP),
                (PadButton::DpadDown, Button::DOWN),
                (PadButton::South, Button::ACTION),
                (PadButton::Start, Button::AGAIN),
            ],
        }
    }
}

/// Have `now` do `button` and nothing else do it. What `now` did before is
/// done by what did `button`, if nothing else does it.
fn swap<T: Copy + PartialEq>(all: &mut Vec<(T, Button)>, button: Button, now: T) {
    let was = all.iter().find(|(_, does)| *does == button).map(|(with, _)| *with);
    let robbed = all.iter().find(|(with, does)| *with == now && *does != button).map(|(_, does)| *does);
    all.retain(|(with, does)| *with != now && *does != button);
    all.push((now, button));
    if let (Some(robbed), Some(was)) = (robbed, was) {
        if !all.iter().any(|(_, does)| *does == robbed) {
            all.push((was, robbed));
        }
    }
}

impl Controls {
    /// As [`Controls::default`], for a game with a menu: a pad's Start is
    /// the menu's, and its View starts again.
    fn beside_a_menu() -> Self {
        let mut controls = Self::default();
        for (pad, _) in &mut controls.pad {
            if *pad == PadButton::Start {
                *pad = PadButton::Back;
            }
        }
        controls
    }

    /// What a key or a pad's button does.
    pub fn does(&self, pressed: Pressed) -> Option<Button> {
        match pressed {
            Pressed::Key(usage) => self.keys.iter().find(|(key, _)| *key == usage).map(|(_, does)| *does),
            Pressed::Pad(button) => self.pad.iter().find(|(pad, _)| *pad == button).map(|(_, does)| *does),
        }
    }

    /// What the key is called that does `button`: the first, if several do.
    pub fn key(&self, button: Button) -> String {
        let key = self.keys.iter().find(|(_, does)| *does == button);
        key.and_then(|(key, _)| key_name(*key)).unwrap_or_default()
    }
    fn pad(&self, button: Button) -> &'static str {
        let on = self.pad.iter().find(|(_, does)| *does == button).map(|(pad, _)| *pad);
        PAD.iter().find(|(pad, ..)| Some(*pad) == on).map_or("", |(_, _, name)| name)
    }

    /// Have `with` do `button`. False for what a player cannot choose.
    fn choose(&mut self, button: Button, with: Pressed) -> bool {
        match with {
            Pressed::Key(usage) if usage != ESCAPE && key_name(usage).is_some() => swap(&mut self.keys, button, usage),
            Pressed::Pad(pad) if PAD.iter().any(|(known, ..)| *known == pad) => swap(&mut self.pad, button, pad),
            _ => return false,
        }
        true
    }
}

/// What the player chose, as it is kept between plays.
#[derive(Clone, Debug, PartialEq)]
struct Choices {
    loud: u8,
    controls: Controls,
}

impl Choices {
    fn new() -> Self {
        Self { loud: 7, controls: Controls::beside_a_menu() }
    }

    /// The version, how loud, how many keys, each key's usage and button,
    /// then each pad button's number and its button; all little-endian.
    fn encode(&self) -> Vec<u8> {
        let mut out = vec![VERSION, self.loud];
        out.extend(u8::try_from(self.controls.keys.len()).unwrap_or(0).to_le_bytes());
        for (key, does) in self.controls.keys.iter().take(255) {
            out.extend(key.to_le_bytes());
            out.extend(does.0.to_le_bytes());
        }
        for (pad, does) in &self.controls.pad {
            if let Some((_, number, _)) = PAD.iter().find(|(known, ..)| known == pad) {
                out.push(*number);
                out.extend(does.0.to_le_bytes());
            }
        }
        out
    }

    /// `None` for bytes that are no player's choices: a key or a button
    /// twice, one no player can choose, or one that does what no key did.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let [VERSION, loud @ 0..=LOUDEST, count, rest @ ..] = bytes else { return None };
        let own = Self::new().controls;
        let (keys, pad) = rest.split_at_checked(usize::from(*count) * 4)?;
        let mut out = Controls { keys: Vec::new(), pad: Vec::new() };
        for four in keys.chunks_exact(4) {
            let [a, b, c, d] = *four else { return None };
            let (key, does) = (u16::from_le_bytes([a, b]), Button(u16::from_le_bytes([c, d])));
            let known = key != ESCAPE && key_name(key).is_some() && own.keys.iter().any(|(_, own)| *own == does);
            if !known || out.keys.iter().any(|(other, _)| *other == key) {
                return None;
            }
            out.keys.push((key, does));
        }
        if pad.len() % 3 != 0 {
            return None;
        }
        for three in pad.chunks_exact(3) {
            let [number, c, d] = *three else { return None };
            let does = Button(u16::from_le_bytes([c, d]));
            let (button, ..) = PAD.iter().find(|(_, own, _)| *own == number)?;
            if !own.pad.iter().any(|(_, own)| *own == does) || out.pad.iter().any(|(other, _)| other == button) {
                return None;
            }
            out.pad.push((*button, does));
        }
        // Whatever could be done at first can still be.
        let whole = own.keys.iter().all(|(_, does)| out.keys.iter().any(|(_, kept)| kept == does));
        whole.then_some(Self { loud: *loud, controls: out })
    }
}

/// One line of a page that can be chosen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub name: String,
    pub value: String,
}

/// What of the menu is to be seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    pub about: String,
    pub lines: Vec<Line>,
    /// Which of the lines is chosen.
    pub at: usize,
    pub foot: String,
}

/// What a line does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Go,
    Again,
    Levels,
    Settings,
    Quit,
    Level(usize),
    Loud,
    Controls,
    Action(usize),
    Reset,
    Back,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sheet {
    Main,
    Levels,
    Settings,
    Controls,
}

/// What a game is to do about what the player did in its menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asked {
    /// Play on, or begin.
    Go,
    /// Everything back at the start, and play.
    Again,
    /// Play this level, by its place among the game's.
    Level(usize),
    Quit,
    /// How loud the game is has changed.
    Loud,
    /// Something else on the page has.
    Moved,
}

/// The menu of a game being played: whether it is open, and on what.
pub struct Front {
    title: String,
    about: String,
    actions: Vec<(Button, String)>,
    saves: Option<Saves>,
    choices: Choices,
    /// The open sheets, the last on top, and the line chosen on each. None
    /// is open while the game plays.
    open: Vec<(Sheet, usize)>,
    /// The play has begun, so that the menu is a pause.
    begun: bool,
    /// The action whose new key is waited for.
    waits: Option<usize>,
    /// Which way a pad's stick was pushed at the last look.
    pushed: Vec2,
    /// What the game's levels are called, how many of them the player may
    /// open, and which is open. How far they came is kept, unless they may
    /// open all.
    levels: Vec<String>,
    reached: usize,
    level: usize,
    keeps: bool,
}

fn short(text: &str, most: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(most).collect()
}

impl Front {
    /// The menu of a game called `title`, open on its title page, with what
    /// the player chose before out of `saves`. Choices that cannot be read
    /// are said once and are the game's own again.
    pub fn new(title: &str, menu: &Menu<'_>, saves: Option<Saves>) -> Self {
        let kept = saves.as_ref().map(|saves| saves.read(SAVE));
        let choices = match kept {
            Some(Ok(Some(bytes))) => Choices::decode(&bytes).ok_or("they are no choices of a player's".to_owned()),
            Some(Err(e)) => Err(e.to_string()),
            Some(Ok(None)) | None => Ok(Choices::new()),
        };
        let choices = choices.unwrap_or_else(|e| {
            eprintln!("ludus: the kept settings: {e}; the game's own are used");
            Choices::new()
        });
        Self {
            title: short(title, MAX_NAME),
            about: short(menu.about, 80),
            actions: menu.actions.iter().take(MAX_ACTIONS).map(|(button, name)| (*button, short(name, MAX_NAME))).collect(),
            saves,
            choices,
            open: vec![(Sheet::Main, 0)],
            begun: false,
            waits: None,
            pushed: Vec2::ZERO,
            levels: Vec::new(),
            reached: 0,
            level: 0,
            keeps: false,
        }
    }

    /// The game has levels called so. The player may open those they came
    /// to, or `all`, which is for who makes the game. Which one to begin
    /// with: the last they played, or with `all` the first.
    pub fn levels(&mut self, titles: Vec<String>, all: bool) -> usize {
        let count = titles.len();
        (self.levels, self.keeps, self.reached, self.level) = (titles, !all, if all { count } else { 1 }, 0);
        if all {
            return 0;
        }
        match self.saves.as_ref().map(|saves| saves.read(REACHED)) {
            // A game may have fewer levels than it had.
            Some(Ok(Some(kept))) => match kept[..] {
                [VERSION, reached, last] if last < reached => {
                    self.reached = usize::from(reached).min(count);
                    self.level = usize::from(last).min(self.reached.saturating_sub(1));
                }
                _ => eprintln!("ludus: how far the player came is not what was kept; the game begins with its first level"),
            },
            Some(Err(e)) => eprintln!("ludus: how far the player came: {e}; the game begins with its first level"),
            Some(Ok(None)) | None => {}
        }
        self.level
    }

    /// Level `at` is open now.
    pub fn opened(&mut self, at: usize) {
        self.level = at;
        self.reached = self.reached.max(at + 1);
        let (Ok(reached), Ok(last)) = (u8::try_from(self.reached), u8::try_from(at)) else { return };
        // A game of one level has nothing to say.
        if self.keeps && self.levels.len() > 1 {
            let kept = self.saves.as_ref().map_or(Ok(()), |saves| saves.write(REACHED, &[VERSION, reached, last]));
            if let Err(e) = kept {
                eprintln!("ludus: how far the player came is not kept: {e}");
            }
        }
    }

    pub fn is_open(&self) -> bool {
        !self.open.is_empty()
    }
    pub fn controls(&self) -> &Controls {
        &self.choices.controls
    }
    /// How loud the game is to be, from 0 to 1: in steps that sound alike.
    pub fn volume(&self) -> f32 {
        (f32::from(self.choices.loud) / f32::from(LOUDEST)).powi(2)
    }
    /// Whether this press opens the menu while the game plays.
    pub fn opens(pressed: Pressed) -> bool {
        matches!(pressed, Pressed::Key(ESCAPE) | Pressed::Pad(PadButton::Start))
    }

    /// Open the menu over the game being played.
    pub fn pause(&mut self) {
        if self.open.is_empty() {
            self.open.push((Sheet::Main, 0));
        }
    }
    /// Shut the menu, and play.
    pub fn go(&mut self) {
        self.open.clear();
        self.waits = None;
        self.begun = true;
    }

    fn items(&self, sheet: Sheet) -> Vec<Item> {
        match sheet {
            Sheet::Main => {
                let again = self.begun && self.actions.iter().any(|(button, _)| *button == Button::AGAIN);
                let levels = (self.reached > 1).then_some(Item::Levels);
                [Some(Item::Go), again.then_some(Item::Again), levels, Some(Item::Settings), Some(Item::Quit)].into_iter().flatten().collect()
            }
            Sheet::Levels => (0..self.reached).map(Item::Level).chain([Item::Back]).collect(),
            Sheet::Settings => {
                let controls = (!self.actions.is_empty()).then_some(Item::Controls);
                [Some(Item::Loud), controls, Some(Item::Back)].into_iter().flatten().collect()
            }
            Sheet::Controls => (0..self.actions.len()).map(Item::Action).chain([Item::Reset, Item::Back]).collect(),
        }
    }

    fn line(&self, item: Item) -> Line {
        let (name, value) = match item {
            Item::Go => (if self.begun { "Continue" } else { "Play" }, String::new()),
            Item::Again => ("Start again", String::new()),
            Item::Levels => ("Levels", self.levels.get(self.level).cloned().unwrap_or_default()),
            Item::Level(n) => (self.levels.get(n).map_or("", String::as_str), if n == self.level { "you are here".into() } else { String::new() }),
            Item::Settings => ("Settings", String::new()),
            Item::Quit => ("Quit", String::new()),
            Item::Loud => ("Volume", if self.choices.loud == 0 { "off".into() } else { self.choices.loud.to_string() }),
            Item::Controls => ("Controls", String::new()),
            Item::Reset => ("Put the keys back", String::new()),
            Item::Back => ("Back", String::new()),
            Item::Action(n) => {
                let Some((button, name)) = self.actions.get(n) else { return Line { name: String::new(), value: String::new() } };
                let value = if self.waits == Some(n) {
                    "press a key".into()
                } else {
                    let (key, pad) = (self.choices.controls.key(*button), self.choices.controls.pad(*button));
                    if pad.is_empty() { key } else { format!("{key}  /  {pad}") }
                };
                (name.as_str(), value)
            }
        };
        Line { name: name.into(), value }
    }

    /// What is to be seen, if the menu is open. `now` is the game's own
    /// line of text, which stands under the title in a pause.
    pub fn page(&self, now: &str) -> Option<Page> {
        let (sheet, at) = *self.open.last()?;
        let (title, about) = match sheet {
            Sheet::Main if self.begun => ("Paused".to_owned(), short(now, 80)),
            Sheet::Main => (self.title.clone(), self.about.clone()),
            Sheet::Levels => ("Levels".to_owned(), String::new()),
            Sheet::Settings => ("Settings".to_owned(), String::new()),
            Sheet::Controls => ("Controls".to_owned(), String::new()),
        };
        let foot = if self.waits.is_some() {
            "Escape leaves it as it was"
        } else if sheet == Sheet::Settings {
            "Left and right change the volume"
        } else {
            "Arrows and Enter, or the mouse"
        };
        let lines = self.items(sheet).into_iter().map(|item| self.line(item)).collect();
        Some(Page { title, about, lines, at, foot: foot.into() })
    }

    /// Keep the player's choices. A game without lasting data, or one whose
    /// disk is full, plays on with them.
    fn keep(&self) {
        let kept: io::Result<()> = self.saves.as_ref().map_or(Ok(()), |saves| saves.write(SAVE, &self.choices.encode()));
        if let Err(e) = kept {
            eprintln!("ludus: the settings are not kept: {e}");
        }
    }

    fn step(&mut self, by: isize) -> Option<Asked> {
        let count = self.items(self.open.last()?.0).len();
        let at = &mut self.open.last_mut()?.1;
        *at = at.checked_add_signed(by).unwrap_or(count.saturating_sub(1));
        if *at >= count {
            *at = 0;
        }
        Some(Asked::Moved)
    }

    fn louder(&mut self, by: i8) -> Option<Asked> {
        let (sheet, at) = *self.open.last()?;
        if self.items(sheet).get(at) != Some(&Item::Loud) {
            return None;
        }
        let loud = self.choices.loud.saturating_add_signed(by).min(LOUDEST);
        if loud == self.choices.loud {
            return None;
        }
        self.choices.loud = loud;
        self.keep();
        Some(Asked::Loud)
    }

    fn back(&mut self) -> Option<Asked> {
        if self.open.len() > 1 {
            self.open.pop();
            return Some(Asked::Moved);
        }
        // There is nothing behind the title page.
        self.begun.then(|| {
            self.go();
            Asked::Go
        })
    }

    fn choose(&mut self) -> Option<Asked> {
        let (sheet, at) = *self.open.last()?;
        match *self.items(sheet).get(at)? {
            Item::Go => {
                self.go();
                return Some(Asked::Go);
            }
            Item::Again => {
                self.go();
                return Some(Asked::Again);
            }
            Item::Quit => return Some(Asked::Quit),
            Item::Levels => self.open.push((Sheet::Levels, self.level)),
            Item::Level(n) => {
                self.go();
                return Some(Asked::Level(n));
            }
            Item::Settings => self.open.push((Sheet::Settings, 0)),
            Item::Controls => self.open.push((Sheet::Controls, 0)),
            // Round from the loudest to silence, for a mouse.
            Item::Loud => {
                self.choices.loud = if self.choices.loud == LOUDEST { 0 } else { self.choices.loud + 1 };
                self.keep();
                return Some(Asked::Loud);
            }
            Item::Action(n) => self.waits = Some(n),
            Item::Reset => {
                self.choices.controls = Choices::new().controls;
                self.keep();
            }
            Item::Back => return self.back(),
        }
        Some(Asked::Moved)
    }

    /// Something went down while the menu is open.
    pub fn press(&mut self, pressed: Pressed) -> Option<Asked> {
        if let Some(n) = self.waits {
            if Self::opens(pressed) {
                self.waits = None;
                return Some(Asked::Moved);
            }
            let (button, _) = *self.actions.get(n)?;
            if self.choices.controls.choose(button, pressed) {
                self.waits = None;
                self.keep();
                return Some(Asked::Moved);
            }
            return None;
        }
        // The menu's own keys are always these, whatever the game's are.
        match pressed {
            Pressed::Key(0x52) | Pressed::Pad(PadButton::DpadUp) => self.step(-1),
            Pressed::Key(0x51) | Pressed::Pad(PadButton::DpadDown) => self.step(1),
            Pressed::Key(0x50) | Pressed::Pad(PadButton::DpadLeft) => self.louder(-1),
            Pressed::Key(0x4f) | Pressed::Pad(PadButton::DpadRight) => self.louder(1),
            Pressed::Key(ENTER | SPACE) | Pressed::Pad(PadButton::South) => self.choose(),
            Pressed::Pad(PadButton::East) => self.back(),
            _ if Self::opens(pressed) => self.back(),
            _ => None,
        }
    }

    /// Where a pad's stick is. Pushed over half way it is one press of the
    /// cross, until it has come back.
    pub fn stick(&mut self, stick: Vec2) -> Option<Asked> {
        let way = |x: f32| if x > 0.5 { 1.0 } else if x < -0.5 { -1.0 } else { 0.0 };
        let now = Vec2::new(way(stick.x), way(stick.y));
        let was = std::mem::replace(&mut self.pushed, now);
        if self.waits.is_some() || now == was {
            return None;
        }
        if now.y != 0.0 && now.y != was.y {
            return self.step(if now.y > 0.0 { 1 } else { -1 });
        }
        if now.x != 0.0 && now.x != was.x {
            return self.louder(if now.x > 0.0 { 1 } else { -1 });
        }
        None
    }

    /// The pointer is over a line, or was pressed there.
    pub fn point(&mut self, line: usize, pressed: bool) -> Option<Asked> {
        let (sheet, at) = *self.open.last()?;
        if self.waits.is_some() || line >= self.items(sheet).len() {
            return None;
        }
        self.open.last_mut()?.1 = line;
        if pressed {
            return self.choose();
        }
        (line != at).then_some(Asked::Moved)
    }
}

/// Where a page's parts are in a window, in points.
pub(crate) struct Layout {
    /// How wide the page is, from the window's left edge.
    pub page: f32,
    /// How large everything is, against what fits a window of any size.
    pub size: f32,
    /// The first line's top, and how high each is.
    pub first: f32,
    pub high: f32,
}

/// How a page of `lines` lines stands in a window of `size` points, over
/// the left of the scene.
pub(crate) fn layout(size: (f32, f32), lines: usize) -> Layout {
    const HEAD: f32 = 116.0;
    const LINE: f32 = 40.0;
    const FOOT: f32 = 48.0;
    // A page has at most a line for each of a game's levels, and one.
    let k = (size.1 / (HEAD + LINE * lines as f32 + FOOT)).min(1.0);
    let page = (size.0 * 0.4).clamp(260.0, 420.0).min(size.0);
    Layout { page, size: k, first: HEAD * k, high: LINE * k }
}

impl Layout {
    /// Which of `lines` lines is at a place in the window.
    pub fn line_at(&self, at: Vec2, lines: usize) -> Option<usize> {
        let down = (at.y - self.first) / self.high;
        if !(0.0..self.page).contains(&at.x) || !(0.0..lines as f32).contains(&down) {
            return None;
        }
        // Below `lines`, so the cast drops only what is after the point.
        Some(down as usize)
    }
}

/// A button a game's menu names that no key does.
pub(crate) fn unknown(menu: &Menu<'_>) -> Option<Button> {
    let own = Choices::new().controls;
    menu.actions.iter().map(|(button, _)| *button).find(|button| own.key(*button).is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: Pressed = Pressed::Key(0x52);
    const DOWN: Pressed = Pressed::Key(0x51);
    const RIGHT: Pressed = Pressed::Key(0x4f);
    const LEFT: Pressed = Pressed::Key(0x50);
    const CHOOSE: Pressed = Pressed::Key(ENTER);
    const LEAVE: Pressed = Pressed::Key(ESCAPE);
    const ACTIONS: [(Button, &str); 3] = [(Button::UP, "Walk on"), (Button::ACTION, "Jump"), (Button::AGAIN, "Start again")];

    fn front(saves: Option<Saves>) -> Front {
        Front::new("A game", &Menu { about: "about it", actions: &ACTIONS }, saves)
    }
    fn names(front: &Front) -> Vec<String> {
        front.page("").unwrap().lines.into_iter().map(|line| line.name).collect()
    }
    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ludus-menu-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_play_begins_is_paused_and_goes_on_begins_again_or_ends() {
        let mut front = front(None);
        let page = front.page("nothing yet").unwrap();
        assert_eq!((page.title.as_str(), page.about.as_str()), ("A game", "about it"));
        assert_eq!(names(&front), ["Play", "Settings", "Quit"]);
        // Nothing is behind the title.
        assert_eq!(front.press(LEAVE), None);
        assert!(front.is_open());
        assert_eq!(front.press(CHOOSE), Some(Asked::Go));
        assert!(!front.is_open() && front.page("").is_none());
        assert!(Front::opens(LEAVE) && Front::opens(Pressed::Pad(PadButton::Start)) && !Front::opens(CHOOSE));
        front.pause();
        let page = front.page("2 of 5").unwrap();
        assert_eq!((page.title.as_str(), page.about.as_str()), ("Paused", "2 of 5"));
        assert_eq!(names(&front), ["Continue", "Start again", "Settings", "Quit"]);
        assert_eq!(front.press(LEAVE), Some(Asked::Go));
        front.pause();
        front.press(DOWN);
        assert_eq!(front.press(CHOOSE), Some(Asked::Again));
        assert!(!front.is_open());
        front.pause();
        // Up from the first line is the last.
        front.press(UP);
        assert_eq!(front.press(Pressed::Pad(PadButton::South)), Some(Asked::Quit));
    }

    #[test]
    fn levels_the_player_came_to_can_be_gone_back_to_in_the_next_play_too() {
        let dir = dir("levels");
        let titles = |count: usize| (1..=count).map(|n| format!("Isle {n}")).collect::<Vec<_>>();
        let mut one = front(Some(Saves::at(&dir)));
        assert_eq!(one.levels(titles(3), false), 0);
        one.opened(0);
        assert_eq!(names(&one), ["Play", "Settings", "Quit"], "there is nothing to choose yet");
        one.go();
        one.opened(1);
        one.pause();
        assert_eq!(names(&one), ["Continue", "Start again", "Levels", "Settings", "Quit"]);
        assert_eq!(one.page("").unwrap().lines[2].value, "Isle 2");
        one.press(DOWN);
        one.press(DOWN);
        one.press(CHOOSE);
        let page = one.page("").unwrap();
        assert_eq!((page.at, page.lines[1].value.as_str()), (1, "you are here"));
        assert_eq!(names(&one), ["Isle 1", "Isle 2", "Back"]);
        one.press(UP);
        assert_eq!((one.press(CHOOSE), one.is_open()), (Some(Asked::Level(0)), false));
        one.opened(0);

        // The next play begins where they were last, with all they came to.
        let mut two = front(Some(Saves::at(&dir)));
        assert_eq!((two.levels(titles(3), false), two.reached), (0, 2));
        two.opened(2);
        assert_eq!(front(Some(Saves::at(&dir))).levels(titles(3), false), 2);
        // Of a game that has fewer by now, the last there is.
        let mut less = front(Some(Saves::at(&dir)));
        assert_eq!((less.levels(titles(2), false), less.reached), (1, 2));
        // Who makes the game may go to all, and leaves no trace.
        let mut maker = front(Some(Saves::at(&dir)));
        assert_eq!((maker.levels(titles(3), true), maker.reached), (0, 3));
        maker.opened(1);
        assert_eq!(front(Some(Saves::at(&dir))).levels(titles(3), false), 2);
        // What was never kept so is not believed.
        for none in [&[1u8, 3][..], &[2, 3, 0], &[1, 2, 2], &[1, 0, 0], &[]] {
            Saves::at(&dir).write(REACHED, none).unwrap();
            let mut front = front(Some(Saves::at(&dir)));
            assert_eq!((front.levels(titles(3), false), front.reached), (0, 1), "{none:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_volume_and_a_key_are_chosen_and_kept_for_the_next_play() {
        let dir = dir("kept");
        let mut one = front(Some(Saves::at(&dir)));
        one.press(DOWN);
        one.press(CHOOSE);
        assert_eq!(names(&one), ["Volume", "Controls", "Back"]);
        let loud = one.volume();
        assert_eq!(one.press(LEFT), Some(Asked::Loud));
        assert!(one.volume() < loud && one.volume() > 0.0);
        for _ in 0..20 {
            one.press(LEFT);
        }
        assert_eq!((one.volume(), one.page("").unwrap().lines[0].value.as_str()), (0.0, "off"));
        for _ in 0..3 {
            one.press(RIGHT);
        }
        one.press(DOWN);
        one.press(CHOOSE);
        assert_eq!(names(&one), ["Walk on", "Jump", "Start again", "Put the keys back", "Back"]);
        assert_eq!(one.page("").unwrap().lines[1].value, "Space  /  A");
        one.press(DOWN);
        one.press(CHOOSE);
        assert_eq!(one.page("").unwrap().lines[1].value, "press a key");
        // A key no player can choose changes nothing and still waits.
        assert_eq!(one.press(Pressed::Key(0x65)), None);
        assert_eq!(one.press(Pressed::Key(0x0d)), Some(Asked::Moved));
        one.press(CHOOSE);
        one.press(Pressed::Pad(PadButton::North));
        assert_eq!(one.page("").unwrap().lines[1].value, "J  /  Y");
        let controls = one.controls().clone();
        assert_eq!(controls.does(Pressed::Key(0x0d)), Some(Button::ACTION));
        assert_eq!((controls.does(Pressed::Key(SPACE)), controls.does(Pressed::Pad(PadButton::South))), (None, None));

        let two = front(Some(Saves::at(&dir)));
        assert_eq!((two.volume(), two.controls()), (one.volume(), &controls));
        // Put back, they are the game's own, and that is kept too.
        for press in [DOWN, DOWN, CHOOSE] {
            one.press(press);
        }
        assert_eq!(one.controls(), &Controls::beside_a_menu());
        assert_eq!(front(Some(Saves::at(&dir))).controls(), &Controls::beside_a_menu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_key_taken_from_another_leaves_none_without_one() {
        let mut controls = Controls::beside_a_menu();
        // R to jump: starting again gets the space that jumped.
        assert!(controls.choose(Button::ACTION, Pressed::Key(0x15)));
        assert_eq!((controls.key(Button::ACTION), controls.key(Button::AGAIN)), ("R".into(), "Space".into()));
        // One of two keys for a direction: the other still does it.
        assert!(controls.choose(Button::ACTION, Pressed::Key(0x04)));
        assert_eq!((controls.key(Button::ACTION), controls.key(Button::LEFT)), ("A".into(), "Left".into()));
        assert_eq!(controls.does(Pressed::Key(0x15)), None);
        // Chosen again it is the same, and Escape and Start are nobody's.
        assert!(controls.choose(Button::ACTION, Pressed::Key(0x04)));
        assert_eq!(controls.key(Button::ACTION), "A");
        for no in [LEAVE, Pressed::Pad(PadButton::Start), Pressed::Pad(PadButton::Guide)] {
            assert!(!controls.choose(Button::ACTION, no));
        }
        for button in [Button::LEFT, Button::RIGHT, Button::UP, Button::DOWN, Button::ACTION, Button::AGAIN] {
            assert!(!controls.key(button).is_empty() && !controls.pad(button).is_empty(), "{button:?}");
        }
    }

    #[test]
    fn kept_choices_that_are_none_are_not_believed() {
        let good = Choices::new().encode();
        assert_eq!(Choices::decode(&good), Some(Choices::new()));
        let with = |at: usize, byte: u8| {
            let mut bytes = good.clone();
            bytes[at] = byte;
            bytes
        };
        let bad = [
            Vec::new(),
            vec![VERSION],
            with(0, 2),
            with(1, LOUDEST + 1),
            // More keys than there are bytes, and fewer than are needed.
            with(2, 255),
            with(2, 0),
            // A key no player can choose, Escape, the same key twice.
            with(3, 0x65),
            with(3, 0x29),
            with(3, 0x04),
            // A key that does what no key did.
            with(5, 99),
            good[..good.len() - 1].to_vec(),
        ];
        for bytes in bad {
            assert_eq!(Choices::decode(&bytes), None, "{bytes:?}");
        }
        let dir = dir("damaged");
        Saves::at(&dir).write(SAVE, &[9; 40]).unwrap();
        assert_eq!(front(Some(Saves::at(&dir))).controls(), &Controls::beside_a_menu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stick_pushed_and_held_is_one_step_and_a_pointer_chooses_what_it_is_on() {
        let mut front = front(None);
        assert_eq!(front.stick(Vec2::new(0.0, 0.9)), Some(Asked::Moved));
        assert_eq!(front.stick(Vec2::new(0.1, 1.0)), None);
        assert_eq!(front.page("").unwrap().at, 1);
        front.stick(Vec2::ZERO);
        assert_eq!(front.point(0, false), Some(Asked::Moved));
        assert_eq!((front.point(0, false), front.point(9, true)), (None, None));
        assert_eq!(front.point(2, true), Some(Asked::Quit));
        front.point(1, true);
        // On the volume a press goes one louder, and round.
        let loud = front.volume();
        assert_eq!(front.point(0, true), Some(Asked::Loud));
        assert!(front.volume() > loud);
    }

    #[test]
    fn a_page_fits_any_window() {
        for size in [(320.0, 180.0), (512.0, 326.0), (800.0, 600.0), (1312.0, 776.0), (4096.0, 500.0)] {
            for lines in [3, MAX_ACTIONS + 2] {
                let at = layout(size, lines);
                assert!(at.first + at.high * lines as f32 <= size.1, "{size:?} {lines}");
                assert!(at.page <= size.0);
                let middle = |n: usize| Vec2::new(30.0, at.first + at.high * (n as f32 + 0.5));
                assert_eq!(at.line_at(middle(lines - 1), lines), Some(lines - 1));
                assert_eq!((at.line_at(middle(lines), lines), at.line_at(Vec2::new(-1.0, at.first + 1.0), lines)), (None, None));
                assert_eq!(at.line_at(Vec2::new(30.0, at.first - 1.0), lines), None);
            }
        }
    }

    #[test]
    fn a_menu_names_only_what_a_key_does() {
        assert_eq!(unknown(&Menu { about: "", actions: &ACTIONS }), None);
        assert_eq!(unknown(&Menu { about: "", actions: &[(Button(77), "Nothing")] }), Some(Button(77)));
    }
}
