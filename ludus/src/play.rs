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
//! in it is another window, the worker's, bound into this one by limend:
//! the game never sees its pixels, and a click there takes the keys there.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bevy_ecs::prelude::Resource;
use bevy_math::Vec2;
use fresco_client::{Connection, Event, JAILED_FRESCO_SOCKET};
use fresco_protocol::{RectParams, WindowHints};
use limen::client::Parent;
use limen::proto::ParentEvent;
use pergola_gamepad::{Button as PadButton, Change, Pads};

use crate::live::Live;
use crate::sound::{Mixer, Sounds, System};
use crate::anim::Clips;
use crate::{system, Button, Clock, Game, Heard, Index, Input, TICK_RATE};

/// Where in a game's bundle its cooked level is: `ludus-cook`'s
/// `scene.ludus` and `assets/`, as `cargo atrium` puts them there.
pub const LEVEL: &str = "assets/level";
/// The largest scene index a game reads.
const MAX_INDEX: u64 = 16 << 20;
/// How many bytes of scene a game asks to hold.
const SCENE_LIMIT: usize = 64 << 20;
/// The smallest a game's scene may be made, in points.
const SMALLEST: (u32, u32) = (320, 180);
/// The largest a scene may be asked for, a side, in points.
const LARGEST: u32 = 4096;
/// The margins of a window with a line of text: at the sides and below, and
/// above, where the line is.
const MARGIN: u32 = 16;
const HEADER: u32 = 40;
/// How long the compositor may take to answer.
const WAIT: Duration = Duration::from_secs(15);

impl Button {
    /// The button a key is, by its USB HID usage: the arrow keys and
    /// W A S D for the four directions, space for the action, and R to
    /// start again.
    pub fn of_key(hid_usage: u16) -> Option<Self> {
        Some(match hid_usage {
            0x50 | 0x04 => Self::LEFT,
            0x4f | 0x07 => Self::RIGHT,
            0x52 | 0x1a => Self::UP,
            0x51 | 0x16 => Self::DOWN,
            0x2c => Self::ACTION,
            0x15 => Self::AGAIN,
            _ => return None,
        })
    }
    /// The button a pad's is: its cross for the four directions, its lower
    /// button for the action, and Start to start again.
    fn of_pad(button: PadButton) -> Option<Self> {
        Some(match button {
            PadButton::DpadLeft => Self::LEFT,
            PadButton::DpadRight => Self::RIGHT,
            PadButton::DpadUp => Self::UP,
            PadButton::DpadDown => Self::DOWN,
            PadButton::South => Self::ACTION,
            PadButton::Start => Self::AGAIN,
            _ => return None,
        })
    }
}

/// What a game's window is made like.
pub struct Opening<'a> {
    pub title: &'a str,
    /// The scene's size in points, a side at most 4,096.
    pub scene: (u32, u32),
    /// Room above the scene for a line of text ([`Window::line`]), and a
    /// border around it. Without, the scene fills the window.
    pub line: bool,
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
    /// The font of the line above the scene, in a window that has one.
    font: Option<u32>,
    /// The whole window, in points.
    size: (f32, f32),
    /// The line of text on show.
    shown: Option<String>,
    /// The pads that are this window's while it has the keys.
    pads: Pads,
}

/// What the player did at the window since the last look.
#[derive(Default)]
pub struct Happened {
    /// Buttons that went down (`true`) or up, in order.
    pub buttons: Vec<(bool, Button)>,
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
                self.buttons.extend(Button::of_pad(button).map(|button| (pressed, button)));
            }
        }
        let sticks = pads.iter().map(|pad| Vec2::from(pad.stick(true)));
        self.stick = sticks.max_by(|a, b| a.length().total_cmp(&b.length())).unwrap_or(Vec2::ZERO);
    }
}

impl Window {
    pub fn open(opening: &Opening<'_>) -> Result<Self, String> {
        let (w, h) = (opening.scene.0.clamp(1, LARGEST), opening.scene.1.clamp(1, LARGEST));
        let (width, height) = if opening.line { (w + 2 * MARGIN, h + HEADER + MARGIN) } else { (w, h) };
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
        let font = if opening.line {
            let font = display.font_open("system-sans").map_err(|e| io("font", e))?.font_id;
            if font == 0 {
                return Err("window: the system font is not available".into());
            }
            Some(font)
        } else {
            None
        };
        let mut window = Self { display, id, token, font, size, shown: None, pads: Pads::new() };
        window.line(opening.title)?;
        Ok(window)
    }

    /// What names this window to limend, for a scene to be put in it.
    pub fn token(&self) -> [u8; 16] {
        self.token
    }

    /// The scene's place in the window, in points: x, y, width, height.
    fn scene_at(&self) -> [f32; 4] {
        let (x, y, bottom) = if self.font.is_some() { (MARGIN as f32, HEADER as f32, MARGIN as f32) } else { (0.0, 0.0, 0.0) };
        [x, y, (self.size.0 - 2.0 * x).max(1.0), (self.size.1 - y - bottom).max(1.0)]
    }

    /// The scene's place in the window, in the window's surface pixels.
    pub fn scene_rect(&self) -> [f32; 4] {
        let k = self.display.window_scale(self.id);
        self.scene_at().map(|side| side * k)
    }

    /// The scene's size in points.
    pub fn scene(&self) -> (u32, u32) {
        let [_, _, w, h] = self.scene_at();
        // A cast of a float saturates, and both are at least one.
        ((w.round() as u32).min(LARGEST), (h.round() as u32).min(LARGEST))
    }

    /// Draw the window's own picture, with `line` above the scene where
    /// there is room for one: the game's 2D, which is ordinary app drawing
    /// and never the worker's. A line already on show costs nothing.
    pub fn line(&mut self, line: &str) -> Result<(), String> {
        if self.shown.as_deref() == Some(line) {
            return Ok(());
        }
        let io = |e: std::io::Error| format!("window: draw: {e}");
        let k = self.display.window_scale(self.id);
        let rect = |x: f32, y: f32, w: f32, h: f32, rgb: [f32; 3]| RectParams {
            x: x * k,
            y: y * k,
            w: w * k,
            h: h * k,
            r: rgb[0],
            g: rgb[1],
            b: rgb[2],
            a: 1.0,
            radius: 0.0,
        };
        let [x, y, w, h] = self.scene_at();
        let mut frame = self.display.frame().map_err(io)?;
        if let Some(font) = self.font {
            frame.rect(rect(0.0, 0.0, self.size.0, self.size.1, [0.92, 0.94, 0.95])).map_err(io)?;
            // A dark border one point outside the scene; the scene covers its inside.
            frame.rect(rect(x - 1.0, y - 1.0, w + 2.0, h + 2.0, [0.20, 0.25, 0.28])).map_err(io)?;
            frame.text_run(font, 15.0 * k, x * k, 12.0 * k, [0.08, 0.12, 0.18, 1.0], line).map_err(io)?;
        } else {
            // What shows until the scene does.
            frame.rect(rect(x, y, w, h, [0.0; 3])).map_err(io)?;
        }
        frame.finish().map_err(io)?;
        self.display.window_present(self.id).map_err(io)?;
        self.shown = Some(line.to_owned());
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
                    out.buttons.extend(Button::of_key(hid_usage).map(|button| (pressed, button)));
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
            if let Some(line) = self.shown.take() {
                self.line(&line)?;
            }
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
    /// Put what the player did into `input`, which has already heard the
    /// scene's own events ([`Game::hear`]). How many buttons went down.
    pub fn take(&mut self, input: &mut Input, happened: &Happened) -> usize {
        input.set_stick(happened.stick);
        let had = self.keys;
        self.keys[0] = happened.focus.unwrap_or(self.keys[0]);
        let mut buttons = happened.buttons.clone();
        for event in input.happened() {
            match *event {
                Heard::Key { usage, pressed, repeat: false, .. } => buttons.extend(Button::of_key(usage).map(|button| (pressed, button))),
                Heard::Focus { gained } => self.keys[1] = gained,
                _ => (),
            }
        }
        // Keys gone to neither window, or some that were dropped on the
        // way: a key let go now would not be heard of.
        let deaf = had != self.keys && self.keys == [false; 2];
        if deaf || input.happened().contains(&Heard::Lost) {
            for button in std::mem::take(&mut self.held) {
                input.release(button);
            }
        }
        let mut downs = 0;
        for (press, button) in buttons {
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

/// What the window of a game is like.
pub struct Settings<'a> {
    pub title: &'a str,
    /// How large its scene opens, in points.
    pub size: (u32, u32),
    /// A line of text above the scene: the game's [`Headline`].
    pub line: bool,
    /// The game is heard: its [`Sounds`]. It needs the `audio` capability,
    /// and plays on in silence where the system has no sound.
    pub sound: bool,
}
impl Default for Settings<'_> {
    fn default() -> Self {
        Self { title: "Ludus", size: (1280, 720), line: false, sound: false }
    }
}

/// The line of text above the scene, for a game's systems to write.
#[derive(Resource, Default, Clone, Debug, PartialEq)]
pub struct Headline(pub String);

/// The game's bundle: the directory above the program's. In its jail that
/// is the root, which is also the answer when the system cannot name the
/// program's own path.
pub fn bundle() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/bin/game"));
    exe.parent().and_then(Path::parent).unwrap_or(Path::new("/")).to_path_buf()
}

/// The scene index of the cooked level in `level`.
fn index(level: &Path) -> Result<Index, String> {
    let path = level.join("scene.ludus");
    let say = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut bytes = Vec::new();
    let file = std::fs::File::open(&path).map_err(|e| say(&e))?;
    file.take(MAX_INDEX + 1).read_to_end(&mut bytes).map_err(|e| say(&e))?;
    if bytes.len() as u64 > MAX_INDEX {
        return Err(say(&"too large"));
    }
    Index::decode(&bytes).map_err(|e| say(&e))
}

/// Play the level in this program's bundle ([`LEVEL`]): open its window, have the system
/// start its scene, build the level, let `rules` add the game's systems,
/// which find its movements in [`Clips`], and run by the wall clock until the player closes the window.
pub fn play(settings: &Settings<'_>, rules: impl FnOnce(&mut Game) -> Result<(), String>) -> Result<(), String> {
    let level = bundle().join(LEVEL);
    let index = index(&level)?;
    let mut window = Window::open(&Opening { title: settings.title, scene: settings.size, line: settings.line, at: None })?;
    // limend keeps the scene for as long as this connection lasts.
    let mut limend = Parent::connect().map_err(|e| format!("limend: {e:?}"))?;
    let granted = system::scene(
        &mut limend,
        &system::Ask {
            window: window.token(),
            assets: Some(&level.join("assets")),
            extent: window.scene(),
            scene_limit: SCENE_LIMIT,
        },
    )
    .map_err(|e| format!("scene: {e}"))?;
    let embed = granted.embed;
    let place = |window: &Window, limend: &mut Parent| {
        limend.place(embed, Some(window.scene_rect())).map_err(|e| format!("limend: place: {e:?}"))
    };
    place(&window, &mut limend)?;
    let mut game = Game::open(granted.scene, &index, Clock::Wall).map_err(|e| e.to_string())?;
    game.listen().map_err(|e| e.to_string())?;
    game.app.insert_resource(Clips::of_level(&index, &level.join("assets"))?);
    // Only in a dev build that an editor's Run started.
    let mut live = Live::from_env(&mut game);
    rules(&mut game)?;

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
            place(&window, &mut limend)?;
        }
        while let Some(event) = limend.poll(Duration::ZERO).map_err(|e| format!("limend: {e:?}"))? {
            if matches!(event, ParentEvent::ChildLost { .. } | ParentEvent::Detached { .. }) {
                return Err("the scene worker is gone".into());
            }
        }
        game.hear().map_err(|e| e.to_string())?;
        player.take(&mut game.input(), &happened);
        if let Some(Err(gone)) = live.as_mut().map(|live| live.hear(&mut game)) {
            eprintln!("ludus: the editor: {gone}; the game plays on without it");
            live = None;
        }
        game.frame()?;
        let heard = game.app.world_mut().resource_mut::<Sounds>().take();
        if let Some(mixer) = &mut mixer {
            for (clip, gain) in heard {
                mixer.play(&clip, gain);
            }
            mixer.pump();
        }
        if settings.line {
            window.line(&game.app.world().resource::<Headline>().0)?;
        }
        if let Some(live) = &mut live {
            live.tell(&mut game);
        }
        // A frame that came late does not make the next ones hurry.
        due = (due + pace).max(Instant::now());
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    game.quit().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RIGHT: u16 = 0x4f;

    fn window(buttons: &[(bool, Button)], focus: Option<bool>) -> Happened {
        Happened { buttons: buttons.to_vec(), focus, ..Default::default() }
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
            (input.way(), input.held(Button::ACTION))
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

    #[test]
    fn a_bundle_without_a_level_or_with_a_broken_one_says_which_file() {
        let dir = std::env::temp_dir().join(format!("ludus-play-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(index(&dir).unwrap_err().contains("scene.ludus"));
        std::fs::write(dir.join("scene.ludus"), b"not a scene").unwrap();
        assert!(index(&dir).unwrap_err().contains("scene.ludus"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
