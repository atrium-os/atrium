//! forum-wm — the Forum WM daemon (`docs/spec/forum.md`).
//!
//! Connects to frescod over the display socket (with the `window-management`
//! capability), then runs the reconcile loop the core defines:
//!
//!   enumerate the session's surfaces → arrange by role → declare the atomic
//!   layout → set per-surface rendering (gate the fully-occluded).
//!
//! This binary is the real I/O binding: `ClientConn` wraps a
//! `fresco_client::Connection` and implements the `FrescoConn` seam the pure
//! core (`lib.rs`) is written against. The placement/occlusion policy lives in
//! the lib and is unit-tested without a live frescod; here we just drive it.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forum_wm::daemon::{FrescoConn, Wm};
use forum_wm::{Screen, Snap};
use fresco_client::{Connection, Event};
use fresco_protocol::{WmDeclareLayoutPayload, WmRect, WmSetRenderingPayload, WmSurfaceInfo};

mod config;

/// The WM's shared mutable core: the policy state + the live frescod connection.
/// Two threads touch it — the forum-ctl server (chrome intents) and the input
/// poller (focus-follows-click) — so they serialize on this lock. The single
/// connection is fine: every reader (`wait_event`/`poll_event`) and request
/// (`enumerate`/`declare`) happens under the lock, so they never race on the
/// stream, and the one subscriber is drained by the poller every tick.
type Core = Arc<Mutex<(Wm, ClientConn)>>;

/// The switcher hotkey: Super(GUI)+Tab cycles document focus. HID usage 0x2B =
/// Tab (USB HID Usage Page 0x07); MOD_GUI = either GUI/Super modifier bit (left
/// 0x08 | right 0x80). Super rather than Alt so it doesn't collide with app Tab.
const KEY_TAB: u16 = 0x2B;
const MOD_GUI: u8 = 0x08 | 0x80;
/// Super+1..Super+N switches space. HID usages 0x1E..=0x27 are the digit
/// row '1'..'9','0'; we map '1'.. to space 0.. up to the space count.
const KEY_1: u16 = 0x1E;
/// Either Shift modifier bit (left 0x02 | right 0x20). Super+Shift+N moves the
/// focused window to space N (vs plain Super+N which switches to it).
const MOD_SHIFT: u8 = 0x02 | 0x20;
/// Super+S toggles the split (tiled) layout for the active space. HID 0x16 = 'S'.
const KEY_S: u16 = 0x16;
/// Super+F toggles zoom (fullscreen) for the focused surface. HID 0x09 = 'F'.
const KEY_F: u16 = 0x09;
/// Super+G manually toggles Game Mode on the focused surface (`docs/spec/game-mode.md` §2.3).
/// HID 0x0A = 'G'.
const KEY_G: u16 = 0x0A;
/// Snap the focused document: Super+Left/Right snap to a half, Super+Up un-snaps.
/// HID arrow usages: Right 0x4F, Left 0x50, Up 0x52.
const KEY_RIGHT: u16 = 0x4F;
const KEY_LEFT: u16 = 0x50;
const KEY_UP: u16 = 0x52;
/// Super+A opens or closes the dock's Applications view (forum.md §6.1).
/// HID 0x04 = 'A'.
const KEY_A: u16 = 0x04;
/// Print Screen (HID usage 0x46) and the Alt modifier bits (left, right).
const KEY_PRINT: u16 = 0x46;
const MOD_ALT: u8 = 0x04 | 0x40;

struct HudOverlaySlot {
    conn: Connection,
    wid: u32,
    font_id: Option<u32>,
    last_text: String,
}

fn hud_overlay_needs_repaint(last_text: Option<&str>, next_text: &str) -> bool {
    last_text != Some(next_text)
}

/// The live frescod connection — the production implementation of the seam the
/// reconcile loop drives. Each method is one window-management protocol op.
struct ClientConn {
    conn: Connection,
    activity_cache: Option<(std::time::Instant, Vec<fresco_protocol::WmWindowActivity>)>,
    hud_window: Option<HudOverlaySlot>,
    perf_hud_window: Option<HudOverlaySlot>,
}

impl ClientConn {
    fn new(conn: Connection) -> Self {
        Self {
            conn,
            activity_cache: None,
            hud_window: None,
            perf_hud_window: None,
        }
    }

    fn clear_hud_slot(slot: &mut Option<HudOverlaySlot>) {
        if let Some(mut s) = slot.take() {
            let _ = s.conn.window_destroy(s.wid);
        }
    }

    fn sync_hud_overlay_window(
        slot: &mut Option<HudOverlaySlot>,
        visible: bool,
        non_focusable: bool,
        width: u32,
        height: u32,
        text: &str,
    ) {
        if !visible || !non_focusable {
            Self::clear_hud_slot(slot);
            return;
        }
        if let Some(existing) = slot.as_ref() {
            if !hud_overlay_needs_repaint(Some(existing.last_text.as_str()), text) {
                return;
            }
        } else {
            let _ = hud_overlay_needs_repaint(None, text);
            let sock = fresco_client::default_socket_path();
            let Ok(mut hconn) = Connection::connect(&sock) else {
                return;
            };
            let _ = hconn.set_read_timeout(Some(std::time::Duration::from_millis(200)));
            let hints = fresco_protocol::WindowHints {
                role: Some(fresco_protocol::WmRole::Hud),
                server_decorations: Some(false),
                min_size: Some((width, height)),
                max_size: Some((width.saturating_add(160), height.saturating_add(12))),
                ..Default::default()
            };
            let Ok(wid) = hconn.window_create(width, height, text, hints) else {
                return;
            };
            let font_id = hconn
                .font_open("system-sans")
                .ok()
                .and_then(|f| (f.font_id != 0).then_some(f.font_id));
            *slot = Some(HudOverlaySlot {
                conn: hconn,
                wid,
                font_id,
                last_text: String::new(),
            });
        }
        let failed = if let Some(s) = slot.as_mut() {
            let mut ok = s.conn.window_set_title(s.wid, text).is_ok()
                && s.conn.scene_frame_begin().is_ok();
            if ok {
                let bg = fresco_protocol::RectParams {
                    x: 0.0,
                    y: 0.0,
                    w: width as f32,
                    h: height as f32,
                    r: 0.08,
                    g: 0.09,
                    b: 0.12,
                    a: 0.92,
                    radius: (height as f32) / 2.0,
                };
                ok = s.conn.scene_node_rect(1, bg).is_ok();
                if ok {
                    if let Some(font_id) = s.font_id {
                        ok = s
                            .conn
                            .text_run_install(
                                2,
                                font_id,
                                12.5,
                                14.0,
                                (height as f32) * 0.64,
                                [0.95, 0.96, 0.98, 1.0],
                                text,
                                600,
                            )
                            .is_ok();
                    }
                }
                ok = ok
                    && s.conn.scene_frame_end().is_ok()
                    && s.conn.window_present(s.wid).is_ok();
            }
            if ok {
                s.last_text.clear();
                s.last_text.push_str(text);
            }
            !ok
        } else {
            false
        };
        if failed {
            Self::clear_hud_slot(slot);
        }
    }
}

impl FrescoConn for ClientConn {
    fn enumerate(&mut self) -> io::Result<Vec<WmSurfaceInfo>> {
        self.conn.wm_enumerate()
    }
    fn embed_parent(&mut self, child: u32) -> io::Result<Option<u32>> {
        Ok(self.conn.wm_enumerate_all()?.embeds.iter().find(|e| e[0] == child).map(|e| e[1]))
    }
    fn declare_layout(&mut self, layout: &WmDeclareLayoutPayload) -> io::Result<()> {
        self.conn.wm_declare_layout(layout)
    }
    fn set_rendering(&mut self, decisions: &[WmSetRenderingPayload]) -> io::Result<()> {
        // The protocol marks one surface at a time; the WM batches the set.
        // Log the gated surfaces — this is the F1 engine tie made visible: a
        // fully-occluded surface stops compositing, its GPU work idles, and the
        // idle blocks let the GPU power-gate (forum.md §2.5).
        for d in decisions {
            if !d.rendering {
                eprintln!("forum-wm: render-gating surface {} (fully occluded)", d.surface_id);
            }
            self.conn.wm_set_rendering(d)?;
        }
        Ok(())
    }
    fn display_modes(&mut self) -> io::Result<fresco_protocol::WmDisplayModesReply> {
        self.conn.wm_display_modes()
    }
    fn set_display_mode(&mut self, width: u32, height: u32, refresh_mhz: u32) -> io::Result<()> {
        self.conn.wm_set_display_mode(width, height, refresh_mhz)
    }
    fn outputs(&mut self) -> io::Result<Vec<fresco_protocol::WmOutput>> {
        self.conn.wm_outputs().map(|r| r.outputs)
    }
    fn arrange_outputs(&mut self, placements: Vec<fresco_protocol::WmOutputPlacement>) -> io::Result<()> {
        self.conn.wm_arrange_outputs(placements)
    }
    fn set_output_ui_size(&mut self, identity: u64, ui_size_milli: u32) -> io::Result<()> {
        self.conn.wm_set_output_ui_size(identity, ui_size_milli)
    }
    fn set_appearance(&mut self, a: fresco_protocol::AppearancePayload) -> io::Result<()> {
        self.conn.wm_set_appearance(a)
    }
    fn appearance(&mut self) -> io::Result<fresco_protocol::AppearancePayload> {
        self.conn.appearance()
    }
    fn mirror_output(&mut self, identity: u64, of: u64) -> io::Result<()> {
        self.conn.wm_mirror_output(identity, of)
    }
    fn span_group(&mut self, p: fresco_protocol::WmSpanGroupPayload) -> io::Result<fresco_protocol::WmRect> {
        self.conn.wm_span_group(p.window_id, p.members, p.gaps_x, p.gaps_y)
    }
    fn pads(&mut self) -> io::Result<Vec<fresco_protocol::WmPad>> {
        self.conn.wm_pads()
    }
    fn pad_release(&mut self, device_id: u32) -> io::Result<()> {
        self.conn.wm_pad_release(device_id)
    }
    fn game_activity(&mut self) -> io::Result<Vec<fresco_protocol::WmWindowActivity>> {
        let now = std::time::Instant::now();
        if let Some((at, ref cached)) = self.activity_cache {
            if now.saturating_duration_since(at) < Duration::from_millis(250) {
                return Ok(cached.clone());
            }
        }
        let entries = self.conn.wm_game_activity()?;
        self.activity_cache = Some((now, entries.clone()));
        Ok(entries)
    }
    fn sync_hud_pill(&mut self, pill: &forum_wm::game_mode::HudPillState) -> io::Result<()> {
        Self::sync_hud_overlay_window(
            &mut self.hud_window,
            pill.visible,
            pill.non_focusable,
            280,
            36,
            pill.text,
        );
        Ok(())
    }
    fn sync_perf_hud(&mut self, hud: &forum_wm::game_mode::PerfHudState) -> io::Result<()> {
        Self::sync_hud_overlay_window(
            &mut self.perf_hud_window,
            hud.visible,
            hud.non_focusable,
            340,
            28,
            &hud.text,
        );
        Ok(())
    }
}


/// The output geometry, ASKED of frescod (the mode query this comment used to
/// say was missing). The WM places every surface, so if it believes a different
/// screen than the compositor is scanning out, every window is laid out for a
/// screen that does not exist. FORUM_SCREEN still overrides, for driving a
/// layout the hardware isn't showing.
///
/// The chrome reservations (bar/dock) stay the shell's own: frescod reports the
/// mode, not what the session has reserved from it.
fn screen(conn: &mut Connection) -> Screen {
    let (w, h, top, scale) = std::env::var("FORUM_SCREEN")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
        })
        .map(|(w, h)| (w, h, 0, 1000))
        .or_else(|| match conn.display_info() {
            Ok(d) => screen_geometry(&d),
            Err(e) => { eprintln!("forum-wm: display_info failed: {e}"); None }
        })
        .unwrap_or((1920, 1080, 0, 1000));
    screen_from(w, h, top, scale)
}

/// frescod's reported mode → (w, h, top rows reserved, scale), or None if
/// no mode.
fn screen_geometry(d: &fresco_protocol::DisplayInfoResponse) -> Option<(i32, i32, i32, u32)> {
    if d.width == 0 || d.height == 0 {
        eprintln!("forum-wm: frescod reports no mode");
        return None;
    }
    eprintln!("forum-wm: screen {}x{} @ {} mHz, scale {}, top {} rows frescod's (from frescod)",
              d.width, d.height, d.refresh_mhz, d.scale_milli as f32 / 1000.0, d.reserved_top);
    let top = (d.reserved_top as i32).min(d.height as i32 / 2);
    Some((d.width as i32, d.height as i32, top, d.scale_milli.max(1)))
}

/// The bar's height in points (Pergola `theme::shell::BAR_H`).
const BAR_H: i32 = 38;

fn screen_from(w: i32, h: i32, top: i32, scale_milli: u32) -> Screen {
    /* frescod's trusted strip (F4d) covers the top `top` rows: the session's
     * screen, bar included, starts below it. */
    /* The bar's window is as tall as the bar draws (Pergola shell::BAR_H,
     * 38): at 24 its lower part was cut off, and a drop-down's anchor (a
     * bar button) fell outside the window, so frescod refused it. */
    /* Bar and dock in points, at the monitor's scale (each monitor's own
     * once frescod lists them: `Wm::screen_of`). */
    Screen { rect: WmRect { x: 0, y: top, w, h: h - top }, bar_h: BAR_H, dock_h: 0, scale_milli }
}

/// Tell the user (Praeco, as a system poster: praecod's
/// `PRAECO_SYSTEM_POSTERS` lists Forum's uid), off the event loop.
fn post_notices(notices: Vec<(String, String)>) {
    if notices.is_empty() {
        return;
    }
    let sock = praeco::client::socket();
    std::thread::spawn(move || {
        for (title, body) in notices {
            match praeco::client::post(&sock, praeco::proto::urgency::NORMAL, &title, &body) {
                Ok(id) => eprintln!("forum-wm: told the user: {title} (notification {id})"),
                Err(e) => eprintln!("forum-wm: could not tell the user \"{title}: {body}\" ({}: {e})", sock.display()),
            }
        }
    });
}

fn main() -> io::Result<()> {
    // The WM drives its cross-app ops over the DEDICATED window-management socket
    // (reachability = the window-management grant; frescod reads no policy), not
    // the shared client socket. See fresco_client::default_wm_socket_path.
    let path = fresco_client::default_wm_socket_path();
    eprintln!("forum-wm: connecting to frescod window-management socket at {}", path.display());
    let conn = Connection::connect(&path)?;
    // frescod now replies to a refused WM op with an IS_ERROR response, so a
    // denied enumerate surfaces a PermissionDenied immediately. This read timeout
    // is the secondary safety net for a genuinely unresponsive server (crash /
    // stall), so the reconcile can't block forever.
    conn.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut io_conn = ClientConn::new(conn);

    // Per-user space config (count / names / app rules); defaults if absent.
    let cfg_watcher = Arc::new(Mutex::new(config::ForumConfigWatcher::load_default()));
    let cfg = cfg_watcher.lock().unwrap().current().clone();
    let mut wm = Wm::new_with_moderamen(
        screen(&mut io_conn.conn),
        Box::new(forum_wm::game_mode::ModeramenSocketSink::new(
            forum_wm::game_mode::default_moderamen_socket_path(),
        )),
    );
    wm.apply_game_mode_config(
        cfg.game_mode_auto_detect,
        cfg.game_mode_hud,
        cfg.game_mode_apps,
        cfg.game_mode_consented_hints.into_iter().collect(),
    );
    wm.seat_path = std::env::var("FORUM_WM_SEAT").ok().filter(|s| !s.is_empty());
    wm.spaces = cfg.spaces;
    // The monitors (display 3.0); the first reconcile lays out on them.
    // and how the session last left them (arrangement per set, scales).
    let store = forum_wm::displays::default_path();
    wm.displays = forum_wm::displays::load(&store);
    // The dock reports its height once, at its start: keep the space it
    // last reported until it says again (it may be up already).
    wm.screen.dock_h = wm.displays.dock_pt as i32;
    if wm.displays.bar_pt != 0 {
        wm.screen.bar_h = wm.displays.bar_pt as i32;
    }
    wm.display_store = Some(store);
    // The text size the user set comes back (frescod starts at 100%).
    if wm.displays.text_size_milli != 0 {
        let t = wm.displays.text_size_milli;
        if let Err(e) = wm.set_text_size(&mut io_conn, t) {
            eprintln!("forum-wm: restoring the text size: {e}");
        }
    }
    match io_conn.conn.wm_outputs() {
        Ok(r) => {
            wm.outputs = r.outputs.clone();
            if let Err(e) = wm.apply_remembered_displays(&mut io_conn, &r.outputs, true) {
                eprintln!("forum-wm: restoring the monitors: {e}");
            }
        }
        Err(e) => eprintln!("forum-wm: outputs: {e} (one screen)"),
    }
    wm.names = cfg.names;
    wm.assign_rules = cfg.assign;
    // Overlay the learned placements (persisted manual moves) — they win over the
    // config defaults so "where I last put this app" survives reboot.
    for (app, ws) in config::load_state() {
        wm.assign_rules.insert(app, ws);
    }
    // The launch registry (uid → app-id) resolves a surface's owner_uid to its
    // app-id so per-app space rules apply. Reloaded on each new window
    // (it's append-only) to pick up apps launched after startup.
    wm.registry = portcullis_peer::AppRegistry::load(portcullis_peer::DEFAULT_REGISTRY)
        .unwrap_or_default();
    let layout = wm.reconcile(&mut io_conn)?;
    eprintln!(
        "forum-wm: declared layout — {} surface(s), focus={}",
        layout.slots.len(),
        layout.focus
    );

    if std::env::var("FORUM_WM_ONESHOT").is_ok() {
        // F0 behaviour: reconcile once and exit. No event loop, no daemon.
        return Ok(());
    }

    // Become the WM core daemon. Two concurrent drivers share the core:
    //
    //   - the INPUT POLLER reads frescod's event stream (the WM connection is a
    //     subscriber like any client) and applies focus-follows-click — a
    //     pointer press over an app surface moves keyboard focus there;
    //   - the FORUM-CTL SERVER answers the chrome apps' intents (dock/bar/
    //     overview) over forum-ctl, each re-driving Fresco through reconcile.
    //
    // Both re-derive the layout through the same `Wm`, so they must not run
    // concurrently against the one connection — `Core` (Arc<Mutex>) serializes
    // them. forum-ctl's path resolves to the canonical in-jail location (or
    // $FORUM_CTL_SOCKET / a dev fallback), so a jailed forum-wm serves the same
    // socket the jailed chrome apps reach through their shared
    // /atrium/sockets/forum-ctl/ mount.
    let core: Core = Arc::new(Mutex::new((wm, io_conn)));
    let wake_pipe = WakePipe::new().ok().map(Arc::new);

    spawn_input_poller(
        Arc::clone(&core),
        Arc::clone(&cfg_watcher),
        wake_pipe.as_ref().map(Arc::clone),
    );

    spawn_status_server();
    spawn_capture_server();

    spawn_settings_server(
        Arc::clone(&core),
        wake_pipe.as_ref().map(Arc::clone),
    );

    let ctl = forum_ctl::default_socket_path();
    let ctl = ctl.to_string_lossy();
    eprintln!("forum-wm: serving forum-ctl at {ctl}");
    let r = serve_forum_ctl(&ctl, &core, &cfg_watcher, wake_pipe.as_deref());
    remove_ctl_socket(); // also covers serve_forum_ctl failing after the bind
    r
}

struct WakePipe {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

impl WakePipe {
    fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element `c_int` array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            // SAFETY: `fd` is a valid pipe descriptor owned by `WakePipe`.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
                let sflags = libc::fcntl(fd, libc::F_GETFL);
                if sflags >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, sflags | libc::O_NONBLOCK);
                }
            }
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    fn notify(&self) {
        let b = [1u8; 1];
        // SAFETY: `self.write_fd` is a valid non-blocking pipe write fd and `b` points to 1 byte.
        let _ = unsafe { libc::write(self.write_fd, b.as_ptr().cast(), 1) };
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `self.read_fd` is a valid non-blocking pipe read fd and `buf` holds 64 bytes.
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        // SAFETY: `read_fd` and `write_fd` are open fds owned exclusively by `WakePipe`.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// The input poller — focus-follows-click. frescod broadcasts every input event
/// to every connection (no ownership filter), and tags each pointer-button event
/// with the hit-test target (the surface under the cursor), so the WM learns
/// which surface the human clicked just by reading its own event stream.
///
/// A short non-blocking poll keeps the core lock free almost all the time: we
/// grab it, drain whatever events are queued (so a burst of motion events can't
/// back up the socket), note the last primary-button press, release the lock,
/// then act on that press under a fresh lock. The forum-ctl server therefore
/// sees the lock contended only for the brief drain + an actual focus change.
/// Is this poll error the compositor going away, rather than a transient hiccup?
///
/// A dead frescod shows up as an EOF mid-message ("failed to fill whole buffer"
/// — `UnexpectedEof`) or a reset/closed pipe. Read timeouts (`WouldBlock`,
/// `TimedOut`) are the NORMAL idle case for a polling reader and must never
/// count here, or an idle session would shut its own WM down.
fn is_compositor_gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

fn maybe_apply_reloaded_config(
    core: &Core,
    watcher: &Mutex<config::ForumConfigWatcher>,
    force: bool,
) {
    let updated = {
        let mut w = watcher.lock().unwrap_or_else(|p| p.into_inner());
        if force {
            w.force_reload().cloned()
        } else {
            w.reload_if_changed().cloned()
        }
    };
    if let Some(cfg) = updated {
        let mut g = core.lock().unwrap_or_else(|p| p.into_inner());
        let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
        wm.spaces = cfg.spaces;
        wm.names = cfg.names;
        wm.apply_game_mode_config(
            cfg.game_mode_auto_detect,
            cfg.game_mode_hud,
            cfg.game_mode_apps,
            cfg.game_mode_consented_hints.into_iter().collect(),
        );
        let _ = wm.sync_perf_hud_state(conn);
    }
}

fn spawn_input_poller(
    core: Core,
    cfg_watcher: Arc<Mutex<config::ForumConfigWatcher>>,
    wake_pipe: Option<Arc<WakePipe>>,
) {
    std::thread::Builder::new()
        .name("forum-wm-input".into())
        .spawn(move || {
          // Media keys and focus go to choragusd (atrium-player-pip-keys.md §4.3).
          let mut media = forum_wm::media::Link::new(|| lyra_protocol::client::Media::connect(forum_wm::media::SOCKET, false));
          let mut told_focus = u32::MAX;
          let mut media_down = false;
          let mut last_gm_sync = std::time::Instant::now()
              .checked_sub(Duration::from_secs(1))
              .unwrap_or_else(std::time::Instant::now);
          let volume = forum_wm::media::VolumeLink::spawn();
          loop {
            // Drain the event backlog under one short lock; keep the last
            // primary press (a later click supersedes an earlier one this tick)
            // and note whether the surface set changed (a window appeared or
            // disappeared — the WM must re-place the survivors).
            let mut clicked: Option<u32> = None;
            let mut pressed_in: Option<u32> = None;
            let mut print: Option<u8> = None;
            let mut pointer_motion: Option<(u32, f32, f32)> = None;
            let mut surfaces_changed = false;
            let mut created: Option<u32> = None;
            let mut cycle = false;
            let mut switch_ws: Option<usize> = None;
            let mut move_ws: Option<usize> = None;
            let mut swipe: Option<(f32, f32)> = None;
            let mut split = false;
            let mut zoom = false;
            let mut toggle_game_mode = false;
            let mut snap_dir: Option<Snap> = None;
            let mut unsnap = false;
            let mut next_monitor = false;
            let mut activate: Option<u32> = None;
            let mut media_keys = Vec::new();
            let mut volume_keys = Vec::new();
            let mut display: Option<fresco_protocol::DisplayInfoResponse> = None;
            {
                let mut g = core.lock().unwrap();
                loop {
                    match g.1.conn.poll_event() {
                        Ok(Some(Event::PointerButton {
                            window_id, pressed: true, button: 1, activation, ..
                        })) if window_id != 0 => {
                            clicked = Some(window_id);
                            // A real press opens the app again for its
                            // screenshot asks (screenshot.md §3.2).
                            if forum_wm::capture::real(&activation) {
                                pressed_in = Some(window_id);
                            }
                        }
                        // Print Screen (screenshot.md §3.2), from a real
                        // device only: the screen at once; with Alt the
                        // focused window at once; with Shift the overlay.
                        Ok(Some(Event::Key { hid_usage: KEY_PRINT, pressed: true, repeat: false, modifiers, activation, .. }))
                            if forum_wm::capture::real(&activation) => print = Some(modifiers),
                        Ok(Some(Event::PointerMotion { window_id, x, y })) => {
                            pointer_motion = Some((window_id, x, y));
                        }
                        Ok(Some(Event::WindowCreated { window_id })) => {
                            surfaces_changed = true;
                            created = Some(window_id); // a new doc opens focused
                        }
                        Ok(Some(Event::WindowDestroyed { .. })) => surfaces_changed = true,
                        // An app's minimum size changed (its text grew): place it again.
                        Ok(Some(Event::WindowMinSize { .. })) => surfaces_changed = true,
                        // A link was handed to its app: bring it forward.
                        Ok(Some(Event::WindowActivate { window_id })) => activate = Some(window_id),
                        // The output changed (a mode switch or a monitor swap):
                        // keep the latest, re-lay out once below.
                        Ok(Some(Event::DisplayChanged(d))) => display = Some(d),
                        // The switcher hotkey (Super+Tab): cycle document focus.
                        // The WM sees every key (it's a subscriber); this one is
                        // a window-management gesture, not app text input.
                        Ok(Some(Event::Key { hid_usage: KEY_TAB, pressed: true, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => cycle = true,
                        // (Held keys repeat: Super+Tab keeps cycling, but toggles,
                        // snaps, space moves and media keys act once per press.)
                        // Super+S: toggle split (tiled) layout for the active space.
                        Ok(Some(Event::Key { hid_usage: KEY_S, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => split = true,
                        // Super+A: the dock's Applications view. Answered right
                        // here, without the core: only parked connections hear it.
                        Ok(Some(Event::Key { hid_usage: KEY_A, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 && modifiers & MOD_SHIFT == 0 => {
                            let told = forum_wm::apps_key::fire();
                            if told == 0 {
                                eprintln!("forum-wm: Super+A, but no dock is waiting for it");
                            }
                        }
                        // Super+F: toggle zoom (fullscreen) for the focused surface.
                        Ok(Some(Event::Key { hid_usage: KEY_F, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => zoom = true,
                        // Super+G: toggle Game Mode on the focused surface.
                        Ok(Some(Event::Key { hid_usage: KEY_G, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => toggle_game_mode = true,
                        // Super+Left / Right: snap the focused document to a half.
                        // Super+Shift+Right: send the focused window to the next monitor
                        // (must precede the plain Super+Right snap arm).
                        Ok(Some(Event::Key { hid_usage: KEY_RIGHT, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 && modifiers & MOD_SHIFT != 0 => next_monitor = true,
                        Ok(Some(Event::Key { hid_usage: KEY_LEFT, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => snap_dir = Some(Snap::Left),
                        Ok(Some(Event::Key { hid_usage: KEY_RIGHT, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => snap_dir = Some(Snap::Right),
                        // Super+Up: un-snap the focused document.
                        Ok(Some(Event::Key { hid_usage: KEY_UP, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 => unsnap = true,
                        // Super+Shift+1..N: MOVE the focused window to space N
                        // (must precede the plain Super+N arm, which it also matches).
                        Ok(Some(Event::Key { hid_usage, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 && modifiers & MOD_SHIFT != 0
                                && hid_usage >= KEY_1 && hid_usage < KEY_1 + 9 =>
                            move_ws = Some((hid_usage - KEY_1) as usize),
                        // Super+1..N: switch the active space.
                        Ok(Some(Event::Key { hid_usage, pressed: true, repeat: false, modifiers, .. }))
                            if modifiers & MOD_GUI != 0 && modifiers & MOD_SHIFT == 0
                                && hid_usage >= KEY_1 && hid_usage < KEY_1 + 9 =>
                            switch_ws = Some((hid_usage - KEY_1) as usize),
                        // A three- or four-finger swipe sideways, when the
                        // fingers lift: the next or previous space.
                        Ok(Some(Event::Swipe { fingers, dx, dy, phase: fresco_protocol::scroll_phase::END, .. }))
                            if fingers >= 3 => swipe = Some((dx, dy)),
                        // A media key: never the focused app's (§4.3).
                        Ok(Some(Event::Key { hid_usage, pressed: true, repeat: false, .. }))
                            if forum_wm::media::action(hid_usage).is_some() =>
                            media_keys.extend(forum_wm::media::action(hid_usage)),
                        // A volume key: choragusd's master level.
                        Ok(Some(Event::Key { hid_usage, pressed: true, .. }))
                            if forum_wm::media::volume(hid_usage).is_some() =>
                            volume_keys.extend(forum_wm::media::volume(hid_usage)),
                        Ok(Some(_)) => {}        // other event — ignore
                        Ok(None) => break,       // backlog drained
                        Err(ref e) if is_compositor_gone(e) => {
                            // frescod has gone away. Every later poll returns
                            // this same error, so treating it like a transient
                            // one means logging it every tick forever: measured
                            // at 2.9 KB/s (~250 MB/day) against a dead socket.
                            // Worse, the process stays up and keeps serving
                            // forum-ctl, so the chrome apps go on believing a
                            // working WM is there when it can no longer reach
                            // the compositor at all. Nothing here works without
                            // frescod — say so once and go.
                            eprintln!("forum-wm: compositor connection lost ({e}) — exiting");
                            g.0.game_mode.revoke_immediate();
                            remove_ctl_socket();
                            std::process::exit(1);
                        }
                        Err(e) => {
                            eprintln!("forum-wm: input poll error: {e}");
                            break;
                        }
                    }
                }
            }

            // A new screen size: re-place every surface for it, unless
            // FORUM_SCREEN pins the layout to a screen the hardware isn't showing.
            if let Some(d) = display {
                if std::env::var_os("FORUM_SCREEN").is_none() {
                    if let Some((w, h, top, scale)) = screen_geometry(&d) {
                        let mut g = core.lock().unwrap();
                        let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                        match wm.set_screen(conn, screen_from(w, h, top, scale)) {
                            Ok(Some(l)) => eprintln!(
                                "forum-wm: display now {w}x{h} — re-laid out {} surface(s)", l.slots.len()),
                            Ok(None) => {}       // same geometry (a refresh-only switch)
                            Err(e) => eprintln!("forum-wm: relayout on display change: {e}"),
                        }
                        // The monitors on it: windows follow their monitor,
                        // or are rescued to the primary while it is away.
                        match conn.outputs() {
                            Ok(outs) => {
                                let n = outs.iter().filter(|o| o.present).count();
                                match wm.set_outputs(conn, outs) {
                                    Ok(Some(l)) => eprintln!(
                                        "forum-wm: {n} monitor(s) — re-laid out {} surface(s)", l.slots.len()),
                                    Ok(None) => {}
                                    Err(e) => eprintln!("forum-wm: relayout on monitor change: {e}"),
                                }
                                post_notices(std::mem::take(&mut wm.notices));
                            }
                            Err(e) => eprintln!("forum-wm: outputs: {e}"),
                        }
                    }
                }
            }

            // A surface came or went → re-derive the whole layout so the new
            // window is placed (or the gone one's slot reclaimed). Do this
            // before applying any click, so focus-follows-click sees the
            // up-to-date surface set. A newly-created document opens focused on
            // the active space.
            if surfaces_changed {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                let r = match created {
                    Some(id) => {
                        // Refresh the registry so an app launched since startup
                        // resolves to its app-id (→ its configured space).
                        wm.registry = portcullis_peer::AppRegistry::load(
                            portcullis_peer::DEFAULT_REGISTRY,
                        )
                        .unwrap_or_default();
                        wm.focus_new(conn, id) // assigns by app rule, else active
                    }
                    None => wm.reconcile(conn),
                };
                match r {
                    Ok(l) => eprintln!(
                        "forum-wm: reconciled on surface change — {} active surface(s), focus={}",
                        l.slots.len(), l.focus,
                    ),
                    Err(e) => eprintln!("forum-wm: reconcile error: {e}"),
                }
            }

            if let Some(ws) = move_ws {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.move_focused_to_space(conn, ws) {
                    Ok(Some(s)) => {
                        eprintln!("forum-wm: moved surface {s} to {}", wm.space_label(ws));
                        // Persist the learned per-app placement (survives reboot).
                        config::save_state(&wm.assign_rules);
                    }
                    Ok(None) => {}               // nothing focused / out of range
                    Err(e) => eprintln!("forum-wm: move_focused_to_space error: {e}"),
                }
            }

            if let Some((dx, dy)) = swipe {
                let g = core.lock().unwrap();
                if let Some(ws) = forum_wm::swipe_space(g.0.active, g.0.spaces, dx, dy) {
                    switch_ws = Some(ws);
                }
            }

            if let Some(ws) = switch_ws {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.switch_space(conn, ws) {
                    Ok(Some(w)) => eprintln!("forum-wm: switched to {}", wm.space_label(w)),
                    Ok(None) => {}               // out of range or already active
                    Err(e) => eprintln!("forum-wm: switch_space error: {e}"),
                }
            }

            if split {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.toggle_split(conn) {
                    Ok(t) => eprintln!("forum-wm: split {} for active space", if t { "ON (tiled)" } else { "OFF (stacked)" }),
                    Err(e) => eprintln!("forum-wm: toggle_split error: {e}"),
                }
            }

            if zoom {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.toggle_zoom(conn) {
                    Ok(z) => eprintln!("forum-wm: zoom {}", if z { "ON (fullscreen)" } else { "OFF" }),
                    Err(e) => eprintln!("forum-wm: toggle_zoom error: {e}"),
                }
            }

            if toggle_game_mode {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.toggle_game_mode(conn, std::time::Instant::now()) {
                    Ok(st) => eprintln!(
                        "forum-wm: game-mode {} (surface={}, output={})",
                        if st.active { "ON" } else { "OFF" },
                        st.surface_id,
                        st.output_id
                    ),
                    Err(e) => eprintln!("forum-wm: toggle_game_mode error: {e}"),
                }
                last_gm_sync = std::time::Instant::now();
            }

            if let Some(d) = snap_dir {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.snap_focused(conn, d) {
                    Ok(Some(s)) => eprintln!("forum-wm: snapped surface {s} {d:?}"),
                    Ok(None) => {}               // nothing focusable to snap
                    Err(e) => eprintln!("forum-wm: snap_focused error: {e}"),
                }
            }

            if next_monitor {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.move_focused_to_next_monitor(conn) {
                    Ok(Some(m)) => eprintln!("forum-wm: window sent to monitor {m:016x}"),
                    Ok(None) => {}
                    Err(e) => eprintln!("forum-wm: move to monitor: {e}"),
                }
            }

            if unsnap {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.unsnap_focused(conn) {
                    Ok(Some(s)) => eprintln!("forum-wm: un-snapped surface {s}"),
                    Ok(None) => {}               // wasn't snapped
                    Err(e) => eprintln!("forum-wm: unsnap_focused error: {e}"),
                }
            }

            if cycle {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.cycle_focus(conn) {
                    Ok(Some(f)) => eprintln!("forum-wm: switcher → focus surface {f}"),
                    Ok(None) => {}               // <2 documents — nothing to cycle
                    Err(e) => eprintln!("forum-wm: cycle_focus error: {e}"),
                }
            }

            if let Some(w) = activate {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.activate(conn, w) {
                    Ok(Some(f)) => eprintln!("forum-wm: a link was handed to surface {w}'s app → focus surface {f}"),
                    Ok(None) => {}
                    Err(e) => eprintln!("forum-wm: activate error: {e}"),
                }
            }

            if let Some(w) = pressed_in {
                let mut g = core.lock().unwrap();
                let uid = g.1.enumerate().ok().and_then(|all| all.iter().find(|s| s.surface_id == w).map(|s| s.owner_uid));
                drop(g);
                if let Some(uid) = uid.filter(|&u| u != 0) {
                    CAPTURE_ASKS.lock().unwrap_or_else(|p| p.into_inner()).opened(uid);
                }
            }
            if let Some(mods) = print {
                let focused = core.lock().unwrap().0.focus_intent;
                std::thread::spawn(move || print_screen(mods, focused));
            }

            if let Some(w) = clicked {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                match wm.focus_click(conn, w) {
                    Ok(Some(f)) => eprintln!("forum-wm: focus-follows-click → surface {f}"),
                    Ok(None) => {}               // click didn't change focus
                    Err(e) => eprintln!("forum-wm: focus_click error: {e}"),
                }
            }

            if let Some((wid, x, y)) = pointer_motion {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                if let Err(e) = wm.on_pointer_motion(conn, wid, x, y) {
                    eprintln!("forum-wm: dock hover reconcile error: {e}");
                }
            }

            {
                let now = std::time::Instant::now();
                let wm_changed = surfaces_changed
                    || clicked.is_some()
                    || switch_ws.is_some()
                    || move_ws.is_some()
                    || zoom
                    || split
                    || snap_dir.is_some()
                    || unsnap
                    || next_monitor
                    || cycle
                    || activate.is_some();
                let do_gm_sync =
                    wm_changed || now.saturating_duration_since(last_gm_sync) >= Duration::from_millis(250);
                if do_gm_sync {
                    maybe_apply_reloaded_config(&core, &cfg_watcher, false);
                }
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                if let Err(e) = wm.tick_dock_preview(conn) {
                    eprintln!("forum-wm: dock preview tick error: {e}");
                }
                if do_gm_sync {
                    last_gm_sync = now;
                    if let Err(e) = wm.sync_game_mode(conn, now) {
                        eprintln!("forum-wm: game-mode sync error: {e}");
                    }
                }
            }

            // Tell choragusd when focus moves to another surface, then send
            // the media keys. choragusd may be absent: said once, retried.
            let focus_app = {
                let mut g = core.lock().unwrap();
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                let f = wm.declared_focus();
                if f != told_focus {
                    told_focus = f;
                    Some(wm.app_of(conn, f).unwrap_or_default())
                } else {
                    None
                }
            };
            let mut sent = Ok(());
            if let Some(app) = focus_app {
                sent = media.focus(&app);
            }
            for k in volume_keys {
                volume.key(k);
            }
            for a in media_keys {
                sent = sent.and(media.key(a));
            }
            match sent {
                Err(e) if !media_down => {
                    eprintln!("forum-wm: choragusd media-control: {e} (media keys do nothing until it is back)");
                    media_down = true;
                }
                Ok(()) => media_down = false,
                Err(_) => {}
            }

            let (raw_fd, wait, has_pending) = {
                let g = core.lock().unwrap();
                let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&g.1.conn);
                let wait = g.0.next_poll_timeout(std::time::Instant::now(), last_gm_sync);
                let has_pending = g.1.conn.has_pending_events();
                (raw_fd, wait, has_pending)
            };
            if has_pending {
                continue;
            }
            let wait_ms = wait.as_millis().clamp(1, 5000) as libc::c_int;
            if let Some(ref wp) = wake_pipe {
                let mut fds = [
                    libc::pollfd { fd: raw_fd, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: wp.read_fd, events: libc::POLLIN, revents: 0 },
                ];
                // SAFETY: `fds` is a valid 2-element `pollfd` array with open descriptors `raw_fd` and `wp.read_fd`.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait_ms) };
                if rc > 0 && (fds[1].revents & libc::POLLIN) != 0 {
                    wp.drain();
                }
            } else {
                let mut pfd = libc::pollfd { fd: raw_fd, events: libc::POLLIN, revents: 0 };
                // SAFETY: `pfd` points to 1 valid `pollfd` struct with open descriptor `raw_fd`.
                let _ = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            }
          }
        })
        .expect("spawn forum-wm input poller");
}

/// Serve forum-ctl: accept chrome connections, carry out one intent each against
/// Fresco.
///
/// ADMISSION = REACHABILITY (object-capability; minimal trust). We do NOT read
/// the owner's policy or the registry to authorize a peer. `forum-control` is
/// enforced by the TCB at the JAIL BOUNDARY: a chrome app can only see + connect
/// to this socket because Portcullis mounted `/atrium/sockets/forum-ctl/` into
/// its jail (`apply_forum_control`, gated by the manifest cap + the owner's
/// launch-time policy grant). An app without the grant has no mount → cannot
/// reach us. So a connection on this socket IS the capability — possession of the
/// channel, not a lookup. forum-wm re-checking a policy would only duplicate (and
/// widen the trust of) a decision the TCB already made + enforced. See docs/spec/
/// portcullis.md §9.0. (Dev `--no-prompt` launches skip the launch-time policy
/// gate — an explicit operator trust decision, not a hole here.)
/// The forum-ctl socket we bound, remembered so every exit path can unlink it:
/// the path as a C string (a signal handler may not allocate), plus the
/// (dev, ino) it had at bind time.
///
/// The identity check matters. `serve_forum_ctl` unlinks a stale socket before
/// binding, so a second forum-wm displaces the first's file — without it, the
/// displaced process would delete the NEW server's socket on its way out and
/// leave a live daemon nobody can reach. We only remove the file if it is still
/// the one we created.
static CTL_SOCKET: std::sync::OnceLock<(std::ffi::CString, u64, u64)> = std::sync::OnceLock::new();

/// Unlink our forum-ctl socket if the path still refers to it. Allocation-free
/// and async-signal-safe (`stat`/`unlink` on a pre-built C string), so the same
/// function serves the normal return, the fatal-error exit, and the signal
/// handler.
fn remove_ctl_socket() {
    let Some((path, dev, ino)) = CTL_SOCKET.get() else { return };
    // SAFETY: `path` is a NUL-terminated CString stored in OnceLock (`stat`/`unlink`
    // are async-signal-safe), and `st` is POD zeroed before passing `&mut st`.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::stat(path.as_ptr(), &mut st) == 0
            && st.st_dev as u64 == *dev
            && st.st_ino as u64 == *ino
        {
            libc::unlink(path.as_ptr());
        }
    }
}

/// SIGTERM/SIGINT/SIGHUP: `pkill forum-wm` is how this daemon is stopped, and
/// the default disposition would leave the socket file behind. Clean up, then
/// `_exit` — the only async-signal-safe way out.
extern "C" fn on_terminate(sig: libc::c_int) {
    remove_ctl_socket();
    // SAFETY: `_exit` is async-signal-safe and immediately terminates after socket cleanup.
    unsafe { libc::_exit(128 + sig) };
}

/// The listening socket for `path`: the one portcullisd bound for this session
/// (session.d `[[sockets]]`), else one of our own (run by hand). 0666, so that
/// the bar, the dock and the apps, each with its own uid, can connect:
/// reaching the socket is the authority, since Portcullis mounts its folder
/// only into jails that hold the capability.
fn serve_at(path: &std::path::Path) -> io::Result<(std::os::unix::net::UnixListener, atrium_listen::Origin)> {
    let (l, origin) = atrium_listen::listener(path)?;
    if origin == atrium_listen::Origin::Bound {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
    }
    Ok((l, origin))
}

fn serve_forum_ctl(
    path: &str,
    core: &Core,
    cfg_watcher: &Mutex<config::ForumConfigWatcher>,
    wake_pipe: Option<&WakePipe>,
) -> io::Result<()> {
    let (listener, origin) = serve_at(std::path::Path::new(path))?;
    // Remember what we just bound, then arrange to remove it on the way out.
    // A socket handed over is its binder's to remove.
    if let (atrium_listen::Origin::Bound, Ok(c)) = (origin, std::ffi::CString::new(path)) {
        if let Ok(md) = std::fs::metadata(path) {
            use std::os::unix::fs::MetadataExt;
            let _ = CTL_SOCKET.set((c, md.dev() as u64, md.ino() as u64));
        }
    }
    // SAFETY: `on_terminate` is an `extern "C"` async-signal-safe handler installed for
    // SIGTERM, SIGINT, and SIGHUP.
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(sig, on_terminate as libc::sighandler_t);
        }
    }
    eprintln!("forum-wm: serving forum-ctl on {path}");
    let mut registry = forum_wm::peers::RegistryCache::new(portcullis_peer::DEFAULT_REGISTRY);
    for stream in listener.incoming() {
        let mut s = match stream { Ok(s) => s, Err(_) => continue };
        if anothers(&mut registry, &s) {
            continue;
        }
        if let Some(uid) = peer_uid(&s) {
            eprintln!("forum-wm: forum-ctl: chrome connected (uid {uid})");
        }
        /* One connection at a time is served here, so a client that connects
         * and sends nothing would stall every other control request: bound
         * the wait as the settings socket does. */
        let limit = Some(std::time::Duration::from_secs(5));
        if s.set_read_timeout(limit).is_err() || s.set_write_timeout(limit).is_err() {
            continue;
        }
        let intent = match forum_ctl::read_frame(&mut s)
            .ok()
            .and_then(|b| forum_ctl::decode::<forum_ctl::Intent>(&b).ok())
        {
            Some(i) => i,
            None => continue,
        };
        // Super+A is answered late, by the input poller (forum.md §6.1).
        if intent == forum_ctl::Intent::WaitAppsKey {
            forum_wm::apps_key::park(s);
            continue;
        }
        // Carry out the intent under the core lock — serialized against the
        // input poller's focus-follows-click so the two never drive the one
        // connection at once.
        let force_reload = matches!(intent, forum_ctl::Intent::GameMode { .. });
        maybe_apply_reloaded_config(core, cfg_watcher, force_reload);
        let reply = {
            let mut g = core.lock().unwrap();
            let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
            let reply = forum_wm::control::handle_intent(wm, conn, intent);
            if conn.conn.has_pending_events() {
                if let Some(wp) = wake_pipe {
                    wp.notify();
                }
            }
            reply
        };
        if let Ok(bytes) = forum_ctl::encode(&reply) {
            let _ = forum_ctl::write_frame(&mut s, &bytes);
        }
    }
    Ok(())
}

/// Serve the status-item socket (forum-status-items.md) on a thread of its
/// own. Reaching it is the `status-item` capability (Portcullis mounts
/// `/atrium/sockets/forum-status/` only into jails holding it); the app is
/// named by the launch registry, so it cannot put an item up as another app.
/// An unregistered peer is refused, unless `FORUM_STATUS_ANY=1` (development:
/// it is named `uid:N`).
/// Serve the settings socket (`display-settings`, Curia only; curia.md §11) on a
/// thread of its own: the same core, but only `forum_ctl::settings_intent`s.
/// Reaching it is the capability (Portcullis mounts the directory only into a
/// jail holding `display-settings`). Each request has 5 s to arrive, so a stuck
/// client cannot hold the core.
fn spawn_settings_server(core: Core, wake_pipe: Option<Arc<WakePipe>>) {
    let path = forum_ctl::display_settings_socket_path();
    let listener = match serve_at(&path) {
        Ok((l, _)) => l,
        Err(e) => return eprintln!("forum-wm: settings: cannot bind {}: {e}", path.display()),
    };
    eprintln!("forum-wm: serving settings on {}", path.display());
    std::thread::spawn(move || {
        let mut registry = forum_wm::peers::RegistryCache::new(portcullis_peer::DEFAULT_REGISTRY);
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            if anothers(&mut registry, &s) {
                continue;
            }
            let limit = Some(std::time::Duration::from_secs(5));
            let _ = s.set_read_timeout(limit);
            let _ = s.set_write_timeout(limit);
            let Some(intent) = forum_ctl::read_frame(&mut s)
                .ok()
                .and_then(|b| forum_ctl::decode::<forum_ctl::Intent>(&b).ok())
            else {
                continue;
            };
            let reply = if forum_ctl::settings_intent(&intent) {
                let mut g = core.lock().unwrap_or_else(|p| p.into_inner());
                let (wm, conn) = { let c = &mut *g; (&mut c.0, &mut c.1) };
                let reply = forum_wm::control::handle_intent(wm, conn, intent);
                if conn.conn.has_pending_events() {
                    if let Some(ref wp) = wake_pipe {
                        wp.notify();
                    }
                }
                reply
            } else {
                forum_ctl::Reply::Err { message: "not a settings request".into() }
            };
            if let Ok(bytes) = forum_ctl::encode(&reply) {
                let _ = forum_ctl::write_frame(&mut s, &bytes);
            }
        }
    });
}

/// Serve the capture socket (screenshot.md §3.2) on a thread of its own.
/// Reaching it is the `screen-capture` capability (Portcullis mounts
/// `/atrium/sockets/forum-capture/` only into jails holding it); the app is
/// named by the launch registry, so the picture can only go to the app that
/// asked. One request per connection; the connection waits for the answer.
fn spawn_capture_server() {
    let path = forum_ctl::capture_socket_path();
    let listener = match serve_at(&path) {
        Ok((l, _)) => l,
        Err(e) => return eprintln!("forum-wm: capture: cannot bind {}: {e}", path.display()),
    };
    eprintln!("forum-wm: serving capture requests on {}", path.display());
    let registry_path = std::env::var("FORUM_CAPTURE_APP_REGISTRY")
        .unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
    let asks = CAPTURE_ASKS.clone();
    let slots = forum_wm::peers::Slots::default();
    std::thread::spawn(move || {
        let mut registry = forum_wm::peers::RegistryCache::new(registry_path.clone());
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            if anothers(&mut registry, &s) {
                continue;
            }
            // Admission here, before any thread: the caller must be a
            // launched app instance with no ask open, and only so many
            // asks are served at once.
            let caller = peer_uid(&s).and_then(|uid| {
                let r = registry.get();
                let (_, app) = r.resolve(uid)?;
                Some(forum_wm::capture::Caller { uid, app_id: app.to_string(), persona: r.persona(uid).flatten().map(String::from) })
            });
            let refused = |s: &mut std::os::unix::net::UnixStream, why: &str| {
                let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(1)));
                if let Ok(b) = forum_ctl::encode(&forum_ctl::FromCapture::Denied { message: why.into() }) {
                    let _ = forum_ctl::write_frame(s, &b);
                }
            };
            if let Err(why) = asks.lock().unwrap_or_else(|p| p.into_inner()).begin(caller.as_ref()) {
                eprintln!("forum-wm: capture: refused ({})", why.words());
                refused(&mut s, why.words());
                continue;
            }
            let Some(caller) = caller else { continue };
            let Some(slot) = slots.take(caller.uid, 1, CAPTURE_MAX_SERVED) else {
                asks.lock().unwrap_or_else(|p| p.into_inner()).withdraw(caller.uid);
                refused(&mut s, "too many screenshot requests are open");
                continue;
            };
            let (asks, registry_path) = (asks.clone(), registry_path.clone());
            std::thread::spawn(move || {
                let _slot = slot;
                serve_capture(s, &caller, &asks, &registry_path);
            });
        }
    });
}

/// The asks apps have open, per instance (screenshot.md §3.2).
static CAPTURE_ASKS: std::sync::LazyLock<Arc<Mutex<forum_wm::capture::Asks>>> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(forum_wm::capture::Asks::default())));

/// Print Screen with `mods` held: the person's own picture, for Screenshot.
fn print_screen(mods: u8, focused: Option<u32>) {
    use forum_wm::take::{self, Ended, Print};
    let kind = if mods & MOD_SHIFT != 0 {
        Print::Choose
    } else if mods & MOD_ALT != 0 {
        Print::Window
    } else {
        Print::Screen
    };
    match take::print(kind, focused) {
        Ended::Taken { width, height } => eprintln!("forum-wm: Print Screen: {width} x {height}"),
        Ended::Cancelled | Ended::Withdrawn => {}
        Ended::Failed(why) => eprintln!("forum-wm: Print Screen: {why}"),
    }
}

/// The most capture asks served at once (each is one admitted instance).
const CAPTURE_MAX_SERVED: usize = 32;

fn serve_capture(mut s: std::os::unix::net::UnixStream, caller: &forum_wm::capture::Caller, asks: &Mutex<forum_wm::capture::Asks>, registry_path: &str) {
    use forum_ctl::{FromCapture, ToCapture};
    let answer = |s: &mut std::os::unix::net::UnixStream, m: &FromCapture| {
        if let Ok(b) = forum_ctl::encode(m) {
            let _ = forum_ctl::write_frame(s, &b);
        }
    };
    let limit = Some(std::time::Duration::from_secs(5));
    let ask = if s.set_read_timeout(limit).is_ok() && s.set_write_timeout(limit).is_ok() {
        forum_ctl::read_frame(&mut s).ok().and_then(|b| forum_ctl::decode::<ToCapture>(&b).ok())
    } else {
        None
    };
    let Some(ToCapture::Ask { mode }) = ask else {
        asks.lock().unwrap_or_else(|p| p.into_inner()).withdraw(caller.uid);
        return;
    };
    eprintln!("forum-wm: capture: {} (uid {}, persona {}) asks ({mode:?})", caller.app_id, caller.uid, caller.persona.as_deref().unwrap_or("none"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(forum_ctl::CAPTURE_ASK_SECS);
    let same = || {
        let Ok(r) = portcullis_peer::AppRegistry::load(registry_path) else { return false };
        r.resolve(caller.uid).map(|(_, a)| a) == Some(caller.app_id.as_str())
            && r.persona(caller.uid).flatten() == caller.persona.as_deref()
    };
    // A workspace's `screenshot` command (screenshot.md §6): the picture
    // comes back here, with its frame, as the one descriptor.
    let back = |width: u32, height: u32, fd: &std::os::fd::OwnedFd| -> Result<(), String> {
        use std::os::fd::AsRawFd;
        let b = forum_ctl::encode(&FromCapture::Picture { width, height }).map_err(|e| e.to_string())?;
        let mut frame = (b.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&b);
        let sent = atrium_fdpass::send_on(&s, &frame, &[fd.as_raw_fd()]).map_err(|e| e.to_string())?;
        if sent != frame.len() {
            return Err("the picture's frame went short".into());
        }
        Ok(())
    };
    let back: Option<forum_wm::take::Back> = caller.workspace().is_some().then_some(&back);
    let ended = forum_wm::take::ask(forum_wm::take::For::App(caller.clone()), mode, deadline, &|| forum_wm::take::still_open(&s), &same, back);
    use forum_wm::capture::Outcome;
    use forum_wm::take::Ended;
    let mut asks = asks.lock().unwrap_or_else(|p| p.into_inner());
    let reply = match ended {
        Ended::Taken { .. } if caller.workspace().is_some() => {
            // Its answer, Picture, went with the descriptor.
            asks.end(caller.uid, Outcome::Taken);
            return;
        }
        Ended::Taken { width, height } => {
            asks.end(caller.uid, Outcome::Taken);
            FromCapture::Taken { width, height }
        }
        Ended::Cancelled => {
            asks.end(caller.uid, Outcome::Cancelled);
            FromCapture::Cancelled
        }
        Ended::Withdrawn => {
            asks.withdraw(caller.uid);
            FromCapture::Denied { message: "the screenshot wasn't taken".into() }
        }
        Ended::Failed(why) => {
            eprintln!("forum-wm: capture: for {}: {why}", caller.app_id);
            asks.withdraw(caller.uid);
            FromCapture::Denied { message: "the screenshot couldn't be taken".into() }
        }
    };
    drop(asks);
    answer(&mut s, &reply);
}

fn spawn_status_server() {
    let path = forum_ctl::status_socket_path();
    let listener = match serve_at(&path) {
        Ok((l, _)) => l,
        Err(e) => return eprintln!("forum-wm: status items: cannot bind {}: {e}", path.display()),
    };
    eprintln!("forum-wm: serving status items on {}", path.display());
    let any = std::env::var("FORUM_STATUS_ANY").as_deref() == Ok("1");
    std::thread::spawn(move || {
        let mut next = 0u64;
        let registry_path = std::env::var("FORUM_STATUS_APP_REGISTRY")
            .unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
        let mut registry = forum_wm::peers::RegistryCache::new(registry_path);
        let slots = forum_wm::peers::Slots::default();
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            if anothers(&mut registry, &s) {
                continue;
            }
            // Named here, before any thread: an app the registry doesn't
            // know is refused at once, and only so many items are served.
            let uid = peer_uid(&s);
            let app_id = match uid.and_then(|u| registry.get().resolve(u).map(|(_, a)| a.to_string())) {
                Some(a) => a,
                None if any => format!("uid:{}", uid.unwrap_or(0)),
                None => {
                    status_denied(&mut s, "not a launched app");
                    continue;
                }
            };
            let Some(slot) = slots.take(uid.unwrap_or(0), STATUS_PER_APP, STATUS_MAX_SERVED) else {
                status_denied(&mut s, "too many status items");
                continue;
            };
            next += 1;
            let conn = next;
            std::thread::spawn(move || {
                let _slot = slot;
                serve_status(s, conn, app_id);
            });
        }
    });
}

/// The most status-item connections served at once, in all and per app.
const STATUS_MAX_SERVED: usize = 64;
const STATUS_PER_APP: usize = 4;

fn status_denied(s: &mut std::os::unix::net::UnixStream, why: &str) {
    let _ = s.set_write_timeout(Some(std::time::Duration::from_secs(1)));
    if let Ok(b) = forum_ctl::encode(&forum_ctl::FromStatus::Denied { message: why.into() }) {
        let _ = forum_ctl::write_frame(s, &b);
    }
}

fn serve_status(mut s: std::os::unix::net::UnixStream, conn: u64, app_id: String) {
    use forum_ctl::{FromStatus, ToStatus};
    let send = |s: &mut std::os::unix::net::UnixStream, m: &FromStatus| {
        forum_ctl::encode(m).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)).and_then(|b| forum_ctl::write_frame(s, &b))
    };
    eprintln!("forum-wm: status item from {app_id}");
    let (tx, rx) = std::sync::mpsc::channel::<FromStatus>();
    if let Ok(mut w) = s.try_clone() {
        std::thread::spawn(move || {
            for m in rx {
                if send(&mut w, &m).is_err() {
                    return;
                }
            }
        });
    }
    while let Ok(frame) = forum_ctl::read_frame(&mut s) {
        match forum_ctl::decode::<ToStatus>(&frame) {
            Ok(m) => forum_wm::status::apply(&app_id, conn, &tx, m),
            Err(_) => break,
        }
    }
    forum_wm::status::closed(conn);
}

/// Whether `s` comes from a program of somebody else than this forum-wm's
/// person ([`forum_wm::peers::anothers`]). Logged once for each uid: a
/// hand-over starts a new forum-wm, so that is once for each too.
fn anothers(registry: &mut forum_wm::peers::RegistryCache, s: &std::os::unix::net::UnixStream) -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let Some(uid) = peer_uid(s).filter(|&uid| forum_wm::peers::anothers(registry.get(), me, uid)) else { return false };
    static TOLD: Mutex<std::collections::BTreeSet<u32>> = Mutex::new(std::collections::BTreeSet::new());
    if TOLD.lock().unwrap_or_else(|p| p.into_inner()).insert(uid) {
        eprintln!("forum-wm: uid {uid} runs for somebody who isn't at the machine: its connections are closed");
    }
    true
}

/// The connecting peer's uid (getpeereid over the UDS) — for the log line only;
/// admission does not depend on it (see `serve_forum_ctl`).
fn peer_uid(s: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0u32, 0u32);
    // SAFETY: `s.as_raw_fd()` is a live Unix-domain socket descriptor and `uid`/`gid`
    // are valid aligned stack out-parameters for `getpeereid(2)`.
    let rc = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dangerous direction is the false positive: a read timeout is the
    /// NORMAL idle case for the polling reader, so classifying it as "gone"
    /// would make an idle session shut its own WM down after five seconds.
    #[test]
    fn read_timeouts_are_not_the_compositor_going_away() {
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut, io::ErrorKind::Interrupted] {
            assert!(
                !is_compositor_gone(&io::Error::new(kind, "poll tick")),
                "{kind:?} must not be treated as a dead compositor"
            );
        }
    }

    /// The other direction: a dead frescod surfaces as an EOF mid-message
    /// ("failed to fill whole buffer") or a reset pipe. Each must be fatal, or
    /// the poller logs it every tick forever — measured at 2.9 KB/s.
    #[test]
    fn eof_and_reset_are_the_compositor_going_away() {
        for kind in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::NotConnected,
        ] {
            assert!(
                is_compositor_gone(&io::Error::new(kind, "frescod gone")),
                "{kind:?} must end the poller"
            );
        }
    }

    /// read_exact's own EOF error is the exact one seen in the VM; assert on the
    /// real constructor rather than a hand-made ErrorKind.
    #[test]
    fn read_exact_eof_is_recognised() {
        use std::io::Read;
        let mut buf = [0u8; 8];
        let err = (&[1u8, 2, 3][..]).read_exact(&mut buf).unwrap_err();
        assert_eq!(err.to_string(), "failed to fill whole buffer");
        assert!(is_compositor_gone(&err));
    }

    #[test]
    fn hud_overlay_needs_repaint_skips_unchanged_text_and_redraws_on_change() {
        assert!(hud_overlay_needs_repaint(None, "Game Mode active · Super+G"));
        assert!(hud_overlay_needs_repaint(None, ""));
        assert!(!hud_overlay_needs_repaint(
            Some("Game Mode active · Super+G"),
            "Game Mode active · Super+G"
        ));
        assert!(hud_overlay_needs_repaint(
            Some("GM · 60 fps · p99 8.4 ms · smooth"),
            "GM · 120 fps · p99 8.1 ms · smooth"
        ));
        assert!(hud_overlay_needs_repaint(Some(""), "Game Mode off"));
    }
}
