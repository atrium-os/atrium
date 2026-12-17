//! atrium-find-socket — two-pane file browser on the Atrium FreeBSD-
//! native stack, ported to fresco-client (M3d). Up/Down navigate,
//! Enter descends, Backspace/Left goes to parent, Esc/Ctrl+Q quits.
//! Vi-style hjkl also work via the keymap.

mod dir;
mod keymap;
mod render;

use std::io;
use std::path::PathBuf;

use fresco_client::{Connection, Event};
use fresco_protocol::WindowHints;

const FONT_NAME:    &str   = "system-mono";
const FONT_SIZE_PX: f32    = 18.0;
const PREVIEW_LINES: usize = 64;
const PREVIEW_BYTES: usize = 8192;
const WIN_W: u32 = 1000;
const WIN_H: u32 = 600;

fn preview_slice_len(file_len: usize) -> usize {
    file_len.min(PREVIEW_BYTES)
}

fn is_binary_preview(head: &[u8]) -> bool {
    for &b in head {
        if b == 0 {
            return true;
        }
    }
    false
}

fn step_selection(
    len: usize,
    selected: usize,
    scroll_top: usize,
    delta: isize,
    visible: usize,
) -> (usize, usize) {
    if len == 0 {
        return (0, 0);
    }
    let max_idx = len - 1;
    let base = selected.min(max_idx);
    let next_sel = if delta >= 0 {
        base.saturating_add(delta.unsigned_abs()).min(max_idx)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    };
    let vis = visible.max(1);
    let mut top = scroll_top.min(next_sel);
    if next_sel >= top.saturating_add(vis) {
        top = next_sel.saturating_sub(vis - 1);
    }
    (next_sel, top)
}

struct State {
    cwd:        PathBuf,
    entries:    Vec<dir::Entry>,
    selected:   usize,
    scroll_top: usize,
    preview:    Vec<String>,
}

impl State {
    fn open(path: PathBuf) -> io::Result<Self> {
        let entries = dir::read(&path)?;
        let mut s = State { cwd: path, entries, selected: 0, scroll_top: 0, preview: vec![] };
        s.refresh_preview();
        Ok(s)
    }

    fn refresh_preview(&mut self) {
        let Some(ent) = self.entries.get(self.selected) else { self.preview.clear(); return };
        let path = dir::join(&self.cwd, &ent.name);
        if ent.is_dir {
            self.preview = vec![format!("(directory: {})", path.display())];
            return;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => { self.preview = vec![format!("(error: {e})")]; return; }
        };
        let take = preview_slice_len(bytes.len());
        let head = &bytes[..take];
        if is_binary_preview(head) {
            self.preview = vec![format!("(binary, {} bytes)", bytes.len())];
            return;
        }
        let text = String::from_utf8_lossy(head);
        self.preview = text.lines().take(PREVIEW_LINES).map(String::from).collect();
        if self.preview.is_empty() { self.preview = vec!["(empty)".into()]; }
    }

    fn move_sel(&mut self, delta: isize, visible: usize) {
        let (sel, top) = step_selection(
            self.entries.len(),
            self.selected,
            self.scroll_top,
            delta,
            visible,
        );
        self.selected = sel;
        self.scroll_top = top;
        if !self.entries.is_empty() {
            self.refresh_preview();
        }
    }

    fn enter(&mut self) {
        let Some(ent) = self.entries.get(self.selected).cloned() else { return };
        if !ent.is_dir { return; }
        let new_path = dir::join(&self.cwd, &ent.name);
        if let Ok(es) = dir::read(&new_path) {
            self.cwd = new_path;
            self.entries = es;
            self.selected = 0;
            self.scroll_top = 0;
            self.refresh_preview();
        }
    }

    fn parent(&mut self) {
        if let Some(parent) = self.cwd.parent() {
            let parent = parent.to_path_buf();
            if let Ok(es) = dir::read(&parent) {
                self.cwd = parent;
                self.entries = es;
                self.selected = 0;
                self.scroll_top = 0;
                self.refresh_preview();
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let start: PathBuf = std::env::args().nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| "/".into()));

    let mut state = State::open(start)?;
    eprintln!("atrium-find-socket: cwd={} ({} entries)",
        state.cwd.display(), state.entries.len());

    let sock = std::env::var("FRESCOD_SOCK")
        .unwrap_or_else(|_| "/tmp/frescod.sock".to_string());
    let mut conn = Connection::connect(&sock)?;
    eprintln!("atrium-find-socket: connected to {sock}");

    let win = conn.window_create(WIN_W, WIN_H, "find", WindowHints {
        initial_position: Some((100, 100)),
        ..Default::default()
    })?;
    eprintln!("atrium-find-socket: window {win} created — {WIN_W}x{WIN_H}");

    let font = conn.font_open(FONT_NAME)?;
    if font.font_id == 0 {
        return Err(format!("server could not open '{FONT_NAME}'").into());
    }
    let upe = font.units_per_em as f32;
    let ascent_px  = font.ascent_units  as f32 * FONT_SIZE_PX / upe;
    let descent_px = -(font.descent_units as f32) * FONT_SIZE_PX / upe;
    let cell_w     = if font.mono_advance_units > 0 {
        font.mono_advance_units as f32 * FONT_SIZE_PX / upe
    } else { FONT_SIZE_PX * 0.6 };
    let line_h = ascent_px + descent_px + 2.0;

    let mut renderer = render::Renderer::new(font.font_id, FONT_SIZE_PX,
                                         cell_w, line_h, ascent_px,
                                         WIN_W, WIN_H);
    renderer.k = conn.window_scale(win);
    let mut keymap = keymap::Keymap::new();

    let mut list_visible = renderer.list_visible();

    renderer.render(&mut conn, &state.cwd.display().to_string(),
                    &state.entries, state.selected, state.scroll_top, &state.preview)?;

    let mut alive = true;
    while alive {
        let ev = conn.wait_event(None)?;
        let mut dirty = false;
        let mut next = ev;
        loop {
            match next {
                Some(Event::CloseRequested { window_id }) if window_id == win => {
                    alive = false;
                }
                // The WM's size and the monitor's scale (points;
                // resolution-independence.md §3): lay the panes out again.
                Some(Event::Resized { window_id, width, height, scale, .. }) if window_id == win => {
                    if scale > 0.0 {
                        renderer.k = scale;
                    }
                    renderer.win_w = width;
                    renderer.win_h = height;
                    list_visible = renderer.list_visible();
                    state.move_sel(0, list_visible);
                    dirty = true;
                }
                Some(Event::Key { hid_usage, pressed, window_id, .. }) if window_id == win => {
                    if let Some(action) = keymap.handle(hid_usage, pressed) {
                        use keymap::Action::*;
                        match action {
                            Up        => { state.move_sel(-1, list_visible); dirty = true; }
                            Down      => { state.move_sel( 1, list_visible); dirty = true; }
                            PageUp    => { state.move_sel(-(list_visible as isize), list_visible); dirty = true; }
                            PageDown  => { state.move_sel( list_visible as isize,   list_visible); dirty = true; }
                            Enter     => { state.enter(); dirty = true; }
                            ParentDir => { state.parent(); dirty = true; }
                            Quit      => { alive = false; }
                        }
                    }
                }
                Some(_) => {}
                None    => break,
            }
            if !alive { break; }
            next = conn.poll_event()?;
        }

        if dirty {
            renderer.render(&mut conn, &state.cwd.display().to_string(),
                            &state.entries, state.selected, state.scroll_top, &state.preview)?;
        }
    }

    eprintln!("atrium-find-socket: exiting");
    Ok(())
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn selection_zero_visible_and_preview_bounds() {
        assert_eq!(step_selection(0, 5, 2, 1, 10), (0, 0));
        assert_eq!(step_selection(10, 0, 0, 5, 0), (5, 5));
        assert_eq!(step_selection(10, 9, 0, isize::MIN, 4), (0, 0));
        assert_eq!(step_selection(10, 0, 0, isize::MAX, 4), (9, 6));
        assert_eq!(preview_slice_len(usize::MAX), PREVIEW_BYTES);
        assert_eq!(preview_slice_len(128), 128);
        assert!(is_binary_preview(b"abc\x00def"));
        assert!(!is_binary_preview(b"abcdef"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_step_selection_bounds() {
        let len: usize = kani::any();
        let selected: usize = kani::any();
        let scroll_top: usize = kani::any();
        let delta: isize = kani::any();
        let visible: usize = kani::any();
        let (sel, top) = step_selection(len, selected, scroll_top, delta, visible);
        if len == 0 {
            assert_eq!(sel, 0);
            assert_eq!(top, 0);
        } else {
            assert!(sel < len);
            assert!(top <= sel);
            assert!(sel - top < visible.max(1));
        }
    }

    #[kani::proof]
    fn verify_preview_slice_len_capped() {
        let n: usize = kani::any();
        let capped = preview_slice_len(n);
        assert!(capped <= PREVIEW_BYTES);
        assert!(capped <= n);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_is_binary_preview_detects_nul() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let idx: usize = kani::any();
        kani::assume(idx < len);
        if buf[idx] == 0 {
            assert!(is_binary_preview(&buf[..len]));
        }
    }
}
