//! A game started the ordinary way: its window, the player's keys, and the
//! loop from the first frame to the last.
//!
//! ```no_run
//! use ludus::play::{play, Settings};
//! use ludus::prelude::*;
//!
//! fn rules(game: &mut Game) -> Result<(), String> {
//!     game.app.add_systems(FixedUpdate, (|| {}).in_set(Simulate::Control));
//!     Ok(())
//! }
//! play(&Settings { title: "My game", ..Settings::default() }, rules).unwrap();
//! ```
//!
//! The window is ordinary app graphics from the game's own jail. The scene
//! is another window, the worker's, which limend binds right below this
//! one: it shows where this one is transparent, so the game's text and menu
//! stand over it. The game never sees its pixels, and a click there takes
//! the keys there.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use atrium_inspect::Link;
use bevy_ecs::prelude::Resource;
use bevy_math::Vec2;
use fresco_client::{Connection, Event, JAILED_FRESCO_SOCKET};
use fresco_protocol::{RectParams, WindowHints};
use limen::client::Parent;
use limen::proto::{EmbedId, ParentEvent};
use pergola_gamepad::{Change, Pads};

use crate::live::Live;
use crate::menu::{self, Asked, Controls, Front, Menu, Page, Pressed};
use crate::save::Saves;
use crate::sound::{Clip, Mixer, Sounds, System};
use crate::anim::Clips;
use crate::{levels, system, Button, Clock, Game, Heard, Index, Input, Levels, TICK_RATE};

/// How many bytes of scene a game asks to hold.
const SCENE_LIMIT: usize = 64 << 20;
/// The smallest a game's scene may be made, in points.
const SMALLEST: (u32, u32) = (320, 180);
/// The largest a scene may be asked for, a side, in points.
const LARGEST: u32 = 4096;
/// The margins of a window whose scene lies above it: at the sides and
/// below, and above, where a line of text has room.
const MARGIN: u32 = 16;
const HEADER: u32 = 40;
/// The menu's colours: the ground, the line that is chosen, what is bright
/// and what is not. Linear light, as Fresco takes colours.
const PAGE: [[f32; 3]; 4] = [[0.0060, 0.0086, 0.0137], [0.0242, 0.0467, 0.0887], [0.887, 0.913, 0.930], [0.342, 0.407, 0.491]];
/// How much of the scene the ground hides, under the page and beside it.
const VEIL: [f32; 2] = [0.82, 0.45];
/// The pointer's first button, as Fresco numbers them.
const FIRST: u8 = 1;
/// How long nobody has the keys before the game is paused, in seconds and
/// in frames: they pass from the window to its scene by two ways, and one
/// may be later.
const AWAY: (Duration, u32) = (Duration::from_millis(400), 3);
/// How long the level stands behind the title page before it is held
/// still, for what lies in it to come to rest and for the view to be the
/// game's.
const STANDS: u32 = 30;
/// How long "Start again" holds its button: some steps see it.
const TAP: Duration = Duration::from_millis(100);
/// How long the compositor may take to answer.
const WAIT: Duration = Duration::from_secs(15);

/// What a game's window is made like.
pub struct Opening<'a> {
    pub title: &'a str,
    /// The scene's size in points, a side at most 4,096.
    pub scene: (u32, u32),
    /// The scene fills the window and lies right below it, and what
    /// [`Window::line`] writes stands over it: it is to be asked for with
    /// `under` ([`system::Ask`]). Without, the scene lies above the window,
    /// with a border and the line's own room around it.
    pub over: bool,
    /// Where to stand, with no title bar and no smaller than it opens: for
    /// a test that knows where everything is. The window manager places and
    /// frames any other window.
    pub at: Option<(i32, i32)>,
}

/// The game's open window: it stays while this lives, and the player's keys
/// arrive on it.
pub struct Window {
    display: Connection,
    id: u32,
    token: [u8; 16],
    /// The system's font, once something was written in it.
    font: Option<u32>,
    /// The scene is right below this window, not above it.
    over: bool,
    /// The scene is on show, so that a window over it may be clear.
    up: bool,
    /// The whole window, in points.
    size: (f32, f32),
    /// What this window shows of its own.
    shown: Option<Shown>,
    /// The pads that are this window's while it has the keys.
    pads: Pads,
}

#[derive(Clone, PartialEq)]
enum Shown {
    Line(String),
    Page(Page),
}

/// What the player did at the window since the last look.
#[derive(Default)]
pub struct Happened {
    /// Keys and pad buttons that went down (`true`) or up, in order.
    pub presses: Vec<(bool, Pressed)>,
    /// Where the pointer is in the window, in points, if it moved over
    /// something the window shows, and whether its first button went down
    /// there. Over the scene itself it is the scene's ([`Input::pointer`]).
    pub pointer: Option<(Vec2, bool)>,
    /// The keys came to this window (`true`) or left it, if they moved.
    pub focus: Option<bool>,
    /// Where the stick of the pad that is pushed farthest is.
    pub stick: Vec2,
    /// The window has another size: [`Window::scene_rect`] is new.
    pub resized: bool,
    /// The window was asked to close, or is gone.
    pub closed: bool,
}

impl Happened {
    fn pad(&mut self, pads: &Pads, changes: &[Change]) {
        for change in changes {
            if let Change::Button { button, pressed, .. } = *change {
                self.presses.push((pressed, Pressed::Pad(button)));
            }
        }
        let sticks = pads.iter().map(|pad| Vec2::from(pad.stick(true)));
        self.stick = sticks.max_by(|a, b| a.length().total_cmp(&b.length())).unwrap_or(Vec2::ZERO);
    }
}

impl Window {
    pub fn open(opening: &Opening<'_>) -> Result<Self, String> {
        let (w, h) = (opening.scene.0.clamp(1, LARGEST), opening.scene.1.clamp(1, LARGEST));
        let (width, height) = if opening.over { (w, h) } else { (w + 2 * MARGIN, h + HEADER + MARGIN) };
        let io = |what: &str, e: std::io::Error| format!("window: {what}: {e}");
        let mut display = Connection::connect(JAILED_FRESCO_SOCKET).map_err(|e| io("connect", e))?;
        display.set_read_timeout(Some(WAIT)).map_err(|e| io("timeout", e))?;
        let hints = WindowHints {
            min_size: Some(if opening.at.is_some() { (width, height) } else { (SMALLEST.0.min(width), SMALLEST.1.min(height)) }),
            server_decorations: opening.at.map(|_| false),
            initial_position: opening.at,
            ..Default::default()
        };
        let id = display.window_create(width, height, opening.title.to_owned(), hints).map_err(|e| io("create", e))?;
        // Sizes are at most a few thousand, exact in an f32.
        let mut size = (width as f32, height as f32);
        let until = Instant::now() + WAIT;
        let token = loop {
            let left = until.checked_duration_since(Instant::now()).ok_or("window: no embed token")?;
            match display.wait_event(Some(left)).map_err(|e| io("event", e))? {
                Some(Event::EmbedToken { window_id, token }) if window_id == id => break token,
                Some(Event::Resized { window_id, width, height, .. }) if window_id == id => size = (width, height),
                Some(Event::CloseRequested { window_id }) if window_id == id => return Err("window: closed".into()),
                None => return Err("window: no embed token".into()),
                _ => (),
            }
        };
        let mut window = Self { display, id, token, font: None, over: opening.over, up: false, size, shown: None, pads: Pads::new() };
        // Over the scene nothing is written but what the game writes.
        window.line(if opening.over { "" } else { opening.title })?;
        Ok(window)
    }

    /// The scene is on show: a window over it is clear from now on, and
    /// until then it hides that nothing is there yet.
    pub fn reveal(&mut self) -> Result<(), String> {
        if self.up {
            return Ok(());
        }
        self.up = true;
        self.again()
    }
    /// Hide what is under the window until [`Window::reveal`].
    fn cover(&mut self) -> Result<(), String> {
        self.up = false;
        self.again()
    }
    fn again(&mut self) -> Result<(), String> {
        match self.shown.take() {
            Some(shown) => self.draw(shown),
            None => Ok(()),
        }
    }

    /// What names this window to limend, for a scene to be put in it.
    pub fn token(&self) -> [u8; 16] {
        self.token
    }

    /// The scene's place in the window, in points: x, y, width, height.
    fn scene_at(&self) -> [f32; 4] {
        let (x, y, bottom) = if self.over { (0.0, 0.0, 0.0) } else { (MARGIN as f32, HEADER as f32, MARGIN as f32) };
        [x, y, (self.size.0 - 2.0 * x).max(1.0), (self.size.1 - y - bottom).max(1.0)]
    }

    /// The scene's place in the window, in the window's surface pixels.
    pub fn scene_rect(&self) -> [f32; 4] {
        let k = self.display.window_scale(self.id);
        self.scene_at().map(|side| side * k)
    }
    /// The line of the page on show that is at a place in the window.
    fn line_at(&self, at: Vec2) -> Option<usize> {
        let Some(Shown::Page(page)) = &self.shown else { return None };
        menu::layout(self.size, page.lines.len()).line_at(at, page.lines.len())
    }

    /// The scene's size in points.
    pub fn scene(&self) -> (u32, u32) {
        let [_, _, w, h] = self.scene_at();
        // A cast of a float saturates, and both are at least one.
        ((w.round() as u32).min(LARGEST), (h.round() as u32).min(LARGEST))
    }

    /// Draw the window's own picture, with `line` over the scene or above
    /// it: the game's 2D, which is ordinary app drawing and never the
    /// worker's. A line already on show costs nothing.
    pub fn line(&mut self, line: &str) -> Result<(), String> {
        if matches!(&self.shown, Some(Shown::Line(shown)) if shown == line) {
            return Ok(());
        }
        self.draw(Shown::Line(line.to_owned()))
    }
    /// Draw a page of the menu. One already on show costs nothing.
    fn page(&mut self, page: Page) -> Result<(), String> {
        let page = Shown::Page(page);
        if self.shown.as_ref() == Some(&page) {
            return Ok(());
        }
        self.draw(page)
    }

    fn draw(&mut self, what: Shown) -> Result<(), String> {
        let io = |e: std::io::Error| format!("window: draw: {e}");
        let k = self.display.window_scale(self.id);
        let rect = |x: f32, y: f32, w: f32, h: f32, [r, g, b]: [f32; 3], a: f32| RectParams {
            x: x * k,
            y: y * k,
            w: w * k,
            h: h * k,
            r,
            g,
            b,
            a,
            radius: 0.0,
        };
        let [x, y, w, h] = self.scene_at();
        let font = match self.font {
            Some(font) => font,
            // Nothing is written, so a system without the font will do.
            None if matches!(&what, Shown::Line(line) if line.is_empty()) => 0,
            None => {
                let font = self.display.font_open("system-sans").map_err(io)?.font_id;
                if font == 0 {
                    return Err("window: the system font is not available".into());
                }
                *self.font.insert(font)
            }
        };
        let mut frame = self.display.frame().map_err(io)?;
        let text = |frame: &mut fresco_client::FrameBuilder<'_>, size: f32, x: f32, y: f32, [r, g, b]: [f32; 3], a: f32, text: &str| {
            // An empty run is no run.
            if text.is_empty() { Ok(()) } else { frame.text_run(font, size * k, x * k, y * k, [r, g, b, a], text).map(|_| ()).map_err(io) }
        };
        let [ground, chosen, bright, dim] = PAGE;
        if self.over && !self.up {
            frame.rect(rect(0.0, 0.0, self.size.0, self.size.1, [0.0; 3], 1.0)).map_err(io)?;
        }
        match &what {
            Shown::Page(page) => {
                let at = menu::layout(self.size, page.lines.len());
                frame.rect(rect(0.0, 0.0, at.page, self.size.1, ground, VEIL[0])).map_err(io)?;
                frame.rect(rect(at.page, 0.0, (self.size.0 - at.page).max(0.0), self.size.1, ground, VEIL[1])).map_err(io)?;
                let left = 32.0 * at.size;
                text(&mut frame, 30.0 * at.size, left, 30.0 * at.size, bright, 1.0, &page.title)?;
                text(&mut frame, 14.0 * at.size, left, 76.0 * at.size, dim, 1.0, &page.about)?;
                for (n, line) in page.lines.iter().enumerate() {
                    let top = at.first + at.high * n as f32;
                    if n == page.at {
                        frame.rect(rect(left / 2.0, top, at.page - left, at.high * 0.9, chosen, 1.0)).map_err(io)?;
                    }
                    let rgb = if n == page.at { bright } else { dim };
                    let size = 18.0 * at.size;
                    text(&mut frame, size, left, top + 8.0 * at.size, rgb, 1.0, &line.name)?;
                    text(&mut frame, size, at.page * 0.56, top + 8.0 * at.size, rgb, 1.0, &line.value)?;
                }
                let foot = at.first + at.high * page.lines.len() as f32 + 14.0 * at.size;
                text(&mut frame, 13.0 * at.size, left, foot, dim, 1.0, &page.foot)?;
            }
            Shown::Line(line) if self.over => {
                // Dark behind bright, to be read on any picture.
                text(&mut frame, 17.0, 17.5, 13.5, [0.0; 3], 0.85, line)?;
                text(&mut frame, 17.0, 16.0, 12.0, bright, 1.0, line)?;
            }
            Shown::Line(line) => {
                frame.rect(rect(0.0, 0.0, self.size.0, self.size.1, [0.92, 0.94, 0.95], 1.0)).map_err(io)?;
                // A dark border one point outside the scene; the scene covers its inside.
                frame.rect(rect(x - 1.0, y - 1.0, w + 2.0, h + 2.0, [0.20, 0.25, 0.28], 1.0)).map_err(io)?;
                text(&mut frame, 15.0, x, 12.0, [0.08, 0.12, 0.18], 1.0, line)?;
            }
        }
        frame.finish().map_err(io)?;
        self.display.window_present(self.id).map_err(io)?;
        self.shown = Some(what);
        Ok(())
    }

    /// Take what the compositor has sent, without waiting. At most 256
    /// events a look; the rest wait for the next.
    pub fn happened(&mut self) -> Result<Happened, String> {
        let mut out = Happened::default();
        let mut pad = Vec::new();
        for _ in 0..256 {
            match self.display.poll_event().map_err(|e| format!("window: {e}"))? {
                None => break,
                Some(Event::Key { window_id, hid_usage, pressed, repeat: false, .. }) if window_id == self.id => {
                    out.presses.push((pressed, Pressed::Key(hid_usage)));
                }
                Some(Event::GamepadConnect { window_id, device_id, vendor, product, buttons, axes, name }) if window_id == self.id => {
                    pad.extend(self.pads.connect(device_id, vendor, product, buttons, axes, &name));
                }
                Some(Event::GamepadDisconnect { window_id, device_id }) if window_id == self.id => {
                    pad.extend(self.pads.disconnect(device_id));
                }
                Some(Event::GamepadButton { window_id, device_id, usage, pressed }) if window_id == self.id => {
                    pad.extend(self.pads.button(device_id, usage, pressed));
                }
                Some(Event::GamepadAxis { window_id, device_id, usage, value }) if window_id == self.id => {
                    pad.extend(self.pads.axis(device_id, usage, value));
                }
                Some(Event::PointerMotion { window_id, x, y }) if window_id == self.id => {
                    // A press in the same look is not lost to a move after it.
                    let pressed = out.pointer.is_some_and(|(_, pressed)| pressed);
                    if !pressed {
                        out.pointer = Some((Vec2::new(x, y), false));
                    }
                }
                Some(Event::PointerButton { window_id, x, y, button: FIRST, pressed: true, .. }) if window_id == self.id => {
                    out.pointer = Some((Vec2::new(x, y), true));
                }
                Some(Event::FocusChanged { window_id, gained, .. }) if window_id == self.id => out.focus = Some(gained),
                Some(Event::Resized { window_id, width, height, .. }) if window_id == self.id => {
                    self.size = (width, height);
                    out.resized = true;
                }
                Some(Event::CloseRequested { window_id } | Event::WindowDestroyed { window_id })
                    if window_id == self.id =>
                {
                    out.closed = true
                }
                _ => (),
            }
        }
        out.pad(&self.pads, &pad);
        if out.resized {
            self.again()?;
        }
        Ok(out)
    }
}

/// The player at the game's window and at the scene in it, which is a
/// window of its own: a click there takes the keys with it.
#[derive(Default)]
pub struct Player {
    /// What the player holds, apart from what the game itself presses.
    held: BTreeSet<Button>,
    /// Whether the game's window has the keys, and the scene's.
    keys: [bool; 2],
}

impl Player {
    /// The keys and pad buttons that went down or up at the window or at
    /// its scene, whose events `input` has already heard ([`Game::hear`]).
    fn presses(&mut self, input: &Input, happened: &Happened) -> Vec<(bool, Pressed)> {
        self.keys[0] = happened.focus.unwrap_or(self.keys[0]);
        let mut presses = happened.presses.clone();
        for event in input.happened() {
            match *event {
                Heard::Key { usage, pressed, repeat: false, .. } => presses.push((pressed, Pressed::Key(usage))),
                Heard::Focus { gained } => self.keys[1] = gained,
                _ => (),
            }
        }
        presses
    }

    /// Whether the window or its scene has the keys.
    fn here(&self) -> bool {
        self.keys != [false; 2]
    }

    /// The player is in another level: what was held is not held there, and
    /// the scene's window, with the keys if it had them, is gone. They are
    /// the game's window's then.
    fn goes_on(&mut self) {
        self.held.clear();
        self.keys = [self.here(), false];
    }

    /// Let go of all the player holds.
    fn let_go(&mut self, input: &mut Input) {
        for button in std::mem::take(&mut self.held) {
            input.release(button);
        }
        input.forget();
        input.set_stick(Vec2::ZERO);
    }

    /// Put what the player did into `input`, which has already heard the
    /// scene's own events ([`Game::hear`]), by the game's own keys. How
    /// many buttons went down.
    pub fn take(&mut self, input: &mut Input, happened: &Happened) -> usize {
        let had = self.here();
        let presses = self.presses(input, happened);
        self.put(input, happened.stick, &presses, had, &Controls::default())
    }

    fn put(&mut self, input: &mut Input, stick: Vec2, presses: &[(bool, Pressed)], had: bool, controls: &Controls) -> usize {
        // Keys gone to neither window, or some that were dropped on the
        // way: a key let go now would not be heard of.
        if (had && !self.here()) || input.happened().contains(&Heard::Lost) {
            self.let_go(input);
        }
        input.set_stick(stick);
        let mut downs = 0;
        for &(press, pressed) in presses {
            let Some(button) = controls.does(pressed) else { continue };
            if press {
                downs += 1;
                self.held.insert(button);
                input.press(button);
            } else {
                self.held.remove(&button);
                input.release(button);
            }
        }
        downs
    }
}

/// A game with a menu being played: the menu, and what follows from it.
struct Around {
    front: Front,
    /// Whether the game may be paused by looking elsewhere, and since when
    /// and for how many frames nobody has had the keys.
    minds: bool,
    away: Option<(Instant, u32)>,
    /// When the button for starting again is let go.
    tap: Option<Instant>,
    /// Frames the level still stands behind the title page.
    stands: u32,
    /// The player chose another level, which is not open yet.
    waits: bool,
}

/// What the loop is to do after [`Around::take`].
#[derive(Default, Debug, PartialEq)]
struct Told {
    quit: bool,
    /// The menu has something to be heard.
    tick: bool,
    /// The player chose this level.
    level: Option<usize>,
}

impl Around {
    fn new(front: Front, minds: bool) -> Self {
        Self { front, minds, away: None, tap: None, stands: STANDS, waits: false }
    }

    /// Give what the player did to the menu if it is open, and else to the
    /// game. `line` is the line of the page the pointer is on.
    fn take(&mut self, player: &mut Player, input: &mut Input, happened: &Happened, line: Option<usize>, now: Instant) -> Told {
        if self.tap.is_some_and(|until| now >= until) {
            self.tap = None;
            input.release(Button::AGAIN);
        }
        let had = player.here();
        let presses = player.presses(input, happened);
        self.away = if player.here() || !self.minds { None } else { self.away.or(had.then_some((now, 0))) };
        if let Some((since, frames)) = &mut self.away {
            *frames += 1;
            if now.saturating_duration_since(*since) >= AWAY.0 && *frames >= AWAY.1 {
                self.front.pause();
            }
        }
        let mut told = Told::default();
        let mut play = Vec::new();
        let mut asked = Vec::new();
        for (down, pressed) in presses {
            if !self.front.is_open() {
                if down && Front::opens(pressed) {
                    self.front.pause();
                    player.let_go(input);
                    play.clear();
                } else {
                    play.push((down, pressed));
                }
            } else if down {
                asked.extend(self.front.press(pressed));
            }
        }
        if self.front.is_open() {
            asked.extend(self.front.stick(happened.stick));
            if let (Some(line), Some((_, pressed))) = (line, happened.pointer) {
                asked.extend(self.front.point(line, pressed));
            }
        }
        for asked in asked {
            match asked {
                Asked::Quit => told.quit = true,
                Asked::Again => {
                    input.press(Button::AGAIN);
                    self.tap = Some(now + TAP);
                }
                Asked::Level(at) => told.level = Some(at),
                Asked::Loud => told.tick = true,
                Asked::Go | Asked::Moved => (),
            }
        }
        if self.front.is_open() {
            player.let_go(input);
        } else {
            player.put(input, happened.stick, &play, had, self.front.controls());
        }
        told
    }

    /// Level `at` is open.
    fn goes_on(&mut self, at: usize) {
        (self.waits, self.tap) = (false, None);
        self.front.opened(at);
    }

    /// Whether the game's time stands still in this frame.
    fn still(&mut self) -> bool {
        if self.waits {
            return true;
        }
        if !self.front.is_open() {
            self.stands = 0;
            return false;
        }
        self.stands = self.stands.saturating_sub(1);
        self.stands == 0
    }
}

/// What the window of a game is like.
pub struct Settings<'a> {
    pub title: &'a str,
    /// How large its scene opens, in points.
    pub size: (u32, u32),
    /// A line of text over the scene: the game's [`Headline`].
    pub line: bool,
    /// The game is heard: its [`Sounds`]. It needs the `audio` capability,
    /// and plays on in silence where the system has no sound.
    pub sound: bool,
    /// A title page, a pause, and settings kept in the game's saves
    /// ([`Menu`]). Without one the game starts at once and has no pause.
    pub menu: Option<Menu<'a>>,
}
impl Default for Settings<'_> {
    fn default() -> Self {
        Self { title: "Ludus", size: (1280, 720), line: false, sound: false, menu: None }
    }
}

/// The line of text over the scene, for a game's systems to write.
#[derive(Resource, Default, Clone, Debug, PartialEq)]
pub struct Headline(pub String);

/// The game's bundle: the directory above the program's. In its jail that
/// is the root, which is also the answer when the system cannot name the
/// program's own path.
pub fn bundle() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/bin/game"));
    exe.parent().and_then(Path::parent).unwrap_or(Path::new("/")).to_path_buf()
}

/// A level whose worker runs, before it is a game.
struct Ready {
    limend: Parent,
    granted: system::Granted,
    index: Index,
    clips: Clips,
}

/// Have the system start a scene in `window`, `at` this place, for the level
/// cooked into `level`: what of a level's opening takes long and needs
/// nothing of the game's. Each level has a connection of its own to limend,
/// which keeps the scene for as long as that lasts.
fn fetch(level: &Path, window: [u8; 16], extent: (u32, u32), at: [f32; 4], z: u8) -> Result<Ready, String> {
    let index = levels::index(level)?;
    let assets = level.join("assets");
    let clips = Clips::of_level(&index, &assets)?;
    let mut limend = Parent::connect().map_err(|e| format!("limend: {e:?}"))?;
    let ask = system::Ask { window, assets: Some(&assets), extent, scene_limit: SCENE_LIMIT, under: true, z };
    let granted = system::scene(&mut limend, &ask).map_err(|e| format!("scene: {e}"))?;
    limend.place(granted.embed, Some(at)).map_err(|e| format!("limend: place: {e:?}"))?;
    Ok(Ready { limend, granted, index, clips })
}

/// A level being played, and what keeps its scene.
struct Stage {
    game: Game,
    limend: Parent,
    embed: EmbedId,
    /// Under the window, the higher is over the lower.
    z: u8,
}

impl Stage {
    /// Make the level a game by `rules`, and wait until it can be seen.
    /// `link` becomes the game's end of it, `live`, on the way, and one of
    /// the two still has it if the level does not open.
    fn open(
        ready: Ready,
        z: u8,
        levels: Levels,
        link: &mut Option<Link>,
        live: &mut Option<Live>,
        rules: &mut impl FnMut(&mut Game) -> Result<(), String>,
    ) -> Result<Self, String> {
        let mut game = Game::open(ready.granted.scene, &ready.index, Clock::Wall).map_err(|e| e.to_string())?;
        game.listen().map_err(|e| e.to_string())?;
        game.app.insert_resource(ready.clips);
        game.app.insert_resource(levels);
        *live = link.take().map(|link| Live::over(link, &mut game));
        rules(&mut game)?;
        game.settle()?;
        Ok(Self { game, limend: ready.limend, embed: ready.granted.embed, z })
    }

    fn place(&mut self, window: &Window) -> Result<(), String> {
        self.limend.place(self.embed, Some(window.scene_rect())).map_err(|e| format!("limend: place: {e:?}"))
    }

    /// Let go of the level. The one behind it shows from then on.
    fn leave(mut self) {
        // What this can't say, the end of the connection does.
        let _ = self.limend.detach(self.embed);
        // The worker is told to go already, and may be gone.
        let _ = self.game.quit();
    }
}

/// The level that is to come, being fetched beside the play.
struct Coming {
    at: usize,
    z: u8,
    ready: JoinHandle<Result<Ready, String>>,
}

/// How long the player reads that a level did not open.
const SAID: Duration = Duration::from_secs(6);

/// The level the player or the game asked for did not open. The one being
/// played goes on, and this is what the player is told.
fn refused(levels: &mut Levels, around: Option<&mut Around>, why: &str) -> String {
    let title = levels.asked().map_or("The next level", |at| levels.title_of(at)).to_owned();
    eprintln!("ludus: {title} did not open: {why}");
    levels.refuse();
    if let Some(around) = around {
        around.waits = false;
    }
    format!("{title} did not open. The game goes on here.")
}

/// Play the levels in this program's bundle ([`levels::FIRST`]): open its
/// window, have the system start the scene, build the level, let `rules` add
/// the game's systems, which find its movements in [`Clips`], and run by the
/// wall clock until the player closes the window. A system that asks for
/// another level ([`Levels::go`]) has it opened in the same way behind the
/// one on show, `rules` called for it, and the old one let go. If it does not
/// open, the player is told and the play goes on in the old one.
pub fn play(settings: &Settings<'_>, mut rules: impl FnMut(&mut Game) -> Result<(), String>) -> Result<(), String> {
    if let Some(Button(none)) = settings.menu.as_ref().and_then(menu::unknown) {
        return Err(format!("the menu offers keys for button {none}, which no key is"));
    }
    let levels = Levels::read(&bundle().join(levels::FIRST))?;
    // Only in a dev build that an editor's Run started.
    let mut link = Live::link();
    // The editor that started a game follows its play: no title is in the
    // way, looking at the editor is no reason to pause, and every level can
    // be gone to.
    let edited = link.is_some();
    let shown = link.as_mut().and_then(Live::first).and_then(|name| levels.named(&name));
    let mut first = 0;
    let mut around = settings.menu.as_ref().map(|menu| {
        let mut front = Front::new(settings.title, menu, Saves::of_this_game());
        first = front.levels(levels.titles(), edited);
        if edited {
            front.go();
        }
        Around::new(front, !edited)
    });
    // And begins with the level that is on show there.
    first = shown.unwrap_or(first);
    let mut window = Window::open(&Opening { title: settings.title, scene: settings.size, over: true, at: None })?;
    let dir = levels.dir(first).ok_or("there is no first level")?;
    let ready = fetch(dir, window.token(), window.scene(), window.scene_rect(), u8::MAX)?;
    let mut live = None;
    let mut stage = Stage::open(ready, u8::MAX, levels.at(first), &mut link, &mut live, &mut rules)?;
    if let Some(around) = &mut around {
        around.front.opened(first);
    }
    let mut coming: Option<Coming> = None;
    let mut said: Option<(String, Instant)> = None;
    window.reveal()?;
    let ticks = Clip::struck(660.0, 0.12);
    let mut open = false;
    // The line was the engine's own, in the last frame.
    let mut lined = false;

    let mut mixer = None;
    if settings.sound {
        match System::open(settings.title) {
            Ok(system) => mixer = Some(Mixer::new(Box::new(system))),
            Err(e) => eprintln!("ludus: no sound: {e}"),
        }
    }

    let mut player = Player::default();
    let pace = Duration::from_secs_f64(1.0 / TICK_RATE);
    let mut due = Instant::now();
    loop {
        let happened = window.happened()?;
        if happened.closed {
            break;
        }
        if happened.resized {
            stage.place(&window)?;
        }
        while let Some(event) = stage.limend.poll(Duration::ZERO).map_err(|e| format!("limend: {e:?}"))? {
            if matches!(event, ParentEvent::ChildLost { .. } | ParentEvent::Detached { .. }) {
                return Err("the scene worker is gone".into());
            }
        }
        stage.game.hear().map_err(|e| e.to_string())?;
        if let Some(around) = &mut around {
            let line = happened.pointer.and_then(|(at, _)| window.line_at(at));
            let told = around.take(&mut player, &mut stage.game.input(), &happened, line, Instant::now());
            if told.quit {
                break;
            }
            if let Some(to) = told.level {
                around.waits |= stage.game.app.world_mut().resource_mut::<Levels>().go(to);
            }
            let controls = around.front.controls();
            if stage.game.app.world().resource::<Controls>() != controls {
                stage.game.app.insert_resource(controls.clone());
            }
            if let Some(mixer) = &mut mixer {
                mixer.set_volume(around.front.volume());
                mixer.hold(around.front.is_open());
                if let (true, Some(tick)) = (told.tick, &ticks) {
                    mixer.play_over(tick, 0.6);
                }
            }
            stage.game.stand_still(around.still());
        } else {
            player.take(&mut stage.game.input(), &happened);
        }
        if let Some(Err(gone)) = live.as_mut().map(|live| live.hear(&mut stage.game)) {
            eprintln!("ludus: the editor: {gone}; the game plays on without it");
            live = None;
        }
        stage.game.frame()?;
        let heard = stage.game.app.world_mut().resource_mut::<Sounds>().take();
        if let Some(mixer) = &mut mixer {
            // What the level does behind the title page is not heard.
            for (clip, gain) in heard.into_iter().filter(|_| !open) {
                mixer.play(&clip, gain);
            }
            mixer.pump();
        }
        let now = &stage.game.app.world().resource::<Headline>().0;
        // One the player chose is waited for; one the game asked for is
        // opened behind its play.
        let levels = stage.game.app.world().resource::<Levels>();
        let waited = around.as_ref().is_some_and(|around| around.waits);
        let next = if waited { levels.asked().map(|to| levels.title_of(to)) } else { None };
        said.take_if(|(_, at)| at.elapsed() > SAID);
        let told = next.is_some() || said.is_some();
        let now = next.or(said.as_ref().map(|(line, _)| line.as_str())).unwrap_or(now);
        let page = around.as_ref().and_then(|around| around.front.page(now));
        let opened = page.is_some();
        match page {
            Some(page) => window.page(page)?,
            None if settings.line || told => window.line(now)?,
            None if open || lined => window.line("")?,
            None => (),
        }
        (open, lined) = (opened, told);
        if let Some(live) = &mut live {
            live.tell(&mut stage.game);
        }
        let asked = stage.game.app.world().resource::<Levels>().asked();
        if let (Some(at), None) = (asked, &coming) {
            let dir = stage.game.app.world().resource::<Levels>().dir(at).ok_or("the level asked for is none")?.to_path_buf();
            let z = stage.z.wrapping_sub(1);
            if z > stage.z {
                // It cannot be behind the old one, so neither is seen.
                window.cover()?;
            }
            let (token, extent, place) = (window.token(), window.scene(), window.scene_rect());
            let ready = std::thread::Builder::new().name("next level".into()).spawn(move || fetch(&dir, token, extent, place, z));
            coming = Some(Coming { at, z, ready: ready.map_err(|e| format!("the next level: {e}"))? });
        }
        if let Some(next) = coming.take_if(|next| next.ready.is_finished()) {
            let mut link = live.take().map(Live::into_link);
            let opened = next.ready.join().unwrap_or_else(|_| Err("opening it broke down".into())).and_then(|ready| {
                let levels = stage.game.app.world_mut().resource_mut::<Levels>().next(next.at);
                let mut new = Stage::open(ready, next.z, levels, &mut link, &mut live, &mut rules)?;
                // The window may have another size by now.
                new.place(&window)?;
                Ok(new)
            });
            match opened {
                Ok(new) => {
                    std::mem::replace(&mut stage, new).leave();
                    player.goes_on();
                    if let Some(around) = &mut around {
                        around.goes_on(next.at);
                    }
                    said = None;
                }
                Err(why) => {
                    let line = refused(&mut stage.game.app.world_mut().resource_mut::<Levels>(), around.as_mut(), &why);
                    said = Some((line, Instant::now()));
                    // The editor was told of the one that is not to be.
                    live = live.take().map(Live::into_link).or(link).map(|link| Live::over(link, &mut stage.game));
                }
            }
            window.reveal()?;
        }
        // A frame that came late does not make the next ones hurry.
        due = (due + pace).max(Instant::now());
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    stage.game.quit().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RIGHT: u16 = 0x4f;
    const ESCAPE: Pressed = Pressed::Key(0x29);
    const ENTER: Pressed = Pressed::Key(0x28);

    /// A key that does `button`.
    fn key(button: Button) -> Pressed {
        let does = |usage: &u16| Controls::default().does(Pressed::Key(*usage)) == Some(button);
        Pressed::Key((0..256).find(does).unwrap())
    }

    fn window(buttons: &[(bool, Button)], focus: Option<bool>) -> Happened {
        Happened { presses: buttons.iter().map(|(down, button)| (*down, key(*button))).collect(), focus, ..Default::default() }
    }

    /// The scene's side of a look: what the worker told.
    fn scene(input: &mut Input, events: &[Heard]) {
        input.hear(events.to_vec());
    }

    #[test]
    fn a_key_held_at_the_window_and_let_go_over_the_scene_is_let_go() {
        let (mut player, mut input) = (Player::default(), Input::default());
        assert_eq!(player.take(&mut input, &window(&[(true, Button::RIGHT)], Some(true))), 1);
        assert!(input.held(Button::RIGHT));
        // The click over the scene moves the keys there: nothing is let go.
        scene(&mut input, &[Heard::Focus { gained: true }]);
        assert_eq!(player.take(&mut input, &window(&[], Some(false))), 0);
        assert!(input.held(Button::RIGHT));
        input.met();
        scene(&mut input, &[Heard::Key { usage: RIGHT, pressed: false, repeat: false, modifiers: 0 }]);
        player.take(&mut input, &window(&[], None));
        assert!(!input.held(Button::RIGHT));
    }

    #[test]
    fn keys_gone_elsewhere_or_dropped_let_go_of_the_players_buttons_alone() {
        for lost in [false, true] {
            let (mut player, mut input) = (Player::default(), Input::default());
            // The game itself holds one: a script, or a pad.
            input.press(Button::ACTION);
            player.take(&mut input, &window(&[(true, Button::UP)], Some(true)));
            scene(&mut input, if lost { &[Heard::Lost] } else { &[] });
            player.take(&mut input, &window(&[], (!lost).then_some(false)));
            assert!(!input.held(Button::UP) && input.held(Button::ACTION), "lost: {lost}");
        }
    }

    #[test]
    fn a_pads_cross_and_stick_go_the_way_the_keys_do_and_are_let_go_with_it() {
        let (mut player, mut input, mut pads) = (Player::default(), Input::default(), Pads::new());
        let mut look = |pads: &Pads, changes: Vec<Change>| {
            let mut happened = Happened::default();
            happened.pad(pads, &changes);
            player.take(&mut input, &happened);
            let now = (input.way(), input.held(Button::ACTION));
            // A step of the game between every two looks.
            input.met();
            now
        };
        let changes = pads.connect(3, 0x045e, 0x028e, 16, 2, "a pad");
        assert_eq!(look(&pads, changes), (Vec2::ZERO, false));
        // The stick all the way to the right, then the lower button.
        pads.axis(3, 0x0001_0031, 0);
        let changes = pads.axis(3, 0x0001_0030, 32767);
        let (way, _) = look(&pads, changes);
        assert!(way.distance(Vec2::X) < 0.01, "{way}");
        let changes = pads.button(3, 0x0009_0001, true);
        assert!(look(&pads, changes).1);
        // The cross adds to it, and no way is longer than one.
        let changes = pads.button(3, 0x0001_0090, true);
        let (way, _) = look(&pads, changes);
        assert!((way.length() - 1.0).abs() < 1e-4 && way.y < -0.5, "{way}");
        // Unplugged, or the keys gone elsewhere: nothing is held.
        let changes = pads.disconnect(3);
        assert_eq!(look(&pads, changes), (Vec2::ZERO, false));
    }

    /// The menu around a game: what a look at `presses` does at `now`
    /// milliseconds in.
    struct Seat {
        around: Around,
        player: Player,
        input: Input,
        start: Instant,
    }
    impl Seat {
        const ACTIONS: [(Button, &'static str); 2] = [(Button::ACTION, "Jump"), (Button::AGAIN, "Start again")];
        fn new(minds: bool) -> Self {
            let front = Front::new("A game", &Menu { about: "", actions: &Self::ACTIONS }, None);
            Self { around: Around::new(front, minds), player: Player::default(), input: Input::default(), start: Instant::now() }
        }
        fn look(&mut self, now: u64, happened: &Happened, line: Option<usize>) -> Told {
            self.around.take(&mut self.player, &mut self.input, happened, line, self.start + Duration::from_millis(now))
        }
        fn down(&mut self, now: u64, pressed: Pressed) -> Told {
            self.look(now, &Happened { presses: vec![(true, pressed)], ..Default::default() }, None)
        }
    }

    #[test]
    fn the_menus_keys_never_reach_the_game_nor_the_games_the_menu() {
        let mut seat = Seat::new(true);
        let space = key(Button::ACTION);
        seat.look(0, &window(&[], Some(true)), None);
        // Space chooses Play, and is no jump, down or up.
        assert_eq!(seat.down(10, space), Told::default());
        assert!(!seat.around.front.is_open() && !seat.input.held(Button::ACTION));
        seat.look(20, &window(&[(false, Button::ACTION)], None), None);
        assert!(!seat.input.held(Button::ACTION) && seat.player.held.is_empty());
        seat.look(30, &window(&[(true, Button::ACTION), (true, Button::UP)], None), None);
        assert!(seat.input.held(Button::ACTION) && seat.input.held(Button::UP));
        // The pause lets go of all that was held, and a stick pushed
        // meanwhile moves the menu alone.
        seat.down(40, ESCAPE);
        assert!(seat.around.front.is_open() && !seat.input.held(Button::ACTION));
        seat.look(50, &Happened { stick: Vec2::Y, ..Default::default() }, None);
        assert_eq!((seat.input.way(), seat.around.front.page("").unwrap().at), (Vec2::ZERO, 1));
        // The line under it starts again: its button goes down for a tenth
        // of a second.
        seat.down(60, ENTER);
        assert!(!seat.around.front.is_open() && seat.input.held(Button::AGAIN));
        seat.look(100, &Happened::default(), None);
        assert!(seat.input.held(Button::AGAIN));
        seat.input.met();
        seat.look(161, &Happened::default(), None);
        assert!(!seat.input.held(Button::AGAIN));
        // The mouse on the last line quits.
        seat.down(200, ESCAPE);
        let click = Happened { pointer: Some((Vec2::ZERO, true)), ..Default::default() };
        assert_eq!(seat.look(210, &click, None), Told::default());
        assert!(seat.look(220, &click, Some(3)).quit);
    }

    #[test]
    fn a_game_nobody_looks_at_is_paused_and_one_an_editor_follows_is_not() {
        for minds in [true, false] {
            let mut seat = Seat::new(minds);
            seat.look(0, &window(&[], Some(true)), None);
            seat.down(1, ENTER);
            // The keys pass from the window to its scene, a little late.
            seat.look(10, &window(&[], Some(false)), None);
            seat.look(300, &Happened::default(), None);
            scene(&mut seat.input, &[Heard::Focus { gained: true }]);
            seat.look(500, &Happened::default(), None);
            scene(&mut seat.input, &[]);
            seat.look(2000, &Happened::default(), None);
            assert!(!seat.around.front.is_open());
            // And then to another window.
            scene(&mut seat.input, &[Heard::Focus { gained: false }]);
            seat.look(2010, &Happened::default(), None);
            scene(&mut seat.input, &[]);
            seat.look(2500, &Happened::default(), None);
            assert!(!seat.around.front.is_open(), "two frames are no time, however long they took");
            seat.look(2510, &Happened::default(), None);
            assert_eq!(seat.around.front.is_open(), minds);
        }
    }

    #[test]
    fn a_level_that_does_not_open_leaves_the_one_that_is_played() {
        let none = std::env::temp_dir().join("ludus-no-such-level");
        let why = fetch(&none, [0; 16], (8, 8), [0.0; 4], 0).err().unwrap();
        assert!(why.contains("scene.ludus"), "{why}");
        let mut seat = Seat::new(true);
        seat.around.front.go();
        seat.around.waits = true;
        assert!(seat.around.still());
        let mut levels = Levels::default();
        assert!(levels.go(0));
        assert_eq!(refused(&mut levels, Some(&mut seat.around), &why), "Level 1 did not open. The game goes on here.");
        assert!(!seat.around.still(), "the game goes on");
        assert_eq!((levels.open(), levels.asked()), (0, None));
        assert!(!levels.go(0), "not at once again");
    }

    #[test]
    fn a_level_the_player_chose_is_waited_for_and_begins_with_nothing_held() {
        let mut seat = Seat::new(true);
        seat.around.front.levels(vec!["One".into(), "Two".into()], true);
        seat.look(0, &window(&[], Some(true)), None);
        // Down to the levels, in, down to the second, and there.
        for pressed in [Pressed::Key(0x51), ENTER, Pressed::Key(0x51)] {
            assert_eq!(seat.down(1, pressed), Told::default());
        }
        let told = seat.down(2, ENTER);
        assert_eq!((told, seat.around.front.is_open()), (Told { level: Some(1), ..Default::default() }, false));
        seat.around.waits = true;
        assert!(seat.around.still());
        // The player clicked the old scene, and holds a key as it goes.
        scene(&mut seat.input, &[Heard::Focus { gained: true }]);
        seat.look(3, &window(&[(true, Button::UP)], Some(false)), None);
        seat.around.goes_on(1);
        seat.player.goes_on();
        seat.input = Input::default();
        assert!(!seat.around.still() && seat.player.held.is_empty());
        // Nobody left, so the new level is not paused.
        for now in [500, 1000, 1500, 2000] {
            seat.look(now, &Happened::default(), None);
        }
        assert!(!seat.around.front.is_open());
        seat.look(2100, &window(&[(true, Button::UP)], None), None);
        assert!(seat.input.held(Button::UP));
    }

    #[test]
    fn the_level_stands_a_moment_behind_the_title_and_then_time_does() {
        let mut seat = Seat::new(true);
        let still = (0..STANDS + 5).map(|_| seat.around.still()).collect::<Vec<_>>();
        assert_eq!(still.iter().filter(|still| !**still).count() as u32, STANDS - 1);
        seat.down(0, ENTER);
        assert!(!seat.around.still());
        seat.down(1, ESCAPE);
        assert!(seat.around.still(), "a pause holds at once");
    }
}
