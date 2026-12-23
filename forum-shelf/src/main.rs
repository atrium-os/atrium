//! forum-shelf — subscribes to praecod, watches live reminders, enforces
//! authoritative seat, quiet-hours, and lock-screen redaction, and draws toasts.
//!
//! praecod: `praeco::client::socket()`. Runs as a chrome surface; frescod's
//! notification layer (tabula.md §5.2) keeps it above app windows, clamped to
//! its band.

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
mod desktop {
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use aqueduct::{flag, Connection};
    use forum_shelf::{AlarmCard, AlarmPress, LocalClock, Pressed, Shelf, ShelfView};
    use fresco_protocol::{WindowHints, WmRole};
    use pergola::reactive::Mutable;
    use pergola::{App, SizeSpec, StepResult, Window, WindowDesc};
    use praeco::proto::{self, op, status, Event, Notification};

    enum ShelfInput {
        Event(Event),
        Alarms(Vec<AlarmCard>),
        /// The sounding alarm plays only at Choragus' floor.
        Floored(Option<u64>),
        Reminder(Notification),
        Disconnected,
    }

    /// Subscribe and forward events until the connection ends; then retry.
    fn listen(path: String, tx: mpsc::Sender<ShelfInput>, waker: Option<pergola::window::Waker>) {
        let send = |msg: ShelfInput| -> bool {
            let ok = tx.send(msg).is_ok();
            if ok {
                if let Some(w) = &waker {
                    w.wake();
                }
            }
            ok
        };
        loop {
            if let Ok(mut c) = Connection::connect(&path) {
                if c.send_message(proto::CLASS, op::SUBSCRIBE, flag::RESPONSE_EXPECTED, &[])
                    .is_ok()
                {
                    while let Ok(m) = c.recv_message() {
                        if m.flags & flag::IS_RESPONSE != 0 {
                            if m.payload.first() != Some(&status::OK) {
                                eprintln!("forum-shelf: praecod refused the subscription");
                                let _ = send(ShelfInput::Disconnected);
                                return;
                            }
                            continue;
                        }
                        if m.op == op::EV {
                            if let Ok(ev) = postcard::from_bytes::<Event>(&m.payload) {
                                if !send(ShelfInput::Event(ev)) {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            if !send(ShelfInput::Disconnected) {
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Praeco's alarm cards (clock.md §5): listen on the alarm socket and
    /// forward each set; with no socket or on a drop, no cards, then retry.
    fn listen_alarms(path: String, tx: mpsc::Sender<ShelfInput>, waker: Option<pergola::window::Waker>) {
        let send = |cards: Vec<AlarmCard>| -> bool {
            let ok = tx.send(ShelfInput::Alarms(cards)).is_ok();
            if let Some(w) = waker.as_ref().filter(|_| ok) {
                w.wake();
            }
            ok
        };
        loop {
            if let Ok(mut c) = Connection::connect(&path) {
                if c.send_message(proto::CLASS, op::ALARM_LISTEN, flag::RESPONSE_EXPECTED, &[]).is_ok() {
                    while let Ok(m) = c.recv_message() {
                        if m.flags & flag::IS_RESPONSE != 0 {
                            if m.payload.first() != Some(&status::OK) {
                                eprintln!("forum-shelf: praecod refused the alarm cards");
                                break;
                            }
                            continue;
                        }
                        if m.op == op::ALARM_CARDS {
                            let Ok(cards) = postcard::from_bytes::<Vec<AlarmCard>>(&m.payload) else { break };
                            if !send(cards) {
                                return;
                            }
                        }
                    }
                }
            }
            if !send(Vec::new()) {
                return;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Stop or Snooze on an alarm card: frescod grants the click to this
    /// shelf's own uid, and Praeco spends it with the answer.
    fn answer_alarm(path: &str, activation: &str, p: AlarmPress) {
        use fresco_protocol::activation::{purpose, Grant, GrantResult};
        let Some(press) = p.press else {
            eprintln!("forum-shelf: alarm {}: no press with the click", p.token);
            return;
        };
        // SAFETY: getuid has no preconditions and cannot fail.
        let me = unsafe { libc::getuid() };
        let token = match tabula::gate::Frescod::new(activation).grant(Grant { token: press, for_uid: me, purpose: purpose::ACTION }) {
            GrantResult::Ok { token } => token,
            GrantResult::Refused { reason } => {
                eprintln!("forum-shelf: alarm {}: frescod granted no press ({reason})", p.token);
                return;
            }
        };
        let act = praeco::alarms::Act { token: p.token, snooze: p.snooze, press: token };
        let sent = Connection::connect(path).and_then(|mut c| {
            let body = postcard::to_stdvec(&act).map_err(std::io::Error::other)?;
            c.send_message(proto::CLASS, op::ALARM_ACT, flag::RESPONSE_EXPECTED, &body)?;
            c.recv_message()
        });
        match sent.as_ref().map(|m| m.payload.first().copied()) {
            Ok(Some(status::OK)) => {}
            Ok(st) => eprintln!("forum-shelf: praecod refused alarm {} ({st:?})", p.token),
            Err(e) => eprintln!("forum-shelf: alarm {}: {e}", p.token),
        }
    }

    /// Tell Praeco that alarm `token`'s sound couldn't play; its app then
    /// says so another way.
    fn unheard(alarm_path: &str, token: u64) {
        let sent = Connection::connect(alarm_path).and_then(|mut c| {
            c.send_message(proto::CLASS, op::ALARM_UNHEARD, flag::RESPONSE_EXPECTED, &token.to_le_bytes())?;
            c.recv_message()
        });
        if let Err(e) = sent {
            eprintln!("forum-shelf: alarm {token} unheard, and Praeco couldn't be told: {e}");
        }
    }

    /// The sounding alarm card's sound (clock.md §5), through Choragus as
    /// an alarm stream (not muted by the master or the shelf's own level).
    /// `rx` says which card sounds (None: quiet).
    fn sound(rx: mpsc::Receiver<Option<u64>>, alarm_path: String, tx: mpsc::Sender<ShelfInput>, waker: Option<pergola::window::Waker>) {
        use lyra_protocol::client::{Client, Stream};
        use lyra_protocol::wire::{Role, StreamParams, ToApp};
        let floored = |token: Option<u64>| {
            if tx.send(ShelfInput::Floored(token)).is_ok() {
                if let Some(w) = &waker {
                    w.wake();
                }
            }
        };
        let path = std::env::var("SHELF_AUDIO_SOCKET").unwrap_or_else(|_| "/atrium/sockets/audio/audio.sock".into());
        let mut want: Option<u64> = None;
        let mut playing: Option<(u64, Client, Stream, u64)> = None;
        let mut failed: Option<(u64, Instant)> = None;
        let mut told: Option<u64> = None;
        loop {
            let got = if playing.is_some() { rx.recv_timeout(Duration::from_millis(20)) } else { rx.recv_timeout(Duration::from_secs(5)) };
            match got {
                Ok(w) => want = w,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            while let Ok(w) = rx.try_recv() {
                want = w;
            }
            if playing.as_ref().map(|p| p.0) != want {
                if let Some((_, mut c, s, _)) = playing.take() {
                    let _ = c.flush(&s);
                    let _ = c.close(s);
                    floored(None);
                }
                let retry = failed.is_none_or(|(t, at)| Some(t) != want || at.elapsed() > Duration::from_secs(5));
                if let (Some(token), true) = (want, retry) {
                    let opened = Client::connect(&path, None).and_then(|mut c| {
                        let s = c.open(StreamParams { role: Role::Alarm, rate: c.device_rate, channels: 1, buffer_ms: 200, label: "Alarm".into() })?;
                        Ok((c, s))
                    });
                    match opened {
                        Ok((mut c, s)) => {
                            let n = s.writable() as usize;
                            s.write(&forum_shelf::chime::samples(s.rate, 0, n));
                            match c.start(&s) {
                                Ok(()) => {
                                    eprintln!("forum-shelf: alarm {token} sounding at {} Hz", s.rate);
                                    playing = Some((token, c, s, n as u64));
                                }
                                Err(e) => {
                                    eprintln!("forum-shelf: alarm sound: {e}");
                                    failed = Some((token, Instant::now()));
                                    if told != Some(token) {
                                        told = Some(token);
                                        unheard(&alarm_path, token);
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("forum-shelf: alarm sound: {e}");
                            failed = Some((token, Instant::now()));
                            if told != Some(token) {
                                told = Some(token);
                                unheard(&alarm_path, token);
                            }
                        }
                    }
                }
            }
            if let Some((token, c, s, frame)) = playing.as_mut() {
                let n = s.writable() as usize;
                if n > 0 {
                    *frame += s.write(&forum_shelf::chime::samples(s.rate, *frame, n));
                }
                // Bounded: at most a few events a tick from one stream.
                for _ in 0..8 {
                    match c.try_event() {
                        Ok(Some(ToApp::AlarmFloored { stream, floored: f })) if stream == s.id => floored(f.then_some(*token)),
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
    }

    /// Watch live transient reminders from praecod; reconnect on empty timeout
    /// and back off on refusal or disconnect.
    fn watch_reminders(path: String, tx: mpsc::Sender<ShelfInput>, waker: Option<pergola::window::Waker>) {
        let sock = Path::new(&path);
        loop {
            match praeco::reminders::watch(sock, || {}) {
                Ok(Some(n)) => {
                    if tx.send(ShelfInput::Reminder(n)).is_err() {
                        return;
                    }
                    if let Some(w) = &waker {
                        w.wake();
                    }
                }
                Ok(None) => continue,
                Err(_) => std::thread::sleep(Duration::from_secs(2)),
            }
        }
    }

    /// The person pressed an action on `n`: grant the press, tell praecod,
    /// start the app if it isn't listening. Off the drawing thread.
    fn act(praeco: &str, activation: &str, n: &proto::Notification, p: Pressed) {
        use fresco_protocol::activation::{purpose, Grant, GrantResult};
        let Some(press) = p.press else {
            eprintln!(
                "forum-shelf: action {:?} on {}: no press with the click",
                p.action, p.id
            );
            return;
        };
        let token = match tabula::gate::Frescod::new(activation).grant(Grant {
            token: press,
            for_uid: n.uid,
            purpose: purpose::ACTION,
        }) {
            GrantResult::Ok { token } => token,
            GrantResult::Refused { reason } => {
                eprintln!(
                    "forum-shelf: action {:?} on {}: frescod granted no press ({reason})",
                    p.action, p.id
                );
                return;
            }
        };
        match praeco::client::act(Path::new(praeco), p.id, &p.action, token) {
            Ok(status::OK) => eprintln!(
                "forum-shelf: action {:?} on {} for {}: delivered",
                p.action, p.id, n.app
            ),
            Ok(status::NOT_RUNNING) => {
                eprintln!(
                    "forum-shelf: action {:?} on {} for {}: starting it",
                    p.action, p.id, n.app
                );
                let stdio = [0, 2, 2];
                match forum_dock::launch::request_in(&n.app, n.persona.as_deref(), stdio) {
                    forum_dock::launch::PreLaunch::Started(s) => {
                        let app = n.app.clone();
                        std::thread::spawn(move || {
                            eprintln!("forum-shelf: {app} ended: {:?}", s.wait())
                        });
                    }
                    // Running but not listening: it gets the action when it does.
                    forum_dock::launch::PreLaunch::AlreadyRunning { uid, .. } => {
                        eprintln!("forum-shelf: {} runs already (uid {uid})", n.app)
                    }
                    other => eprintln!("forum-shelf: starting {}: {other:?}", n.app),
                }
            }
            Ok(st) => eprintln!(
                "forum-shelf: praecod refused action {:?} on {} (status {st})",
                p.action, p.id
            ),
            Err(e) => eprintln!("forum-shelf: praecod: {e}"),
        }
    }

    pub fn run() -> std::io::Result<()> {
        let path = praeco::client::socket().to_string_lossy().into_owned();
        // In its jail (`notification-shelf`), frescod's activation socket is
        // under /atrium/sockets; on the host, /var/run/atrium.
        let jailed = "/atrium/sockets/fresco-activation/fresco-activation.sock";
        let activation = std::env::var("SHELF_FRESCOD_ACTIVATION").unwrap_or_else(|_| {
            if Path::new(jailed).exists() {
                jailed.into()
            } else {
                "/var/run/atrium/fresco-activation.sock".into()
            }
        });
        let seat_override = std::env::var_os("SHELF_SEAT").is_some_and(|v| !v.is_empty());
        let seat_path = praeco::seat::path_from_env("SHELF_SEAT");
        let mut praeco_seat: Option<praeco::seat::SeatState> = None;
        let quiet_path = praeco::quiet::path_from_env("SHELF_QUIET_POLICY");
        let praeco_path = path.clone();
        let user = portcullis_peer::current_username().unwrap_or_default();
        let persona_filter = match std::env::var("SHELF_PERSONA").ok().as_deref() {
            Some("personal") => Some(None),
            Some(p) if portcullis_peer::valid_person_persona(p) => Some(Some(p.to_owned())),
            _ => None,
        };
        let (tx, rx) = mpsc::channel();

        // A notification-layer window (tabula.md §5.2): frescod keeps it above
        // the rest, clamps it into the top-right band and never gives it keys.
        let band = fresco_protocol::NOTIFICATION_BAND_W;
        let mut desc = WindowDesc::new("forum-shelf", SizeSpec::Fixed(band, 720));
        desc.hints = WindowHints {
            role: Some(WmRole::Notification),
            ..Default::default()
        };
        let mut window = Window::open(&desc)?;
        let waker = window.waker().ok();
        let listen_path = path.clone();
        let listen_tx = tx.clone();
        let listen_waker = waker.clone();
        std::thread::spawn(move || listen(listen_path, listen_tx, listen_waker));
        let alarm_path = std::env::var("SHELF_ALARM_SOCKET").unwrap_or_else(|_| praeco::alarm_desk::SOCKET.into());
        {
            let (p, t, w) = (alarm_path.clone(), tx.clone(), waker.clone());
            std::thread::spawn(move || listen_alarms(p, t, w));
        }
        let watch_waker = waker.clone();
        let sound_feed = tx.clone();
        std::thread::spawn(move || watch_reminders(path, tx, watch_waker));
        let (sound_tx, sound_rx) = mpsc::channel();
        {
            let (p, w) = (alarm_path.clone(), waker.clone());
            std::thread::spawn(move || sound(sound_rx, p, sound_feed, w));
        }
        let mut sounding: Option<u64> = None;
        #[cfg(target_os = "freebsd")]
        if let Some(seat_waker) = waker.clone() {
            let watch_seat = seat_path.clone();
            std::thread::spawn(move || {
                let mut sw: Option<portcullis_peer::seat::SeatWatch> = None;
                loop {
                    match sw.as_mut() {
                        Some(w) => w.refresh(),
                        None => sw = portcullis_peer::seat::SeatWatch::new(&watch_seat).ok(),
                    }
                    if let Some(ref mut w) = sw {
                        match w.wait(None) {
                            Ok(true) => seat_waker.wake(),
                            Ok(false) => {}
                            Err(_) => sw = None,
                        }
                    } else {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        }
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut initial = match persona_filter {
            Some(p) => Shelf::for_persona(user, p),
            None => Shelf::new(user),
        };
        initial.refresh_seat(&seat_path);
        initial.refresh_quiet(quiet_path.as_deref(), LocalClock::now_local());
        let shelf = Mutable::with_dirty(initial, dirty.clone());
        let dismissed = Mutable::with_dirty(None, dirty.clone());
        let width = Mutable::with_dirty(window.width, dirty.clone());
        let acted = Mutable::with_dirty(None, dirty.clone());
        let snoozed = Mutable::with_dirty(None, dirty.clone());
        let alarm_pressed = Mutable::with_dirty(None, dirty.clone());
        let view = ShelfView {
            alarm_pressed: alarm_pressed.clone(),
            w: width.clone(),
            shelf: shelf.clone(),
            dismissed: dismissed.clone(),
            acted: acted.clone(),
            snoozed: snoozed.clone(),
        };
        let mut app = App::new_with_flag(view, dirty);
        let t0 = Instant::now();
        let now = || t0.elapsed().as_secs_f64() * 1e3;
        window.paint(&mut app)?;
        loop {
            let wait = {
                let cur = shelf.get_cloned();
                let mut d = cur
                    .next_wake_ms(now())
                    .map(|ms| Duration::from_secs_f64((ms / 1e3).max(0.01)));
                if quiet_path.is_some() || !cur.quiet_policy.is_empty() {
                    let q_cap = Duration::from_secs(60);
                    d = Some(d.map_or(q_cap, |x| x.min(q_cap)));
                }
                #[cfg(not(target_os = "freebsd"))]
                if seat_override || seat_path.exists() {
                    let l_cap = Duration::from_millis(250);
                    d = Some(d.map_or(l_cap, |x| x.min(l_cap)));
                }
                d
            };
            match window.step(&mut app, wait)? {
                StepResult::Closed => return Ok(()),
                StepResult::Event(fresco_client::Event::Resized { width: w, .. }) => {
                    width.set(w as f32)
                }
                _ => {}
            }
            let mut s = shelf.get_cloned();
            let use_local_seat = seat_override || seat_path.exists();
            let mut changed = if use_local_seat {
                s.refresh_seat(&seat_path)
            } else {
                s.set_seat_state(
                    praeco_seat.unwrap_or(praeco::seat::SeatState::Unavailable),
                )
            };
            changed |= s.refresh_quiet(quiet_path.as_deref(), LocalClock::now_local());
            while let Ok(input) = rx.try_recv() {
                match input {
                    ShelfInput::Alarms(cards) => changed |= s.set_alarms(cards),
                    ShelfInput::Floored(token) => changed |= s.set_alarm_floored(token),
                    ShelfInput::Event(Event::Posted(n)) => {
                        s.posted(n, now());
                        changed = true;
                    }
                    ShelfInput::Event(Event::ChimeOnly(n)) => {
                        let outcome = s.posted_chime_only(n);
                        for chime in s.take_chimes() {
                            eprintln!("forum-shelf: chime-only {} ({})", chime.id, chime.app);
                            let _ = std::io::Write::write_all(&mut std::io::stderr(), b"\x07");
                        }
                        let _ = outcome;
                    }
                    ShelfInput::Event(Event::Withdrawn { id }) => {
                        s.withdrawn(id, now());
                        changed = true;
                    }
                    // praecod names the person a jailed shelf is for (its own
                    // uid's user is the app's, not the person's) and streams
                    // authoritative seat state when Ostiarius isn't mounted.
                    ShelfInput::Event(Event::Person { user }) => {
                        s.user = user;
                        if use_local_seat {
                            s.refresh_seat(&seat_path);
                        }
                        changed = true;
                    }
                    ShelfInput::Event(Event::Seat(st)) => {
                        praeco_seat = Some(st);
                        if !use_local_seat {
                            s.set_seat_state(st);
                        }
                        changed = true;
                    }
                    ShelfInput::Disconnected => {
                        praeco_seat = Some(praeco::seat::SeatState::Unavailable);
                        if !use_local_seat {
                            s.set_seat_state(praeco::seat::SeatState::Unavailable);
                        }
                        changed = true;
                    }
                    ShelfInput::Reminder(n) => {
                        let id = n.id;
                        let outcome = s.posted_reminder(n, now());
                        eprintln!("forum-shelf: reminder {id} -> {outcome:?}");
                        changed = true;
                    }
                }
            }
            if let Some(p) = acted.get_cloned() {
                acted.set(None);
                // Actions are never dispatched while locked or off the active seat.
                if s.seat_state.is_unlocked() {
                    if let Some(t) = s.toasts.iter().find(|t| t.n.id == p.id) {
                        let (n, praeco, act_sock) =
                            (t.n.clone(), praeco_path.clone(), activation.clone());
                        std::thread::spawn(move || act(&praeco, &act_sock, &n, p.clone()));
                        s.dismiss(t.n.id, now());
                        changed = true;
                    }
                }
            }
            if let Some(p) = alarm_pressed.get_cloned() {
                alarm_pressed.set(None);
                // Only a card drawn now, on an unlocked seat.
                if s.may_answer(&p) {
                    let (path, act_sock) = (alarm_path.clone(), activation.clone());
                    std::thread::spawn(move || answer_alarm(&path, &act_sock, p));
                }
            }
            if let Some(req) = snoozed.get_cloned() {
                snoozed.set(None);
                // Snooze is strictly refused while locked or off the active seat.
                if s.seat_state.is_unlocked() {
                    let outcome = s.snooze_reminder(req.id, req.duration_secs, now());
                    eprintln!("forum-shelf: snooze {} -> {outcome:?}", req.id);
                    if let forum_shelf::SnoozeOutcome::Snoozed { .. } = outcome {
                        let praeco = praeco_path.clone();
                        std::thread::spawn(move || {
                            match praeco::reminders::snooze(
                                Path::new(&praeco),
                                req.id,
                                req.duration_secs,
                            ) {
                                Ok(status::OK) => {
                                    eprintln!("forum-shelf: snooze {} forwarded to praecod", req.id);
                                }
                                Ok(st) => {
                                    eprintln!(
                                        "forum-shelf: praecod refused snooze {} (status {st})",
                                        req.id
                                    );
                                }
                                Err(e) => eprintln!("forum-shelf: snooze {}: {e}", req.id),
                            }
                        });
                        changed = true;
                    }
                } else {
                    eprintln!(
                        "forum-shelf: snooze {} refused locally (seat {:?})",
                        req.id, s.seat_state
                    );
                }
            }
            if let Some(id) = dismissed.get_cloned() {
                s.dismiss(id, now());
                dismissed.set(None);
                changed = true;
            }
            changed |= !s.tick_snoozed(now()).is_empty();
            changed |= s.tick(now());
            // The person's sounding alarm (drawn here, or by the lock screen).
            let now_sounding = s.sounding_alarm();
            if now_sounding != sounding {
                sounding = now_sounding;
                let _ = sound_tx.send(sounding);
            }
            if changed {
                shelf.set(s);
                window.paint(&mut app)?;
            }
        }
    }
}

#[cfg(any(target_os = "freebsd", target_os = "linux"))]
fn main() -> std::io::Result<()> {
    desktop::run()
}

#[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
fn main() -> std::process::ExitCode {
    eprintln!("forum-shelf desktop UI runs on FreeBSD or Linux.");
    std::process::ExitCode::FAILURE
}
