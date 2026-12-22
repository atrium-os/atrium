//! System Monitor's binary: the window, a reader thread that asks
//! portcullisd's `Usage` and reads the machine's sysctls once a second
//! while the window shows, and a thread per Quit.
//!
//! Environment: portcullisd's socket (portcullis_ipc::resolve_socket_path).

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use atrium_monitor::ui::{Effect, MonitorView, Msg, Run};
use atrium_monitor::Reading;
use pergola::theme::Semantic;
use pergola::window::StepResult;
use pergola::{App, SizeSpec, Window, WindowDesc};
use portcullis_ipc::{round_trip, Request, Response, PROTO_VERSION};

const TICK: Duration = Duration::from_millis(50);
const EVERY: Duration = Duration::from_secs(1);
const W: u32 = 880;
const H: u32 = 620;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("atrium-monitor: {msg}");
    std::process::exit(1)
}

fn ask(req: &Request) -> Result<Response, String> {
    let path = portcullis_ipc::resolve_socket_path().ok_or("portcullisd is not reachable")?;
    let mut s = UnixStream::connect(path).map_err(|e| format!("portcullisd: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { version }) if version == PROTO_VERSION => {}
        other => return Err(format!("portcullisd: {other:?}")),
    }
    match round_trip(&mut s, req) {
        Ok(Response::Error { message }) => Err(message),
        Ok(r) => Ok(r),
        Err(e) => Err(format!("portcullisd: {e}")),
    }
}

/// Read once a second while `shown`; stop when the window is gone.
fn reader(tx: mpsc::Sender<Msg>, shown: Arc<AtomicBool>, wake: Arc<AtomicBool>) {
    let epoch = Instant::now();
    loop {
        if shown.load(Ordering::Acquire) {
            let m = match ask(&Request::Usage) {
                Ok(Response::Usage { apps, truncated }) => {
                    let at_ns = u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    Msg::Apps(Reading { at_ns, apps, truncated })
                }
                Ok(other) => Msg::AppsRefused(format!("unexpected answer {other:?}")),
                Err(why) => Msg::AppsRefused(why),
            };
            if tx.send(m).is_err() || tx.send(Msg::Machine(atrium_sysstats::sample())).is_err() {
                return;
            }
            wake.store(true, Ordering::Release);
        }
        std::thread::sleep(EVERY);
    }
}

fn main() {
    let dark = std::env::args().skip(1).any(|a| a == "--dark");
    let mut window = Window::open(&WindowDesc::new("System Monitor", SizeSpec::Fixed(W, H))).unwrap_or_else(|e| die(format_args!("no display: {e}")));
    let dirty = Arc::new(AtomicBool::new(true));
    let view = MonitorView::new((window.width, window.height), dirty.clone());
    let mut app = App::new_with_flag(view.clone(), dirty.clone());
    if dark {
        window.follow_appearance(false);
        app.set_theme(Semantic::DARK);
    }
    let cores = std::thread::available_parallelism().map(|n| u32::try_from(n.get()).unwrap_or(1)).unwrap_or(1);
    let mut run = Run::new(view.clone(), cores);

    let (tx, rx) = mpsc::channel();
    let shown = Arc::new(AtomicBool::new(true));
    {
        let (tx, shown, wake) = (tx.clone(), shown.clone(), dirty.clone());
        std::thread::spawn(move || reader(tx, shown, wake));
    }

    loop {
        let keys = view.clone();
        let step = window.step_with(&mut app, Some(TICK), |ev| {
            let activation = match ev {
                fresco_client::Event::Key { pressed: true, activation, .. } => *activation,
                _ => [0; 16],
            };
            pergola::input::translate(ev).is_some_and(|pev| keys.key(&pev, activation))
        });
        match step {
            Ok(StepResult::Closed) => return,
            Ok(_) => {}
            Err(e) => die(format_args!("frescod: {e}")),
        }
        // A hidden window asks for nothing.
        shown.store(window.is_visible(), Ordering::Release);
        if view.size.get() != (window.width, window.height) {
            view.size.set((window.width, window.height));
        }
        while let Ok(m) = rx.try_recv() {
            run.msg(m);
        }
        let mut effects = Vec::new();
        for a in view.take_actions() {
            effects.extend(run.action(a));
        }
        for e in effects {
            let Effect::Quit { instance, name, force, activation } = e;
            let (tx, wake) = (tx.clone(), dirty.clone());
            std::thread::spawn(move || {
                let got = match ask(&Request::QuitApp { instance, force, activation: Some(activation) }) {
                    Ok(Response::Ok) => Ok(()),
                    Ok(other) => Err(format!("unexpected answer {other:?}")),
                    Err(why) => Err(why),
                };
                let _ = tx.send(Msg::Quitted { name, force, got });
                wake.store(true, Ordering::Release);
            });
        }
    }
}
