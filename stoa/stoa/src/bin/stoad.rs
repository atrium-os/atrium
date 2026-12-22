//! `stoad` — daemon: a local mint control plane + per-session UDP ports.
//!
//! Two planes:
//! - **Control** (a local Unix socket): a `MINT <name>` request — sent
//!   directly for a local client, or by `stoa-shell` over an SSH channel
//!   for a remote one — allocates (or resumes) a session and returns its
//!   `{udp_port, K_sess}`. The peer is identified by `getpeereid` (the
//!   kernel's word, not the client's).
//! - **Data** (one UDP socket per session): the minted port carries the
//!   MAC'd, sequenced datagrams. Because each session has its own port,
//!   `stoad` knows which `K_sess` to authenticate with before decoding.
//!
//! The shell lives in the session, independent of any client: a client is
//! just the address `stoad` last received a valid datagram from, so a
//! dropped/roamed client (new source address) resumes the same shell with
//! no explicit reattach. The shell is spawned lazily on the client's first
//! datagram, so its opening prompt is routed to a known address.
//!
//! **Reattach rekeys** (stoa.md §2): a fresh mint of an existing session
//! keeps the shell + port but issues a new `K_sess` and resets the
//! sequence/replay window — a fresh transport session over the same shell.
//! The key therefore lives under the per-session lock, where the recv/reader
//! threads read it.
//!
//! DirectSpawner (no jail); production swaps `BrokerSpawner` behind the
//! same trait.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;


use stoa::persist::{
    dev_state_dir, PersistDivider, PersistPane, PersistSession, PersistState, PersistWindow, Store,
};
use stoa::link::Link;
use stoa::{default_ctl, gen_key, seal, to_hex, Control, CONTROL, KEY_LEN, OUTPUT};
use stoa_proto::{Envelope, MsgType, ReplayWindow};
use stoa_spawn::{DirectSpawner, PtyShell, ShellSpawner, SpawnSpec, Target};

/// Send an OUTPUT datagram, with **test-only** fault injection (off by
/// default — the real path is just `send_to`):
/// - `$STOA_DROP=N` (N>0): drop 1 in every N datagrams (lossy link → exercises
///   the client's seq-gap resync).
/// - `$STOA_REORDER=N` (N>0): hold every Nth datagram back and release it
///   *after* the next one (adjacent swap → the client sees a stale older diff
///   arrive late, exercising its drop-non-advancing rule).
fn send_output(udp: &Link, buf: &[u8], addr: SocketAddr) {
    static DROP_N: OnceLock<u64> = OnceLock::new();
    static REORDER_N: OnceLock<u64> = OnceLock::new();
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static RCOUNT: AtomicU64 = AtomicU64::new(0);
    static PENDING: OnceLock<Mutex<Option<(Vec<u8>, SocketAddr)>>> = OnceLock::new();

    let drop_n = *DROP_N
        .get_or_init(|| std::env::var("STOA_DROP").ok().and_then(|s| s.parse().ok()).unwrap_or(0));
    if drop_n > 0 && (COUNT.fetch_add(1, Ordering::Relaxed) + 1) % drop_n == 0 {
        return; // simulate a dropped datagram
    }

    let reorder_n = *REORDER_N.get_or_init(|| {
        std::env::var("STOA_REORDER").ok().and_then(|s| s.parse().ok()).unwrap_or(0)
    });
    if reorder_n > 0 {
        let slot = PENDING.get_or_init(|| Mutex::new(None));
        let mut pend = slot.lock().unwrap();
        if (RCOUNT.fetch_add(1, Ordering::Relaxed) + 1) % reorder_n == 0 {
            *pend = Some((buf.to_vec(), addr)); // hold this one back
            return;
        }
        let _ = udp.send_to(buf, addr);
        if let Some((b, a)) = pend.take() {
            let _ = udp.send_to(&b, a); // release the held one late → reordered
        }
        return;
    }

    let _ = udp.send_to(buf, addr);
}

/// A dev run's one store for every session (`$STOA_STATE`, set explicitly).
/// Unset in production: there a session is kept only in the store
/// portcullisd hands over for its (person, persona), in that persona's key
/// group (stoa.md §5.4a), and otherwise in memory alone.
static DEV_STORE: OnceLock<Arc<Store>> = OnceLock::new();

/// The stores portcullisd handed over, by (person's uid, persona).
static STORES: OnceLock<Mutex<HashMap<(u32, String), Arc<Store>>>> = OnceLock::new();

fn stores() -> &'static Mutex<HashMap<(u32, String), Arc<Store>>> {
    STORES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// What attaching to a session kept in memory only says (stoa.md §5.4a).
const NOT_KEPT: &str = "nokeep";

/// A persona name as portcullisd takes it (lowercase, digits, dashes).
fn valid_persona(p: &str) -> bool {
    let b = p.as_bytes();
    !b.is_empty() && b.len() <= 32 && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// The store for `uid`'s sessions in `persona`: the dev store, one handed
/// over before, or a new one asked of portcullisd (whose sessions are then
/// restored). `None`: kept in memory only; why is logged.
fn store_for(reg: &Reg, uid: u32, persona: &str) -> Option<Arc<Store>> {
    if let Some(d) = DEV_STORE.get() {
        return Some(d.clone());
    }
    if uid == 0 {
        return None;
    }
    let key = (uid, persona.to_string());
    if let Some(s) = stores().lock().unwrap().get(&key) {
        return Some(s.clone());
    }
    match stoa_spawn::session_state_dir(uid, persona) {
        Ok(fd) => {
            let store = Arc::new(Store::from_fd(fd, format!("uid {uid}'s {persona} key group")));
            let store = stores().lock().unwrap().entry(key).or_insert(store).clone();
            restore_sessions(reg, &store, Some((uid, persona)));
            Some(store)
        }
        Err(e) => {
            eprintln!("stoad: uid {uid}'s {persona} sessions are kept in memory only: {e}");
            None
        }
    }
}

/// A pane's shell cwd for respawn-after-restart, captured in-band from the
/// shell's OSC 7 reports (uniform across macOS/FreeBSD, no syscall). `None`
/// if the shell never emits OSC 7 (respawn then uses the shell default).
fn pane_cwd(p: &Pane) -> Option<String> {
    p.term.grid().cwd().map(str::to_string)
}

/// Snapshot the live sessions kept in `store` to the persisted
/// [`PersistState`] form. Walks `reg` then each `inner` (the reg→inner lock
/// order).
fn snapshot_state(reg: &Reg, store: &Arc<Store>) -> PersistState {
    let map = reg.lock().unwrap();
    let mut sessions = Vec::new();
    for (name, s) in map.iter() {
        if s.dead.load(Ordering::SeqCst) || !persisted(name) || !s.store.as_ref().is_some_and(|t| Arc::ptr_eq(t, store)) {
            continue;
        }
        let inner = s.inner.lock().unwrap();
        let windows: Vec<PersistWindow> = if inner.started {
            inner
                .windows
                .iter()
                .map(|w| PersistWindow {
                    alive: w.alive,
                    active_pane: w.active_pane,
                    title: w.active().map(|p| p.term.title().to_string()).unwrap_or_default(),
                    divider: w.divider.map(|d| match d {
                        Divider::Vertical(c) => PersistDivider::Vertical(c),
                        Divider::Horizontal(r) => PersistDivider::Horizontal(r),
                    }),
                    panes: w
                        .panes
                        .iter()
                        .map(|p| PersistPane {
                            alive: p.alive,
                            top: p.top,
                            left: p.left,
                            prows: p.prows,
                            pcols: p.pcols,
                            cwd: pane_cwd(p),
                        })
                        .collect(),
                })
                .collect()
        } else if let Some(ps) = &inner.restore {
            ps.windows.clone() // dormant restored session — keep its pending layout
        } else {
            continue; // brand-new, never contacted — nothing meaningful yet
        };
        sessions.push(PersistSession {
            name: shown(name).to_string(),
            owner: s.owner,
            persona: s.persona.clone(),
            target: s.target.clone(),
            cols: inner.cols,
            rows: inner.rows,
            active: inner.active,
            last_active: inner.last_active,
            windows,
        });
    }
    PersistState { version: stoa::persist::VERSION, sessions }
}

/// Persist the session table + each started session's per-window scrollback
/// (no-op if `$STOA_STATE` disabled it). Scrollback is best-effort — a write
/// failure is logged but never propagates. Call after a structural or cwd
/// change, with no session lock held.
fn persist(reg: &Reg) {
    // Every store a live session is kept in.
    let mut kept: Vec<Arc<Store>> = Vec::new();
    for s in reg.lock().unwrap().values() {
        if let Some(t) = &s.store {
            if !s.dead.load(Ordering::SeqCst) && !kept.iter().any(|k| Arc::ptr_eq(k, t)) {
                kept.push(t.clone());
            }
        }
    }
    for store in kept {
        persist_store(reg, &store);
    }
}

/// Write `store`'s session table and its sessions' scrollback.
fn persist_store(reg: &Reg, store: &Arc<Store>) {
    let st = snapshot_state(reg, store);
    if let Err(e) = store.save_state(&st) {
        eprintln!("stoad: persist meta to {} failed: {e}", store.label);
    }
    // Scrollback: dump each live window's history+screen as text. A console
    // (`console.<person>:<app>:<n>`, an app's or workspace's shell) is never
    // persisted (§10a), and has no store.
    let map = reg.lock().unwrap();
    for (name, s) in map.iter() {
        if s.dead.load(Ordering::SeqCst) || !persisted(name) || !s.store.as_ref().is_some_and(|t| Arc::ptr_eq(t, store)) {
            continue;
        }
        let inner = s.inner.lock().unwrap();
        if !inner.started {
            continue;
        }
        for (widx, w) in inner.windows.iter().enumerate() {
            if let Some(p) = w.active() {
                if let Err(e) = store.save_scrollback(name, widx, &p.term.scrollback_text()) {
                    eprintln!("stoad: scrollback of {name:?} to {} failed: {e}", store.label);
                }
            }
        }
    }
}

/// Restore dormant sessions from the persisted state at startup: each saved
/// session re-exists (its own UDP port + recv_loop), but shells are NOT
/// spawned — the saved layout is rebuilt + shells respawn on the first client
/// datagram (like the lazy window-0 spawn). The live processes are gone with
/// the old `stoad`; this is the history-only guarantee (S3a).
/// `only`: the (owner, persona) a store handed over belongs to; anything
/// else in it is not restored.
fn restore_sessions(reg: &Reg, store: &Arc<Store>, only: Option<(u32, &str)>) {
    let st = match store.load_state() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("stoad: load state from {}: {e}", store.label);
            return;
        }
    };
    if st.sessions.is_empty() {
        return;
    }
    let mut count = 0;
    for ps in st.sessions {
        // An app's console isn't kept: its shells came from portcullisd,
        // and only a press there makes new ones.
        if !persisted(&ps.name) || !valid_name(&ps.name) {
            continue;
        }
        let key = reg_key(ps.owner, &ps.name);
        let mut map = reg.lock().unwrap();
        if map.contains_key(&key) {
            continue;
        }
        if only.is_some_and(|(o, p)| ps.owner != o || ps.persona != p) {
            eprintln!("stoad: {:?} in {} is not its owner's; not restored", ps.name, store.label);
            continue;
        }
        let udp = match UdpSocket::bind("0.0.0.0:0") {
            Ok(u) => Link::udp(u),
            Err(_) => continue,
        };
        let port = udp.port();
        let (cols, rows) = (ps.cols, ps.rows);
        let name = key;
        let state = Arc::new(SessionState {
            port,
            owner: ps.owner,
            persona: ps.persona.clone(),
            store: Some(store.clone()),
            target: ps.target.clone(),
            dead: AtomicBool::new(false),
            adopted: Mutex::new(Vec::new()),
        link: None,
            inner: Mutex::new(Inner {
                key: gen_key(),
                tx_seq: 0,
                rx: ReplayWindow::new(),
                last_addr: None,
                started: false,
                cols,
                rows,
                windows: Vec::new(),
                active: ps.active,
                last_active: ps.last_active,
                need_snapshot: false,
                scroll: 0,
                sync: false,
                last_sent: stoa_term::Grid::new(cols, rows),
                restore: Some(ps),
                pending_clip: None,
                pending_ask: None,
                pass_asker: None,
            }),
        });
        map.insert(name.clone(), state.clone());
        drop(map);
        let reg2 = reg.clone();
        thread::spawn(move || recv_loop(name, state, udp, reg2));
        count += 1;
    }
    eprintln!("stoad: restored {count} session(s) from {}", store.label);
}

/// Rebuild a restored session's window/pane layout, respawning a fresh shell
/// per pane. Tombstone (closed) windows are recreated as empty placeholders so
/// `Ctrl-B <n>` indices line up with the pre-restart session.
fn rebuild_from_restore(
    name: &str,
    state: &Arc<SessionState>,
    inner: &mut Inner,
    udp: &Link,
    reg: &Reg,
    ps: PersistSession,
) {
    for (pidx, pw) in ps.windows.iter().enumerate() {
        if !pw.alive {
            inner.windows.push(Window {
                panes: Vec::new(),
                active_pane: 0,
                alive: false,
                divider: None,
            });
            continue;
        }
        // Respawn the window's primary pane at its last-known cwd.
        let cwd = pw.panes.first().and_then(|p| p.cwd.as_deref());
        let Some(widx) = spawn_window(name, state, inner, udp, reg, cwd) else { continue };
        inner.active = widx;
        // Restore the persisted scrollback into the primary pane (best-effort:
        // an empty/missing file just leaves a fresh history).
        if let Some(store) = &state.store {
            let lines = store.load_scrollback(name, pidx);
            if !lines.is_empty() {
                if let Some(p) = inner.windows[widx].panes.first_mut() {
                    p.term.restore_scrollback(&lines);
                }
            }
        }
        // Recreate a 2-pane split, if any.
        if let Some(div) = pw.divider {
            let vertical = matches!(div, PersistDivider::Vertical(_));
            split_active(name, state, inner, udp, reg, vertical);
        }
        if let Some(w) = inner.windows.get_mut(widx) {
            if w.panes.get(pw.active_pane).is_some_and(|p| p.alive) {
                w.active_pane = pw.active_pane;
            }
        }
    }
    let last = inner.windows.len().saturating_sub(1);
    inner.active = ps.active.min(last);
    inner.last_active = ps.last_active.min(last);
    // If the saved active landed on a tombstone, fall back to a live window.
    if !inner.windows.get(inner.active).is_some_and(|w| w.alive) {
        if let Some(i) = inner.next_live(0) {
            inner.active = i;
        }
    }
    inner.started = true;
    inner.need_snapshot = true; // paint the rebuilt screen for the client
    eprintln!(
        "stoad: session {name:?} restored {} window(s)",
        inner.windows.iter().filter(|w| w.alive).count()
    );
}

/// One pane: a shell on a pty + a server-side grid mirror + the region it
/// occupies in the window. A window has 1 pane normally; Ctrl-B % / " split
/// it into 2 (v1).
struct Pane {
    pty_fd: i32,
    shell: Option<PtyShell>,
    /// Mirror of this pane's screen — fed every byte; rendered (alone or
    /// composited) on (re)attach, switch, and split.
    term: stoa_term::Terminal,
    alive: bool,
    top: u16,
    left: u16,
    prows: u16,
    pcols: u16,
}

/// How a 2-pane window is divided.
#[derive(Clone, Copy)]
enum Divider {
    Vertical(u16),   // a │ column at this index
    Horizontal(u16), // a ─ row at this index
}

/// One window of a session: 1..2 panes + the active pane. A session has
/// 1..N windows; only the *active* window's output reaches the client.
/// Closed windows become tombstones (`alive = false`) so live window indices
/// stay stable (Ctrl-B `<n>` selects by index).
struct Window {
    panes: Vec<Pane>,
    active_pane: usize,
    alive: bool,
    divider: Option<Divider>,
}

impl Window {
    fn active(&self) -> Option<&Pane> {
        self.panes.get(self.active_pane).filter(|p| p.alive)
    }
    fn live_panes(&self) -> usize {
        self.panes.iter().filter(|p| p.alive).count()
    }
    /// Render the window for the client: a single pane is a plain snapshot;
    /// 2 panes are composited with the divider + the active pane's cursor.
    fn render(&self, cols: u16, rows: u16) -> Vec<u8> {
        if self.live_panes() <= 1 || self.divider.is_none() {
            return match self.active() {
                Some(p) => stoa_term::render_snapshot(p.term.grid()),
                None => Vec::new(),
            };
        }
        let views: Vec<stoa_term::PaneView> = self
            .panes
            .iter()
            .filter(|p| p.alive)
            .map(|p| stoa_term::PaneView { top: p.top, left: p.left, grid: p.term.grid() })
            .collect();
        let (vdivs, hdivs): (Vec<u16>, Vec<u16>) = match self.divider {
            Some(Divider::Vertical(c)) => (vec![c], vec![]),
            Some(Divider::Horizontal(r)) => (vec![], vec![r]),
            None => (vec![], vec![]),
        };
        let cursor = self
            .active()
            .map(|p| {
                let (cr, cc) = p.term.grid().cursor();
                (p.top + cr, p.left + cc)
            })
            .unwrap_or((0, 0));
        stoa_term::render_composite(cols, rows, &views, &vdivs, &hdivs, cursor)
    }

    /// The window's composited grid (the diff source for grid-sync mode): a
    /// single pane fills the window; 2 panes blit with the divider. The cursor
    /// is the active pane's, in window coordinates.
    fn grid(&self, cols: u16, rows: u16) -> stoa_term::Grid {
        let views: Vec<stoa_term::PaneView> = self
            .panes
            .iter()
            .filter(|p| p.alive)
            .map(|p| stoa_term::PaneView { top: p.top, left: p.left, grid: p.term.grid() })
            .collect();
        let (vdivs, hdivs): (Vec<u16>, Vec<u16>) = if self.live_panes() > 1 {
            match self.divider {
                Some(Divider::Vertical(c)) => (vec![c], vec![]),
                Some(Divider::Horizontal(r)) => (vec![], vec![r]),
                None => (vec![], vec![]),
            }
        } else {
            (vec![], vec![])
        };
        let cursor = self
            .active()
            .map(|p| {
                let (cr, cc) = p.term.grid().cursor();
                (p.top + cr, p.left + cc)
            })
            .unwrap_or((0, 0));
        let mut g = stoa_term::compose_grid(cols, rows, &views, &vdivs, &hdivs, cursor);
        // The client keys, pastes and draws the cursor by the active pane's
        // modes. With panes side by side, a click's cell isn't the pane's,
        // so mouse reporting is off.
        if let Some(p) = self.active() {
            let pg = p.term.grid();
            let mut modes = pg.modes();
            if self.live_panes() > 1 {
                modes &= !(stoa_term::mode::MOUSE_ANY | stoa_term::mode::MOUSE_SGR);
            }
            g.set_meta(modes, pg.title());
        }
        g
    }

    /// Recompute pane regions for a `cols`×`rows` window and resize each
    /// pane's pty + mirror. Re-derives the split halves; falls back to a
    /// single full-window pane when there isn't an active split.
    fn relayout(&mut self, cols: u16, rows: u16) {
        let live: Vec<usize> = self
            .panes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.alive)
            .map(|(i, _)| i)
            .collect();
        match (self.divider, live.as_slice()) {
            (Some(Divider::Vertical(_)), &[a0, b0]) => {
                let leftw = cols.saturating_sub(1) / 2;
                let rightw = cols.saturating_sub(leftw + 1);
                let (a, b) = if self.panes[a0].left <= self.panes[b0].left { (a0, b0) } else { (b0, a0) };
                set_pane_region(&mut self.panes[a], 0, 0, rows, leftw);
                set_pane_region(&mut self.panes[b], 0, leftw + 1, rows, rightw);
                self.divider = Some(Divider::Vertical(leftw));
            }
            (Some(Divider::Horizontal(_)), &[a0, b0]) => {
                let toph = rows.saturating_sub(1) / 2;
                let both = rows.saturating_sub(toph + 1);
                let (a, b) = if self.panes[a0].top <= self.panes[b0].top { (a0, b0) } else { (b0, a0) };
                set_pane_region(&mut self.panes[a], 0, 0, toph, cols);
                set_pane_region(&mut self.panes[b], toph + 1, 0, both, cols);
                self.divider = Some(Divider::Horizontal(toph));
            }
            _ => {
                if let Some(&i) = live.first() {
                    set_pane_region(&mut self.panes[i], 0, 0, rows, cols);
                }
                self.divider = None;
            }
        }
    }
}

/// Set a pane's region + resize its pty (TIOCSWINSZ → SIGWINCH inside) + its
/// grid mirror.
fn set_pane_region(p: &mut Pane, top: u16, left: u16, prows: u16, pcols: u16) {
    p.top = top;
    p.left = left;
    p.prows = prows;
    p.pcols = pcols;
    if let Some(sh) = &p.shell {
        let _ = sh.resize(pcols.max(1), prows.max(1));
    }
    p.term.resize(pcols.max(1), prows.max(1));
}

/// Mutable per-session state, behind one lock (low-rate access). The key is
/// here (not in `SessionState`) because reattach rekeys it live.
struct Inner {
    key: [u8; KEY_LEN],
    tx_seq: u32,
    rx: ReplayWindow,
    last_addr: Option<SocketAddr>,
    started: bool, // window 0 has been spawned
    /// Last terminal size the client reported (Control::Resize); windows
    /// spawn at this size and live ptys are resized to it. Default 80×24.
    cols: u16,
    rows: u16,
    /// The session's windows + the active index. `active` always refers to a
    /// live window once `started`.
    windows: Vec<Window>,
    active: usize,
    /// The window active before the current one — for Ctrl-B l (last window).
    last_active: usize,
    /// Set on reattach / window-switch: the next client datagram triggers a
    /// snapshot of the active window.
    need_snapshot: bool,
    /// Scrollback view offset (lines above the live bottom); 0 = live. While
    /// >0, the active window's live output is held (the client is viewing
    /// history); any keystroke returns to 0.
    scroll: usize,
    /// Grid-sync mode: OUTPUT datagrams carry encoded `StateDiff`s instead of
    /// raw bytes (self-healing on loss/corruption). Set when the client sends
    /// `Control::SyncMode` at attach.
    sync: bool,
    /// In sync mode, the grid the client is believed to hold; the next update
    /// is `StateDiff::between(last_sent, current)`. Reset to blanks to force a
    /// full repaint (attach / redraw).
    last_sent: stoa_term::Grid,
    /// A restored session's saved layout, rebuilt (shells respawned) on the
    /// first client datagram instead of a single lazy window-0 (S3a).
    restore: Option<PersistSession>,
    /// Text the active window's program wrote to the clipboard (OSC 52),
    /// sent once with the next grid-sync diff.
    pending_clip: Option<String>,
    /// A `pkg` request (OSC 7770) from the pane input goes to, sent once
    /// with the next grid-sync diff; the Terminal answers on that pane's
    /// input (homes.md §5.5).
    pending_ask: Option<String>,
    /// The pty and foreground process group a `pass` request came from:
    /// its answers (`Control::QuietInput`) go only there, only while that
    /// group still has the pty.
    pass_asker: Option<(i32, i32)>,
}

impl Inner {
    /// The active window's active pane's pty fd (where input goes).
    fn active_pty(&self) -> Option<i32> {
        self.windows
            .get(self.active)
            .filter(|w| w.alive)
            .and_then(|w| w.active())
            .map(|p| p.pty_fd)
    }
    /// Seal an OUTPUT datagram for the active window. In raw mode that's a
    /// full snapshot (single-pane snapshot or composite); in sync mode it's a
    /// **full** StateDiff (last_sent reset to blanks → repaints everything).
    /// Used on attach / redraw / window-switch.
    fn seal_active_snapshot(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        let (cols, rows) = (self.cols, self.rows);
        if self.sync {
            // Force a full repaint: diff the current window against blanks,
            // and say so (the size), so the client blanks its grid first.
            // The client's grid holds whatever it showed (another window,
            // the scrollback): blank cells alone wouldn't clear it.
            self.last_sent = stoa_term::Grid::new(cols, rows);
            return self.seal_sync_diff(true);
        }
        let addr = self.last_addr?;
        let bytes = {
            let w = self.windows.get(self.active).filter(|w| w.alive)?;
            w.render(cols, rows)
        };
        let wire = seal(&self.key, self.tx_seq, OUTPUT, &bytes);
        self.tx_seq = self.tx_seq.wrapping_add(1);
        Some((addr, wire))
    }

    /// Sync mode: diff the active window's composited grid against `last_sent`,
    /// and if anything changed (cells, resize, or cursor) seal the encoded
    /// `StateDiff` as an OUTPUT datagram and advance `last_sent`. `None` if
    /// nothing changed or there's no client address yet.
    fn seal_sync_update(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        self.seal_sync_diff(false)
    }

    /// `full`: the diff resets the client's grid (as a resize does) and
    /// paints every non-blank cell.
    fn seal_sync_diff(&mut self, full: bool) -> Option<(SocketAddr, Vec<u8>)> {
        let addr = self.last_addr?;
        let (cols, rows) = (self.cols, self.rows);
        let grid = self.windows.get(self.active).filter(|w| w.alive)?.grid(cols, rows);
        let mut diff = if full {
            // Against a fresh grid: the client resets to one first.
            let mut d = stoa_term::StateDiff::between(&stoa_term::Grid::new(cols, rows), &grid);
            d.resized = Some((grid.cols(), grid.rows()));
            d
        } else {
            stoa_term::StateDiff::between(&self.last_sent, &grid)
        };
        diff.clipboard = self.pending_clip.take();
        diff.ask = self.pending_ask.take();
        if !full && diff.is_empty() && grid.cursor() == self.last_sent.cursor() {
            return None; // nothing to send
        }
        let wire = seal(&self.key, self.tx_seq, OUTPUT, &diff.encode());
        self.tx_seq = self.tx_seq.wrapping_add(1);
        self.last_sent = grid;
        Some((addr, wire))
    }
    /// Render the active pane's scrollback at the current `scroll` offset.
    /// (Scrollback follows the active pane; other panes aren't shown.)
    fn seal_scrollback(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        let addr = self.last_addr?;
        let off = self.scroll;
        let (cols, rows) = (self.cols, self.rows);
        let bytes = {
            let p = self.windows.get(self.active).filter(|w| w.alive)?.active()?;
            stoa_term::render_scrollback(p.term.grid(), off)
        };
        if self.sync {
            // The scrollback viewport is a screen too: re-emulate it into a
            // grid and ship it as a diff like any other update.
            let mut t = stoa_term::Terminal::new(cols, rows);
            t.feed(&bytes);
            let diff = stoa_term::StateDiff::between(&self.last_sent, t.grid());
            let wire = seal(&self.key, self.tx_seq, OUTPUT, &diff.encode());
            self.tx_seq = self.tx_seq.wrapping_add(1);
            self.last_sent = t.grid().clone();
            return Some((addr, wire));
        }
        let wire = seal(&self.key, self.tx_seq, OUTPUT, &bytes);
        self.tx_seq = self.tx_seq.wrapping_add(1);
        Some((addr, wire))
    }
    /// History length of the active pane (max scroll offset).
    fn active_history_len(&self) -> usize {
        self.windows
            .get(self.active)
            .and_then(|w| w.active())
            .map(|p| p.term.grid().history().len())
            .unwrap_or(0)
    }
    /// First live window index at/after `from` (wrapping forward); `None` if none.
    fn next_live(&self, from: usize) -> Option<usize> {
        let n = self.windows.len();
        (0..n).map(|k| (from + k) % n).find(|&i| self.windows[i].alive)
    }
    /// First live window index at/before `from` (wrapping backward).
    fn prev_live(&self, from: usize) -> Option<usize> {
        let n = self.windows.len();
        (0..n).map(|k| (from + n - k) % n).find(|&i| self.windows[i].alive)
    }
    /// Make `idx` active, remembering the prior active for Ctrl-B l. Sets
    /// `need_snapshot` to repaint. No-op if already active.
    fn set_active(&mut self, idx: usize) {
        if idx != self.active && self.windows.get(idx).is_some_and(|w| w.alive) {
            self.last_active = self.active;
            self.active = idx;
            self.need_snapshot = true;
        }
    }
}

struct SessionState {
    port: u16,
    /// Whose shell it runs: the minting uid (0 for an app's console).
    owner: u32,
    persona: String,
    /// Where its layout and scrollback are kept; `None`: in memory only.
    store: Option<Arc<Store>>,
    /// Where this session's shell runs: `"session"` (the user's session
    /// jail, via DirectSpawner on dev) or `"jail:<id>"` (jexec into a
    /// running jail, via the portcullisd broker — stoa.md §4.5).
    target: String,
    dead: AtomicBool,
    /// An app's console: shells portcullisd started, waiting for a window.
    adopted: Mutex<Vec<PtyShell>>,
    /// An app's console's local link (attached and detached by root).
    link: Option<Link>,
    inner: Mutex<Inner>,
}

/// Sessions holding apps' consoles (docs/spec/homes.md §4) are named
/// `console.<person>.<app id>.<n>`. Only root (portcullisd) makes, lists,
/// attaches or ends them; their target is `console:<app id>`.
const CONSOLE_PREFIX: &str = "console.";

/// Whether a session's layout and scrollback are written to the state
/// directory: never a console's (§10a).
fn persisted(name: &str) -> bool {
    !name.starts_with(CONSOLE_PREFIX)
}

/// The table's key for `uid`'s session `name`: each person names their own
/// sessions, so two people can both have "default". An app's console is
/// root's (portcullisd's) and is keyed by its own name.
fn reg_key(uid: u32, name: &str) -> String {
    format!("{uid}/{name}")
}

/// The name its person gave a session, from its table key.
fn shown(key: &str) -> &str {
    key.split_once('/').map_or(key, |(_, n)| n)
}

/// A session name a person may give: one printable token, no `/` (the
/// table key's separator), not a console's.
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with(CONSOLE_PREFIX)
        && name.bytes().all(|c| c.is_ascii_graphic() && c != b'/')
}

type Reg = Arc<Mutex<HashMap<String, Arc<SessionState>>>>;

fn main() {
    let ctl_path = default_ctl();
    let _ = std::fs::remove_file(&ctl_path);
    let listener = match UnixListener::bind(&ctl_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("stoad: bind control {ctl_path}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("stoad: control on {ctl_path} (mint per-session UDP ports, DirectSpawner)");

    let reg: Reg = Arc::new(Mutex::new(HashMap::new()));

    // Session state (S3a, stoa.md §5.4a): a dev run that sets $STOA_STATE
    // keeps every session there. Otherwise each person's sessions are kept
    // in their persona's key group, in a directory portcullisd hands over at
    // their first mint (and restored from it then), or in memory only.
    match dev_state_dir() {
        Some(dir) => match Store::open_path(&dir) {
            Ok(store) => {
                let store = Arc::new(store);
                eprintln!("stoad: DEV: every session is kept in {dir:?} ($STOA_STATE)");
                restore_sessions(&reg, &store, None);
                let _ = DEV_STORE.set(store);
            }
            Err(e) => {
                eprintln!("stoad: $STOA_STATE {dir:?}: {e}");
                std::process::exit(1);
            }
        },
        None => eprintln!("stoad: sessions are kept in their persona's key group, or in memory only"),
    }

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let reg = reg.clone();
                thread::spawn(move || handle_mint(stream, reg));
            }
            Err(e) => eprintln!("stoad: control accept: {e}"),
        }
    }
}

/// Serve one control-socket command, then close. Commands:
/// - `MINT <name> [target]` → `<port> <keyhex>` (mint/resume a session)
/// - `LIST`                 → one live session name per line
/// - `KILL <name>`          → `OK` / `ERR not found`
fn handle_mint(stream: UnixStream, reg: Reg) {
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: getpeereid on a connected unix-socket fd.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        eprintln!("stoad: getpeereid failed; refusing request");
        return;
    }

    // One line, read a byte at a time: ADOPT and ATTACH send descriptors
    // after it, which a buffered read could swallow.
    let mut line = String::new();
    {
        let mut b = [0u8; 1];
        loop {
            match (&stream).read(&mut b) {
                Ok(1) if b[0] != b'\n' && line.len() < 1024 => line.push(b[0] as char),
                Ok(1) => break,
                _ => return,
            }
        }
    }
    let mut parts = line.split_whitespace();
    let cmd = parts.next();
    // ★ Apps' consoles are root's (portcullisd's) alone: nobody else makes,
    // finds, attaches or ends one.
    let console = line.split_whitespace().nth(1).is_some_and(|n| n.starts_with(CONSOLE_PREFIX));
    if uid != 0 && (console || matches!(cmd, Some("ADOPT" | "ATTACH" | "CONSOLES" | "DROP"))) {
        eprintln!("stoad: {cmd:?} refused to uid {uid}: apps' consoles are portcullisd's");
        let _ = (&stream).write_all(b"ERR not yours\n");
        return;
    }
    match cmd {
        Some("ADOPT") => {
            // `ADOPT <name> <app id> <pid> <cols> <rows>` + [procdesc, pty
            // master]: a shell portcullisd started in the app's jail, as a
            // new window of console session <name> (made if need be).
            let (Some(name), Some(app), Some(pid)) = (parts.next(), parts.next(), parts.next().and_then(|p| p.parse::<i32>().ok())) else {
                let _ = (&stream).write_all(b"ERR usage: ADOPT <name> <app> <pid> <cols> <rows>\n");
                return;
            };
            let cols = parts.next().and_then(|v| v.parse().ok()).unwrap_or(80);
            let rows = parts.next().and_then(|v| v.parse().ok()).unwrap_or(24);
            let _ = (&stream).write_all(b"READY\n");
            let reply = match recv_fds(&stream, 2) {
                Ok(fds) if fds.len() == 2 => {
                    let mut it = fds.into_iter();
                    let (pd, master) = (it.next().unwrap(), it.next().unwrap());
                    adopt(&reg, name, app, pid, pd, master, cols, rows)
                }
                Ok(fds) => format!("ERR expected 2 descriptors, got {}", fds.len()),
                Err(e) => format!("ERR {e}"),
            };
            let _ = (&stream).write_all(format!("{reply}\n").as_bytes());
        }
        Some("ATTACH") => {
            // `ATTACH <name>` + [datagram socket]: the terminal's link (its
            // other end goes to the terminal); answers the session key.
            let Some(name) = parts.next() else { return };
            let _ = (&stream).write_all(b"READY\n");
            let reply = match recv_fds(&stream, 1) {
                Ok(mut fds) if fds.len() == 1 => attach(&reg, name, std::os::unix::net::UnixDatagram::from(fds.pop().unwrap())),
                Ok(fds) => format!("ERR expected 1 descriptor, got {}", fds.len()),
                Err(e) => format!("ERR {e}"),
            };
            let _ = (&stream).write_all(format!("{reply}\n").as_bytes());
        }
        Some("CONSOLES") => {
            // `CONSOLES <prefix>`: `<name> <live windows> <attached 0|1>` per
            // live console session whose name starts with <prefix>.
            let prefix = parts.next().unwrap_or(CONSOLE_PREFIX);
            let map = reg.lock().unwrap();
            let mut body = String::new();
            let mut names: Vec<_> = map.keys().filter(|n| n.starts_with(prefix)).cloned().collect();
            names.sort();
            for n in names {
                let s = &map[&n];
                if s.dead.load(Ordering::SeqCst) {
                    continue;
                }
                let live = s.inner.lock().unwrap().windows.iter().filter(|w| w.alive).count();
                let attached = s.link.as_ref().is_some_and(|l| l.check());
                body.push_str(&format!("{n} {live} {}\n", attached as u8));
            }
            let _ = (&stream).write_all(body.as_bytes());
        }
        Some("MINT") if console => {
            let _ = (&stream).write_all(b"ERR an app's console is attached by portcullisd\n");
        }
        Some("MINT") => {
            // `MINT <name> [target] [persona]` — target "session" (default) or
            // "jail:<id>"; persona "personal" (default) or a named one. The
            // answer is `<port> <key>`, with ` nokeep` when the session is
            // kept in memory only (stoa.md §5.4a).
            let name = parts.next().unwrap_or("default").to_string();
            let target = parts.next().unwrap_or("session").to_string();
            let persona = parts.next().unwrap_or("personal").to_string();
            if !valid_name(&name) {
                let _ = (&stream).write_all(b"ERR not a session name\n");
                return;
            }
            if !valid_persona(&persona) {
                let _ = (&stream).write_all(b"ERR not a persona\n");
                return;
            }
            let reply = match mint(&reg, &reg_key(uid, &name), &target, uid, &persona) {
                Ok((port, key, kept)) => {
                    eprintln!("stoad: mint {name:?} target={target} persona={persona} → port {port} for uid {uid}{}",
                              if kept { "" } else { " (in memory only)" });
                    format!("{port} {}{}\n", to_hex(&key), if kept { String::new() } else { format!(" {NOT_KEPT}") })
                }
                Err(e) => format!("ERR {e}\n"),
            };
            let _ = (&stream).write_all(reply.as_bytes());
        }
        Some("DROP") => {
            // `DROP <uid> <persona|*> <keep|erase>` (root, portcullisd): the
            // person logged out, or the persona is being removed. Their
            // sessions end; `keep` writes them out first, and the store is
            // let go either way (stoa.md §5.4a).
            let (Some(who), Some(persona), Some(how)) = (parts.next().and_then(|u| u.parse::<u32>().ok()), parts.next(), parts.next()) else {
                let _ = (&stream).write_all(b"ERR usage: DROP <uid> <persona|*> <keep|erase>\n");
                return;
            };
            let n = drop_sessions(&reg, who, (persona != "*").then_some(persona), how == "keep");
            let _ = (&stream).write_all(format!("OK {n}\n").as_bytes());
        }
        Some("LIST") => {
            // One session per line: `<name>\t<nwindows>\t<active title>`.
            let mine: Vec<String> = reg.lock().unwrap().iter().filter(|(_, s)| uid == 0 || s.owner == uid).map(|(n, _)| n.clone()).collect();
            let body: String = list_sessions(&reg)
                .into_iter()
                .filter(|(n, _, _)| mine.contains(n))
                .filter(|(n, _, _)| uid == 0 || !n.starts_with(CONSOLE_PREFIX))
                .map(|(n, nw, title)| format!("{}\t{nw}\t{title}\n", if uid == 0 { n.as_str() } else { shown(&n) }))
                .collect();
            let _ = (&stream).write_all(body.as_bytes());
        }
        Some("KILL") => {
            // A person names their own session; root names a table key
            // (`<uid>/<name>`, as its LIST shows).
            let given = parts.next().unwrap_or("");
            let key = if uid == 0 && given.contains('/') { given.to_string() } else { reg_key(uid, given) };
            let name = key.as_str();
            let (owner, store) = match reg.lock().unwrap().get(name) {
                Some(s) => (s.owner, s.store.clone()),
                None => (uid, None),
            };
            let ok = (uid == 0 || owner == uid) && kill_session(&reg, name);
            if ok {
                // Drop the killed session from the snapshot + its scrollback.
                if let Some(store) = store {
                    store.remove_scrollback(name);
                    persist_store(&reg, &store);
                }
            }
            let _ = (&stream).write_all(if ok { b"OK\n" } else { b"ERR not found\n" });
        }
        _ => {
            let _ = (&stream).write_all(b"ERR unknown command\n");
        }
    }
}

/// Receive up to `max` descriptors (one message) on the control socket.
fn recv_fds(s: &UnixStream, max: usize) -> std::io::Result<Vec<std::os::fd::OwnedFd>> {
    use std::os::fd::FromRawFd;
    if max == 0 || max > 64 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid fd count"));
    }
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
    // SAFETY: `(max * size_of::<i32>())` fits in `u32` because `max <= 64`.
    let space = unsafe { libc::CMSG_SPACE((max * std::mem::size_of::<i32>()) as u32) } as usize;
    let hdr_sz = std::mem::size_of::<libc::cmsghdr>();
    // Allocate as `cmsghdr` elements so `msg_control` meets `cmsghdr` alignment,
    // while passing the exact `space` length to `msg_controllen`.
    let n_hdrs = space.div_ceil(hdr_sz);
    let mut aligned: Vec<libc::cmsghdr> = Vec::with_capacity(n_hdrs);
    // SAFETY: `libc::cmsghdr` is a plain C struct; zero-initialization of `n_hdrs` slots is valid.
    unsafe {
        std::ptr::write_bytes(aligned.as_mut_ptr(), 0, n_hdrs);
        aligned.set_len(n_hdrs);
    }
    // SAFETY: zeroed msghdr filled with buffers that outlive the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = aligned.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    #[cfg(target_os = "macos")]
    let flags = 0;
    #[cfg(not(target_os = "macos"))]
    let flags = libc::MSG_CMSG_CLOEXEC;
    // SAFETY: recvmsg into the aligned control buffer and iov above.
    let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, flags) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "peer closed before fd"));
    }
    let mut out = Vec::new();
    // SAFETY: walking the control messages the kernel filled in within `msg.msg_controllen`.
    unsafe {
        let ctrl_end = (msg.msg_control as usize).saturating_add(msg.msg_controllen as usize);
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let base_len = libc::CMSG_LEN(0) as usize;
                let avail = ctrl_end.saturating_sub(c as usize);
                let cmsg_len = ((*c).cmsg_len as usize).min(avail);
                if cmsg_len >= base_len {
                    let data = libc::CMSG_DATA(c) as *const i32;
                    let k = (cmsg_len - base_len) / std::mem::size_of::<i32>();
                    for i in 0..k {
                        let fd = std::ptr::read_unaligned(data.add(i));
                        if fd >= 0 {
                            #[cfg(target_os = "macos")]
                            let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                            out.push(std::os::fd::OwnedFd::from_raw_fd(fd));
                        }
                    }
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 || out.len() > max {
        // Dropping `out` closes all partially/excess received fds before returning the error.
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "truncated control message"));
    }
    Ok(out)
}

/// ADOPT: the shell joins console session `name` (made, detached, if new)
/// as a new window, made the active one. Answers `OK <windows>`.
#[allow(clippy::too_many_arguments)]
fn adopt(reg: &Reg, name: &str, app: &str, pid: i32, procdesc: std::os::fd::OwnedFd, master: std::os::fd::OwnedFd, cols: u16, rows: u16) -> String {
    #[cfg(target_os = "freebsd")]
    let shell = stoa_spawn::pty_shell_from_broker(master, procdesc, pid);
    #[cfg(not(target_os = "freebsd"))]
    let shell: PtyShell = {
        let _ = (master, procdesc, pid);
        return "ERR consoles are FreeBSD's".into();
    };
    let target = format!("console:{app}");
    let state = {
        let mut map = reg.lock().unwrap();
        if map.get(name).is_some_and(|s| s.dead.load(Ordering::SeqCst)) {
            map.remove(name);
        }
        match map.get(name) {
            Some(s) if s.target != target => return format!("ERR {name} is not {app}'s"),
            Some(s) => s.clone(),
            None => {
                let link = Link::local();
                let state = Arc::new(SessionState {
                    port: 0,
                    owner: 0,
                    persona: String::new(),
                    store: None,
                    target,
                    dead: AtomicBool::new(false),
                    adopted: Mutex::new(Vec::new()),
                    link: Some(link.clone()),
                    inner: Mutex::new(Inner {
                        key: gen_key(),
                        tx_seq: 0,
                        rx: ReplayWindow::new(),
                        last_addr: None,
                        started: true,
                        cols,
                        rows,
                        windows: Vec::new(),
                        active: 0,
                        last_active: 0,
                        need_snapshot: false,
                        scroll: 0,
                        sync: false,
                        last_sent: stoa_term::Grid::new(cols, rows),
                        restore: None,
                        pending_clip: None,
                        pending_ask: None,
                pass_asker: None,
                    }),
                });
                map.insert(name.to_string(), state.clone());
                let (n, st, r) = (name.to_string(), state.clone(), reg.clone());
                thread::spawn(move || recv_loop(n, st, link, r));
                state
            }
        }
    };
    let link = state.link.clone().expect("a console session has a local link");
    state.adopted.lock().unwrap().push(shell);
    let mut inner = state.inner.lock().unwrap();
    match spawn_window(name, &state, &mut inner, &link, reg, None) {
        Some(idx) => {
            let first = inner.windows.iter().filter(|w| w.alive).count() == 1;
            if first {
                inner.active = idx;
            } else {
                inner.set_active(idx);
            }
            inner.need_snapshot = true;
            let live = inner.windows.iter().filter(|w| w.alive).count();
            eprintln!("stoad: console {name:?} ({app}) took shell pid {pid} as window {idx}");
            format!("OK {live}")
        }
        None => "ERR no window".into(),
    }
}

/// ATTACH: `s` becomes console session `name`'s link, with a fresh key
/// (whoever held the last one is detached). Answers the key, in hex.
fn attach(reg: &Reg, name: &str, s: std::os::unix::net::UnixDatagram) -> String {
    let map = reg.lock().unwrap();
    let Some(state) = map.get(name).filter(|s| !s.dead.load(Ordering::SeqCst)) else {
        return format!("ERR no console {name}");
    };
    let Some(link) = &state.link else { return format!("ERR {name} is not a console") };
    if let Err(e) = link.attach(s) {
        return format!("ERR {e}");
    }
    let mut inner = state.inner.lock().unwrap();
    let key = gen_key();
    inner.key = key;
    inner.tx_seq = 0;
    inner.rx = ReplayWindow::new();
    inner.last_addr = None;
    inner.need_snapshot = inner.started;
    eprintln!("stoad: console {name:?} attached");
    to_hex(&key)
}

/// All live sessions as `(name, live_window_count, active_window_title)`,
/// sorted by name. Holds `reg` then each `inner` (the reg→inner order).
fn list_sessions(reg: &Reg) -> Vec<(String, usize, String)> {
    let map = reg.lock().unwrap();
    let mut out: Vec<(String, usize, String)> = map
        .iter()
        .filter(|(_, s)| !s.dead.load(Ordering::SeqCst))
        .map(|(n, s)| {
            let inner = s.inner.lock().unwrap();
            // A dormant restored session reports its pending layout (it hasn't
            // been reattached yet, so its live windows are empty).
            let (nwin, title) = if !inner.started {
                if let Some(ps) = &inner.restore {
                    let nwin = ps.windows.iter().filter(|w| w.alive).count().max(1);
                    let title = ps
                        .windows
                        .get(ps.active)
                        .map(|w| w.title.replace(['\t', '\n'], " "))
                        .unwrap_or_default();
                    (nwin, title)
                } else {
                    (1, String::new())
                }
            } else {
                let nwin = inner.windows.iter().filter(|w| w.alive).count().max(1);
                let title = inner
                    .windows
                    .get(inner.active)
                    .and_then(|w| w.active())
                    .map(|p| p.term.title().replace(['\t', '\n'], " "))
                    .unwrap_or_default();
                (nwin, title)
            };
            (n.clone(), nwin, title)
        })
        .collect();
    out.sort();
    out
}

/// Kill a session: HUP its shell (the pty EOF leads the reader to clean up
/// + send Bye) and mark it dead. Returns false if no such live session.
fn kill_session(reg: &Reg, name: &str) -> bool {
    let map = reg.lock().unwrap();
    match map.get(name) {
        Some(s) if !s.dead.load(Ordering::SeqCst) => {
            let inner = s.inner.lock().unwrap();
            for w in inner.windows.iter().filter(|w| w.alive) {
                for p in w.panes.iter().filter(|p| p.alive) {
                    if let Some(sh) = &p.shell {
                        let _ = sh.kill(libc::SIGHUP);
                    }
                }
            }
            s.dead.store(true, Ordering::SeqCst);
            eprintln!("stoad: killed session {name:?}");
            true
        }
        _ => false,
    }
}

/// Find-and-rekey or create the session; return its `{port, key}`.
/// The session's owner is the minting uid: another person's name is
/// refused. `kept`: whether its layout and scrollback are kept.
fn mint(reg: &Reg, name: &str, target: &str, uid: u32, persona: &str) -> Result<(u16, [u8; KEY_LEN], bool), String> {
    // The store first (it may restore this very session), without the
    // table's lock: asking portcullisd takes a while.
    if reg.lock().unwrap().get(name).is_some_and(|s| s.owner != uid && !s.dead.load(Ordering::SeqCst)) {
        return Err("not yours".into());
    }
    let store = store_for(reg, uid, persona);
    let mut map = reg.lock().unwrap();
    if let Some(s) = map.get(name) {
        if s.owner != uid && !s.dead.load(Ordering::SeqCst) {
            return Err("not yours".into());
        }
        if !s.dead.load(Ordering::SeqCst) && s.persona != persona {
            return Err(format!("{} is a session of {}", shown(name), s.persona));
        }
        if !s.dead.load(Ordering::SeqCst) {
            // Resume: keep the shell + port; rekey + reset the transport
            // window (a fresh path is a fresh transport session, same shell).
            let mut inner = s.inner.lock().unwrap();
            let key = gen_key();
            inner.key = key;
            inner.tx_seq = 0;
            inner.rx = ReplayWindow::new();
            inner.last_addr = None;
            // The reattaching client should see the current screen.
            inner.need_snapshot = inner.started;
            return Ok((s.port, key, s.store.is_some()));
        }
        // A dead session (shell exited, or spawn failed) — drop it and make
        // a fresh one below so the name is reusable.
        map.remove(name);
    }
    // New session: its own UDP port + key; the shell spawns lazily on the
    // first datagram (so its prompt has somewhere to go).
    let udp = Link::udp(UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("bind session udp: {e}"))?);
    let port = udp.port();
    let key = gen_key();
    let kept = store.is_some();
    let state = Arc::new(SessionState {
        port,
        owner: uid,
        persona: persona.to_string(),
        store,
        target: target.to_string(),
        dead: AtomicBool::new(false),
        adopted: Mutex::new(Vec::new()),
        link: None,
        inner: Mutex::new(Inner {
            key,
            tx_seq: 0,
            rx: ReplayWindow::new(),
            last_addr: None,
            started: false,
            cols: 80,
            rows: 24,
            windows: Vec::new(),
            active: 0,
            last_active: 0,
            need_snapshot: false,
            scroll: 0,
            sync: false,
            last_sent: stoa_term::Grid::new(80, 24),
            restore: None,
            pending_clip: None,
            pending_ask: None,
                pass_asker: None,
        }),
    });
    map.insert(name.to_string(), state.clone());
    let name = name.to_string();
    let reg = reg.clone();
    thread::spawn(move || recv_loop(name, state, udp, reg));
    Ok((port, key, kept))
}

/// End `uid`'s sessions (in `persona`, or all), writing them out first if
/// `keep`, and let their stores go. Returns how many ended.
fn drop_sessions(reg: &Reg, uid: u32, persona: Option<&str>, keep: bool) -> usize {
    if keep {
        persist(reg);
    }
    // Out of the table first, all at once: a write the ending shells set
    // off then never sees them, so the store keeps them as they were.
    let gone: Vec<(String, Arc<SessionState>)> = {
        let mut map = reg.lock().unwrap();
        let names: Vec<String> = map.iter()
            .filter(|(n, s)| s.owner == uid && persisted(n) && persona.is_none_or(|p| s.persona == p))
            .map(|(n, _)| n.clone()).collect();
        names.into_iter().filter_map(|n| map.remove(&n).map(|s| (n, s))).collect()
    };
    let n = gone.len();
    for (name, s) in gone {
        let inner = s.inner.lock().unwrap();
        for w in inner.windows.iter().filter(|w| w.alive) {
            for p in w.panes.iter().filter(|p| p.alive) {
                if let Some(sh) = &p.shell {
                    let _ = sh.kill(libc::SIGHUP);
                }
            }
        }
        s.dead.store(true, Ordering::SeqCst);
        eprintln!("stoad: session {name:?} of uid {uid} dropped");
    }
    stores().lock().unwrap().retain(|(u, p), _| !(*u == uid && persona.is_none_or(|x| x == p)));
    eprintln!("stoad: dropped {n} session(s) of uid {uid} ({}), {}", persona.unwrap_or("every persona"),
              if keep { "written out first" } else { "unsaved: their persona is being removed" });
    n
}

/// Per-session receive loop: authenticate, anti-replay, learn the client
/// address, lazily spawn the shell, route Input to the pty.
fn recv_loop(name: String, state: Arc<SessionState>, udp: Link, reg: Reg) {
    udp.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let mut buf = [0u8; 65536];
    loop {
        if state.dead.load(Ordering::SeqCst) {
            return;
        }
        let (n, src) = match udp.recv_from(&mut buf) {
            Ok(v) => v,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                // A console's terminal closed: detached (it keeps running).
                if let Link::Local(_) = &udp {
                    let was = udp.attached();
                    if was && !udp.check() {
                        eprintln!("stoad: console {name:?} detached");
                    }
                }
                continue;
            }
            Err(_) => continue,
        };

        // Decode + admit under the lock (the key may be rekeyed by a
        // concurrent mint). Produce the post-unlock action + any snapshot.
        let mut snapshot: Option<(SocketAddr, Vec<u8>)> = None;
        // Set when this datagram changed persisted structure (windows/panes/
        // layout/active/size) → snapshot the session table after unlocking.
        let mut structural = false;
        let mut quiet_out: Option<(i32, Vec<u8>)> = None;
        let action: Option<(MsgType, Option<i32>, Vec<u8>)> = {
            let mut inner = state.inner.lock().unwrap();
            match Envelope::decode(&inner.key, &buf[..n]) {
                Err(_) => None,
                Ok(env) => {
                    if !inner.rx.accept(env.seq) {
                        None
                    } else {
                        inner.last_addr = Some(src);
                        if env.msg_type == MsgType::Control {
                            match Control::decode(&env.payload) {
                                // Resize: record + apply to every live window's
                                // pty + mirror. Before lazy-spawn so window 0
                                // starts at the client's size.
                                Some(Control::Resize { cols, rows }) => {
                                    inner.cols = cols;
                                    inner.rows = rows;
                                    for w in inner.windows.iter_mut().filter(|w| w.alive) {
                                        w.relayout(cols, rows);
                                    }
                                    // In sync mode, repaint at the new size so
                                    // the client isn't left waiting for the
                                    // shell to redraw on its own.
                                    if inner.sync && inner.started {
                                        inner.need_snapshot = true;
                                    }
                                    structural = true; // size persists
                                }
                                // Redraw → repaint the active window from its
                                // mirror (the snapshot block fires below).
                                Some(Control::Redraw) => {
                                    if inner.started {
                                        inner.need_snapshot = true;
                                    }
                                }
                                // Ctrl-B c — new window, make it active.
                                Some(Control::NewWindow) => {
                                    if inner.started {
                                        if let Some(idx) =
                                            spawn_window(&name, &state, &mut inner, &udp, &reg, None)
                                        {
                                            inner.set_active(idx);
                                            structural = true;
                                        }
                                    }
                                }
                                // Ctrl-B <n> — switch to window n if it's live.
                                Some(Control::SwitchWindow(n)) => {
                                    inner.set_active(n as usize);
                                    structural = true;
                                }
                                // Ctrl-B n / p — next / previous live window.
                                Some(Control::NextWindow) => {
                                    if let Some(idx) = inner.next_live(inner.active + 1) {
                                        inner.set_active(idx);
                                        structural = true;
                                    }
                                }
                                Some(Control::PrevWindow) => {
                                    let n = inner.windows.len();
                                    if n > 0 {
                                        if let Some(idx) = inner.prev_live((inner.active + n - 1) % n) {
                                            inner.set_active(idx);
                                            structural = true;
                                        }
                                    }
                                }
                                // Ctrl-B l — last (previously-active) window.
                                Some(Control::LastWindow) => {
                                    let la = inner.last_active;
                                    inner.set_active(la);
                                    structural = true;
                                }
                                // Ctrl-B % / " — split the active window.
                                Some(Control::SplitVertical) => {
                                    if inner.started {
                                        split_active(&name, &state, &mut inner, &udp, &reg, true);
                                        structural = true;
                                    }
                                }
                                Some(Control::SplitHorizontal) => {
                                    if inner.started {
                                        split_active(&name, &state, &mut inner, &udp, &reg, false);
                                        structural = true;
                                    }
                                }
                                // Ctrl-B o — switch pane.
                                Some(Control::PaneSwitch) => {
                                    pane_switch(&mut inner);
                                    structural = true;
                                }
                                // An answer with the person's data: only to a
                                // pty that reads quietly (`stoa::quiet`), and
                                // checked now, as it is typed.
                                Some(Control::QuietInput(b)) => {
                                    match inner.pass_asker {
                                        Some((fd, g)) if inner.active_pty() == Some(fd) && stoa::quiet(fd) && stoa::foreground(fd) == Some(g) => {
                                            quiet_out = Some((fd, b))
                                        }
                                        _ => {
                                            eprintln!("stoad: {name:?}: a quiet answer for a pty that echoes or another program; dropped");
                                            inner.pass_asker = None;
                                        }
                                    }
                                }
                                // Client opts into grid-sync: OUTPUT becomes
                                // encoded StateDiffs. Force a full repaint.
                                Some(Control::SyncMode) => {
                                    inner.sync = true;
                                    inner.last_sent =
                                        stoa_term::Grid::new(inner.cols, inner.rows);
                                    if inner.started {
                                        inner.need_snapshot = true;
                                    }
                                }
                                // Ctrl-B [ / ] — page the scrollback view.
                                Some(Control::ScrollUp) => {
                                    if inner.started {
                                        let page = (inner.rows.saturating_sub(1)).max(1) as usize;
                                        let maxoff = inner.active_history_len();
                                        inner.scroll = (inner.scroll + page).min(maxoff);
                                        snapshot = inner.seal_scrollback();
                                    }
                                }
                                Some(Control::ScrollDown) => {
                                    if inner.started && inner.scroll > 0 {
                                        let page = (inner.rows.saturating_sub(1)).max(1) as usize;
                                        inner.scroll = inner.scroll.saturating_sub(page);
                                        snapshot = if inner.scroll == 0 {
                                            inner.seal_active_snapshot() // back to live
                                        } else {
                                            inner.seal_scrollback()
                                        };
                                    }
                                }
                                _ => {}
                            }
                        }
                        // A keystroke while scrolled returns to the live screen.
                        if env.msg_type == MsgType::Input && inner.scroll > 0 {
                            inner.scroll = 0;
                            inner.need_snapshot = true;
                        }
                        // First datagram: rebuild a restored layout, else lazy
                        // spawn window 0.
                        if !inner.started {
                          if let Some(ps) = inner.restore.take() {
                            rebuild_from_restore(&name, &state, &mut inner, &udp, &reg, ps);
                            structural = true;
                            if inner.windows.iter().all(|w| !w.alive) {
                                // Every restored window failed to respawn — end
                                // the session rather than leave it empty.
                                state.dead.store(true, Ordering::SeqCst);
                            }
                          } else {
                            match spawn_window(&name, &state, &mut inner, &udp, &reg, None) {
                                Some(idx) => {
                                    inner.active = idx;
                                    inner.started = true;
                                    structural = true;
                                }
                                None => {
                                    // window 0 failed → end the session (so the
                                    // client doesn't hang). See `spawn_for`.
                                    if let Some(addr) = inner.last_addr {
                                        let w = seal(
                                            &inner.key,
                                            inner.tx_seq,
                                            CONTROL,
                                            &Control::Bye.encode(),
                                        );
                                        inner.tx_seq = inner.tx_seq.wrapping_add(1);
                                        let _ = udp.send_to(&w, addr);
                                    }
                                    state.dead.store(true, Ordering::SeqCst);
                                }
                            }
                          }
                        }
                        // Snapshot the active window when requested (reattach,
                        // redraw, window switch/new, return-to-live). Any live
                        // snapshot is at the bottom, so clear the scroll offset.
                        if inner.need_snapshot && inner.started {
                            inner.need_snapshot = false;
                            inner.scroll = 0;
                            snapshot = inner.seal_active_snapshot();
                        }
                        let pty = inner.active_pty();
                        Some((env.msg_type, pty, env.payload))
                    }
                }
            }
        };

        if let Some((addr, wire)) = snapshot {
            send_output(&udp, &wire, addr);
        }
        if let Some((MsgType::Input, Some(fd), payload)) = action {
            write_all_fd(fd, &payload);
        }
        if let Some((fd, b)) = quiet_out {
            write_all_fd(fd, &b);
        }
        // Persist after the session lock is released (reg→inner order).
        if structural {
            persist(&reg);
        }
    }
}

/// Parse a session target string → a spawner [`Target`]. `"jail:<id>"` →
/// `Target::Jail(id)`; anything else → `Target::SessionJail`.
fn parse_target(target: &str) -> Target {
    match target.strip_prefix("jail:") {
        Some(id) if !id.is_empty() => Target::Jail(id.to_string()),
        _ => Target::SessionJail,
    }
}

/// Resolve a [`Target::SessionJail`] to its concrete spawn target.
///
/// Three cases, in order:
/// 1. `$STOA_SESSION_JAIL` names a jail → route the session through the
///    broker into that jail (broker-routed, correct on a jailed stoad).
/// 2. stoad is itself **jailed** but no session jail is configured → ERROR.
///    A jailed stoad must never `forkpty` a session shell in its OWN jail
///    (`atrium-stoad`, the wrong jail) — refuse instead of doing the wrong
///    thing. The operator sets `STOA_SESSION_JAIL`, or the client uses
///    `--jail`.
/// 3. stoad is **not** jailed (dev/macOS) → `Target::SessionJail`, i.e.
///    `DirectSpawner` `forkpty`s as the current user, no jail.
///
/// NOTE: one configured jail serves all sessions for now — operator-scoped,
/// not yet per-user. The seam generalizes: when the session model wires
/// per-user session jails, it sets this per session (stoa.md §4.5, §17).
fn resolve_session_target() -> std::io::Result<Target> {
    if let Ok(j) = std::env::var("STOA_SESSION_JAIL") {
        if !j.is_empty() {
            return Ok(Target::Jail(j));
        }
    }
    if stoad_is_jailed() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "session target on a jailed stoad: set STOA_SESSION_JAIL or attach with --jail \
             (a jailed stoad will not run a session shell in its own jail)",
        ));
    }
    Ok(Target::SessionJail)
}

/// Is this stoad process itself running inside a jail? (`security.jail.jailed`
/// = 1 in a jail.) On non-FreeBSD (the macOS dev host) we're never jailed.
fn stoad_is_jailed() -> bool {
    #[cfg(target_os = "freebsd")]
    {
        let mut jailed: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        let name = c"security.jail.jailed";
        // SAFETY: sysctlbyname reads the int into `jailed`/`len`.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut jailed as *mut _ as *mut libc::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        rc == 0 && jailed != 0
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        false
    }
}

/// The next shell for a session: an adopted one for an app's console
/// (stoad has no way to start those itself), else [`spawn_for`].
fn next_shell(state: &SessionState, cols: u16, rows: u16, cwd: Option<&str>) -> std::io::Result<PtyShell> {
    if state.target.starts_with("console:") {
        return state.adopted.lock().unwrap().pop().ok_or_else(|| std::io::Error::new(
            std::io::ErrorKind::PermissionDenied, "an app's console gets its shells from portcullisd (a press on Terminal)"));
    }
    spawn_for(&parse_target(&state.target), cols, rows, cwd)
}

/// Spawn the shell for a session target: `Jail(id)` via the portcullisd
/// `BrokerSpawner` (FreeBSD); `SessionJail` via [`resolve_session_target`]
/// (DirectSpawner when unjailed, broker when a session jail is configured,
/// error on a jailed stoad with none).
fn spawn_for(
    target: &Target,
    cols: u16,
    rows: u16,
    cwd: Option<&str>,
) -> std::io::Result<PtyShell> {
    let resolved = match target {
        Target::SessionJail => resolve_session_target()?,
        Target::Jail(_) => target.clone(),
    };
    let spec = SpawnSpec {
        target: resolved.clone(),
        cmd: Vec::new(),
        cols,
        rows,
        cwd: cwd.map(str::to_string),
        env: Vec::new(),
    };
    match resolved {
        Target::SessionJail => DirectSpawner::new().spawn(&spec),
        Target::Jail(_) => spawn_broker(&spec),
    }
}

#[cfg(target_os = "freebsd")]
fn spawn_broker(spec: &SpawnSpec) -> std::io::Result<PtyShell> {
    use stoa_spawn::BrokerSpawner;
    BrokerSpawner::new().spawn(spec)
}
#[cfg(not(target_os = "freebsd"))]
fn spawn_broker(_spec: &SpawnSpec) -> std::io::Result<PtyShell> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "jail target needs the FreeBSD portcullisd broker (BrokerSpawner)",
    ))
}

/// Spawn one window (shell + pty + grid mirror) and start its reader thread.
/// Appends to `inner.windows`; returns the new window's index, or `None` on
/// spawn failure. Caller holds `inner` and decides the failure policy
/// (window 0 → end the session; a Ctrl-B-c window → ignore).
fn spawn_window(
    name: &str,
    state: &Arc<SessionState>,
    inner: &mut Inner,
    udp: &Link,
    reg: &Reg,
    cwd: Option<&str>,
) -> Option<usize> {
    let (cols, rows) = (inner.cols, inner.rows);
    match next_shell(state, cols, rows, cwd) {
        Ok(shell) => {
            let fd = shell.master_fd();
            let _ = shell.resize(cols, rows);
            let widx = inner.windows.len();
            inner.windows.push(Window {
                panes: vec![Pane {
                    pty_fd: fd,
                    shell: Some(shell),
                    term: stoa_term::Terminal::new(cols, rows),
                    alive: true,
                    top: 0,
                    left: 0,
                    prows: rows,
                    pcols: cols,
                }],
                active_pane: 0,
                alive: true,
                divider: None,
            });
            spawn_reader(name, widx, 0, fd, state, udp, reg);
            eprintln!("stoad: session {name:?} window {widx} spawned on port {}", state.port);
            Some(widx)
        }
        Err(e) => {
            eprintln!("stoad: session {name:?} window spawn failed: {e}");
            None
        }
    }
}

/// Spawn a new pane into an existing window at `(top,left,prows,pcols)` and
/// start its reader. Returns the new pane index. Caller holds `inner`.
fn spawn_pane(
    name: &str,
    state: &Arc<SessionState>,
    inner: &mut Inner,
    win_idx: usize,
    region: (u16, u16, u16, u16),
    udp: &Link,
    reg: &Reg,
) -> Option<usize> {
    let (top, left, prows, pcols) = region;
    // Split panes respawn at the shell default (restoring a 2nd pane's cwd is
    // a minor follow-up; the window's primary pane carries cwd).
    match next_shell(state, pcols, prows, None) {
        Ok(shell) => {
            let fd = shell.master_fd();
            let w = inner.windows.get_mut(win_idx)?;
            let pidx = w.panes.len();
            w.panes.push(Pane {
                pty_fd: fd,
                shell: Some(shell),
                term: stoa_term::Terminal::new(pcols, prows),
                alive: true,
                top,
                left,
                prows,
                pcols,
            });
            spawn_reader(name, win_idx, pidx, fd, state, udp, reg);
            Some(pidx)
        }
        Err(e) => {
            eprintln!("stoad: session {name:?} pane spawn failed: {e}");
            None
        }
    }
}

/// Split the active window into two panes (v1: only a single-pane window).
/// The active pane keeps the first half; a new pane fills the second.
fn split_active(
    name: &str,
    state: &Arc<SessionState>,
    inner: &mut Inner,
    udp: &Link,
    reg: &Reg,
    vertical: bool,
) {
    let widx = inner.active;
    let (cols, rows) = (inner.cols, inner.rows);
    match inner.windows.get(widx) {
        Some(w) if w.live_panes() == 1 && w.divider.is_none() => {}
        _ => return, // already split, or nothing to split
    }
    let apane = inner.windows[widx].active_pane;
    let (a_region, b_region, divider) = if vertical {
        let leftw = cols.saturating_sub(1) / 2;
        let rightw = cols.saturating_sub(leftw + 1);
        if leftw < 2 || rightw < 2 {
            return; // too narrow to split
        }
        ((0, 0, rows, leftw), (0, leftw + 1, rows, rightw), Divider::Vertical(leftw))
    } else {
        let toph = rows.saturating_sub(1) / 2;
        let both = rows.saturating_sub(toph + 1);
        if toph < 2 || both < 2 {
            return; // too short to split
        }
        ((0, 0, toph, cols), (toph + 1, 0, both, cols), Divider::Horizontal(toph))
    };
    // Shrink the existing pane to the first half, set the divider.
    let (at, al, ar, ac) = a_region;
    set_pane_region(&mut inner.windows[widx].panes[apane], at, al, ar, ac);
    inner.windows[widx].divider = Some(divider);
    // Spawn the new pane in the second half and focus it.
    if let Some(pidx) = spawn_pane(name, state, inner, widx, b_region, udp, reg) {
        inner.windows[widx].active_pane = pidx;
        inner.need_snapshot = true;
        eprintln!("stoad: session {name:?} window {widx} split ({} panes)", inner.windows[widx].live_panes());
    }
}

/// Switch to the next live pane in the active window.
fn pane_switch(inner: &mut Inner) {
    let widx = inner.active;
    let changed = if let Some(w) = inner.windows.get_mut(widx) {
        let n = w.panes.len();
        match (1..=n).map(|k| (w.active_pane + k) % n).find(|&i| w.panes[i].alive) {
            Some(next) if next != w.active_pane => {
                w.active_pane = next;
                true
            }
            _ => false,
        }
    } else {
        false
    };
    if changed {
        inner.need_snapshot = true;
    }
}

/// Start a reader thread for window `win_idx`'s pane `pane_idx`.
fn spawn_reader(
    name: &str,
    win_idx: usize,
    pane_idx: usize,
    fd: i32,
    state: &Arc<SessionState>,
    udp: &Link,
    reg: &Reg,
) {
    let rstate = state.clone();
    let rudp = udp.try_clone().expect("clone udp");
    let rname = name.to_string();
    let rreg = reg.clone();
    thread::spawn(move || reader(rname, win_idx, pane_idx, fd, rstate, rudp, rreg));
}

/// What a pane's reader does after its shell exits.
enum CloseOutcome {
    /// No live windows left → session ends; carries an optional Bye datagram.
    EndSession(Option<(SocketAddr, Vec<u8>)>),
    /// The active window's view changed (active window closed → switched, or a
    /// pane closed → un-split) → repaint; carries the snapshot.
    Repaint(Option<(SocketAddr, Vec<u8>)>),
    /// A background change → nothing to send.
    Nothing,
}

/// Per-pane pty reader: feed this pane's mirror; if its window is active,
/// stream (single pane) or re-composite (multi-pane) to the client. On shell
/// exit, close the pane (un-split if a sibling survives, else close window).
fn reader(name: String, win_idx: usize, pane_idx: usize, pty_fd: i32, state: Arc<SessionState>, udp: Link, reg: Reg) {
    let mut buf = [0u8; 8192];
    loop {
        // SAFETY: read this pane's pty master into our buffer.
        let n = unsafe { libc::read(pty_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            // Shell exited. Decide the outcome under `inner` (released before
            // touching `reg`, to keep the reg→inner lock order).
            let outcome = {
                let mut inner = state.inner.lock().unwrap();
                let (cols, rows) = (inner.cols, inner.rows);
                let mut window_died = false;
                if let Some(w) = inner.windows.get_mut(win_idx) {
                    if let Some(p) = w.panes.get_mut(pane_idx) {
                        p.alive = false;
                        if let Some(sh) = p.shell.take() {
                            let _ = sh.wait();
                        }
                    }
                    let live = w.live_panes();
                    if live == 0 {
                        w.alive = false;
                        window_died = true;
                    } else if w.divider.is_some() {
                        // A pane of a split closed → the survivor takes the
                        // whole window (un-split).
                        if let Some(surv) = w.panes.iter().position(|p| p.alive) {
                            w.divider = None;
                            w.active_pane = surv;
                            let p = &mut w.panes[surv];
                            p.top = 0;
                            p.left = 0;
                            p.prows = rows;
                            p.pcols = cols;
                            if let Some(sh) = &p.shell {
                                let _ = sh.resize(cols, rows);
                            }
                            p.term.resize(cols, rows);
                        }
                    }
                }
                if window_died {
                    if !inner.windows.iter().any(|w| w.alive) {
                        let bye = inner.last_addr.map(|a| {
                            let wire = seal(&inner.key, inner.tx_seq, CONTROL, &Control::Bye.encode());
                            inner.tx_seq = inner.tx_seq.wrapping_add(1);
                            (a, wire)
                        });
                        CloseOutcome::EndSession(bye)
                    } else if inner.active == win_idx {
                        if let Some(idx) = inner.next_live(0) {
                            inner.active = idx;
                        }
                        CloseOutcome::Repaint(inner.seal_active_snapshot())
                    } else {
                        CloseOutcome::Nothing
                    }
                } else if inner.active == win_idx {
                    // pane closed, window un-split → repaint the survivor
                    CloseOutcome::Repaint(inner.seal_active_snapshot())
                } else {
                    CloseOutcome::Nothing
                }
            };
            match outcome {
                CloseOutcome::EndSession(bye) => {
                    state.dead.store(true, Ordering::SeqCst);
                    reg.lock().unwrap().remove(&name);
                    if let Some((addr, wire)) = bye {
                        let _ = udp.send_to(&wire, addr);
                    }
                    eprintln!("stoad: session {name:?} ended (last window closed)");
                }
                CloseOutcome::Repaint(snap) => {
                    if let Some((addr, wire)) = snap {
                        let _ = udp.send_to(&wire, addr);
                    }
                    eprintln!("stoad: session {name:?} window {win_idx} pane {pane_idx} closed");
                }
                CloseOutcome::Nothing => {}
            }
            // A window/pane closing (or the session ending) changes structure.
            persist(&reg);
            return;
        }
        let bytes = &buf[..n as usize];
        let mut cwd_changed = false;
        let mut clip: Option<String> = None;
        let mut ask: Option<String> = None;
        let out = {
            let mut inner = state.inner.lock().unwrap();
            let (cols, rows) = (inner.cols, inner.rows);
            // A raw-mode client whose terminal sees this pane's bytes as they
            // are answers the program's queries itself; otherwise we do.
            let streamed_raw = !inner.sync && inner.active == win_idx && inner.scroll == 0
                && inner.windows.get(win_idx).map_or(false, |w| w.live_panes() <= 1);
            // Mirror every byte into THIS pane's grid (even when not active),
            // so a switch/split can paint its current screen.
            if let Some(w) = inner.windows.get_mut(win_idx) {
                if let Some(p) = w.panes.get_mut(pane_idx) {
                    // A shell's OSC 7 cwd report arrives in this output stream,
                    // not via a structural control — note a change so it gets
                    // persisted (infrequent: once per `cd`).
                    let before = p.term.grid().cwd().map(str::to_string);
                    p.term.feed(bytes);
                    cwd_changed = p.term.grid().cwd().map(str::to_string) != before;
                    // Answers to the program's queries (cursor position,
                    // device attributes, ...) go back to it: editors wait
                    // on them.
                    let replies = p.term.take_replies();
                    if !replies.is_empty() && !streamed_raw {
                        write_all_fd(p.pty_fd, &replies);
                    }
                    clip = p.term.take_clipboard();
                    ask = p.term.take_ask();
                }
            }
            if clip.is_some() && inner.active == win_idx {
                inner.pending_clip = clip;
            }
            // Only from the pane that has the keys: the answer goes there.
            let has_keys = inner.active == win_idx
                && inner.windows.get(win_idx).and_then(|w| w.active()).is_some_and(|p| p.pty_fd == inner.windows[win_idx].panes[pane_idx].pty_fd);
            // A request that carries the person's data is answered only
            // to a pty reading quietly; one asked from a shell's prompt (or
            // with echo on) is dropped here, never shown.
            // It is also bound to the process group that asked: answers go
            // to that pty only while that group has it, and `more` must
            // come from the group the answer began with.
            let fd = inner.windows[win_idx].panes[pane_idx].pty_fd;
            let ask = ask.filter(|a| {
                if !a.starts_with("pass ") {
                    return true;
                }
                let group = stoa::foreground(fd);
                let ok = stoa::quiet(fd) && group.is_some()
                    && (!a.starts_with("pass more ") || inner.pass_asker == group.map(|g| (fd, g)));
                if !ok {
                    eprintln!("stoad: a pass request from a pty that echoes, or another program; dropped");
                    inner.pass_asker = None;
                } else if has_keys {
                    inner.pass_asker = group.map(|g| (fd, g));
                }
                ok
            });
            if ask.is_some() && has_keys {
                inner.pending_ask = ask;
            }
            // Stream only when this pane's window is active and not scrolled.
            if inner.active == win_idx && inner.scroll == 0 {
                if inner.sync {
                    // Grid-sync: send the minimal StateDiff for the window.
                    inner.seal_sync_update()
                } else {
                let multi = inner.windows.get(win_idx).map_or(false, |w| w.live_panes() > 1);
                if multi {
                    // Re-composite the whole window (both panes are visible).
                    let bytes = inner.windows[win_idx].render(cols, rows);
                    inner.last_addr.map(|a| {
                        let w = seal(&inner.key, inner.tx_seq, OUTPUT, &bytes);
                        inner.tx_seq = inner.tx_seq.wrapping_add(1);
                        (a, w)
                    })
                } else {
                    // Single pane: stream raw (cheap, low-latency).
                    inner.last_addr.map(|a| {
                        let w = seal(&inner.key, inner.tx_seq, OUTPUT, bytes);
                        inner.tx_seq = inner.tx_seq.wrapping_add(1);
                        (a, w)
                    })
                }
                }
            } else {
                None
            }
        };
        if let Some((addr, wire)) = out {
            send_output(&udp, &wire, addr);
        }
        if cwd_changed {
            persist(&reg);
        }
    }
}

fn write_all_fd(fd: i32, mut data: &[u8]) {
    while !data.is_empty() {
        // SAFETY: write from a slice we own.
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        data = &data[n as usize..];
    }
}

#[cfg(test)]
mod persist_tests {
    use super::*;

    #[test]
    fn consoles_are_never_written() {
        assert!(!persisted("console.alice:org.test.stay:1"));
        assert!(!persisted("console.alice:ws_scratch:2"));
        assert!(persisted("main"));
        assert!(persisted("alice-work"));
    }

    fn saved(name: &str, owner: u32) -> stoa::persist::PersistSession {
        stoa::persist::PersistSession {
            name: name.into(),
            owner,
            persona: "personal".into(),
            target: "session".into(),
            cols: 80,
            rows: 24,
            active: 0,
            last_active: 0,
            windows: Vec::new(),
        }
    }

    fn store(tag: &str, sessions: Vec<stoa::persist::PersistSession>) -> Arc<Store> {
        let d = std::env::temp_dir().join(format!("stoad-two-owners-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let st = Arc::new(Store::open_path(&d).unwrap());
        st.save_state(&PersistState { version: stoa::persist::VERSION, sessions }).unwrap();
        st
    }

    /// Two people each have a session called "default": both come back,
    /// each from their own store, and each store is written with its own
    /// alone (stoa.md §5.4a).
    #[test]
    fn two_owners_keep_the_same_name_apart() {
        let reg: Reg = Arc::new(Mutex::new(HashMap::new()));
        let a = store("a", vec![saved("default", 1001)]);
        let b = store("b", vec![saved("default", 1002), saved("other", 1001)]);
        restore_sessions(&reg, &a, Some((1001, "personal")));
        restore_sessions(&reg, &b, Some((1002, "personal")));
        let mut keys: Vec<String> = reg.lock().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["1001/default", "1002/default"], "both restored, and 1001's session in 1002's store is not");
        for (st, owner) in [(&a, 1001), (&b, 1002)] {
            let snap = snapshot_state(&reg, st);
            let got: Vec<(String, u32)> = snap.sessions.iter().map(|s| (s.name.clone(), s.owner)).collect();
            assert_eq!(got, [("default".to_string(), owner)]);
        }
        assert_eq!(shown("1002/default"), "default");
    }

    #[test]
    fn a_session_name_is_one_plain_token() {
        assert!(valid_name("default") && valid_name("alice-work.2"));
        for bad in ["", "a/b", "a b", "console.alice:x:1", "\u{1b}[2J"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn recv_fds_rejects_invalid_max_and_truncation() {
        let (a, b) = UnixStream::pair().unwrap();
        assert!(recv_fds(&a, 0).is_err());
        assert!(recv_fds(&a, 65).is_err());

        // Send 3 fds and receive with max=1: kernel sets MSG_CTRUNC and recv_fds must error.
        let send_fds = |sock: &UnixStream, fds: &[i32]| {
            let mut byte = [0u8; 1];
            let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast(), iov_len: 1 };
            // SAFETY: computing cmsg space for 3 raw fds.
            let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) } as usize;
            let hdr_sz = std::mem::size_of::<libc::cmsghdr>();
            let n_hdrs = space.div_ceil(hdr_sz);
            // SAFETY: zero-initialized aligned cmsghdr backing buffer.
            let mut aligned: Vec<libc::cmsghdr> = unsafe {
                let mut v = Vec::with_capacity(n_hdrs);
                std::ptr::write_bytes(v.as_mut_ptr(), 0, n_hdrs);
                v.set_len(n_hdrs);
                v
            };
            // SAFETY: valid msghdr with valid iov and aligned cmsg buffer.
            unsafe {
                let mut msg: libc::msghdr = std::mem::zeroed();
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = aligned.as_mut_ptr().cast();
                msg.msg_controllen = space as _;
                let c = libc::CMSG_FIRSTHDR(&msg);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
                std::ptr::copy_nonoverlapping(
                    fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(c),
                    std::mem::size_of_val(fds),
                );
                assert!(libc::sendmsg(sock.as_raw_fd(), &msg, 0) > 0);
            }
        };
        let (p1, p2) = UnixStream::pair().unwrap();
        let (p3, _) = UnixStream::pair().unwrap();
        send_fds(&b, &[p1.as_raw_fd(), p2.as_raw_fd(), p3.as_raw_fd()]);
        let err = recv_fds(&a, 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
