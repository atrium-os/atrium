//! `vestibulum` — Atrium's login screen. The first real Pergola app.
//!
//! Opens a fresco-server connection, creates a window, builds a login
//! form (heading + username + password + Sign-in button), runs the
//! event loop. On submit, prints credentials + exits with status 0.
//! Real local-auth (pam_local equivalent) integrates at a later
//! milestone; for D2 the credential capture proves the toolkit
//! end-to-end on screen.
//!
//! Connection:
//!   FRESCO_SOCK env var, default `/tmp/frescod.sock`.
//!
//! Usage (in-VM):
//!   FRESCO_SOCK=/tmp/frescod.sock vestibulum
//!
//! Quit: Esc or close button (not in lock mode).
//!
//! Lock mode (`vestibulum --lock USER`, launched by ostiarius when the
//! session locks; docs/spec/lock-screen.md): "Locked", the user's name, the
//! password field, Unlock, and "Use a security key", which asks ostiarius
//! for `unlock_with_key` (Sigillum's sheet then asks for the key or the
//! passcode). It exits once ostiarius answers ok.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use atrium_chrome::{AppMark, APP_MARK_SIZE};
use fresco_client::Connection;
use fresco_protocol::WindowHints;
use pergola::event::{Event, Key, KeyEventKind};
use pergola::geom::Rect;
use pergola::input::translate;
use pergola::node::Node;
use pergola::theme::{font, space, type_size, Weight};
use pergola::text_edit::TextEdit;
use pergola::view::{Ctx, View};
use pergola::widgets::phosphor;
use pergola::{
    commit, App, Button, FrescoSurface, Mutable, Surface, TextField, TextStyle,
};

/// Vestibulum runs *before* the window manager, so it owns the full
/// framebuffer. The smoke harness fixes 1280×720 (D2 lavapipe lane);
/// real frescod scanout will hand us the display dimensions through
/// the wire (WINDOW_CREATE response with 0×0 → fullscreen) — TODO.
const MAX_OSTIARIUS_REPLY_BYTES: usize = 8192;

fn is_valid_reply_len(len: usize) -> bool {
    len > 0 && len <= MAX_OSTIARIUS_REPLY_BYTES
}

fn credentials_non_empty(user_len: usize, pass_len: usize, locked: bool) -> bool {
    pass_len > 0 && (locked || user_len > 0)
}

const WIN_W: u32 = 1280;
const WIN_H: u32 = 720;

/// Form column — narrow, centered, no panel card. Text + inputs sit
/// directly on `bg_window` (Atrium teal); auto-contrast picks white
/// for the heading/subhead.
const FORM_W: f32 = 480.0;
const FORM_H: f32 = 360.0;
const FORM_X: f32 = (WIN_W as f32 - FORM_W) / 2.0;
const FORM_Y: f32 = (WIN_H as f32 - FORM_H) / 2.0;

/// The alarm band on the lock screen, above the form.
const ALARM_Y: f32 = 48.0;

/// An alarm card and what was pressed on it.
type AlarmCard = praeco::alarms::Card;

#[derive(Clone)]
struct LoginView {
    /// Lock mode: the ringing alarms of the locked user (labels already
    /// left out by Praeco).
    alarms: Mutable<Vec<AlarmCard>>,
    /// Stop (`false`) or Snooze (`true`) pressed on alarm `token`.
    alarm_pressed: Mutable<Option<(u64, bool)>>,
    /// Lock mode: the locked session's user.
    lock: Option<String>,
    /// Lock mode: "Use a security key" was pressed; the main loop asks
    /// ostiarius once the status line is painted.
    key_requested: Mutable<bool>,
    username: Mutable<TextEdit>,
    password: Mutable<TextEdit>,
    status: Mutable<String>,
    /// Set true to break out of the event loop after a successful submit.
    done: Mutable<bool>,
}

impl View for LoginView {
    fn render(&self, ctx: &mut Ctx) {
        let theme = ctx.theme;

        // Window background — Atrium signature deep teal, fullscreen.
        // No panel card: vestibulum is the only thing on screen until
        // login completes, so the form floats directly on the
        // chromatic background. Text + button colors are picked via
        // auto-contrast against `bg_window` so they remain readable
        // regardless of the background's luminance.
        ctx.tree.insert(None, Node::Rect {
            rect: Rect::new(0.0, 0.0, WIN_W as f32, WIN_H as f32),
            fill: theme.bg_window(),
            radius: 0.0,
        });
        let on_bg = theme.text_auto_on(theme.bg_window());

        // Heading with inline Atrium AppMark (visual-language §14.4 & §17).
        let lock = self.lock.is_some();
        AppMark::new(
            if lock { phosphor::LOCK_SIMPLE } else { phosphor::SIGN_IN },
            if lock { "Atrium Lock" } else { "Atrium Login" },
        )
        .render_at(ctx, FORM_X, FORM_Y);

        ctx.tree.insert(None, Node::Text {
            rect: Rect::new(
                FORM_X + APP_MARK_SIZE + space::XS,
                FORM_Y,
                0.0,
                APP_MARK_SIZE,
            ),
            content: match &self.lock {
                Some(u) => format!("Locked: {u}"),
                None => "Sign in to Atrium".into(),
            },
            style: TextStyle {
                family: font::SANS.into(),
                size: type_size::XL,
                weight: Weight::Semibold,
                color: on_bg,
            },
        });

        // Subhead / status line.
        ctx.tree.insert(None, Node::Text {
            rect: Rect::new(
                FORM_X,
                FORM_Y + type_size::XL + space::XS,
                0.0,
                type_size::SM,
            ),
            content: self.status.get_cloned(),
            style: TextStyle {
                family: font::SANS.into(),
                size: type_size::SM,
                weight: Weight::Regular,
                color: on_bg.with_alpha(0.85),
            },
        });

        // Username field (the lock screen knows its user).
        if self.lock.is_none() {
            TextField::new(self.username.clone())
                .placeholder("username")
                .at(FORM_X, FORM_Y + 60.0)
                .width(FORM_W)
                .render(ctx);
        }

        // Password field — masked.
        TextField::new(self.password.clone())
            .placeholder("password")
            .at(FORM_X, FORM_Y + 60.0 + 48.0)
            .width(FORM_W)
            .render(ctx);

        // A ringing alarm (clock.md §5): its time, Stop and Snooze. The
        // sounding one first; its label never shows here.
        let mut alarms = self.alarms.get_cloned();
        alarms.sort_by_key(|c| !c.sounding);
        if let (true, Some(card)) = (self.lock.is_some(), alarms.first()) {
            ctx.tree.insert(None, Node::Text {
                rect: Rect::new(FORM_X, ALARM_Y, 0.0, type_size::XXL),
                content: format!("Alarm  {}", alarm_time(card.due_ms)),
                style: TextStyle { family: font::SANS.into(), size: type_size::XXL, weight: Weight::Semibold, color: on_bg },
            });
            let half = (FORM_W - space::MD) / 2.0;
            let (p, token) = (self.alarm_pressed.clone(), card.token);
            Button::secondary("Stop")
                .at(FORM_X, ALARM_Y + type_size::XXL + space::MD)
                .width(if card.can_snooze { half } else { FORM_W })
                .on_click(move || p.set(Some((token, false))))
                .render(ctx);
            if card.can_snooze {
                let p = self.alarm_pressed.clone();
                Button::secondary("Snooze")
                    .at(FORM_X + half + space::MD, ALARM_Y + type_size::XXL + space::MD)
                    .width(half)
                    .on_click(move || p.set(Some((token, true))))
                    .render(ctx);
            }
        }

        if self.lock.is_some() {
            let password = self.password.clone();
            let status = self.status.clone();
            let done = self.done.clone();
            Button::primary("Unlock")
                .at(FORM_X, FORM_Y + 60.0 + 48.0 * 2.0 + space::MD)
                .width(FORM_W)
                .on_click(move || {
                    let p = password.get_cloned().text().to_string();
                    if !credentials_non_empty(0, p.len(), true) {
                        status.set("enter your password".into());
                        return;
                    }
                    match ostiarius(serde_json::json!({ "op": "unlock", "password": p })) {
                        Ok(_) => done.set(true),
                        Err(e) => status.set(e),
                    }
                })
                .render(ctx);
            let key = self.key_requested.clone();
            let status = self.status.clone();
            Button::secondary("Use a security key")
                .at(FORM_X, FORM_Y + 60.0 + 48.0 * 3.0 + space::MD * 2.0)
                .width(FORM_W)
                .on_click(move || {
                    status.set("Follow the prompt for your security key.".into());
                    key.set(true);
                })
                .render(ctx);
            return;
        }

        // Sign-in button.
        let username = self.username.clone();
        let password = self.password.clone();
        let status = self.status.clone();
        let done = self.done.clone();
        Button::primary("Sign in")
            .at(FORM_X, FORM_Y + 60.0 + 48.0 * 2.0 + space::MD)
            .width(FORM_W)
            .on_click(move || {
                let u = username.get_cloned().text().to_string();
                let p = password.get_cloned().text().to_string();
                if !credentials_non_empty(u.len(), p.len(), false) {
                    status.set("enter both fields".into());
                    return;
                }
                // Hand the credential to ostiarius (the doorkeeper): it
                // authenticates and launches the human's jailed session
                // (Forum + chrome). On success vestibulum hands over the seat
                // and exits; on failure it shows the error and stays.
                match session_handoff(&u, &p) {
                    Ok(active) => {
                        status.set(format!("welcome, {active}"));
                        done.set(true);
                    }
                    Err(e) => status.set(e),
                }
            })
            .render(ctx);
    }
}

/// An alarm's local time, `HH:MM`.
fn alarm_time(due_ms: u64) -> String {
    match praeco::quiet::LocalClock::at_unix(due_ms / 1000) {
        Some(c) => format!("{:02}:{:02}", c.minute_of_day / 60, c.minute_of_day % 60),
        None => String::new(),
    }
}

/// Praeco's alarm socket (`VESTIBULUM_ALARM_SOCKET` overrides).
fn alarm_socket() -> String {
    std::env::var("VESTIBULUM_ALARM_SOCKET").unwrap_or_else(|_| praeco::alarm_desk::SOCKET.into())
}

/// Lock mode: forward the locked user's alarm cards until the screen
/// unlocks; with no socket or on a drop, none, then retry.
fn listen_alarms(user: String, tx: std::sync::mpsc::Sender<Vec<AlarmCard>>) {
    use aqueduct::{flag, Connection};
    use praeco::proto::{op, status, CLASS};
    loop {
        if let Ok(mut c) = Connection::connect(&alarm_socket()) {
            if c.send_message(CLASS, op::ALARM_LISTEN, flag::RESPONSE_EXPECTED, &[]).is_ok() {
                while let Ok(m) = c.recv_message() {
                    if m.flags & flag::IS_RESPONSE != 0 {
                        if m.payload.first() != Some(&status::OK) {
                            break;
                        }
                        continue;
                    }
                    if m.op != op::ALARM_CARDS {
                        continue;
                    }
                    let Ok(mut cards) = postcard::from_bytes::<Vec<AlarmCard>>(&m.payload) else { break };
                    cards.retain(|c| c.owner == user);
                    cards.truncate(8);
                    if tx.send(cards).is_err() {
                        return;
                    }
                }
            }
        }
        if tx.send(Vec::new()).is_err() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// Stop or Snooze from the lock screen. Praeco takes it from this uid
/// only while the alarm's owner is locked; frescod gives the lock
/// screen alone input then, so no press grant is sent.
fn answer_alarm(token: u64, snooze: bool) {
    use aqueduct::{flag, Connection};
    use praeco::proto::{op, CLASS};
    let act = praeco::alarms::Act { token, snooze, press: [0; 16] };
    let sent = Connection::connect(&alarm_socket()).and_then(|mut c| {
        let body = postcard::to_stdvec(&act).map_err(std::io::Error::other)?;
        c.send_message(CLASS, op::ALARM_ACT, flag::RESPONSE_EXPECTED, &body)?;
        c.recv_message()
    });
    match sent.map(|m| m.payload.first().copied()) {
        Ok(Some(0)) => {}
        Ok(st) => log::warn!("vestibulum: Praeco refused alarm {token} ({st:?})"),
        Err(e) => log::warn!("vestibulum: alarm {token}: {e}"),
    }
}

/// Hand the authenticated credential to ostiarius over its control socket
/// (`$OSTIARIUS_SOCK`, default `/atrium/sockets/ostiarius/ostiarius.sock`) — one
/// newline-delimited JSON `login` request, one reply. ostiarius authenticates +
/// launches the human's jailed session (Forum + chrome). Returns the active
/// human on success, or a human-readable error (which the form shows).
/// The default lives under /atrium/sockets so a jailed vestibulum (real root,
/// not path=/) reaches it via the same ro service-socket mount as frescod —
/// jaild scrubs env, so the in-jail process relies on this default.
fn session_handoff(user: &str, password: &str) -> Result<String, String> {
    let r = ostiarius(serde_json::json!({
        "op": "login", "user": user, "password": password, "frontend": "gui",
    }))?;
    Ok(r.unwrap_or_else(|| user.to_string()))
}

/// One request to ostiarius's control socket, one reply: the active user
/// on ok, or the error the form shows.
fn ostiarius(req: serde_json::Value) -> Result<Option<String>, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let sock = std::env::var("OSTIARIUS_SOCK")
        .unwrap_or_else(|_| "/atrium/sockets/ostiarius/ostiarius.sock".to_string());
    let stream = UnixStream::connect(&sock)
        .map_err(|e| format!("session manager unavailable: {e}"))?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;

    let mut line = req.to_string();
    line.push('\n');
    writer.write_all(line.as_bytes()).map_err(|e| e.to_string())?;

    let mut resp = String::new();
    let limited = std::io::Read::take(stream, (MAX_OSTIARIUS_REPLY_BYTES + 1) as u64);
    BufReader::new(limited).read_line(&mut resp).map_err(|e| e.to_string())?;
    if !is_valid_reply_len(resp.len()) {
        return Err("reply exceeds bound or is empty".into());
    }
    let v: serde_json::Value =
        serde_json::from_str(resp.trim()).map_err(|e| format!("bad reply: {e}"))?;
    match v.get("status").and_then(|s| s.as_str()) {
        Some("ok") => Ok(v.get("active").and_then(|a| a.as_str()).map(str::to_string)),
        _ => Err(v
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("login failed")
            .to_string()),
    }
}

/// Whether a window-lifecycle event exits the event loop.
/// In `--lock` mode, `CloseRequested` and `Esc` (`0x29`) are strictly ignored:
/// only an `ostiarius` unlock (`status == "ok"`) sets `done = true`.
fn should_exit_on_event(ev: &fresco_client::Event, locked: bool) -> bool {
    if locked {
        return false;
    }
    matches!(
        ev,
        fresco_client::Event::CloseRequested { .. }
            | fresco_client::Event::Key { hid_usage: 0x29, pressed: true, .. }
    )
}

fn main() -> std::io::Result<()> {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let lock = match args.next().as_deref() {
        Some("--lock") => Some(args.next().unwrap_or_default()),
        _ => None,
    };

    // $FRESCO_SOCK overrides (dev/harness); otherwise resolve like every other
    // client — connect_default() finds the canonical in-jail socket
    // (/atrium/sockets/fresco/fresco.sock) the graphics-cap mount provides, then
    // the dev fallback. (jaild doesn't pass FRESCO_SOCK into the jail, so the
    // booted-jailed vestibulum relies on this path.)
    // Connect to frescod. ostiarius gates our launch on frescod being ready
    // (its connect-probe), so the first attempt normally succeeds; the couple of
    // retries here only absorb a brief jitter window. We deliberately FAIL FAST
    // (3 tries, then die) rather than spin forever — vestibulum is a supervised
    // service (restart=on-crash), so a persistent failure is the supervisor's to
    // recover, not ours to mask.
    let connect = || match std::env::var("FRESCO_SOCK") {
        Ok(s) => Connection::connect(&s),
        Err(_) => Connection::connect_default(),
    };
    const TRIES: u32 = 3;
    let mut conn = {
        let mut attempt = 1;
        loop {
            match connect() {
                Ok(c) => break c,
                Err(_) if attempt < TRIES => {
                    log::info!("vestibulum: frescod not ready (try {attempt}/{TRIES}), retrying…");
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                Err(e) => {
                    log::error!("vestibulum: frescod unreachable after {TRIES} tries: {e}");
                    return Err(e);
                }
            }
        }
    };

    // Create a window.
    let window_id = conn.window_create(WIN_W, WIN_H, "Atrium", WindowHints::default())?;
    log::info!("vestibulum: window_id={window_id}");

    // Build app + view.
    let dirty = Arc::new(AtomicBool::new(true));
    let username = Mutable::with_dirty(TextEdit::default(), Arc::clone(&dirty));
    let password = Mutable::with_dirty(TextEdit::default().secret(true), Arc::clone(&dirty));
    let hint = if lock.is_some() { "Enter your password, or use a security key." } else { "Use your local account password." };
    let status   = Mutable::with_dirty(hint.to_string(), Arc::clone(&dirty));
    let key_requested = Mutable::with_dirty(false, Arc::clone(&dirty));
    let done     = Mutable::with_dirty(false, Arc::clone(&dirty));

    let locked = lock.is_some();
    let alarms = Mutable::with_dirty(Vec::new(), Arc::clone(&dirty));
    let alarm_pressed = Mutable::with_dirty(None, Arc::clone(&dirty));
    let (alarm_tx, alarm_rx) = std::sync::mpsc::channel();
    if let Some(user) = lock.clone() {
        std::thread::spawn(move || listen_alarms(user, alarm_tx));
    }
    let view = LoginView {
        alarms: alarms.clone(),
        alarm_pressed: alarm_pressed.clone(),
        lock,
        key_requested: key_requested.clone(),
        username: username.clone(),
        password: password.clone(),
        status: status.clone(),
        done: done.clone(),
    };

    let mut app = App::new_with_flag(view, dirty);
    let mut surface = FrescoSurface::new(conn, window_id);

    // Initial paint.
    let deltas = app.tick();
    commit(&mut surface, &deltas)?;
    surface.present()?;

    // Event loop. wait_event blocks; pass None for "no timeout."
    // Locked, the loop also looks for alarm cards a few times a second.
    let wait = locked.then(|| std::time::Duration::from_millis(250));
    while !done.get() {
        let mut cards = None;
        while let Ok(c) = alarm_rx.try_recv() {
            cards = Some(c);
        }
        if let Some(c) = cards {
            if alarms.get_cloned() != c {
                alarms.set(c);
            }
        }
        if let Some((token, snooze)) = alarm_pressed.get_cloned() {
            alarm_pressed.set(None);
            std::thread::spawn(move || answer_alarm(token, snooze));
        }
        let deltas = app.tick();
        if !deltas.is_empty() {
            commit(&mut surface, &deltas)?;
            surface.present()?;
        }
        let ev = match surface.connection().wait_event(wait)? {
            Some(ev) => ev,
            None => continue,
        };

        // Handle window-lifecycle events at the loop level.
        // The lock screen does not close: only an unlock ends it.
        if should_exit_on_event(&ev, locked) {
            match &ev {
                fresco_client::Event::CloseRequested { .. } => {
                    log::info!("vestibulum: close requested, exiting");
                }
                fresco_client::Event::Key { hid_usage: 0x29, pressed: true, .. } => {
                    // Esc — quit.
                    log::info!("vestibulum: Esc pressed, exiting");
                }
                _ => {}
            }
            break;
        }

        // Translate + dispatch into Pergola.
        if let Some(pergola_ev) = translate(&ev) {
            // Special case Tab to move focus between username/password.
            // (Phase-3.5+ Tab navigation lands toolkit-side; here we're
            // pre-empting it locally for the MVP.)
            if let Event::Key { kind: KeyEventKind::Down, key: Key::Tab, .. } = &pergola_ev {
                // No-op for now — focus management isn't yet
                // sequenced; the user clicks the desired field.
            }
            app.handle_event(pergola_ev);
        }

        // Re-render if anything changed.
        let deltas = app.tick();
        if !deltas.is_empty() {
            commit(&mut surface, &deltas)?;
            surface.present()?;
        }

        // "Use a security key", once its status line is on screen: this
        // waits while Sigillum's sheet runs the ceremony.
        if key_requested.get() {
            key_requested.set(false);
            match ostiarius(serde_json::json!({ "op": "unlock_with_key" })) {
                Ok(_) => done.set(true),
                Err(e) => status.set(e),
            }
            let deltas = app.tick();
            if !deltas.is_empty() {
                commit(&mut surface, &deltas)?;
                surface.present()?;
            }
        }
    }

    log::info!("vestibulum: shutdown");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::theme::Semantic;

    fn make_app(lock: Option<&str>) -> (App<LoginView>, Mutable<bool>, Mutable<TextEdit>) {
        let dirty = Arc::new(AtomicBool::new(true));
        let username = Mutable::with_dirty(TextEdit::default(), Arc::clone(&dirty));
        let password = Mutable::with_dirty(TextEdit::default().secret(true), Arc::clone(&dirty));
        let hint = if lock.is_some() {
            "Enter your password, or use a security key."
        } else {
            "Use your local account password."
        };
        let status = Mutable::with_dirty(hint.to_string(), Arc::clone(&dirty));
        let key_requested = Mutable::with_dirty(false, Arc::clone(&dirty));
        let done = Mutable::with_dirty(false, Arc::clone(&dirty));

        let view = LoginView {
            alarms: Mutable::with_dirty(Vec::new(), Arc::clone(&dirty)),
            alarm_pressed: Mutable::with_dirty(None, Arc::clone(&dirty)),
            lock: lock.map(str::to_string),
            key_requested,
            username,
            password: password.clone(),
            status,
            done: done.clone(),
        };
        (App::new_with_flag(view, dirty), done, password)
    }

    /// The view and its app, sharing state.
    fn make_view(lock: Option<&str>) -> (App<LoginView>, LoginView) {
        let dirty = Arc::new(AtomicBool::new(true));
        let m = |s: &str| Mutable::with_dirty(s.to_string(), Arc::clone(&dirty));
        let view = LoginView {
            alarms: Mutable::with_dirty(Vec::new(), Arc::clone(&dirty)),
            alarm_pressed: Mutable::with_dirty(None, Arc::clone(&dirty)),
            lock: lock.map(str::to_string),
            key_requested: Mutable::with_dirty(false, Arc::clone(&dirty)),
            username: Mutable::with_dirty(TextEdit::default(), Arc::clone(&dirty)),
            password: Mutable::with_dirty(TextEdit::default().secret(true), Arc::clone(&dirty)),
            status: m(""),
            done: Mutable::with_dirty(false, Arc::clone(&dirty)),
        };
        (App::new_with_flag(view.clone(), dirty), view)
    }

    fn assert_chrome_invariants(
        app: &App<LoginView>,
        theme: Semantic,
        expected_icon: char,
        expected_heading: &str,
    ) {
        let tree = app.tree();
        assert!(
            tree.len() < 600,
            "scene ops budget exceeded: {} >= 600",
            tree.len()
        );

        let mut saw_window_bg = false;
        let mut saw_panel_card = false;
        let mut saw_mark_border = false;
        let mut saw_mark_bg = false;
        let mut saw_mark_glyph = false;
        let mut heading_x: Option<f32> = None;
        let mut accent_cta_count = 0usize;

        let icon_str = expected_icon.to_string();
        let on_bg = theme.text_auto_on(theme.bg_window());

        for (_, node) in tree.iter() {
            match node {
                Node::Rect { rect, fill, radius } => {
                    if *rect == Rect::new(0.0, 0.0, WIN_W as f32, WIN_H as f32)
                        && *fill == theme.bg_window()
                    {
                        saw_window_bg = true;
                    }
                    // Trusted §14.4 surface floats directly on bg_window() with no panel card.
                    if *fill == theme.bg_elevated() && rect.w() >= FORM_W && rect.h() >= FORM_H {
                        saw_panel_card = true;
                    }
                    if *rect == Rect::new(FORM_X, FORM_Y, APP_MARK_SIZE, APP_MARK_SIZE)
                        && *fill == theme.brand_border()
                        && (*radius - atrium_chrome::APP_MARK_RADIUS).abs() < 0.01
                    {
                        saw_mark_border = true;
                    }
                    if *fill == theme.brand_bg()
                        && rect.x() >= FORM_X
                        && rect.x() + rect.w() <= FORM_X + APP_MARK_SIZE
                        && rect.y() >= FORM_Y
                        && rect.y() + rect.h() <= FORM_Y + APP_MARK_SIZE
                    {
                        saw_mark_bg = true;
                    }
                    if *fill == theme.accent_fill() {
                        accent_cta_count += 1;
                    }
                }
                Node::Text { rect, content, style } => {
                    if content == &icon_str
                        && style.family == font::ICONS
                        && style.color == theme.brand_fg()
                    {
                        saw_mark_glyph = true;
                    }
                    if content == expected_heading && style.color == on_bg {
                        heading_x = Some(rect.x());
                    }
                }
                _ => {}
            }
        }

        assert!(saw_window_bg, "missing fullscreen bg_window() trusted surface");
        assert!(!saw_panel_card, "trusted §14.4 surface must not draw a panel card");
        assert!(saw_mark_border, "missing AppMark border rect at (FORM_X, FORM_Y)");
        assert!(saw_mark_bg, "missing AppMark brand_bg fill");
        assert!(
            saw_mark_glyph,
            "missing AppMark Phosphor glyph U+{:04X}",
            expected_icon as u32
        );
        let hx = heading_x.expect("missing auto-contrast heading text");
        assert!(
            hx >= FORM_X + APP_MARK_SIZE + space::XS - 0.01,
            "heading x={hx} overlaps AppMark ending at {}",
            FORM_X + APP_MARK_SIZE
        );
        assert!(
            accent_cta_count <= 1,
            "expected <= 1 accent_fill CTA, found {accent_cta_count}"
        );
        assert_eq!(accent_cta_count, 1, "expected exactly 1 primary CTA");
    }

    #[test]
    fn login_view_chrome_and_theme_flip() {
        let (mut app, _, password) = make_app(None);
        assert!(password.get_cloned().is_secret(), "password field must be secret");

        let deltas = app.tick();
        assert!(!deltas.is_empty());
        assert_chrome_invariants(&app, Semantic::LIGHT, phosphor::SIGN_IN, "Sign in to Atrium");

        app.set_theme(Semantic::DARK);
        let deltas = app.tick();
        assert!(!deltas.is_empty());
        assert_chrome_invariants(&app, Semantic::DARK, phosphor::SIGN_IN, "Sign in to Atrium");
    }

    #[test]
    fn lock_view_chrome_theme_flip_and_close_esc_ignored() {
        let (mut app, done, password) = make_app(Some("alice"));
        assert!(password.get_cloned().is_secret(), "password field must be secret");

        let deltas = app.tick();
        assert!(!deltas.is_empty());
        assert_chrome_invariants(&app, Semantic::LIGHT, phosphor::LOCK_SIMPLE, "Locked: alice");

        app.set_theme(Semantic::DARK);
        let deltas = app.tick();
        assert!(!deltas.is_empty());
        assert_chrome_invariants(&app, Semantic::DARK, phosphor::LOCK_SIMPLE, "Locked: alice");

        let close = fresco_client::Event::CloseRequested { window_id: 1 };
        let esc_down = fresco_client::Event::Key {
            window_id: 1,
            hid_usage: 0x29,
            pressed: true,
            modifiers: 0,
            activation: [0; 16],
            repeat: false,
        };
        let esc_up = fresco_client::Event::Key {
            window_id: 1,
            hid_usage: 0x29,
            pressed: false,
            modifiers: 0,
            activation: [0; 16],
            repeat: false,
        };

        // In --lock mode, CloseRequested and Esc MUST be strictly ignored.
        assert!(!should_exit_on_event(&close, true));
        assert!(!should_exit_on_event(&esc_down, true));
        assert!(!should_exit_on_event(&esc_up, true));

        // Dispatching Esc into Pergola in lock mode must also leave done == false.
        if let Some(pergola_ev) = translate(&esc_down) {
            app.handle_event(pergola_ev);
        }
        assert!(!done.get(), "Esc must not dismiss lock screen");

        // In login mode (unlocked), CloseRequested and Esc press exit as expected.
        assert!(should_exit_on_event(&close, false));
        assert!(should_exit_on_event(&esc_down, false));
        assert!(!should_exit_on_event(&esc_up, false));
    }
    #[test]
    fn the_lock_screen_shows_a_ringing_alarm_with_stop_and_snooze() {
        let (mut app, view) = make_view(Some("mina"));
        view.alarms.set(vec![AlarmCard { token: 5, owner: "mina".into(), app: "org.atrium.clock".into(), label: String::new(), due_ms: 0, sounding: true, can_snooze: true, persona: None }]);
        app.tick();
        let (mut stop, mut snooze) = (false, false);
        for y in (ALARM_Y as i32..ALARM_Y as i32 + 120).step_by(4) {
            for x in (FORM_X as i32..(FORM_X + FORM_W) as i32).step_by(8) {
                let at = pergola::geom::Point::new(x as f32, y as f32);
                app.handle_event(Event::PointerDown { at });
                app.handle_event(Event::PointerUp { at });
                if let Some((t, sn)) = view.alarm_pressed.get_cloned() {
                    view.alarm_pressed.set(None);
                    assert_eq!(t, 5);
                    if sn { snooze = true } else { stop = true }
                }
            }
        }
        assert!(stop && snooze, "stop {stop}, snooze {snooze}");
        // Outside lock mode there is no alarm band.
        let (mut login, v) = make_view(None);
        v.alarms.set(view.alarms.get_cloned());
        login.tick();
        for x in (FORM_X as i32..(FORM_X + FORM_W) as i32).step_by(8) {
            let at = pergola::geom::Point::new(x as f32, ALARM_Y + type_size::XXL + space::MD + 10.0);
            login.handle_event(Event::PointerDown { at });
            login.handle_event(Event::PointerUp { at });
        }
        assert_eq!(v.alarm_pressed.get_cloned(), None);
    }

}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn credential_and_reply_bounds_and_lock_guard() {
        assert!(!credentials_non_empty(0, 0, false));
        assert!(!credentials_non_empty(5, 0, false));
        assert!(!credentials_non_empty(0, 4, false));
        assert!(credentials_non_empty(5, 4, false));
        assert!(credentials_non_empty(0, 4, true));
        assert!(!credentials_non_empty(5, 0, true));

        assert!(!is_valid_reply_len(0));
        assert!(is_valid_reply_len(1));
        assert!(is_valid_reply_len(MAX_OSTIARIUS_REPLY_BYTES));
        assert!(!is_valid_reply_len(MAX_OSTIARIUS_REPLY_BYTES + 1));

        let esc = fresco_client::Event::Key {
            window_id: 1,
            hid_usage: 0x29,
            pressed: true,
            modifiers: 0,
            activation: [0; 16],
            repeat: false,
        };
        assert!(!should_exit_on_event(&esc, true));
        assert!(should_exit_on_event(&esc, false));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_locked_mode_never_exits_on_event() {
        let wid: u32 = kani::any();
        let pressed: bool = kani::any();
        let hid_usage: u16 = kani::any();
        let close = fresco_client::Event::CloseRequested { window_id: wid };
        let key = fresco_client::Event::Key {
            window_id: wid,
            hid_usage,
            pressed,
            modifiers: 0,
            activation: [0; 16],
            repeat: false,
        };
        assert!(!should_exit_on_event(&close, true));
        assert!(!should_exit_on_event(&key, true));
        assert_eq!(should_exit_on_event(&key, false), pressed && hid_usage == 0x29);
    }

    #[kani::proof]
    fn verify_credentials_non_empty() {
        let u: usize = kani::any();
        let p: usize = kani::any();
        let locked: bool = kani::any();
        let ok = credentials_non_empty(u, p, locked);
        if p == 0 {
            assert!(!ok);
        } else if locked {
            assert!(ok);
        } else {
            assert_eq!(ok, u > 0);
        }
    }

    #[kani::proof]
    fn verify_is_valid_reply_len() {
        let len: usize = kani::any();
        assert_eq!(
            is_valid_reply_len(len),
            len > 0 && len <= MAX_OSTIARIUS_REPLY_BYTES
        );
    }

}
