//! The game's own window on the compositor: ordinary app graphics, from
//! the game's jail, with a frame around the place where the scene goes. The
//! game never draws the scene and never sees its pixels; the scene worker's
//! window is bound into this one by whoever started both.

use std::time::{Duration, Instant};

use fresco_client::{Connection, Event, JAILED_FRESCO_SOCKET};
use fresco_protocol::{RectParams, WindowHints};

/// Where the scene sits inside the window, in logical points: a margin on
/// each side and a taller one above.
pub const SCENE_AT: (f32, f32) = (16.0, 40.0);
const MARGIN: u32 = 16;
const HEADER: u32 = 40;
const WAIT: Duration = Duration::from_secs(15);

/// The game's open window: it stays while this lives, and the player's
/// keys arrive on it.
pub struct Window {
    display: Connection,
    id: u32,
    font: u32,
    /// The scene's place and the whole window, in points.
    scene: (u32, u32),
    size: (u32, u32),
    /// The line of text on show.
    shown: String,
}

/// What the player did since the last look.
#[derive(Default)]
pub struct Happened {
    /// Buttons that went down (`true`) or up, in order.
    pub buttons: Vec<(bool, ludus::Button)>,
    /// The keys came to this window (`true`) or left it, if they moved.
    pub focus: Option<bool>,
    /// The window was asked to close, or is gone.
    pub closed: bool,
}

/// The keys the yard answers to, by USB HID usage: the arrow keys and
/// W A S D for the four directions, and space.
pub fn button(hid_usage: u16) -> Option<ludus::Button> {
    use ludus::Button;
    Some(match hid_usage {
        0x50 | 0x04 => Button::LEFT,
        0x4f | 0x07 => Button::RIGHT,
        0x52 | 0x1a => Button::UP,
        0x51 | 0x16 => Button::DOWN,
        0x2c => Button::ACTION,
        _ => return None,
    })
}

impl Window {
    /// Draw the window's own picture with `line` above the scene: the
    /// game's 2D, which is ordinary app drawing and never the worker's.
    /// A line already on show costs nothing.
    pub fn hud(&mut self, line: &str) -> Result<(), String> {
        if self.shown == line {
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
        // Sizes are at most a few thousand, exact in an f32.
        let (fw, fh) = (self.size.0 as f32, self.size.1 as f32);
        let (sw, sh) = (self.scene.0 as f32, self.scene.1 as f32);
        let font = self.font;
        let mut frame = self.display.frame().map_err(io)?;
        frame.rect(rect(0.0, 0.0, fw, fh, [0.92, 0.94, 0.95])).map_err(io)?;
        // A dark border one point outside the scene; the scene covers its inside.
        frame.rect(rect(SCENE_AT.0 - 1.0, SCENE_AT.1 - 1.0, sw + 2.0, sh + 2.0, [0.20, 0.25, 0.28])).map_err(io)?;
        frame.text_run(font, 15.0 * k, SCENE_AT.0 * k, 12.0 * k, [0.08, 0.12, 0.18, 1.0], line).map_err(io)?;
        frame.finish().map_err(io)?;
        self.display.window_present(self.id).map_err(io)?;
        self.shown = line.to_owned();
        Ok(())
    }

    /// The scene's size, in logical points.
    pub fn scene(&self) -> (u32, u32) {
        self.scene
    }

    /// Where the scene goes in this window, in the window's surface pixels.
    pub fn scene_rect(&self) -> [f32; 4] {
        let k = self.display.window_scale(self.id);
        // Sizes are at most a few thousand, exact in an f32.
        [SCENE_AT.0 * k, SCENE_AT.1 * k, self.scene.0 as f32 * k, self.scene.1 as f32 * k]
    }

    /// Take what the compositor has sent, without waiting. At most 256
    /// events a look; the rest wait for the next.
    pub fn happened(&mut self) -> Result<Happened, String> {
        let mut out = Happened::default();
        for _ in 0..256 {
            match self.display.poll_event().map_err(|e| format!("window: {e}"))? {
                None => break,
                Some(Event::Key { window_id, hid_usage, pressed, repeat: false, .. }) if window_id == self.id => {
                    if let Some(button) = button(hid_usage) {
                        out.buttons.push((pressed, button));
                    }
                }
                Some(Event::FocusChanged { window_id, gained, .. }) if window_id == self.id => out.focus = Some(gained),
                Some(Event::CloseRequested { window_id } | Event::WindowDestroyed { window_id })
                    if window_id == self.id =>
                {
                    out.closed = true
                }
                _ => (),
            }
        }
        Ok(out)
    }
}

/// Open the window described by the bundle's `window` file, "SCENE_WIDTH
/// SCENE_HEIGHT X Y" in logical points, and return it with its embed token.
pub fn open(text: &str) -> Result<(Window, u128), String> {
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    let [w, h, x, y] = words.as_slice() else {
        return Err("window: expected `WIDTH HEIGHT X Y`".into());
    };
    let number = |s: &str, most: u32| s.parse::<u32>().ok().filter(|n| *n <= most).ok_or("window: bad number".to_string());
    let (w, h) = (number(w, 4096)?.max(1), number(h, 4096)?.max(1));
    // At most 16,384: fits an i32.
    let (x, y) = (number(x, 16_384)? as i32, number(y, 16_384)? as i32);
    let (width, height) = (w + 2 * MARGIN, h + HEADER + MARGIN);

    let io = |what: &str, e: std::io::Error| format!("window: {what}: {e}");
    let mut display = Connection::connect(JAILED_FRESCO_SOCKET).map_err(|e| io("connect", e))?;
    display.set_read_timeout(Some(WAIT)).map_err(|e| io("timeout", e))?;
    let hints = WindowHints {
        min_size: Some((width, height)),
        server_decorations: Some(false),
        initial_position: Some((x, y)),
        ..Default::default()
    };
    let id = display.window_create(width, height, "Ludus yard".to_string(), hints).map_err(|e| io("create", e))?;
    let until = Instant::now() + WAIT;
    let token = loop {
        let left = until.checked_duration_since(Instant::now()).ok_or("window: no embed token")?;
        match display.wait_event(Some(left)).map_err(|e| io("event", e))? {
            Some(Event::EmbedToken { window_id, token }) if window_id == id => break token,
            Some(Event::CloseRequested { window_id }) if window_id == id => return Err("window: closed".into()),
            None => return Err("window: no embed token".into()),
            _ => (),
        }
    };
    let font = display.font_open("system-sans").map_err(|e| io("font", e))?.font_id;
    if font == 0 {
        return Err("window: the system font is not available".into());
    }
    let mut window = Window { display, id, font, scene: (w, h), size: (width, height), shown: String::new() };
    window.hud("Ludus yard")?;
    Ok((window, u128::from_be_bytes(token)))
}
