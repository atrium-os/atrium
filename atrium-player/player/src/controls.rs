//! The native controls (atrium-player.md §7), drawn in the player's own
//! window over the video layer: a floating Stone-glass HUD along the bottom
//! (plus a standalone-only top title/info HUD bar) using Atrium's Semantic
//! theme tokens and Phosphor Regular icons (`docs/design/atrium-visual-language.md`
//! §17). They hide after [`IDLE_HIDE`] idle seconds and come back on pointer
//! motion or a key; they stay up while paused or dragging.
//!
//! Drawn directly onto Fresco scene nodes so `FrescoSink` keeps owning
//! `fresco_client::Connection` for zero-copy `video_layer_*` playback and
//! Limen `--limen` embedding.
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use fresco_client::Connection;
use fresco_protocol::{GlyphInstance, GlyphRunParams, RectParams, TextureFormat};
use pergola::theme::{Mode, Semantic};
use pergola::widgets::phosphor;
use pergola::Color;

pub const BAR_H: f32 = 58.0;
pub const TOP_BAR_H: f32 = 38.0;
pub const HUD_MARGIN: f32 = 16.0;
pub const HUD_RADIUS: f32 = 10.0;
const INNER_PAD_X: f32 = 12.0;
const BTN_W: f32 = 28.0;
const BTN_H: f32 = 26.0;
const BTN_GAP: f32 = 4.0;
const SPEED_W: f32 = 40.0;
const VOL_W: f32 = 58.0;
const VOL_TRACK_H: f32 = 4.0;
const VOL_THUMB: f32 = 10.0;
const TRACK_H: f32 = 4.0;
const THUMB: f32 = 12.0;
const THUMB_HOVER: f32 = 14.0;
const APP_MARK_SIZE: f32 = 22.0;
const APP_MARK_RADIUS: f32 = 5.0;
const APP_MARK_BAR_W: f32 = 2.0;
const RANGES_MAX: usize = 16;
const SUB_LINES: usize = 4;
const TITLE_CHARS_MAX: usize = 256;
const MAX_FONT_BYTES: u64 = 4 * 1024 * 1024;
pub const IDLE_HIDE: Duration = Duration::from_secs(3);

/// Standard playback speed steps cycled by the speed pill.
pub const SPEEDS: &[f64] = &[0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

// Scene node IDs (the window's scene is ours alone; total worst-case ops < 75).
// Bottom floating stone-glass HUD pill.
const N_BAR_BORDER: u32 = 10;
const N_BAR_BG: u32 = 11;
const N_TRACK: u32 = 12;
const N_RANGE0: u32 = 16; // 16..32 (RANGES_MAX = 16)
const N_PLAYED: u32 = 35;
const N_THUMB_RING: u32 = 36;
const N_THUMB_CORE: u32 = 37;
const N_HOVER_PILL_BG: u32 = 38;
const N_HOVER_PILL_TEXT: u32 = 39;

// Transport & controls row.
const N_SKIP_BACK_BG: u32 = 40;
const N_SKIP_BACK_ICON: u32 = 41;
const N_PLAY_BG: u32 = 42;
const N_PLAY_ICON: u32 = 43;
const N_SKIP_FWD_BG: u32 = 44;
const N_SKIP_FWD_ICON: u32 = 45;
const N_TIME_TEXT: u32 = 46;
const N_MUTE_BG: u32 = 47;
const N_MUTE_ICON: u32 = 48;
const N_VOL_TRACK: u32 = 49;
const N_VOL_FILL: u32 = 50;
const N_VOL_THUMB: u32 = 51;
const N_SUB_BG: u32 = 52;
const N_SUB_ICON: u32 = 53;
const N_SPEED_BG: u32 = 54;
const N_SPEED_TEXT: u32 = 55;
const N_PIP_BG: u32 = 56;
const N_PIP_ICON: u32 = 57;
const N_FULL_BG: u32 = 58;
const N_FULL_ICON: u32 = 59;

// Subtitle lines: a backing box and a glyph run each.
const N_SUB_BG0: u32 = 60; // 60..64
const N_SUB0: u32 = 64; // 64..68

// Standalone-only top floating HUD bar.
const N_TOP_BORDER: u32 = 70;
const N_TOP_BG: u32 = 71;
const N_MARK_BORDER: u32 = 72;
const N_MARK_BG: u32 = 73;
const N_MARK_BAR: u32 = 74;
const N_MARK_ICON: u32 = 75;
const N_TITLE_TEXT: u32 = 76;
const N_INFO_BG: u32 = 77;
const N_INFO_ICON: u32 = 78;

// Standalone floating media-stats card.
const N_STATS_BORDER: u32 = 80;
const N_STATS_BG: u32 = 81;
const N_STATS_TITLE: u32 = 82;
const N_STATS_LINE0: u32 = 83; // 83..87 (4 lines)
const STATS_LINES: usize = 4;

/// All HUD (non-subtitle) node ids, cleared when the HUD hides.
const ALL_HUD_NODES: &[u32] = &[
    N_BAR_BORDER,
    N_BAR_BG,
    N_TRACK,
    N_PLAYED,
    N_THUMB_RING,
    N_THUMB_CORE,
    N_HOVER_PILL_BG,
    N_HOVER_PILL_TEXT,
    N_SKIP_BACK_BG,
    N_SKIP_BACK_ICON,
    N_PLAY_BG,
    N_PLAY_ICON,
    N_SKIP_FWD_BG,
    N_SKIP_FWD_ICON,
    N_TIME_TEXT,
    N_MUTE_BG,
    N_MUTE_ICON,
    N_VOL_TRACK,
    N_VOL_FILL,
    N_VOL_THUMB,
    N_SUB_BG,
    N_SUB_ICON,
    N_SPEED_BG,
    N_SPEED_TEXT,
    N_PIP_BG,
    N_PIP_ICON,
    N_FULL_BG,
    N_FULL_ICON,
    N_TOP_BORDER,
    N_TOP_BG,
    N_MARK_BORDER,
    N_MARK_BG,
    N_MARK_BAR,
    N_MARK_ICON,
    N_TITLE_TEXT,
    N_INFO_BG,
    N_INFO_ICON,
    N_STATS_BORDER,
    N_STATS_BG,
    N_STATS_TITLE,
    N_STATS_LINE0,
    N_STATS_LINE0 + 1,
    N_STATS_LINE0 + 2,
    N_STATS_LINE0 + 3,
];

const TOP_HUD_NODES: &[u32] = &[
    N_TOP_BORDER,
    N_TOP_BG,
    N_MARK_BORDER,
    N_MARK_BG,
    N_MARK_BAR,
    N_MARK_ICON,
    N_TITLE_TEXT,
    N_INFO_BG,
    N_INFO_ICON,
];

const STATS_CARD_NODES: &[u32] = &[
    N_STATS_BORDER,
    N_STATS_BG,
    N_STATS_TITLE,
    N_STATS_LINE0,
    N_STATS_LINE0 + 1,
    N_STATS_LINE0 + 2,
    N_STATS_LINE0 + 3,
];

/// The glyph atlas's texture slot on our connection.
const ATLAS_SLOT: u32 = 0x00A7_5B70;
static FONT: &[u8] = include_bytes!("../../../fonts/ibm-plex/IBMPlexSans.ttf");

/// Standard Atrium runtime & repo-fallback locations for `Phosphor.ttf`.
const PHOSPHOR_PATHS: &[&str] = &[
    "/usr/local/share/fonts/Phosphor.ttf",
    "/usr/local/share/fonts/ibm-plex/Phosphor.ttf",
    "/usr/local/share/fonts/phosphor/Phosphor.ttf",
    "/usr/share/fonts/atrium/phosphor/Phosphor.ttf",
    "fonts/phosphor/Phosphor.ttf",
    "../fonts/phosphor/Phosphor.ttf",
    "../../fonts/phosphor/Phosphor.ttf",
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Toggle,
    /// Seek to this fraction of the duration.
    Seek(f64),
    /// Step this many seconds.
    Step(f64),
    /// Change the volume by this delta (0 to 1 scale).
    Volume(f32),
    /// Set volume directly (0 to 1 scale, e.g. from the volume slider).
    SetVolume(f32),
    ToggleMute,
    /// Subtitles off, or back on.
    ToggleSubtitles,
    /// Set playback rate (e.g. `0.5`, `1.0`, `1.5`, `2.0`).
    SetRate(f64),
    /// A page's action (shift-N, shift-P): a `media_action` bit.
    PageAction(u16),
    /// Into picture-in-picture, or back.
    TogglePip,
    /// Toggle fit (letterbox) vs fill (cover).
    ToggleFullscreen,
    /// Toggle the standalone media-info stats card.
    ToggleInfo,
}

/// Live stream metadata displayed in the standalone floating Media Info card.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaInfo {
    pub video_size: Option<(u32, u32)>,
    pub bit_depth: u8,
    pub audio_rate: Option<u32>,
    pub audio_channels: u16,
    pub presented: u32,
    pub dropped: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DragMode {
    #[default]
    None,
    Scrubber,
    Volume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HoverTarget {
    #[default]
    None,
    Scrubber,
    SkipBack,
    PlayPause,
    SkipFwd,
    Mute,
    Volume,
    Subtitles,
    Speed,
    Pip,
    Fullscreen,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BoxRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl BoxRect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    fn cx(self) -> f32 {
        self.x + self.w / 2.0
    }
    fn cy(self) -> f32 {
        self.y + self.h / 2.0
    }
    fn right(self) -> f32 {
        self.x + self.w
    }
    fn bottom(self) -> f32 {
        self.y + self.h
    }
}

/// Single source of truth for HUD layout (in points), shared by drawing and hit-testing.
#[derive(Debug, Clone)]
struct HudLayout {
    bottom_pill: BoxRect,
    track_x0: f32,
    track_x1: f32,
    track_y: f32,
    scrubber_hit: BoxRect,
    skip_back: Option<BoxRect>,
    play_pause: BoxRect,
    skip_fwd: Option<BoxRect>,
    time_slot: Option<(f32, f32, f32)>,
    mute: BoxRect,
    volume_slider: Option<BoxRect>,
    subtitles: Option<BoxRect>,
    speed: Option<BoxRect>,
    pip: Option<BoxRect>,
    fullscreen: BoxRect,
    top_pill: Option<BoxRect>,
    app_mark: Option<BoxRect>,
    title_slot: Option<(f32, f32, f32)>,
    info_btn: Option<BoxRect>,
    stats_card: Option<BoxRect>,
}

/// Minimal scene target abstraction so unit tests can verify exact ops,
/// colors, and Phosphor glyph runs without a live `frescod`.
trait SceneTarget {
    fn scene_frame_begin(&mut self) -> io::Result<()>;
    fn scene_frame_end(&mut self) -> io::Result<()>;
    fn scene_node_rect(&mut self, id: u32, params: RectParams) -> io::Result<()>;
    fn scene_node_glyph_run(&mut self, id: u32, params: GlyphRunParams) -> io::Result<()>;
    fn scene_node_clear(&mut self, id: u32) -> io::Result<()>;
    fn upload_blob(&mut self, bytes: &[u8]) -> io::Result<[u8; 32]>;
    fn slot_set_texture(&mut self, slot: u32, hash: [u8; 32], w: u32, h: u32, fmt: TextureFormat) -> io::Result<()>;
    fn slot_update_region(&mut self, slot: u32, x: u32, y: u32, w: u32, h: u32, px: Vec<u8>) -> io::Result<()>;
}

impl SceneTarget for Connection {
    fn scene_frame_begin(&mut self) -> io::Result<()> {
        Connection::scene_frame_begin(self)
    }
    fn scene_frame_end(&mut self) -> io::Result<()> {
        Connection::scene_frame_end(self)
    }
    fn scene_node_rect(&mut self, id: u32, params: RectParams) -> io::Result<()> {
        Connection::scene_node_rect(self, id, params)
    }
    fn scene_node_glyph_run(&mut self, id: u32, params: GlyphRunParams) -> io::Result<()> {
        Connection::scene_node_glyph_run(self, id, params)
    }
    fn scene_node_clear(&mut self, id: u32) -> io::Result<()> {
        Connection::scene_node_clear(self, id)
    }
    fn upload_blob(&mut self, bytes: &[u8]) -> io::Result<[u8; 32]> {
        Connection::upload_blob(self, bytes)
    }
    fn slot_set_texture(&mut self, slot: u32, hash: [u8; 32], w: u32, h: u32, fmt: TextureFormat) -> io::Result<()> {
        Connection::slot_set_texture(self, slot, hash, w, h, fmt)
    }
    fn slot_update_region(&mut self, slot: u32, x: u32, y: u32, w: u32, h: u32, px: Vec<u8>) -> io::Result<()> {
        Connection::slot_update_region(self, slot, x, y, w, h, px)
    }
}

/// Format a timestamp in seconds as `MM:SS`, or `HH:MM:SS` when `>= 1h` or `force_hours`.
pub fn format_time(secs: f64, force_hours: bool) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return if force_hours { "00:00:00".into() } else { "00:00".into() };
    }
    let total = secs.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if force_hours || h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Format `position / duration` (or just `position` if duration is unknown).
pub fn format_time_pair(position_s: f64, duration_s: f64) -> String {
    let show_h = (duration_s.is_finite() && duration_s >= 3600.0) || (position_s.is_finite() && position_s >= 3600.0);
    if duration_s.is_finite() && duration_s > 0.0 {
        format!("{} / {}", format_time(position_s, show_h), format_time(duration_s, show_h))
    } else {
        format_time(position_s, show_h)
    }
}

/// Format playback rate for the speed pill (`1×`, `0.5×`, `1.25×`, ...).
pub fn format_speed(rate: f64) -> String {
    if !rate.is_finite() || rate <= 0.0 {
        return "1×".into();
    }
    let rounded = (rate * 100.0).round() as i64;
    if rounded % 100 == 0 {
        format!("{}×", rounded / 100)
    } else if rounded % 10 == 0 {
        format!("{}.{}×", rounded / 100, (rounded % 100) / 10)
    } else {
        format!("{}.{:02}×", rounded / 100, rounded % 100)
    }
}

/// Next playback speed in [`SPEEDS`] after `current`, wrapping to `0.5×`.
pub fn next_speed(current: f64) -> f64 {
    for &s in SPEEDS {
        if s > current + 0.01 {
            return s;
        }
    }
    SPEEDS[0]
}

fn sanitize_label(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(TITLE_CHARS_MAX).collect()
}

/// Load `Phosphor.ttf` from standard Atrium font paths or repo fallback.
/// Never panics if missing or unreadable.
fn load_phosphor_face() -> Option<pergola::glyphs::Face> {
    let read_valid = |p: &Path| -> Option<pergola::glyphs::Face> {
        let meta = std::fs::metadata(p).ok()?;
        if meta.len() == 0 || meta.len() > MAX_FONT_BYTES {
            return None;
        }
        let bytes = std::fs::read(p).ok()?;
        swash::FontRef::from_index(&bytes, 0)?;
        Some(pergola::glyphs::Face::new(bytes, 0))
    };
    for &path in PHOSPHOR_PATHS {
        if let Some(face) = read_valid(Path::new(path)) {
            return Some(face);
        }
    }
    let manifest_fallback = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fonts/phosphor/Phosphor.ttf");
    read_valid(&manifest_fallback)
}

#[derive(Debug, Clone, PartialEq, Default)]
struct Drawn {
    visible: bool,
    embedded: bool,
    dark_theme: bool,
    playing: bool,
    size: (u32, u32),
    /// The window's scale in thousandths.
    scale_milli: u32,
    /// In tenths of a pixel, so tiny moves don't redraw.
    played: i32,
    ranges: Vec<(i32, i32)>,
    subtitles: Vec<String>,
    subtitles_on: bool,
    volume_pct: u8,
    muted: bool,
    rate_centi: u16,
    pip_button: bool,
    fullscreen: bool,
    info_open: bool,
    title: String,
    time_label: String,
    hover: HoverTarget,
    /// Hover/drag seek preview `(x_tenths, formatted_time)` when active.
    seek_preview: Option<(i32, String)>,
    /// Included only when `info_open` is true so frame-count ticks don't redraw a closed card.
    media_info: Option<MediaInfo>,
}

pub struct Controls {
    /// The window's size in points: the controls lay out in points and
    /// draw in device pixels at `scale` (resolution-independence.md §3).
    pub size: (f32, f32),
    /// Device px per pt.
    pub scale: f32,
    /// System appearance theme (`pergola::window::theme_for(&conn.appearance())`).
    pub theme: Semantic,
    /// True when running as a Limen `--limen` embedded child (no standalone top HUD).
    pub embedded: bool,
    pub playing: bool,
    pub duration_s: f64,
    pub position_s: f64,
    /// Volume on `0.0..=1.0`.
    pub volume: f32,
    pub muted: bool,
    /// Playback speed (`1.0` normal).
    pub rate: f64,
    /// Buffered ranges in seconds, merged over tracks.
    pub buffered: Vec<(f64, f64)>,
    /// Subtitle lines to show now (at most four), top to bottom.
    pub subtitles: Vec<String>,
    /// Whether subtitles/captions are currently enabled.
    pub subtitles_on: bool,
    /// A picture-in-picture button at the right of the bar (an embedded
    /// player with video).
    pub pip_button: bool,
    /// Whether video is expanded to fill/cover (`CORNERS_IN`) vs fit (`CORNERS_OUT`).
    pub fullscreen: bool,
    /// Media title shown in the standalone top floating HUD bar.
    pub title: String,
    /// Whether the standalone floating Media Info stats card is open.
    pub info_open: bool,
    /// Live video/audio/frame stats for the standalone Media Info card.
    pub media_info: MediaInfo,
    shown_until: Instant,
    hover_pos: Option<(f32, f32)>,
    drag: DragMode,
    drawn: Option<Drawn>,
    text: Option<Text>,
}

/// Shaped text and Phosphor icons for the controls: IBM Plex Sans + Phosphor
/// Regular, shaped here with swash and drawn as Fresco glyph runs from
/// Pergola's shared R8 atlas (text is the app's to shape, not frescod's).
struct Text {
    face: pergola::glyphs::Face,
    icon_face: Option<pergola::glyphs::Face>,
    atlas: pergola::glyphs::Atlas,
    shaper: swash::shape::ShapeContext,
    bound: bool,
}

impl Text {
    fn new() -> Self {
        Text {
            face: pergola::glyphs::Face::from_static(FONT, 0),
            icon_face: load_phosphor_face(),
            atlas: pergola::glyphs::Atlas::new(),
            shaper: swash::shape::ShapeContext::new(),
            bound: false,
        }
    }

    /// Glyphs of `s` at `size` px from a pen at 0, and the run's width.
    fn shape(&mut self, s: &str, size: f32) -> (Vec<pergola::glyphs::Glyph>, f32) {
        self.shape_opts(s, size, false)
    }

    /// Glyphs of `s` with optional OpenType tabular numerals (`tnum`).
    fn shape_opts(&mut self, s: &str, size: f32, tabular: bool) -> (Vec<pergola::glyphs::Glyph>, f32) {
        let Some(font) = swash::FontRef::from_index(FONT, 0) else { return (Vec::new(), 0.0) };
        let mut builder = self.shaper.builder(font).size(size);
        if tabular {
            builder = builder.features(&[("tnum", 1u16)]);
        }
        let mut sh = builder.build();
        sh.add_str(s);
        let (mut out, mut x) = (Vec::new(), 0f32);
        sh.shape_with(|cluster| {
            for g in cluster.glyphs {
                out.push(pergola::glyphs::Glyph { id: g.id, dx: x + g.x, dy: -g.y });
                x += g.advance;
            }
        });
        (out, x)
    }

    /// Shape `s` truncated with `…` so its width fits in `max_w` px.
    fn shape_truncated(&mut self, s: &str, size: f32, max_w: f32) -> (Vec<pergola::glyphs::Glyph>, f32) {
        if max_w <= 0.0 {
            return (Vec::new(), 0.0);
        }
        let clean = sanitize_label(s);
        let (glyphs, w) = self.shape(&clean, size);
        if w <= max_w {
            return (glyphs, w);
        }
        let chars: Vec<char> = clean.chars().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut candidate: String = chars[..mid].iter().collect();
            candidate.push('…');
            let (_, cw) = self.shape(&candidate, size);
            if cw <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if lo == 0 {
            let (eg, ew) = self.shape("…", size);
            return if ew <= max_w { (eg, ew) } else { (Vec::new(), 0.0) };
        }
        let mut out_s: String = chars[..lo].iter().collect();
        out_s.push('…');
        self.shape(&out_s, size)
    }

    fn flush_atlas<S: SceneTarget>(&mut self, c: &mut S) -> io::Result<()> {
        use pergola::glyphs::{ATLAS_H, ATLAS_W};
        if !self.bound {
            let _ = self.atlas.take_dirty();
            let hash = c.upload_blob(self.atlas.pixels())?;
            c.slot_set_texture(ATLAS_SLOT, hash, ATLAS_W, ATLAS_H, TextureFormat::R8Unorm)?;
            self.bound = true;
        } else if let Some((y, rows, px)) = self.atlas.take_dirty() {
            let px = px.to_vec();
            c.slot_update_region(ATLAS_SLOT, 0, y, ATLAS_W, rows, px)?;
        }
        Ok(())
    }

    /// A text glyph run at `origin` (baseline) in `color`, uploading what the atlas gained.
    fn run<S: SceneTarget>(
        &mut self,
        c: &mut S,
        glyphs: &[pergola::glyphs::Glyph],
        size: f32,
        origin: (f32, f32),
        color: Color,
    ) -> io::Result<GlyphRunParams> {
        use pergola::glyphs::{ATLAS_H, ATLAS_W};
        let mut out = Vec::with_capacity(glyphs.len());
        for g in glyphs {
            if let Some(e) = self.atlas.glyph(&self.face, size, g.id) {
                out.push(GlyphInstance {
                    dx: g.dx.round(),
                    dy: g.dy.round(),
                    atlas_u: e.u,
                    atlas_v: e.v,
                    atlas_w: e.w,
                    atlas_h: e.h,
                    bearing_x: e.left,
                    bearing_y: e.top,
                });
            }
        }
        self.flush_atlas(c)?;
        Ok(GlyphRunParams {
            x: origin.0.round(),
            y: origin.1.round(),
            atlas_slot_id: ATLAS_SLOT,
            atlas_width: ATLAS_W,
            atlas_height: ATLAS_H,
            r: color.r,
            g: color.g,
            b: color.b,
            a: color.a,
            glyphs: out,
        })
    }

    /// One Phosphor icon glyph mathematically centered at `(cx, cy)` device px.
    /// Falls back gracefully to a short Sans label if `Phosphor.ttf` is absent.
    fn icon_run<S: SceneTarget>(
        &mut self,
        c: &mut S,
        ch: char,
        fallback: &str,
        size: f32,
        center: (f32, f32),
        color: Color,
    ) -> io::Result<Option<GlyphRunParams>> {
        use pergola::glyphs::{ATLAS_H, ATLAS_W};
        if let Some(icon_face) = self.icon_face.clone() {
            if let Some(font) = swash::FontRef::from_index(icon_face.bytes(), icon_face.index() as usize) {
                let gid = font.charmap().map(ch);
                if gid != 0 {
                    if let Some(e) = self.atlas.glyph(&icon_face, size, gid) {
                        self.flush_atlas(c)?;
                        let x = (center.0 - e.left - e.w as f32 / 2.0).round();
                        let y = (center.1 + e.top - e.h as f32 / 2.0).round();
                        return Ok(Some(GlyphRunParams {
                            x,
                            y,
                            atlas_slot_id: ATLAS_SLOT,
                            atlas_width: ATLAS_W,
                            atlas_height: ATLAS_H,
                            r: color.r,
                            g: color.g,
                            b: color.b,
                            a: color.a,
                            glyphs: vec![GlyphInstance {
                                dx: 0.0,
                                dy: 0.0,
                                atlas_u: e.u,
                                atlas_v: e.v,
                                atlas_w: e.w,
                                atlas_h: e.h,
                                bearing_x: e.left,
                                bearing_y: e.top,
                            }],
                        }));
                    }
                }
            }
        }
        // Graceful fallback when Phosphor.ttf is unavailable.
        let fb_size = (size * 0.72).max(10.0);
        let (glyphs, w) = self.shape(fallback, fb_size);
        if glyphs.is_empty() {
            return Ok(None);
        }
        let origin = (center.0 - w / 2.0, center.1 + 0.349 * fb_size);
        self.run(c, &glyphs, fb_size, origin, color).map(Some)
    }
}

/// Convert a Semantic `Color` + point rect to snapped device-px `RectParams`.
fn snap_color_rect(x: f32, y: f32, w: f32, h: f32, k: f32, c: Color, radius: f32) -> RectParams {
    let (sx, sy, sw, sh) = pergola::surface::snap_rect(x, y, w, h, k);
    RectParams { x: sx, y: sy, w: sw, h: sh, r: c.r, g: c.g, b: c.b, a: c.a, radius: radius * k }
}

impl Controls {
    pub fn new(size: (u32, u32)) -> Self {
        Controls {
            size: (size.0 as f32, size.1 as f32),
            scale: 1.0,
            theme: Semantic::DARK,
            embedded: false,
            playing: false,
            duration_s: 0.0,
            position_s: 0.0,
            volume: 1.0,
            muted: false,
            rate: 1.0,
            buffered: Vec::new(),
            subtitles: Vec::new(),
            subtitles_on: true,
            pip_button: false,
            fullscreen: false,
            title: String::new(),
            info_open: false,
            media_info: MediaInfo::default(),
            shown_until: Instant::now() + IDLE_HIDE,
            hover_pos: None,
            drag: DragMode::None,
            drawn: None,
            text: None,
        }
    }

    /// Pointer motion or a key: show for a while.
    pub fn poke(&mut self) {
        self.shown_until = Instant::now() + IDLE_HIDE;
    }

    pub fn visible(&self) -> bool {
        !self.playing || self.drag != DragMode::None || Instant::now() < self.shown_until
    }

    fn layout(&self) -> HudLayout {
        let (w, h) = self.size;
        let margin = if w < 240.0 || h < 140.0 { 8.0 } else { HUD_MARGIN };
        let pill_w = (w - 2.0 * margin).max(120.0);
        let pill_x = ((w - pill_w) / 2.0).max(0.0);
        let pill_y = (h - margin - BAR_H).max(0.0);
        let bottom_pill = BoxRect::new(pill_x, pill_y, pill_w, BAR_H);

        // Row 1: full-width scrubber track inside bottom pill.
        let track_x0 = pill_x + INNER_PAD_X;
        let track_x1 = (pill_x + pill_w - INNER_PAD_X).max(track_x0 + 1.0);
        let track_y = pill_y + 14.0;
        let scrubber_hit = BoxRect::new(track_x0 - THUMB / 2.0, pill_y + 2.0, (track_x1 - track_x0) + THUMB, 22.0);

        // Row 2: transport & controls row.
        let ctrl_y = pill_y + 39.0;
        let btn_top = ctrl_y - BTN_H / 2.0;

        // Left cluster: [SkipBack] Play/Pause [SkipFwd] [Time]
        let mut lx = pill_x + INNER_PAD_X;
        let show_skip = pill_w >= 240.0;
        let skip_back = if show_skip {
            let r = BoxRect::new(lx, btn_top, BTN_W, BTN_H);
            lx += BTN_W + BTN_GAP;
            Some(r)
        } else {
            None
        };
        let play_pause = BoxRect::new(lx, btn_top, BTN_W, BTN_H);
        lx += BTN_W + BTN_GAP;
        let skip_fwd = if show_skip {
            let r = BoxRect::new(lx, btn_top, BTN_W, BTN_H);
            lx += BTN_W + BTN_GAP;
            Some(r)
        } else {
            None
        };

        // Right cluster (packed right-to-left): [Mute] [VolSlider] [Subtitles] [Speed] [PiP] Fullscreen
        let mut rx = pill_x + pill_w - INNER_PAD_X;
        rx -= BTN_W;
        let fullscreen = BoxRect::new(rx, btn_top, BTN_W, BTN_H);

        let pip = if self.pip_button {
            rx -= BTN_GAP + BTN_W;
            Some(BoxRect::new(rx, btn_top, BTN_W, BTN_H))
        } else {
            None
        };

        let speed = if pill_w >= 340.0 {
            rx -= BTN_GAP + SPEED_W;
            Some(BoxRect::new(rx, btn_top + 1.0, SPEED_W, BTN_H - 2.0))
        } else {
            None
        };

        let subtitles = if pill_w >= 260.0 {
            rx -= BTN_GAP + BTN_W;
            Some(BoxRect::new(rx, btn_top, BTN_W, BTN_H))
        } else {
            None
        };

        let volume_slider = if pill_w >= 440.0 {
            rx -= BTN_GAP + 2.0 + VOL_W;
            Some(BoxRect::new(rx, btn_top, VOL_W, BTN_H))
        } else {
            None
        };

        rx -= BTN_GAP + BTN_W;
        let mute = BoxRect::new(rx, btn_top, BTN_W, BTN_H);

        // Time readout gets whatever breathing room remains between left & right clusters.
        let time_x = lx + 6.0;
        let time_max_w = rx - 8.0 - time_x;
        let time_slot = if time_max_w >= 40.0 { Some((time_x, ctrl_y, time_max_w)) } else { None };

        // Standalone-only top floating HUD bar (`!embedded`).
        let show_top = !self.embedded && h >= TOP_BAR_H + BAR_H + 3.0 * margin;
        let (top_pill, app_mark, title_slot, info_btn, stats_card) = if show_top {
            let tp = BoxRect::new(pill_x, margin, pill_w, TOP_BAR_H);
            let mark = BoxRect::new(tp.x + 10.0, tp.y + (TOP_BAR_H - APP_MARK_SIZE) / 2.0, APP_MARK_SIZE, APP_MARK_SIZE);
            let info = BoxRect::new(tp.right() - 10.0 - BTN_W, tp.y + (TOP_BAR_H - BTN_H) / 2.0, BTN_W, BTN_H);
            let tx = mark.right() + 10.0;
            let tw = info.x - 10.0 - tx;
            let title = if tw >= 24.0 { Some((tx, tp.cy(), tw)) } else { None };
            let card = if self.info_open {
                let cw = 248.0f32.min(pill_w);
                let ch = 108.0f32;
                let cy = tp.bottom() + 8.0;
                if cy + ch <= bottom_pill.y - 6.0 {
                    Some(BoxRect::new(tp.right() - cw, cy, cw, ch))
                } else {
                    None
                }
            } else {
                None
            };
            (Some(tp), Some(mark), title, Some(info), card)
        } else {
            (None, None, None, None, None)
        };

        HudLayout {
            bottom_pill,
            track_x0,
            track_x1,
            track_y,
            scrubber_hit,
            skip_back,
            play_pause,
            skip_fwd,
            time_slot,
            mute,
            volume_slider,
            subtitles,
            speed,
            pip,
            fullscreen,
            top_pill,
            app_mark,
            title_slot,
            info_btn,
            stats_card,
        }
    }

    fn track(&self) -> (f32, f32, f32) {
        let l = self.layout();
        (l.track_x0, l.track_x1, l.track_y)
    }

    fn x_of(&self, secs: f64) -> f32 {
        let (x0, x1, _) = self.track();
        let f = if self.duration_s > 0.0 && secs.is_finite() { (secs / self.duration_s).clamp(0.0, 1.0) } else { 0.0 };
        x0 + (x1 - x0) * f as f32
    }

    fn vol_track(r: BoxRect) -> (f32, f32, f32) {
        (r.x + 5.0, (r.right() - 5.0).max(r.x + 6.0), r.cy())
    }

    fn hover_target(&self, l: &HudLayout) -> HoverTarget {
        match self.drag {
            DragMode::Scrubber => return HoverTarget::Scrubber,
            DragMode::Volume => return HoverTarget::Volume,
            DragMode::None => {}
        }
        let Some((x, y)) = self.hover_pos else { return HoverTarget::None };
        if l.scrubber_hit.contains(x, y) {
            return HoverTarget::Scrubber;
        }
        if l.skip_back.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::SkipBack;
        }
        if l.play_pause.contains(x, y) {
            return HoverTarget::PlayPause;
        }
        if l.skip_fwd.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::SkipFwd;
        }
        if l.mute.contains(x, y) {
            return HoverTarget::Mute;
        }
        if l.volume_slider.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::Volume;
        }
        if l.subtitles.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::Subtitles;
        }
        if l.speed.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::Speed;
        }
        if l.pip.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::Pip;
        }
        if l.fullscreen.contains(x, y) {
            return HoverTarget::Fullscreen;
        }
        if l.info_btn.is_some_and(|r| r.contains(x, y)) {
            return HoverTarget::Info;
        }
        HoverTarget::None
    }

    /// Pointer motion in window-local points: reveals controls, updates hover
    /// preview, and emits continuous Seek / SetVolume actions while dragging.
    pub fn motion(&mut self, x: f32, y: f32) -> Option<Action> {
        self.poke();
        self.hover_pos = Some((x, y));
        let l = self.layout();
        match self.drag {
            DragMode::Scrubber if self.duration_s > 0.0 => {
                let frac = (((x - l.track_x0) / (l.track_x1 - l.track_x0)) as f64).clamp(0.0, 1.0);
                Some(Action::Seek(frac))
            }
            DragMode::Volume => {
                if let Some(vr) = l.volume_slider {
                    let (vx0, vx1, _) = Self::vol_track(vr);
                    let vol = ((x - vx0) / (vx1 - vx0)).clamp(0.0, 1.0);
                    return Some(Action::SetVolume(vol));
                }
                None
            }
            _ => None,
        }
    }

    /// Pointer button release: ends any scrubber or volume slider drag.
    pub fn release(&mut self) {
        self.drag = DragMode::None;
    }

    /// What a primary press at `(x, y)` points means.
    pub fn press(&mut self, x: f32, y: f32) -> Option<Action> {
        let was_visible = self.visible();
        self.poke();
        self.hover_pos = Some((x, y));
        self.drag = DragMode::None;
        let (w, h) = self.size;
        if !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
            return None;
        }
        let l = self.layout();

        // Standalone top floating HUD bar & open stats card.
        if was_visible {
            if let Some(info_r) = l.info_btn {
                if info_r.contains(x, y) {
                    self.info_open = !self.info_open;
                    return Some(Action::ToggleInfo);
                }
            }
            if l.top_pill.is_some_and(|r| r.contains(x, y)) || l.stats_card.is_some_and(|r| r.contains(x, y)) {
                return None;
            }
        }

        // Bottom floating HUD pill hit area.
        if l.bottom_pill.contains(x, y) || l.scrubber_hit.contains(x, y) {
            if !was_visible {
                // First touch of a hidden bar only shows it.
                return None;
            }
            if l.scrubber_hit.contains(x, y) {
                if self.duration_s > 0.0 {
                    self.drag = DragMode::Scrubber;
                    let frac = (((x - l.track_x0) / (l.track_x1 - l.track_x0)) as f64).clamp(0.0, 1.0);
                    return Some(Action::Seek(frac));
                }
                return None;
            }
            if l.skip_back.is_some_and(|r| r.contains(x, y)) {
                return Some(Action::Step(-10.0));
            }
            if l.play_pause.contains(x, y) {
                return Some(Action::Toggle);
            }
            if l.skip_fwd.is_some_and(|r| r.contains(x, y)) {
                return Some(Action::Step(10.0));
            }
            if l.mute.contains(x, y) {
                return Some(Action::ToggleMute);
            }
            if let Some(vr) = l.volume_slider {
                if vr.contains(x, y) {
                    self.drag = DragMode::Volume;
                    let (vx0, vx1, _) = Self::vol_track(vr);
                    let vol = ((x - vx0) / (vx1 - vx0)).clamp(0.0, 1.0);
                    return Some(Action::SetVolume(vol));
                }
            }
            if l.subtitles.is_some_and(|r| r.contains(x, y)) {
                return Some(Action::ToggleSubtitles);
            }
            if l.speed.is_some_and(|r| r.contains(x, y)) {
                return Some(Action::SetRate(next_speed(self.rate)));
            }
            if l.pip.is_some_and(|r| r.contains(x, y)) {
                return Some(Action::TogglePip);
            }
            if l.fullscreen.contains(x, y) {
                return Some(Action::ToggleFullscreen);
            }
            return None;
        }

        // Click on the video picture itself: play/pause.
        Some(Action::Toggle)
    }

    /// A key press, by HID usage, with Fresco's modifier byte (HID: Shift
    /// is 0x02 or 0x20).
    pub fn key(&mut self, hid_usage: u16, modifiers: u8) -> Option<Action> {
        self.poke();
        if modifiers & 0x22 != 0 {
            return match hid_usage {
                0x11 => Some(Action::PageAction(limen::media_player::media_action::NEXT_TRACK)), // N
                0x13 => Some(Action::PageAction(limen::media_player::media_action::PREVIOUS_TRACK)), // P
                _ => None,
            };
        }
        // The keys most players share (YouTube's set, mostly).
        match hid_usage {
            0x2C | 0x0E => Some(Action::Toggle),     // space, k
            0x4F => Some(Action::Step(5.0)),         // right
            0x50 => Some(Action::Step(-5.0)),        // left
            0x0F => Some(Action::Step(10.0)),        // l
            0x0D => Some(Action::Step(-10.0)),       // j
            0x52 => Some(Action::Volume(0.05)),      // up
            0x51 => Some(Action::Volume(-0.05)),     // down
            0x10 => Some(Action::ToggleMute),        // m
            0x06 => Some(Action::ToggleSubtitles),   // c
            0x0C => Some(Action::TogglePip),         // i
            0x09 => Some(Action::ToggleFullscreen),  // f
            0x4A => Some(Action::Seek(0.0)),         // home
            0x4D => Some(Action::Seek(1.0)),         // end
            0x27 => Some(Action::Seek(0.0)),         // 0
            // 1 to 9: a tenth of the way per digit.
            0x1E..=0x26 => Some(Action::Seek((hid_usage - 0x1D) as f64 / 10.0)),
            _ => None,
        }
    }

    fn state(&self) -> Drawn {
        let l = self.layout();
        let hover = self.hover_target(&l);
        let mut ranges: Vec<(i32, i32)> = self
            .buffered
            .iter()
            .map(|&(a, b)| ((self.x_of(a) * 10.0) as i32, (self.x_of(b) * 10.0) as i32))
            .filter(|(a, b)| b > a)
            .collect();
        ranges.truncate(RANGES_MAX);
        let mut subtitles = self.subtitles.iter().flat_map(|s| s.lines()).map(str::to_string).collect::<Vec<_>>();
        subtitles.truncate(SUB_LINES);

        let seek_preview = if hover == HoverTarget::Scrubber && self.duration_s > 0.0 {
            self.hover_pos.map(|(hx, _)| {
                let cx = hx.clamp(l.track_x0, l.track_x1);
                let frac = (((cx - l.track_x0) / (l.track_x1 - l.track_x0)) as f64).clamp(0.0, 1.0);
                let show_h = self.duration_s >= 3600.0;
                ((cx * 10.0).round() as i32, format_time(frac * self.duration_s, show_h))
            })
        } else {
            None
        };

        let title = if self.embedded {
            String::new()
        } else {
            let clean = sanitize_label(&self.title);
            if clean.is_empty() {
                "Media Player".into()
            } else {
                clean
            }
        };

        Drawn {
            visible: self.visible(),
            embedded: self.embedded,
            dark_theme: self.theme.mode == Mode::Dark,
            playing: self.playing,
            size: (self.size.0.round() as u32, self.size.1.round() as u32),
            scale_milli: (self.scale * 1000.0).round() as u32,
            played: (self.x_of(self.position_s) * 10.0) as i32,
            ranges,
            subtitles,
            subtitles_on: self.subtitles_on,
            volume_pct: (self.volume.clamp(0.0, 1.0) * 100.0).round() as u8,
            muted: self.muted,
            rate_centi: (self.rate.clamp(0.25, 4.0) * 100.0).round() as u16,
            pip_button: self.pip_button,
            fullscreen: self.fullscreen,
            info_open: !self.embedded && self.info_open,
            title,
            time_label: format_time_pair(self.position_s, self.duration_s),
            hover,
            seek_preview,
            media_info: (!self.embedded && self.info_open).then(|| self.media_info.clone()),
        }
    }

    /// Subtitle lines, centred near the bottom (above the floating HUD when
    /// visible), each on a translucent dark stone backing box.
    fn draw_subtitles<S: SceneTarget>(&mut self, c: &mut S, st: &Drawn) -> io::Result<()> {
        let hud = Semantic::DARK;
        let k = self.scale;
        let (w, h) = (self.size.0 * k, self.size.1 * k);
        let size = (self.size.1 * 0.05).clamp(14.0, 48.0) * k;
        let line_h = size * 1.35;
        let clearance = if st.visible { (HUD_MARGIN + BAR_H + 8.0) * k } else { 0.0 };
        let bottom = h - clearance - size * 0.8;
        let n = st.subtitles.len();
        let text = self.text.get_or_insert_with(Text::new);
        let bg_col = hud.bg_canvas().with_alpha(0.78);
        let fg_col = hud.text_primary();
        for i in 0..SUB_LINES {
            let (bg, run) = (N_SUB_BG0 + i as u32, N_SUB0 + i as u32);
            let Some(line) = st.subtitles.get(i) else {
                c.scene_node_clear(bg)?;
                c.scene_node_clear(run)?;
                continue;
            };
            let (glyphs, width) = text.shape(line, size);
            // Wider than the window: the line is cut by the edges, not wrapped.
            let x = ((w - width) / 2.0).max(4.0 * k).round();
            let baseline = (bottom - (n - 1 - i) as f32 * line_h).round();
            let pad = size * 0.25;
            c.scene_node_rect(
                bg,
                RectParams {
                    x: x - pad,
                    y: baseline - size * 0.95,
                    w: width + 2.0 * pad,
                    h: line_h,
                    r: bg_col.r,
                    g: bg_col.g,
                    b: bg_col.b,
                    a: bg_col.a,
                    radius: 4.0 * k,
                },
            )?;
            let params = text.run(c, &glyphs, size, (x, baseline), fg_col)?;
            c.scene_node_glyph_run(run, params)?;
        }
        Ok(())
    }

    /// Redraw if anything visible changed.
    pub fn draw(&mut self, c: &mut Connection) -> io::Result<()> {
        self.draw_to(c)
    }

    fn draw_to<S: SceneTarget>(&mut self, c: &mut S) -> io::Result<()> {
        let st = self.state();
        if self.drawn.as_ref() == Some(&st) {
            return Ok(());
        }
        let was = self.drawn.replace(st.clone());
        c.scene_frame_begin()?;
        if was.as_ref().map_or(true, |w| w.subtitles != st.subtitles || w.size != st.size || w.visible != st.visible) {
            self.draw_subtitles(c, &st)?;
        }
        if !st.visible {
            if was.is_some_and(|w| w.visible) {
                for &n in ALL_HUD_NODES {
                    c.scene_node_clear(n)?;
                }
                for n in N_RANGE0..N_RANGE0 + RANGES_MAX as u32 {
                    c.scene_node_clear(n)?;
                }
            }
            return c.scene_frame_end();
        }

        // Semantic tokens: translucent dark stone glass over video, Romanesque
        // amber-bronze accent_fill for scrubber/volume, brand_* for AppMark.
        let hud = Semantic::DARK;
        let theme = self.theme;
        let glass_bg = hud.bg_elevated().with_alpha(0.88);
        let glass_card_bg = hud.bg_elevated().with_alpha(0.92);
        let glass_border = hud.border_strong().with_alpha(0.75);
        let fg_primary = hud.text_primary();
        let fg_secondary = hud.text_secondary();
        let accent_fill = theme.accent_fill();
        let accent_bg = hud.accent_bg().with_alpha(0.90);
        let accent_fg = hud.accent_fg();
        let on_accent = theme.text_on_accent();
        let hover_fill = hud.state_hover().over(hud.bg_elevated()).with_alpha(0.90);

        let k = self.scale;
        let l = self.layout();
        let text = self.text.get_or_insert_with(Text::new);

        // 1) Bottom floating Stone-glass pill (1 pt hairline border + glass fill).
        let bp = l.bottom_pill;
        c.scene_node_rect(N_BAR_BORDER, snap_color_rect(bp.x, bp.y, bp.w, bp.h, k, glass_border, HUD_RADIUS))?;
        c.scene_node_rect(
            N_BAR_BG,
            snap_color_rect(bp.x + 1.0, bp.y + 1.0, bp.w - 2.0, bp.h - 2.0, k, glass_bg, (HUD_RADIUS - 1.0).max(0.0)),
        )?;

        // 2) Scrubber row: track, buffered segments, amber-bronze played bar, crisp thumb.
        let (x0, x1, ty) = (l.track_x0, l.track_x1, l.track_y);
        c.scene_node_rect(N_TRACK, snap_color_rect(x0, ty - TRACK_H / 2.0, x1 - x0, TRACK_H, k, fg_primary.with_alpha(0.20), TRACK_H / 2.0))?;
        for i in 0..RANGES_MAX {
            let n = N_RANGE0 + i as u32;
            match st.ranges.get(i) {
                Some(&(a, b)) => {
                    c.scene_node_rect(
                        n,
                        snap_color_rect(
                            a as f32 / 10.0,
                            ty - TRACK_H / 2.0,
                            (b - a) as f32 / 10.0,
                            TRACK_H,
                            k,
                            fg_primary.with_alpha(0.42),
                            TRACK_H / 2.0,
                        ),
                    )?;
                }
                None => c.scene_node_clear(n)?,
            }
        }
        let played = (st.played as f32 / 10.0).clamp(x0, x1);
        c.scene_node_rect(
            N_PLAYED,
            snap_color_rect(x0, ty - TRACK_H / 2.0, (played - x0).max(0.0), TRACK_H, k, accent_fill, TRACK_H / 2.0),
        )?;
        let thumb_d = if st.hover == HoverTarget::Scrubber { THUMB_HOVER } else { THUMB };
        let core_d = thumb_d * 0.48;
        c.scene_node_rect(
            N_THUMB_RING,
            snap_color_rect(played - thumb_d / 2.0, ty - thumb_d / 2.0, thumb_d, thumb_d, k, accent_fill, thumb_d / 2.0),
        )?;
        c.scene_node_rect(
            N_THUMB_CORE,
            snap_color_rect(played - core_d / 2.0, ty - core_d / 2.0, core_d, core_d, k, on_accent, core_d / 2.0),
        )?;

        // Hover / drag seek preview pill above the scrubber.
        if let Some((px_tenths, ref label)) = st.seek_preview {
            let p_size = 11.0 * k;
            let (glyphs, tw) = text.shape_opts(label, p_size, true);
            let pw = (tw / k + 14.0).max(40.0);
            let ph = 22.0;
            let cx = (px_tenths as f32 / 10.0).clamp(bp.x + pw / 2.0, bp.right() - pw / 2.0);
            let py = (bp.y - ph - 6.0).max(4.0);
            c.scene_node_rect(N_HOVER_PILL_BG, snap_color_rect(cx - pw / 2.0, py, pw, ph, k, glass_card_bg, 6.0))?;
            let origin = (cx * k - tw / 2.0, (py + ph / 2.0) * k + 0.349 * p_size);
            let run = text.run(c, &glyphs, p_size, origin, fg_primary)?;
            c.scene_node_glyph_run(N_HOVER_PILL_TEXT, run)?;
        } else {
            c.scene_node_clear(N_HOVER_PILL_BG)?;
            c.scene_node_clear(N_HOVER_PILL_TEXT)?;
        }

        // Helper closure for icon buttons in the transport/controls row.
        let icon_sz = 16.0 * k;
        let draw_icon_btn = |c: &mut S,
                                 text: &mut Text,
                                 bg_node: u32,
                                 icon_node: u32,
                                 rect: Option<BoxRect>,
                                 ch: char,
                                 fb: &str,
                                 hovered: bool,
                                 active: bool|
         -> io::Result<()> {
            let Some(r) = rect else {
                c.scene_node_clear(bg_node)?;
                c.scene_node_clear(icon_node)?;
                return Ok(());
            };
            if active {
                c.scene_node_rect(bg_node, snap_color_rect(r.x, r.y, r.w, r.h, k, accent_bg, 6.0))?;
            } else if hovered {
                c.scene_node_rect(bg_node, snap_color_rect(r.x, r.y, r.w, r.h, k, hover_fill, 6.0))?;
            } else {
                c.scene_node_clear(bg_node)?;
            }
            let ic = if active { accent_fg } else { fg_primary };
            if let Some(run) = text.icon_run(c, ch, fb, icon_sz, (r.cx() * k, r.cy() * k), ic)? {
                c.scene_node_glyph_run(icon_node, run)?;
            } else {
                c.scene_node_clear(icon_node)?;
            }
            Ok(())
        };

        // 3) Left cluster: SkipBack, Play/Pause, SkipFwd, tabular MM:SS / MM:SS readout.
        draw_icon_btn(
            c,
            text,
            N_SKIP_BACK_BG,
            N_SKIP_BACK_ICON,
            l.skip_back,
            phosphor::SKIP_BACK,
            "-10",
            st.hover == HoverTarget::SkipBack,
            false,
        )?;
        draw_icon_btn(
            c,
            text,
            N_PLAY_BG,
            N_PLAY_ICON,
            Some(l.play_pause),
            if st.playing { phosphor::PAUSE } else { phosphor::PLAY },
            if st.playing { "||" } else { ">" },
            st.hover == HoverTarget::PlayPause,
            false,
        )?;
        draw_icon_btn(
            c,
            text,
            N_SKIP_FWD_BG,
            N_SKIP_FWD_ICON,
            l.skip_fwd,
            phosphor::SKIP_FORWARD,
            "+10",
            st.hover == HoverTarget::SkipFwd,
            false,
        )?;

        if let Some((tx, tcy, max_w)) = l.time_slot {
            let t_size = 11.5 * k;
            let (glyphs, tw) = text.shape_opts(&st.time_label, t_size, true);
            let (glyphs, _) = if tw <= max_w * k {
                (glyphs, tw)
            } else {
                // Narrow window fallback: show elapsed position only.
                let short = format_time(self.position_s, self.position_s >= 3600.0);
                let (sg, sw) = text.shape_opts(&short, t_size, true);
                if sw <= max_w * k { (sg, sw) } else { (Vec::new(), 0.0) }
            };
            if !glyphs.is_empty() {
                let run = text.run(c, &glyphs, t_size, (tx * k, tcy * k + 0.349 * t_size), fg_secondary)?;
                c.scene_node_glyph_run(N_TIME_TEXT, run)?;
            } else {
                c.scene_node_clear(N_TIME_TEXT)?;
            }
        } else {
            c.scene_node_clear(N_TIME_TEXT)?;
        }

        // 4) Right cluster: Mute + Volume slider, Subtitles, Speed pill, PiP, Fullscreen/Fit.
        let spk_icon = if st.muted || st.volume_pct == 0 {
            phosphor::SPEAKER_X
        } else if st.volume_pct <= 50 {
            phosphor::SPEAKER_LOW
        } else {
            phosphor::SPEAKER_HIGH
        };
        draw_icon_btn(
            c,
            text,
            N_MUTE_BG,
            N_MUTE_ICON,
            Some(l.mute),
            spk_icon,
            if st.muted { "X" } else { "V" },
            st.hover == HoverTarget::Mute,
            st.muted,
        )?;

        if let Some(vr) = l.volume_slider {
            let (vx0, vx1, vcy) = Self::vol_track(vr);
            let eff_vol = if st.muted { 0.0 } else { st.volume_pct as f32 / 100.0 };
            let vx_val = vx0 + (vx1 - vx0) * eff_vol;
            c.scene_node_rect(
                N_VOL_TRACK,
                snap_color_rect(vx0, vcy - VOL_TRACK_H / 2.0, vx1 - vx0, VOL_TRACK_H, k, fg_primary.with_alpha(0.22), VOL_TRACK_H / 2.0),
            )?;
            c.scene_node_rect(
                N_VOL_FILL,
                snap_color_rect(vx0, vcy - VOL_TRACK_H / 2.0, (vx_val - vx0).max(0.0), VOL_TRACK_H, k, accent_fill, VOL_TRACK_H / 2.0),
            )?;
            let td = if st.hover == HoverTarget::Volume { VOL_THUMB + 2.0 } else { VOL_THUMB };
            c.scene_node_rect(
                N_VOL_THUMB,
                snap_color_rect(vx_val - td / 2.0, vcy - td / 2.0, td, td, k, fg_primary, td / 2.0),
            )?;
        } else {
            c.scene_node_clear(N_VOL_TRACK)?;
            c.scene_node_clear(N_VOL_FILL)?;
            c.scene_node_clear(N_VOL_THUMB)?;
        }

        draw_icon_btn(
            c,
            text,
            N_SUB_BG,
            N_SUB_ICON,
            l.subtitles,
            phosphor::SUBTITLES,
            "CC",
            st.hover == HoverTarget::Subtitles,
            st.subtitles_on,
        )?;

        if let Some(sr) = l.speed {
            let speed_active = st.rate_centi != 100;
            let bg = if speed_active {
                accent_bg
            } else if st.hover == HoverTarget::Speed {
                hover_fill
            } else {
                hud.bg_surface().with_alpha(0.65)
            };
            let fg = if speed_active { accent_fg } else { fg_primary };
            c.scene_node_rect(N_SPEED_BG, snap_color_rect(sr.x, sr.y, sr.w, sr.h, k, bg, 6.0))?;
            let sp_size = 11.5 * k;
            let label = format_speed(self.rate);
            let (glyphs, sw) = text.shape_opts(&label, sp_size, true);
            let run = text.run(c, &glyphs, sp_size, (sr.cx() * k - sw / 2.0, sr.cy() * k + 0.349 * sp_size), fg)?;
            c.scene_node_glyph_run(N_SPEED_TEXT, run)?;
        } else {
            c.scene_node_clear(N_SPEED_BG)?;
            c.scene_node_clear(N_SPEED_TEXT)?;
        }

        draw_icon_btn(
            c,
            text,
            N_PIP_BG,
            N_PIP_ICON,
            l.pip,
            phosphor::PICTURE_IN_PICTURE,
            "PiP",
            st.hover == HoverTarget::Pip,
            false,
        )?;

        draw_icon_btn(
            c,
            text,
            N_FULL_BG,
            N_FULL_ICON,
            Some(l.fullscreen),
            if st.fullscreen { phosphor::CORNERS_IN } else { phosphor::CORNERS_OUT },
            if st.fullscreen { "Fit" } else { "Full" },
            st.hover == HoverTarget::Fullscreen,
            st.fullscreen,
        )?;

        // 5) Standalone-only Top Floating HUD Bar (`!embedded`).
        if let Some(tp) = l.top_pill {
            c.scene_node_rect(N_TOP_BORDER, snap_color_rect(tp.x, tp.y, tp.w, tp.h, k, glass_border, HUD_RADIUS))?;
            c.scene_node_rect(
                N_TOP_BG,
                snap_color_rect(tp.x + 1.0, tp.y + 1.0, tp.w - 2.0, tp.h - 2.0, k, glass_bg, (HUD_RADIUS - 1.0).max(0.0)),
            )?;
            if let Some(mr) = l.app_mark {
                // Atrium Signature AppMark: 22x22 deep-teal badge + 2px left brand_fg bar + 14pt FILM_STRIP glyph.
                c.scene_node_rect(N_MARK_BORDER, snap_color_rect(mr.x, mr.y, mr.w, mr.h, k, theme.brand_border(), APP_MARK_RADIUS))?;
                c.scene_node_rect(
                    N_MARK_BG,
                    snap_color_rect(mr.x + 1.0, mr.y + 1.0, mr.w - 2.0, mr.h - 2.0, k, theme.brand_bg(), (APP_MARK_RADIUS - 1.0).max(0.0)),
                )?;
                c.scene_node_rect(
                    N_MARK_BAR,
                    snap_color_rect(mr.x + 1.0, mr.y + 4.0, APP_MARK_BAR_W, mr.h - 8.0, k, theme.brand_fg(), 0.0),
                )?;
                if let Some(run) = text.icon_run(c, phosphor::FILM_STRIP, "M", 14.0 * k, ((mr.cx() + 1.0) * k, mr.cy() * k), theme.brand_fg())? {
                    c.scene_node_glyph_run(N_MARK_ICON, run)?;
                } else {
                    c.scene_node_clear(N_MARK_ICON)?;
                }
            }
            if let Some((tx, tcy, tw)) = l.title_slot {
                let title_sz = 13.0 * k;
                let (glyphs, _) = text.shape_truncated(&st.title, title_sz, tw * k);
                if !glyphs.is_empty() {
                    let run = text.run(c, &glyphs, title_sz, (tx * k, tcy * k + 0.349 * title_sz), fg_primary)?;
                    c.scene_node_glyph_run(N_TITLE_TEXT, run)?;
                } else {
                    c.scene_node_clear(N_TITLE_TEXT)?;
                }
            } else {
                c.scene_node_clear(N_TITLE_TEXT)?;
            }
            draw_icon_btn(
                c,
                text,
                N_INFO_BG,
                N_INFO_ICON,
                l.info_btn,
                phosphor::INFO,
                "i",
                st.hover == HoverTarget::Info,
                st.info_open,
            )?;
        } else {
            for &n in TOP_HUD_NODES {
                c.scene_node_clear(n)?;
            }
        }

        // 6) Standalone floating Media Info card (`!embedded && info_open`).
        if let Some(card) = l.stats_card {
            c.scene_node_rect(N_STATS_BORDER, snap_color_rect(card.x, card.y, card.w, card.h, k, glass_border, 8.0))?;
            c.scene_node_rect(
                N_STATS_BG,
                snap_color_rect(card.x + 1.0, card.y + 1.0, card.w - 2.0, card.h - 2.0, k, glass_card_bg, 7.0),
            )?;
            let inner_x = card.x + 12.0;
            let inner_w = (card.w - 24.0).max(40.0);
            let hdr_sz = 10.5 * k;
            let (hg, _) = text.shape_truncated("MEDIA INFO", hdr_sz, inner_w * k);
            let hrun = text.run(c, &hg, hdr_sz, (inner_x * k, (card.y + 16.0) * k + 0.349 * hdr_sz), accent_fg)?;
            c.scene_node_glyph_run(N_STATS_TITLE, hrun)?;

            let mi = &self.media_info;
            let video_line = match mi.video_size {
                Some((vw, vh)) if mi.bit_depth > 0 => format!("Video: {vw}×{vh} · {}-bit", mi.bit_depth),
                Some((vw, vh)) => format!("Video: {vw}×{vh}"),
                None => "Video: none".into(),
            };
            let fmt_line = {
                let pix = if mi.bit_depth > 8 { "P010" } else { "NV12" };
                format!("Format: {pix} · Speed {}", format_speed(self.rate))
            };
            let audio_line = match mi.audio_rate {
                Some(hz) => format!("Audio: {hz} Hz · {} ch", mi.audio_channels),
                None => "Audio: none".into(),
            };
            let frames_line = format!("Frames: {} · Dropped: {}", mi.presented, mi.dropped);
            let lines = [video_line, fmt_line, audio_line, frames_line];
            let body_sz = 11.5 * k;
            for (i, line) in lines.iter().enumerate().take(STATS_LINES) {
                let ly = card.y + 36.0 + i as f32 * 18.0;
                let (lg, _) = text.shape_truncated(line, body_sz, inner_w * k);
                let lrun = text.run(c, &lg, body_sz, (inner_x * k, ly * k + 0.349 * body_sz), fg_primary)?;
                c.scene_node_glyph_run(N_STATS_LINE0 + i as u32, lrun)?;
            }
        } else {
            for &n in STATS_CARD_NODES {
                c.scene_node_clear(n)?;
            }
        }

        c.scene_frame_end()
    }
}

/// Keys whose action repeats while held: the arrows (step, volume) and
/// j/l (step); toggles act once per press.
pub fn repeats(hid_usage: u16) -> bool {
    matches!(hid_usage, 0x4F..=0x52 | 0x0D | 0x0F)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct MockScene {
        rects: BTreeMap<u32, RectParams>,
        glyph_runs: BTreeMap<u32, GlyphRunParams>,
        frame_ops: usize,
        last_frame_ops: usize,
        atlas_uploads: usize,
    }

    impl SceneTarget for MockScene {
        fn scene_frame_begin(&mut self) -> io::Result<()> {
            self.frame_ops = 0;
            Ok(())
        }
        fn scene_frame_end(&mut self) -> io::Result<()> {
            self.last_frame_ops = self.frame_ops;
            Ok(())
        }
        fn scene_node_rect(&mut self, id: u32, params: RectParams) -> io::Result<()> {
            self.frame_ops += 1;
            self.rects.insert(id, params);
            Ok(())
        }
        fn scene_node_glyph_run(&mut self, id: u32, params: GlyphRunParams) -> io::Result<()> {
            self.frame_ops += 1;
            self.glyph_runs.insert(id, params);
            Ok(())
        }
        fn scene_node_clear(&mut self, id: u32) -> io::Result<()> {
            self.rects.remove(&id);
            self.glyph_runs.remove(&id);
            Ok(())
        }
        fn upload_blob(&mut self, _bytes: &[u8]) -> io::Result<[u8; 32]> {
            self.atlas_uploads += 1;
            Ok([0u8; 32])
        }
        fn slot_set_texture(&mut self, _slot: u32, _hash: [u8; 32], _w: u32, _h: u32, _fmt: TextureFormat) -> io::Result<()> {
            Ok(())
        }
        fn slot_update_region(&mut self, _slot: u32, _x: u32, _y: u32, _w: u32, _h: u32, _px: Vec<u8>) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn time_and_speed_formatting() {
        assert_eq!(format_time(0.0, false), "00:00");
        assert_eq!(format_time(-5.0, false), "00:00");
        assert_eq!(format_time(f64::NAN, false), "00:00");
        assert_eq!(format_time(65.9, false), "01:05");
        assert_eq!(format_time(3661.0, false), "01:01:01");
        assert_eq!(format_time(65.0, true), "00:01:05");
        assert_eq!(format_time_pair(12.0, 125.0), "00:12 / 02:05");
        assert_eq!(format_time_pair(65.0, 3661.0), "00:01:05 / 01:01:01");
        assert_eq!(format_time_pair(3665.0, 7200.0), "01:01:05 / 02:00:00");
        assert_eq!(format_time_pair(42.0, 0.0), "00:42");

        assert_eq!(format_speed(0.5), "0.5×");
        assert_eq!(format_speed(0.75), "0.75×");
        assert_eq!(format_speed(1.0), "1×");
        assert_eq!(format_speed(1.25), "1.25×");
        assert_eq!(format_speed(1.5), "1.5×");
        assert_eq!(format_speed(2.0), "2×");
        assert_eq!(next_speed(1.0), 1.25);
        assert_eq!(next_speed(2.0), 0.5);
    }

    #[test]
    fn subtitle_text_shapes_and_phosphor_loads() {
        let mut t = Text::new();
        assert!(t.icon_face.is_some(), "Phosphor.ttf must load in host tests");
        let (g, w) = t.shape("Hello, world", 20.0);
        assert_eq!(g.len(), 12);
        assert!((80.0..140.0).contains(&w), "width {w}");
        assert!(g.windows(2).all(|p| p[1].dx > p[0].dx), "pen moves right");
        // Verify multiplication sign in speed labels shapes cleanly.
        let (sg, sw) = t.shape("1.25×", 12.0);
        assert_eq!(sg.len(), 5);
        assert!(sw > 10.0);
        // Lines over four are dropped; each cue's lines are split.
        let mut c = Controls::new((640, 360));
        c.subtitles = vec!["a\nb".into(), "c\nd\ne".into()];
        assert_eq!(c.state().subtitles, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn the_bar_lays_out_in_points_at_any_scale() {
        // The same window in points at scale 1, 1.5 and 2: the same press
        // means the same thing, and the floating pill keeps its point geometry.
        for k in [1.0, 1.5, 2.0] {
            let mut c = Controls::new((640, 360));
            c.scale = k;
            c.duration_s = 100.0;
            let l = c.layout();
            assert_eq!(l.bottom_pill.y, 360.0 - HUD_MARGIN - BAR_H);
            let (x0, x1, y) = c.track();
            assert_eq!(c.press((x0 + x1) / 2.0, y), Some(Action::Seek(0.5)));
            c.release();
            assert_eq!(c.press(l.play_pause.cx(), l.play_pause.cy()), Some(Action::Toggle));
            assert_eq!(c.state().scale_milli, (k * 1000.0) as u32);
        }
    }

    #[test]
    fn hit_testing_and_click_dispatch_for_all_controls() {
        let mut c = Controls::new((800, 450));
        c.duration_s = 200.0;
        c.playing = true;
        c.pip_button = true;
        c.embedded = false;
        let l = c.layout();

        // Transport cluster: SkipBack, Play/Pause, SkipFwd.
        let sb = l.skip_back.expect("skip_back shown at 800w");
        assert_eq!(c.press(sb.cx(), sb.cy()), Some(Action::Step(-10.0)));
        assert_eq!(c.press(l.play_pause.cx(), l.play_pause.cy()), Some(Action::Toggle));
        let sf = l.skip_fwd.expect("skip_fwd shown at 800w");
        assert_eq!(c.press(sf.cx(), sf.cy()), Some(Action::Step(10.0)));

        // Scrubber click + drag.
        let (x0, x1, y) = c.track();
        assert_eq!(c.press((x0 + x1) / 2.0, y), Some(Action::Seek(0.5)));
        assert_eq!(c.motion(x0 + (x1 - x0) * 0.75, y), Some(Action::Seek(0.75)));
        c.release();
        assert_eq!(c.motion(x0 + (x1 - x0) * 0.25, y), None);

        // Mute button + Volume slider click & drag.
        assert_eq!(c.press(l.mute.cx(), l.mute.cy()), Some(Action::ToggleMute));
        let vr = l.volume_slider.expect("volume slider shown at 800w");
        let (vx0, vx1, vcy) = Controls::vol_track(vr);
        match c.press((vx0 + vx1) / 2.0, vcy) {
            Some(Action::SetVolume(v)) => assert!((v - 0.5).abs() < 0.02, "expected ~0.5, got {v}"),
            other => panic!("expected SetVolume, got {other:?}"),
        }
        match c.motion(vx1, vcy) {
            Some(Action::SetVolume(v)) => assert!((v - 1.0).abs() < 0.01, "expected 1.0, got {v}"),
            other => panic!("expected drag SetVolume, got {other:?}"),
        }
        c.release();

        // Subtitles, Speed, PiP, Fullscreen.
        let sub = l.subtitles.expect("subtitles btn");
        assert_eq!(c.press(sub.cx(), sub.cy()), Some(Action::ToggleSubtitles));
        let sp = l.speed.expect("speed pill");
        assert_eq!(c.press(sp.cx(), sp.cy()), Some(Action::SetRate(1.25)));
        let pip = l.pip.expect("pip btn");
        assert_eq!(c.press(pip.cx(), pip.cy()), Some(Action::TogglePip));
        assert_eq!(c.press(l.fullscreen.cx(), l.fullscreen.cy()), Some(Action::ToggleFullscreen));

        // Standalone top HUD Info toggle button.
        let info = l.info_btn.expect("info button in standalone");
        assert!(!c.info_open);
        assert_eq!(c.press(info.cx(), info.cy()), Some(Action::ToggleInfo));
        assert!(c.info_open);
        assert_eq!(c.press(info.cx(), info.cy()), Some(Action::ToggleInfo));
        assert!(!c.info_open);

        // Video picture click toggles play/pause; out-of-bounds is None.
        assert_eq!(c.press(400.0, 200.0), Some(Action::Toggle));
        assert_eq!(c.press(-1.0, 200.0), None);

        // Hidden bar: first touch only reveals it.
        c.shown_until = Instant::now() - Duration::from_secs(1);
        assert!(!c.visible());
        assert_eq!(c.press(l.play_pause.cx(), l.play_pause.cy()), None);
        assert!(c.visible());

        // Paused: always visible even after IDLE_HIDE expires.
        c.playing = false;
        c.shown_until = Instant::now() - Duration::from_secs(1);
        assert!(c.visible());

        // All existing keyboard shortcuts preserved.
        assert_eq!(c.key(0x2C, 0), Some(Action::Toggle));
        assert_eq!(c.key(0x0E, 0), Some(Action::Toggle));
        assert_eq!(c.key(0x4F, 0), Some(Action::Step(5.0)));
        assert_eq!(c.key(0x50, 0), Some(Action::Step(-5.0)));
        assert_eq!(c.key(0x0F, 0), Some(Action::Step(10.0)));
        assert_eq!(c.key(0x0D, 0), Some(Action::Step(-10.0)));
        assert_eq!(c.key(0x52, 0), Some(Action::Volume(0.05)));
        assert_eq!(c.key(0x51, 0), Some(Action::Volume(-0.05)));
        assert_eq!(c.key(0x10, 0), Some(Action::ToggleMute));
        assert_eq!(c.key(0x06, 0), Some(Action::ToggleSubtitles));
        assert_eq!(c.key(0x0C, 0), Some(Action::TogglePip));
        assert_eq!(c.key(0x09, 0), Some(Action::ToggleFullscreen));
        assert_eq!(c.key(0x4A, 0), Some(Action::Seek(0.0)));
        assert_eq!(c.key(0x4D, 0), Some(Action::Seek(1.0)));
        assert_eq!(c.key(0x27, 0), Some(Action::Seek(0.0)));
        assert_eq!(c.key(0x20, 0), Some(Action::Seek(0.3)));
        assert_eq!(c.key(0x26, 0), Some(Action::Seek(0.9)));
        assert_eq!(c.key(0x11, 0x02), Some(Action::PageAction(1)));
        assert_eq!(c.key(0x13, 0x02), Some(Action::PageAction(2)));
        assert_eq!(c.key(0x04, 0), None);
    }

    #[test]
    fn semantic_tokens_no_hardcoded_blue_and_op_budget_under_120() {
        let mut c = Controls::new((1280, 720));
        c.theme = Semantic::LIGHT;
        c.embedded = false;
        c.playing = false;
        c.duration_s = 5400.0;
        c.position_s = 1234.0;
        c.volume = 0.7;
        c.pip_button = true;
        c.info_open = true;
        c.title = "Atrium Cinema Demo — 4K HDR".into();
        c.media_info = MediaInfo {
            video_size: Some((3840, 2160)),
            bit_depth: 10,
            audio_rate: Some(48_000),
            audio_channels: 2,
            presented: 1420,
            dropped: 1,
        };
        c.buffered = (0..RANGES_MAX).map(|i| (i as f64 * 200.0, i as f64 * 200.0 + 150.0)).collect();
        c.subtitles = vec!["Line one".into(), "Line two".into(), "Line three".into(), "Line four".into()];
        let (x0, x1, y) = c.track();
        let _ = c.motion((x0 + x1) / 2.0, y);

        let mut mock = MockScene::default();
        c.draw_to(&mut mock).expect("draw succeeds");

        // Worst-case op count (all 16 buffered ranges + 4 subtitle lines + hover preview + top HUD + stats card) < 120!
        assert!(mock.last_frame_ops > 20 && mock.last_frame_ops < 120, "ops = {}", mock.last_frame_ops);
        assert!(mock.rects.len() + mock.glyph_runs.len() < 120);

        // Played scrubber bar uses Romanesque amber-bronze Semantic::accent_fill(), NEVER old hardcoded #0D73FF blue!
        let accent = Semantic::LIGHT.accent_fill();
        let played = mock.rects.get(&N_PLAYED).expect("N_PLAYED rect");
        assert!((played.r - accent.r).abs() < 1e-4 && (played.g - accent.g).abs() < 1e-4 && (played.b - accent.b).abs() < 1e-4);

        // Verify ZERO rects anywhere match legacy hardcoded blue (0.05, 0.45, 1.0).
        for (&id, r) in &mock.rects {
            let is_legacy_blue = (r.r - 0.05).abs() < 0.02 && (r.g - 0.45).abs() < 0.02 && (r.b - 1.0).abs() < 0.02;
            assert!(!is_legacy_blue, "node {id} used legacy hardcoded blue: {r:?}");
        }

        // Verify AppMark uses brand_* tokens from active theme.
        let mark_bg = mock.rects.get(&N_MARK_BG).expect("N_MARK_BG");
        let brand_bg = Semantic::LIGHT.brand_bg();
        assert!((mark_bg.r - brand_bg.r).abs() < 1e-4 && (mark_bg.g - brand_bg.g).abs() < 1e-4 && (mark_bg.b - brand_bg.b).abs() < 1e-4);

        // Verify Phosphor icons & text actually emitted non-empty glyph runs.
        for &id in &[N_PLAY_ICON, N_SKIP_BACK_ICON, N_SKIP_FWD_ICON, N_MUTE_ICON, N_SUB_ICON, N_PIP_ICON, N_FULL_ICON, N_MARK_ICON, N_INFO_ICON, N_TIME_TEXT, N_TITLE_TEXT, N_HOVER_PILL_TEXT] {
            let run = mock.glyph_runs.get(&id).unwrap_or_else(|| panic!("missing glyph run node {id}"));
            assert!(!run.glyphs.is_empty(), "empty glyph run on node {id}");
        }
    }

    #[test]
    fn standalone_vs_embedded_top_hud_visibility() {
        // Standalone shows top HUD bar, AppMark, title, and Info toggle/stats card.
        let mut standalone = Controls::new((640, 360));
        standalone.embedded = false;
        standalone.title = "clip.webm".into();
        standalone.info_open = true;
        let mut s_mock = MockScene::default();
        standalone.draw_to(&mut s_mock).unwrap();
        assert!(s_mock.rects.contains_key(&N_TOP_BG));
        assert!(s_mock.rects.contains_key(&N_MARK_BG));
        assert!(s_mock.glyph_runs.contains_key(&N_TITLE_TEXT));
        assert!(s_mock.glyph_runs.contains_key(&N_INFO_ICON));
        assert!(s_mock.rects.contains_key(&N_STATS_BG));

        // Embedded (--limen) stays strictly minimal: zero top HUD bar and zero stats card!
        let mut embedded = Controls::new((640, 360));
        embedded.embedded = true;
        embedded.title = "should-not-appear.webm".into();
        embedded.info_open = true;
        let mut e_mock = MockScene::default();
        embedded.draw_to(&mut e_mock).unwrap();
        for &n in TOP_HUD_NODES {
            assert!(!e_mock.rects.contains_key(&n) && !e_mock.glyph_runs.contains_key(&n), "embedded drew top HUD node {n}");
        }
        for &n in STATS_CARD_NODES {
            assert!(!e_mock.rects.contains_key(&n) && !e_mock.glyph_runs.contains_key(&n), "embedded drew stats node {n}");
        }
        assert!(e_mock.rects.contains_key(&N_BAR_BG), "embedded still draws bottom floating HUD");
        assert!(e_mock.last_frame_ops < 120);
    }

    #[test]
    fn graceful_fallback_without_phosphor_and_hide_clears_all_nodes() {
        let mut c = Controls::new((640, 360));
        c.embedded = false;
        c.playing = true;
        c.duration_s = 120.0;
        c.position_s = 30.0;
        c.pip_button = true;
        c.info_open = true;
        let mut t = Text::new();
        t.icon_face = None; // simulate missing Phosphor.ttf
        c.text = Some(t);

        let mut mock = MockScene::default();
        c.draw_to(&mut mock).expect("draw without Phosphor.ttf must not panic");
        assert!(mock.rects.contains_key(&N_BAR_BG));
        assert!(mock.glyph_runs.contains_key(&N_PLAY_ICON), "fallback label rendered");

        // Switch theme from Dark to Light: AppMark brand_bg updates.
        let dark_mark = mock.rects.get(&N_MARK_BG).copied().unwrap();
        c.theme = Semantic::LIGHT;
        c.draw_to(&mut mock).unwrap();
        let light_mark = mock.rects.get(&N_MARK_BG).copied().unwrap();
        assert_ne!((dark_mark.r, dark_mark.g, dark_mark.b), (light_mark.r, light_mark.g, light_mark.b));

        // Auto-hide after IDLE_HIDE expires while playing: clears all HUD nodes.
        c.shown_until = Instant::now() - Duration::from_secs(1);
        assert!(!c.visible());
        c.draw_to(&mut mock).unwrap();
        assert!(mock.rects.is_empty(), "all HUD rects cleared on hide: {:?}", mock.rects.keys().collect::<Vec<_>>());
        assert!(mock.glyph_runs.is_empty(), "all HUD glyph runs cleared on hide");
    }
}
