//! The monitors frescod drives (display ABI 3.0): one head per lit output,
//! each with its own scanout buffers, fences, mode, HDR state and place on
//! the desktop (outputs.rs), and the reconfiguration that changes the set
//! of heads as one atomic commit.
//!
//! The desktop is one surface in pixels, the bounding box of the heads'
//! viewports. The renderer draws it once per frame; each head shows its
//! viewport's part. Heads are paced on their own: a head whose last flip
//! has not landed yet skips a frame and catches up with the newest one
//! (`stale`), so a 60 Hz monitor never holds back a 144 Hz one.

use std::collections::HashMap;
use std::io;

use atrium_gpu::amd::{
    ConnectorV2, Display, Gpu, ModeV2, OutputCommit, Scanout, Syncobj, Vm, COMMIT_VRR,
    FAULT_BANDWIDTH, FORMAT_XRGB2101010, FORMAT_XRGB8888,
};

use crate::outputs::{self, Arrangement, DisplaySet, Seen, Viewport};

/// Scanout buffers per head: one on screen, one being filled.
pub const SCANOUT_BUFFERS: usize = 2;

pub struct Head<'a> {
    pub output: u32,
    pub identity: u64,
    pub conn: ConnectorV2,
    pub mode_index: usize,
    pub mode: ModeV2,
    pub vrr: bool,
    pub scan: Scanout<'a>,
    /// copy_done reaches N when this head's frame N is in VRAM; flip_done
    /// when it is on screen (and frame N-1's buffer is free).
    pub copy_done: Syncobj<'a>,
    pub flip_done: Syncobj<'a>,
    /// The last frame committed (flip_done reaches it once it is up).
    pub frame: u64,
    pub(super) guard_frames: Vec<(u64, super::GuardFrame)>,
    pub on_screen: usize,
    pub hdr_on: bool,
    pub staging: Vec<u8>,
    pub vp: Viewport,
    /// Missed the newest desktop frame (its flip was still pending).
    pub stale: bool,
    /// Its monitor is attached (false while it is gone within the grace).
    pub present: bool,
    /// Powered off via `ATRIUM_DISPLAY_COMMIT_OFF` during idle blanking / lock.
    pub powered_off: bool,
    /// The monitor (identity) this head mirrors: it shows that head's part
    /// of the desktop (its `vp` is the source's) instead of a part of its own.
    pub mirror_of: Option<u64>,
    /// Where each scanout buffer differs from the newest desktop frame.
    pub dirty: Dirty,
    /// Per scanout buffer, the drawing of a spanning window it holds a
    /// tile of (direct scanout, fresco-span.md §5), with the HDR and place
    /// it was cut for; `None`: anything else.
    pub direct: Vec<Option<(u64, bool, Viewport)>>,
}

/// Per scanout buffer, the desktop rect where it differs from the newest
/// desktop frame (`None`: anywhere), so a present copies up only that.
#[derive(Default)]
pub struct Dirty {
    /// What the buffers were filled for (buffer, HDR, place, mode): when
    /// it changes, every buffer is stale.
    key: Option<(u64, bool, Viewport, u32, u32)>,
    bufs: Vec<Option<[u32; 4]>>,
}

impl Dirty {
    /// A new desktop frame changed `d` (`None`: anywhere).
    pub fn add(&mut self, d: Option<[u32; 4]>) {
        for b in &mut self.bufs {
            *b = match (*b, d) {
                (Some(a), Some(d)) => Some(crate::render_backend::union(a, d)),
                _ => None,
            };
        }
    }

    /// Every buffer stale.
    pub fn forget(&mut self) {
        self.bufs.iter_mut().for_each(|b| *b = None);
    }

    /// What buffer `i` of `h` lacks (`None`: all of it); from now on it
    /// holds the newest frame.
    pub fn take(h: &mut Head<'_>, i: usize) -> Option<[u32; 4]> {
        let key = (h.scan.buffer(0).gpu_va(), h.hdr_on, h.vp, h.mode.width, h.mode.height);
        let n = h.scan.len();
        let d = &mut h.dirty;
        if d.key != Some(key) || d.bufs.len() != n {
            d.key = Some(key);
            d.bufs = vec![None; n];
        }
        std::mem::replace(&mut d.bufs[i], Some([0; 4]))
    }
}

impl Head<'_> {
    pub fn observe_guard_flip(&mut self, comp: &std::sync::Mutex<fresco_scene_server::window::Compositor>) {
        if !self.guard_frames.is_empty() && self.present && !crate::viewed::active() {
            crate::presentation::observe_scanout(&mut self.guard_frames, self.frame, self.flip_done.query(), comp);
        }
    }

    /// The last committed frame is on screen.
    pub fn landed(&self) -> bool {
        self.flip_done.query().map_or(true, |v| v >= self.frame)
    }

    pub fn format(&self) -> u32 {
        if self.hdr_on { FORMAT_XRGB2101010 } else { FORMAT_XRGB8888 }
    }
}

/// What the frame loop needs to (re)build heads.
pub struct Ctx<'a> {
    pub gpu: &'a Gpu,
    pub vm: &'a Vm<'a>,
    pub dpy: &'a Display,
}

/// The listed mode matching (width, height, refresh mHz): refresh 0 takes
/// the first at that size, else the closest within 1 Hz.
pub fn find_mode(modes: &[ModeV2], want: Option<(u32, u32, u32)>) -> Option<usize> {
    let (w, h, r) = want?;
    let mut sized = modes.iter().enumerate().filter(|(_, m)| m.width == w && m.height == h);
    if r == 0 {
        return sized.next().map(|(i, _)| i);
    }
    sized
        .filter(|(_, m)| m.refresh_mhz.abs_diff(r) <= 1000)
        .min_by_key(|(_, m)| m.refresh_mhz.abs_diff(r))
        .map(|(i, _)| i)
}

/// The monitor's preferred mode (flagged; the first listed otherwise).
pub fn preferred_mode(modes: &[ModeV2]) -> Option<usize> {
    modes
        .iter()
        .position(|m| m.flags & atrium_gpu::amd::MODE_PREFERRED != 0)
        .or(if modes.is_empty() { None } else { Some(0) })
}

/// The next mode down from `modes[i]` when the bandwidth runs short: the
/// one with the highest pixel clock below it (ties: the larger), so the
/// choice is the same every time.
pub fn next_lower(modes: &[ModeV2], i: usize) -> Option<usize> {
    let pc = modes[i].pixel_clock_khz;
    modes
        .iter()
        .enumerate()
        .filter(|(_, m)| m.pixel_clock_khz < pc)
        .max_by_key(|(_, m)| (m.pixel_clock_khz, m.width * m.height))
        .map(|(j, _)| j)
}

/// One output's part of a reconfiguration.
struct Plan {
    output: u32,
    identity: u64,
    conn: ConnectorV2,
    mode_index: usize,
}

/// Change the heads to show `target` (outputs.rs Tracker), in one atomic
/// commit. A head that keeps its monitor and mode is left alone (no mode
/// set, no flicker); new monitors get their remembered mode for this set
/// of monitors, else `want` (output 0, FRESCOD_MODE), else their preferred
/// mode. `requests` re-mode outputs: (output, (width, height, refresh mHz)),
/// a WM's mode switch for output 0, or a mirror going to its source's size. If the outputs
/// together need more bandwidth than the display has, the refused output
/// steps down to its next mode, deterministically, and is left dark only if
/// none fits; every such choice is logged with its reason.
///
/// Returns whether the heads changed. On a failed commit nothing changed.
#[allow(clippy::too_many_arguments)]
pub fn reconfigure<'a>(
    cx: &Ctx<'a>,
    heads: &mut Vec<Head<'a>>,
    target: &[Seen],
    requests: &[(u32, (u32, u32, u32))],
    want0: Option<(u32, u32, u32)>,
    remembered: &HashMap<DisplaySet, Arrangement>,
    can_hdr: bool,
) -> io::Result<bool> {
    let set = outputs::display_set(target.iter().map(|s| s.identity));
    let memo = remembered.get(&set);
    let mut plans: Vec<Plan> = Vec::new();
    for s in target {
        let held = heads.iter().find(|h| h.output == s.output && h.identity == s.identity);
        if let Some(h) = held {
            if !h.present {
                continue; // gone within its grace: leave it be
            }
        }
        let (conn, _) = cx.dpy.connector_at(s.output)?;
        if !conn.connected || conn.modes.is_empty() {
            if let Some(h) = held {
                // Kept in place without its monitor.
                let _ = h;
                continue;
            }
            continue;
        }
        let cur = held.map(|h| (h.mode.width, h.mode.height, h.mode.refresh_mhz));
        let pick = requests
            .iter()
            .find(|r| r.0 == s.output)
            .and_then(|r| find_mode(&conn.modes, Some(r.1)))
        .or_else(|| find_mode(&conn.modes, cur))
        .or_else(|| find_mode(&conn.modes, memo.and_then(|a| a.get(&s.identity)).map(|&(_, _, w, h, r)| (w, h, r))))
        .or_else(|| if s.output == 0 { find_mode(&conn.modes, want0) } else { None })
        .or_else(|| preferred_mode(&conn.modes));
        let Some(i) = pick else { continue };
        if let Some(h) = held {
            if conn.current == Some(i) && conn.vrr_active == crate::use_vrr(&conn, &conn.modes[i], s.identity) {
                continue; // lit at that mode already
            }
            let _ = h;
        }
        plans.push(Plan { output: s.output, identity: s.identity, conn, mode_index: i });
    }
    let offs: Vec<u32> = heads
        .iter()
        .filter(|h| !target.iter().any(|s| s.output == h.output && s.identity == h.identity))
        // A new monitor on a head's output is a mode set, not an off.
        .filter(|h| !plans.iter().any(|p| p.output == h.output))
        .map(|h| h.output)
        .collect();
    if plans.is_empty() && offs.is_empty() {
        return Ok(false);
    }

    // Buffers for every output that gets a mode set: a head's own when
    // they are big enough for the new mode (VRAM is precious: the device's
    // allocator does not take freed VRAM back yet), else fresh ones.
    let mut fresh: Vec<Buf<'a>> = Vec::new();
    let alloc = |p: &Plan, heads: &[Head<'a>], prev: Option<Buf<'a>>| -> io::Result<Buf<'a>> {
        let m = p.conn.modes[p.mode_index];
        let need = u64::from(m.width) * u64::from(m.height) * 4;
        if heads.iter().any(|h| h.output == p.output && h.scan.size() >= need) {
            return Ok(Buf::Reuse(p.output));
        }
        match prev {
            Some(Buf::Fresh(s)) if s.size() >= need => Ok(Buf::Fresh(s)),
            _ => Ok(Buf::Fresh(Scanout::with_buffers(cx.vm, need, SCANOUT_BUFFERS)?)),
        }
    };
    for p in &plans {
        fresh.push(alloc(p, heads, None)?);
    }
    // Check the whole configuration first; step down on BANDWIDTH.
    for _ in 0..32 {
        let parts = parts(heads, &plans, &fresh, &offs);
        let r = cx.dpy.commit_multi(&parts, true)?;
        let Some(i) = r.failed else { break };
        let pi = i.checked_sub(offs.len()).filter(|&k| k < plans.len());
        let Some(k) = pi else {
            eprintln!("frescod: turning output {} off refused (fault {}); display unchanged", offs[i], r.reason);
            return Ok(false);
        };
        let p = &plans[k];
        let m = p.conn.modes[p.mode_index];
        let lower = if r.reason == FAULT_BANDWIDTH { next_lower(&p.conn.modes, p.mode_index) } else { None };
        match lower {
            Some(j) => {
                let n = p.conn.modes[j];
                eprintln!(
                    "frescod: output {}: {}x{}@{} mHz needs more display bandwidth than is left; {}x{}@{} mHz instead",
                    p.output, m.width, m.height, m.refresh_mhz, n.width, n.height, n.refresh_mhz
                );
                plans[k].mode_index = j;
                let prev = std::mem::replace(&mut fresh[k], Buf::Reuse(u32::MAX));
                fresh[k] = alloc(&plans[k], heads, Some(prev))?;
            }
            None => {
                eprintln!(
                    "frescod: output {} stays dark: {}",
                    p.output,
                    if r.reason == FAULT_BANDWIDTH {
                        "no mode fits the display bandwidth left".to_string()
                    } else {
                        format!("the display refused {}x{}@{} mHz (fault {})", m.width, m.height, m.refresh_mhz, r.reason)
                    }
                );
                plans.remove(k);
                fresh.remove(k);
            }
        }
    }
    if plans.is_empty() && offs.is_empty() {
        return Ok(false);
    }
    let r = cx.dpy.commit_multi(&parts(heads, &plans, &fresh, &offs), false)?;
    if let Some(i) = r.failed {
        eprintln!("frescod: display reconfiguration refused at part {i} (fault {}); display unchanged", r.reason);
        return Ok(false);
    }

    // The commit went through: the heads follow it.
    heads.retain(|h| !offs.contains(&h.output));
    for o in &offs {
        eprintln!("frescod: output {o} off (its monitor left)");
    }
    for (p, buf) in plans.into_iter().zip(fresh) {
        let m = p.conn.modes[p.mode_index];
        let vrr = crate::use_vrr(&p.conn, &m, p.identity);
        let pos = heads.iter().position(|h| h.output == p.output);
        let was_hdr = pos.map(|k| heads[k].hdr_on);
        let hdr_on = crate::apply_hdr(cx.dpy, p.output, &p.conn, can_hdr, was_hdr);
        match pos {
            Some(k) => {
                let h = &mut heads[k];
                eprintln!(
                    "frescod: mode {}x{} @ {} mHz -> {}x{} @ {} mHz{}{}",
                    h.mode.width, h.mode.height, h.mode.refresh_mhz, m.width, m.height, m.refresh_mhz,
                    if vrr { ", variable refresh" } else { "" },
                    if h.identity != p.identity { " (monitor changed)" } else { "" }
                );
                /* A mirror belongs to the monitor that was told to mirror,
                 * not to the output: a new monitor here shows a part of its
                 * own. If this set of monitors was left mirrored, the
                 * caller mirrors it again through set_mirror, which also
                 * re-modes it to its source's size. Keeping mirror_of
                 * would show the source's place at whatever mode was
                 * picked for the new monitor (a scaled "hybrid") and get
                 * remembered as a mirror the user never set up. */
                if h.identity != p.identity && h.mirror_of.take().is_some() {
                    eprintln!("frescod: output {} stops mirroring (its monitor changed)", h.output);
                }
                h.identity = p.identity;
                h.mode = m;
                h.mode_index = p.mode_index;
                h.vrr = vrr;
                h.conn = p.conn;
                if let Buf::Fresh(scan) = buf {
                    h.scan = scan;
                    h.on_screen = 0;
                }
                h.staging = vec![0u8; (m.width * m.height * 4) as usize];
                h.direct.clear();
                h.guard_frames.clear();
                h.hdr_on = hdr_on;
                h.present = true;
                h.powered_off = false;
            }
            None => {
                let Buf::Fresh(scan) = buf else { continue };
                eprintln!(
                    "frescod: output {} connector type {} {}x{} @ {} mHz ({} of {} modes), {} scanout buffers",
                    p.output, p.conn.connector_type, m.width, m.height, m.refresh_mhz,
                    p.mode_index + 1, p.conn.modes.len(), SCANOUT_BUFFERS
                );
                if vrr {
                    let (lo, hi) = p.conn.vrr.unwrap_or_default();
                    eprintln!("frescod: variable refresh on ({lo}-{hi} Hz): a frame goes up as soon as it is ready");
                }
                heads.push(Head {
                    output: p.output,
                    identity: p.identity,
                    mode_index: p.mode_index,
                    mode: m,
                    vrr,
                    scan,
                    copy_done: cx.gpu.create_syncobj()?,
                    flip_done: cx.gpu.create_syncobj()?,
                    frame: 0,
                    guard_frames: Vec::new(),
                    on_screen: 0,
                    hdr_on,
                    staging: vec![0u8; (m.width * m.height * 4) as usize],
                    vp: Viewport { output: p.output, identity: p.identity, x: 0, y: 0, width: m.width, height: m.height, refresh_mhz: m.refresh_mhz },
                    stale: true,
                    present: true,
                    powered_off: false,
                    mirror_of: None,
                    dirty: Dirty::default(),
                    direct: Vec::new(),
                    conn: p.conn,
                });
            }
        }
    }
    heads.sort_by_key(|h| h.output);
    arrange(heads, remembered);
    Ok(true)
}

/// Place the heads: the remembered arrangement of this set of monitors,
/// else left to right. Mirrors take no place of their own (see
/// [`place_mirrors`]).
pub fn arrange(heads: &mut [Head<'_>], remembered: &HashMap<DisplaySet, Arrangement>) {
    drop_orphan_mirrors(heads);
    let mons: Vec<(u32, u64, u32, u32, u32)> = heads
        .iter()
        .filter(|h| h.mirror_of.is_none())
        .map(|h| (h.output, h.identity, h.mode.width, h.mode.height, h.mode.refresh_mhz))
        .collect();
    let set = outputs::display_set(heads.iter().map(|h| h.identity));
    let mut vps = outputs::arrange(&mons, remembered.get(&set));
    if outputs::validate(&vps).is_err() || remembered.get(&set).is_none_or(|a| a.len() != mons.len()) {
        /* Nothing (valid) remembered: keep the monitors where they are if
         * that still holds together (a mirror leaving the layout), else
         * left to right. */
        let cur: Vec<Viewport> = heads.iter().filter(|h| h.mirror_of.is_none()).map(|h| h.vp).collect();
        let (mx, my) = (cur.iter().map(|v| v.x).min().unwrap_or(0), cur.iter().map(|v| v.y).min().unwrap_or(0));
        let cur: Vec<Viewport> = cur
            .iter()
            .zip(&mons)
            .map(|(v, m)| Viewport { output: m.0, identity: m.1, x: v.x - mx, y: v.y - my, width: m.2, height: m.3, refresh_mhz: m.4 })
            .collect();
        let fresh_heads = heads.iter().any(|h| h.mirror_of.is_none() && h.stale && h.frame == 0);
        vps = if !fresh_heads && outputs::validate(&cur).is_ok() { cur } else { outputs::arrange(&mons, None) };
    }
    for h in heads.iter_mut() {
        if let Some(v) = vps.iter().find(|v| v.output == h.output) {
            h.vp = *v;
        }
    }
    place_mirrors(heads);
}

/// A mirror whose source is not a head (or is a mirror itself) shows a
/// part of its own again.
fn drop_orphan_mirrors(heads: &mut [Head<'_>]) {
    let plain: Vec<u64> = heads.iter().filter(|h| h.mirror_of.is_none()).map(|h| h.identity).collect();
    for h in heads.iter_mut() {
        if h.mirror_of.is_some_and(|src| !plain.contains(&src)) {
            eprintln!("frescod: output {} stops mirroring (its source left)", h.output);
            h.mirror_of = None;
        }
    }
}

/// Each mirror shows its source's part of the desktop.
pub fn place_mirrors(heads: &mut [Head<'_>]) {
    let srcs: Vec<(u64, Viewport)> = heads.iter().filter(|h| h.mirror_of.is_none()).map(|h| (h.identity, h.vp)).collect();
    for h in heads.iter_mut() {
        if let Some(src) = h.mirror_of {
            if let Some(&(_, v)) = srcs.iter().find(|(id, _)| *id == src) {
                h.vp = Viewport { output: h.output, identity: h.identity, refresh_mhz: h.mode.refresh_mhz, ..v };
            }
        }
    }
}

/// Where an output's mode set takes its buffers from.
enum Buf<'a> {
    Fresh(Scanout<'a>),
    /// The head on this output keeps its own (big enough for the mode).
    Reuse(u32),
}

fn parts<'b, 'a>(heads: &'b [Head<'a>], plans: &[Plan], fresh: &'b [Buf<'a>], offs: &[u32]) -> Vec<OutputCommit<'b, 'a>> {
    let mut v: Vec<OutputCommit<'b, 'a>> = offs.iter().map(|&o| OutputCommit::off(o)).collect();
    for (p, b) in plans.iter().zip(fresh) {
        let bo = match b {
            Buf::Fresh(s) => s.buffer(0),
            Buf::Reuse(o) => {
                let h = heads.iter().find(|h| h.output == *o).expect("reused head");
                h.scan.buffer(h.on_screen)
            }
        };
        let mut c = OutputCommit::modeset(p.output, bo, p.mode_index as u32, p.conn.generation);
        if crate::use_vrr(&p.conn, &p.conn.modes[p.mode_index], p.identity) {
            c.flags |= COMMIT_VRR;
        }
        v.push(c);
    }
    v
}

/// Build an atomic primary-plane page-flip for `output_id` without issuing a
/// `MODESET` (`docs/spec/game-mode.md` §7.2: Game Mode toggles must never emit a
/// modeset or drop VRR).
pub fn direct_flip_commit_no_modeset<'a>(
    head: &'a Head<'a>,
    bo: &'a atrium_gpu::amd::Bo<'a>,
) -> OutputCommit<'a, 'a> {
    OutputCommit::flip(head.output, Some(bo), true)
}

/// Power off every currently active present output via `ATRIUM_DISPLAY_COMMIT_OFF`.
/// Returns `Ok(true)` if all active present heads are now powered off, or `Ok(false)`
/// if the display rejected the off commit (leaving heads active for black-frame fallback).
pub fn power_off(dpy: &Display, heads: &mut [Head<'_>]) -> io::Result<bool> {
    let offs: Vec<OutputCommit<'_, '_>> = heads
        .iter()
        .filter(|h| h.present && !h.powered_off)
        .map(|h| OutputCommit::off(h.output))
        .collect();
    if offs.is_empty() {
        return Ok(true);
    }
    let r = dpy.commit_multi(&offs, false)?;
    if let Some(i) = r.failed {
        eprintln!("frescod: COMMIT_OFF refused at output index {i} (fault {}); falling back to blank frame", r.reason);
        return Ok(false);
    }
    for h in heads.iter_mut().filter(|h| h.present && !h.powered_off) {
        h.powered_off = true;
    }
    Ok(true)
}

/// Re-light outputs previously powered off by [`power_off`] using their saved
/// mode, scanout buffer, VRR, and HDR state. Returns `Ok(false)` if any commit
/// is rejected so the caller can trigger a full `reconfigure`.
pub fn power_on(dpy: &Display, heads: &mut [Head<'_>], can_hdr: bool) -> io::Result<bool> {
    let ons: Vec<OutputCommit<'_, '_>> = heads
        .iter()
        .filter(|h| h.present && h.powered_off)
        .map(|h| {
            let mut c = OutputCommit::modeset(h.output, h.scan.buffer(h.on_screen), h.mode_index as u32, h.conn.generation);
            if h.vrr {
                c.flags |= COMMIT_VRR;
            }
            c
        })
        .collect();
    if ons.is_empty() {
        return Ok(true);
    }
    let r = dpy.commit_multi(&ons, false)?;
    if let Some(i) = r.failed {
        eprintln!("frescod: wake re-modeset refused at part {i} (fault {}); scheduling reconfigure", r.reason);
        for h in heads.iter_mut() {
            h.powered_off = false;
        }
        return Ok(false);
    }
    for h in heads.iter_mut().filter(|h| h.present && h.powered_off) {
        h.powered_off = false;
        h.dirty.forget();
        h.hdr_on = crate::apply_hdr(dpy, h.output, &h.conn, can_hdr, Some(h.hdr_on));
    }
    Ok(true)
}

/// Verify that a Game Mode transition keeps VRR state unchanged without forcing
/// a modeset when mode index and VRR support are unchanged.
pub fn preserves_vrr_without_modeset(
    conn: &ConnectorV2,
    mode_index: usize,
    identity: u64,
) -> (bool, bool) {
    let vrr_wanted = conn
        .modes
        .get(mode_index)
        .is_some_and(|m| crate::use_vrr(conn, m, identity));
    let needs_modeset = conn.current != Some(mode_index) || conn.vrr_active != vrr_wanted;
    (vrr_wanted, needs_modeset)
}
