//! ostiarius — the doorkeeper daemon.
//!
//!   ostiarius --demo [gui|cli]   exercise the flow with a logging launcher (no
//!                                jaild needed): boot → auth → login → logout,
//!                                against a real (temp) seat. Host-runnable.
//!   ostiarius                    the daemon (drives the real JaildLauncher) —
//!                                the boot→login loop lands incrementally.

use ostiarius::{seat, Frontend, Jail, JaildLauncher, Launcher, LaunchSpec, Ostiarius};

/// A launcher that logs instead of contacting jaild — for the demo.
struct LogLauncher;
impl Launcher for LogLauncher {
    fn launch(&mut self, s: &LaunchSpec) -> Result<Jail, String> {
        // `owner` is the human identity the app belongs to — NOT its run uid. The
        // real JaildLauncher allocates a dedicated per-app uid (≥50000) and execs
        // under it; no app runs as root. We log a placeholder uid to make that
        // explicit (the demo doesn't actually allocate one).
        eprintln!(
            "  → request jaild: launch {} (owner={}, exec as per-app uid ~50000) ({}{}) caps={:?}",
            s.app_id, s.owner, s.bin,
            if s.argv.is_empty() { String::new() } else { format!(" {}", s.argv.join(" ")) },
            s.caps
        );
        Ok(Jail { name: s.app_id.clone(), pid: 0 })
    }
    fn teardown(&mut self, app: &str) -> Result<(), String> {
        eprintln!("  → request jaild: teardown {app}");
        Ok(())
    }
}

/// A demo launcher that runs the *real* uid path minus jaild: it allocates a
/// dedicated per-app uid and registers `uid → (owner, app-id)` exactly as the
/// production `JaildLauncher` does, then logs (instead of asking jaild to
/// jail+exec). This makes the privilege separation visible in the trace — each
/// app gets its own non-root uid, owned by the human — without needing the TCB.
struct AllocLauncher;
impl Launcher for AllocLauncher {
    fn launch(&mut self, s: &LaunchSpec) -> Result<Jail, String> {
        let reg = portcullis_peer::DEFAULT_REGISTRY;
        let _guard = portcullis_peer::lock_registry(reg).map_err(|e| e.to_string())?;
        let uid = portcullis_peer::allocate(reg).map_err(|e| format!("allocate uid: {e}"))?;
        portcullis_peer::register(reg, uid, &s.owner, &s.app_id)
            .map_err(|e| format!("register uid {uid}: {e}"))?;
        eprintln!(
            "  → jaild: jail {} owner={} exec-uid={} ({}) caps={:?}",
            s.app_id, s.owner, uid, s.bin, s.caps,
        );
        Ok(Jail { name: s.app_id.clone(), pid: 0 })
    }
    fn teardown(&mut self, app: &str) -> Result<(), String> {
        eprintln!("  → jaild: teardown {app}");
        Ok(())
    }
}

/// Wait for frescod to become *connectable* — a connect, not a stat (a socket
/// file can exist while stale or mid-bind and still refuse). Waits as long as
/// it takes, quietly: exiting after a deadline only made the supervisor
/// restart us every 16 s for as long as frescod was missing (a headless host,
/// a slow GPU init), a crash loop that fixed nothing (fast-boot.md §2.0).
/// Once the supervisor binds frescod's socket ahead of time (§5) the first
/// connect succeeds at once.
/// $FRESCO_SOCK overrides the path; default is the canonical in-jail socket.
fn wait_for_frescod() {
    wait_for_service("frescod", &std::env::var("FRESCO_SOCK")
        .unwrap_or_else(|_| "/atrium/sockets/fresco/fresco.sock".into()));
}

/// Block until `what` answers at `path`, however long: without it there is no
/// login screen to show. Says so every ten seconds.
fn wait_for_service(what: &str, path: &str) {
    use std::time::{Duration, Instant};
    const NOTE: Duration = Duration::from_secs(10);
    let start = Instant::now();
    let mut noted = start;
    // Waits on the socket's directory (fast-boot.md §7).
    loop {
        match atrium_listen::connect(path, Some(NOTE)) {
            Ok(_) => {
                eprintln!("ostiarius: {what} ready at {path} after {} ms", start.elapsed().as_millis());
                return;
            }
            Err(e) if noted.elapsed() >= NOTE => {
                noted = Instant::now();
                let s = start.elapsed().as_secs();
                let long = if s >= 120 { ", so there is no login screen" } else { "" };
                eprintln!("ostiarius: still waiting for {what} at {path} after {s} s{long}: {e}");
            }
            Err(_) => {}
        }
        // An error other than "not there yet" comes back at once: a service
        // that has bound its socket but not opened it to others yet.
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// While an installation's marker is there, nobody has a passcode and there is
/// nothing to sign in to: show the screen where the first person chooses theirs
/// (`atrium-oobe --first-boot`), and Vestibulum only after it. It runs here, in
/// this jail and under this uid, the one arcad lets make a store. It removes the
/// marker when it is done; if it ends any other way, it is opened again.
fn first_boot(arca: &str) {
    const MARKER: &str = "/var/db/atrium/oobe/oobe-pending.toml";
    const SCREEN: &str = "/usr/local/bin/atrium-oobe";
    loop {
        match std::fs::symlink_metadata(MARKER) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                eprintln!("ostiarius: can't look for {MARKER} ({e}): no first-boot screen");
                return;
            }
        }
        wait_for_service("arcad", arca);
        eprintln!("ostiarius: nobody has a passcode yet: opening the first-boot screen");
        match std::process::Command::new(SCREEN).args(["--first-boot", "--oobe-file", MARKER]).status() {
            Ok(s) if s.success() => eprintln!("ostiarius: the first-boot screen is done"),
            Ok(s) => eprintln!("ostiarius: the first-boot screen ended ({s})"),
            Err(e) => eprintln!("ostiarius: can't start {SCREEN}: {e}"),
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Serve Sigillum's passcode checks (ostiarius::verify) on their own thread,
/// decided as a login is.
/// $OSTIARIUS_VERIFY_SOCK and $OSTIARIUS_SIGILLUM_UID override.
fn spawn_verify(broker_sock: String, arca: String) {
    let sock = std::env::var("OSTIARIUS_VERIFY_SOCK").unwrap_or_else(|_| ostiarius::verify::SOCKET.into());
    let uid = std::env::var("OSTIARIUS_SIGILLUM_UID").ok().and_then(|v| v.parse().ok()).unwrap_or(ostiarius::verify::SIGILLUM_UID);
    std::thread::spawn(move || {
        let l = JaildLauncher { broker_sock };
        let vault = arcad::client::VestibulumLink::new(arca);
        eprintln!("ostiarius: passcode checks for uid {uid} on {sock}");
        if let Err(e) = ostiarius::verify::serve(&sock, uid, |u, p| {
            ostiarius::check_passcode(Some(&vault), u, p, |u, p| l.verify_credential(u, p))
        }) {
            eprintln!("ostiarius: verify socket {sock}: {e}");
        }
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--demo") {
        let frontend = if args.iter().any(|a| a == "cli") { Frontend::Cli } else { Frontend::Gui };
        let seat = format!("/tmp/ostiarius-demo-{}", std::process::id());
        let _ = std::fs::remove_file(&seat);
        let mut o = Ostiarius::new(LogLauncher).with_seat_path(seat.clone());

        eprintln!("boot: bring up the login screen");
        let _ = o.boot();
        eprintln!("authenticate alice (stub)");
        let human = o.authenticate("alice", "pw").expect("auth");
        eprintln!("login: bind the seat + launch the {frontend:?} session");
        o.login(&human, frontend).expect("login");
        eprintln!("seat active = {:?}", o.active_human());
        eprintln!("logout");
        o.logout().expect("logout");
        eprintln!("seat active = {:?} (back to the login screen)", o.active_human());
        let _ = std::fs::remove_file(&seat);
        return;
    }

    // Demo daemon: serve the control socket with the LogLauncher (no jaild, no
    // PAM → the stub auth accepts any non-empty credential), so the
    // vestibulum→ostiarius→session-launch handoff can be exercised in-VM without
    // the full TCB. `OSTIARIUS_SOCK` sets the socket; `OSTIARIUS_OPEN=1` bypasses
    // the vestibulum peer gate (else the caller must be registered as
    // org.atrium.vestibulum). The launches are logged, not really jailed.
    if args.iter().any(|a| a == "--serve-demo") {
        let sock = std::env::var("OSTIARIUS_SOCK")
            .unwrap_or_else(|_| "/atrium/sockets/ostiarius/ostiarius.sock".into());
        let seat = std::env::var("OSTIARIUS_SEAT")
            .unwrap_or_else(|_| seat::ACTIVE_SESSION.to_string());
        let _ = std::fs::remove_file(&seat);
        // AllocLauncher = the real allocate-uid + register path, minus jaild, so
        // the trace shows each app's dedicated per-app uid + human owner.
        let mut o = Ostiarius::new(AllocLauncher).with_seat_path(seat);
        eprintln!("ostiarius(demo): serving {sock} (allocates per-app uids, no jaild)");
        let r = if std::env::var("OSTIARIUS_OPEN").is_ok() {
            ostiarius::control::serve(&mut o, &sock, |_| Some(ostiarius::control::Access::Full))
        } else {
            ostiarius::control::serve(&mut o, &sock, ostiarius::control::vestibulum_gate)
        };
        if let Err(e) = r {
            eprintln!("ostiarius(demo): serve {sock}: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Production-launch test mode: the REAL JaildLauncher (verify → uid → jaild
    // jail+exec, retaining procdesc fds) but the stub auth (no PAM) + optional
    // OSTIARIUS_OPEN gate — so the full login→jailed-session path is exercisable
    // in-VM without a PAM stack. Unlike --serve-demo (which logs/allocs without
    // jaild), this puts apps in real jails. $OSTIARIUS_SOCK / $JAILD_SOCK /
    // $ATRIUM_PUBLISHERS configure it.
    if args.iter().any(|a| a == "--serve-prod") {
        let sock = std::env::var("OSTIARIUS_SOCK")
            .unwrap_or_else(|_| "/atrium/sockets/ostiarius/ostiarius.sock".into());
        let seat = std::env::var("OSTIARIUS_SEAT")
            .unwrap_or_else(|_| seat::ACTIVE_SESSION.to_string());
        let _ = std::fs::remove_file(&seat);
        let mut launcher = JaildLauncher::default();
        // De-rooted: ostiarius launches via the portcullisd broker, not jaild.
        if let Ok(b) = std::env::var("BROKER_SOCK") { launcher.broker_sock = b; }
        let broker = launcher.broker_sock.clone();
        let arca = std::env::var("ARCA_SOCKET")
            .unwrap_or_else(|_| "/atrium/sockets/arca/arcad.sock".into());
        spawn_verify(broker.clone(), arca.clone());
        spawn_lock(&sock);
        let mut o = with_sigillum(Ostiarius::new(launcher).with_seat_path(seat).with_arca(arca.clone()))
            .with_watch(watch(&sock, &broker));
        // Gate on the display server being READY before booting the login UI:
        // as the supervisor, ostiarius sequences startup rather than launching
        // a doomed vestibulum into a not-yet-up frescod. It waits, however
        // long; the verify and lock sockets above already answer meanwhile.
        wait_for_frescod();
        // portcullisd, which launches it, starts after the network and so
        // often after this.
        wait_for_service("portcullisd", &broker);
        first_boot(&arca);
        // Boot the login UI (vestibulum) first, like the real daemon — so this is
        // a complete boot-to-vestibulum path (jailed), minus PAM. OSTIARIUS_NO_BOOT
        // skips it (e.g. driving login by hand against an already-running UI).
        if std::env::var_os("OSTIARIUS_NO_BOOT").is_none() {
            match o.boot() {
                Ok(jail) => {
                    eprintln!("ostiarius(prod-test): booted vestibulum (pid {})", jail.pid);
                    // The login screen is up: idle-class services may start
                    // (fast-boot.md §6.3).
                    let _ = atrium_listen::ready();
                }
                Err(e) => eprintln!("ostiarius(prod-test): boot vestibulum failed: {e}"),
            }
        }
        eprintln!("ostiarius(prod-test): serving {sock} with JaildLauncher (real jails)");
        let r = if std::env::var("OSTIARIUS_OPEN").is_ok() {
            ostiarius::control::serve(&mut o, &sock, |_| Some(ostiarius::control::Access::Full))
        } else {
            ostiarius::control::serve(&mut o, &sock, ostiarius::control::vestibulum_gate)
        };
        if let Err(e) = r {
            eprintln!("ostiarius(prod-test): serve {sock}: {e}");
            std::process::exit(1);
        }
        return;
    }

    // Daemon mode: listen on the control socket for vestibulum's authenticated
    // logins, peer-gated by getpeereid. Boot launches the login UI first.
    const SOCK: &str = "/atrium/sockets/ostiarius/ostiarius.sock";
    // Auth + launch both go through the portcullisd broker (PAM runs there, as
    // root; this jailed ostiarius never reads shadow). $BROKER_SOCK overrides.
    let mut launcher = JaildLauncher::default();
    if let Ok(b) = std::env::var("BROKER_SOCK") { launcher.broker_sock = b; }
    let arca = std::env::var("ARCA_SOCKET").unwrap_or_else(|_| "/atrium/sockets/arca/arcad.sock".into());
    let watch = watch(SOCK, &launcher.broker_sock);
    spawn_verify(launcher.broker_sock.clone(), arca);
    spawn_lock(SOCK);
    let mut o = with_sigillum(with_arca(Ostiarius::new(launcher))).with_watch(watch);
    match o.boot() {
        Err(e) => eprintln!("ostiarius: boot (launch vestibulum): {e}"),
        // The login screen is up: idle-class services may start (fast-boot.md §6.3).
        Ok(_) => { let _ = atrium_listen::ready(); }
    }
    eprintln!("ostiarius: serving on {SOCK} (vestibulum-only)");
    if let Err(e) = ostiarius::control::serve(&mut o, SOCK, ostiarius::control::vestibulum_gate) {
        eprintln!("ostiarius: serve {SOCK}: {e}");
        std::process::exit(1);
    }
}

/// Launches the login or lock screen, and the parts of a desktop, again when
/// they end while they are needed.
fn watch(control_sock: &str, broker_sock: &str) -> ostiarius::Watch {
    let l = JaildLauncher { broker_sock: broker_sock.into() };
    ostiarius::control::watch(control_sock.into(), move |jail| l.await_end(jail))
}

/// Arca control socket (`$ARCA_SOCKET`, default `/atrium/sockets/arca/arcad.sock`);
/// `none` turns it off.
fn with_arca<L: ostiarius::Launcher>(o: Ostiarius<L>) -> Ostiarius<L> {
    match std::env::var("ARCA_SOCKET") {
        Ok(v) if v == "none" => o,
        v => o.with_arca(v.unwrap_or_else(|_| "/atrium/sockets/arca/arcad.sock".into())),
    }
}

/// Sigillum's unlock sheet and key enrolment (sigillum.md §12, §16.6):
/// `$SIGILLUM_SOCKET` (default sigillumd's client socket); `none` turns it off.
fn with_sigillum<L: ostiarius::Launcher>(o: Ostiarius<L>) -> Ostiarius<L> {
    match std::env::var("SIGILLUM_SOCKET") {
        Ok(v) if v == "none" => o,
        v => o.with_sigillum(Box::new(ostiarius::sigillum::SigillumLink::new(
            v.unwrap_or_else(|_| sigillum_proto::client::SOCKET.into()),
        ))),
    }
}

/// The lock-only socket Forum's bar reaches (lock-screen.md §2):
/// `$OSTIARIUS_LOCK_SOCK`, default `control::LOCK_SOCK`; `none` turns it off.
fn spawn_lock(control_sock: &str) {
    match std::env::var("OSTIARIUS_LOCK_SOCK") {
        Ok(v) if v == "none" => {}
        v => ostiarius::control::spawn_lock_socket(v.unwrap_or_else(|_| ostiarius::control::LOCK_SOCK.into()), control_sock.into()),
    }
}
