//! Curia, the Settings app (docs/spec/curia.md): the window, and the
//! Network page's calls to atrium-netconf on threads of their own.
//!
//! Environment: `CURIA_NET_DIR` (atrium-netconf's sockets, /atrium/sockets),
//! `CURIA_DEVICES_SOCK` (dispensatord's device list,
//! /atrium/sockets/device-list/device-list.sock),
//! `DISPLAY_SETTINGS_SOCKET` (forum-wm's settings socket,
//! /atrium/sockets/display-settings/display-settings.sock),
//! portcullisd's socket (the Apps page; portcullis_ipc::resolve_socket_path),
//! `CURIA_BT_SOCK` (vinculumd's control socket,
//! /atrium/sockets/bluetooth-control/control.sock),
//! `CURIA_PRINT_SOCK` (prelumd, /atrium/sockets/print/print.sock),
//! `CURIA_HARDWARE_TOML_PATH` (/etc/atrium/hardware.toml),
//! `CURIA_GPU_TRIAL_STATE_PATH` (/var/db/atrium/gpu-trial.state),
//! `CURIA_GPU_TRIAL_ARM_BIN` (/usr/local/bin/atrium-oobe),
//! `CURIA_SIGILLUM_SOCK` / `SIGILLUM_SOCKET` (/atrium/sockets/sigillum/sigillumd.sock),
//! `CURIA_USER` / `USER` (account name for security keys),
//! `CURIA_SIZE` (1280x720), `CURIA_SECS` (quit after, for checks).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use atrium_chrome::CommandPaletteState;
use atrium_netconf::client::Client;
use atrium_netconf::{Grant, Join};
use curia::network::{Got, NetPage, Want};
use curia::view::CuriaView;
use pergola::embed::Embeds;
use pergola::input::translate;
use pergola::widgets::{CredentialField, CredentialState};
use pergola::window::StepResult;
use pergola::{App, Mutable, SizeSpec, Window, WindowDesc};

fn dir() -> PathBuf {
    std::env::var_os("CURIA_NET_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/atrium/sockets"))
}

fn connect(g: Grant) -> Result<Client, String> {
    Client::connect(&Client::path(&dir(), g)).map_err(|e| format!("{}: {e}", g.name()))
}

/// Status now and on every change; None while atrium-netconf is away.
/// A quiet stream is checked every 30 s with a status call of its own, so a
/// service that hangs (alive, socket open, not answering) is seen as away.
fn follow(tx: Sender<Got>) {
    std::thread::spawn(move || loop {
        if let Ok(mut ch) = connect(Grant::Wifi).and_then(|c| c.subscribe().map_err(|f| f.1)) {
            loop {
                match ch.next_within(Duration::from_secs(30)) {
                    Ok(Some(s)) => {
                        if tx.send(Got::Status(Some(s))).is_err() {
                            return;
                        }
                    }
                    Ok(None) if connect(Grant::Wifi).and_then(|mut c| c.status().map_err(|f| f.1)).is_ok() => {}
                    _ => break,
                }
            }
        }
        if tx.send(Got::Status(None)).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_secs(3));
    });
}

/// The device list now and on every change (device-assignment.md §6.10).
fn follow_devices(tx: Sender<Result<Vec<atrium_devices::Device>, String>>) {
    let sock = std::env::var_os("CURIA_DEVICES_SOCK").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/atrium/sockets/device-list/device-list.sock"));
    std::thread::spawn(move || loop {
        let why = match atrium_devices::client::Changes::open(&sock) {
            Ok(mut ch) => loop {
                match ch.next_within(Duration::from_secs(30)) {
                    Ok(Some(_)) => {}
                    // Quiet: is it still there? (The list below asks.)
                    Ok(None) => {}
                    Err(e) => break e,
                }
                match atrium_devices::client::list(&sock) {
                    Ok(v) => {
                        if tx.send(Ok(v)).is_err() {
                            return;
                        }
                    }
                    Err(e) => break e,
                }
            },
            Err(e) => e,
        };
        let msg = match why.kind() {
            std::io::ErrorKind::PermissionDenied => "only the person using this machine may see it".to_string(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => "dispensatord is not running".to_string(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "dispensatord is not answering".to_string(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset => "dispensatord went away; asking again".to_string(),
            _ => why.to_string(),
        };
        if tx.send(Err(msg)).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_secs(5));
    });
}

/// What the Sound page's connection thread reports.
enum SoundMsg {
    Up,
    Got(lyra_protocol::wire::FromControl),
    Lost(String),
}

type SoundSend = Arc<std::sync::Mutex<Option<lyra_protocol::client::Control>>>;

/// choragusd's volume-control socket (lyra-v1.md §7), followed on a thread:
/// `Apps` and `Outputs` arrive unasked on every change. A quiet connection
/// is asked for its outputs every 30 s; no answer in 10 s and it is dropped
/// as hung. Gone: say why, try again every 5 s.
fn follow_sound(tx: Sender<SoundMsg>, send: SoundSend) {
    use lyra_protocol::wire::ToControl;
    let path = std::env::var("CURIA_AUDIO_SOCK").unwrap_or_else(|_| "/atrium/sockets/audio-control/audio-control.sock".into());
    std::thread::spawn(move || loop {
        let why = match lyra_protocol::client::Control::connect_within(&path, Some(Duration::from_secs(10))) {
            Ok(mut c) => {
                *send.lock().unwrap_or_else(|p| p.into_inner()) = c.try_clone().ok();
                let _ = c.socket().set_read_timeout(Some(Duration::from_secs(30)));
                if tx.send(SoundMsg::Up).is_err() {
                    return;
                }
                let mut probing = false;
                let why = if c.send(&ToControl::List).and_then(|_| c.send(&ToControl::ListOutputs)).is_err() {
                    "choragusd went away".to_string()
                } else {
                    loop {
                        match c.recv() {
                            Ok(m) => {
                                if probing {
                                    probing = false;
                                    let _ = c.socket().set_read_timeout(Some(Duration::from_secs(30)));
                                }
                                if tx.send(SoundMsg::Got(m)).is_err() {
                                    return;
                                }
                            }
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) && !probing => {
                                probing = true;
                                let _ = c.socket().set_read_timeout(Some(Duration::from_secs(10)));
                                if c.send(&ToControl::ListOutputs).is_err() {
                                    break "choragusd went away".to_string();
                                }
                            }
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break "choragusd is not answering".to_string(),
                            Err(_) => break "choragusd went away".to_string(),
                        }
                    }
                };
                *send.lock().unwrap_or_else(|p| p.into_inner()) = None;
                why
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => "choragusd is not running".to_string(),
                std::io::ErrorKind::PermissionDenied => "Settings may not change the volume".to_string(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "choragusd is not answering".to_string(),
                _ => format!("choragusd: {e}"),
            },
        };
        if tx.send(SoundMsg::Lost(why)).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_secs(5));
    });
}

/// One request to forum-wm's settings socket, 5 s at most.
fn ask_wm(i: &forum_ctl::Intent) -> Result<forum_ctl::Reply, String> {
    use std::os::unix::net::UnixStream;
    let path = forum_ctl::display_settings_socket_path();
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => "Forum is not running".to_string(),
        std::io::ErrorKind::PermissionDenied => "Settings may not change the displays".to_string(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "Forum is not answering".to_string(),
        _ => format!("Forum went away ({e})"),
    };
    let mut s = UnixStream::connect(&path).map_err(io)?;
    let limit = Some(Duration::from_secs(5));
    s.set_read_timeout(limit).and_then(|_| s.set_write_timeout(limit)).map_err(io)?;
    let b = forum_ctl::encode(i).map_err(|e| e.to_string())?;
    forum_ctl::write_frame(&mut s, &b).map_err(io)?;
    let r = forum_ctl::read_frame(&mut s).map_err(io)?;
    match forum_ctl::decode::<forum_ctl::Reply>(&r).map_err(|e| e.to_string())? {
        forum_ctl::Reply::Err { message } => Err(message),
        r => Ok(r),
    }
}

/// The Display page's whole state.
fn display_snapshot() -> Result<curia::display::Snapshot, String> {
    use forum_ctl::{Intent, Reply};
    let (dark, text_size) = match ask_wm(&Intent::GetAppearance)? {
        Reply::Appearance { dark, text_size_milli } => (dark, text_size_milli),
        r => return Err(format!("unexpected answer {r:?}")),
    };
    let outputs = match ask_wm(&Intent::ListOutputs)? {
        Reply::Outputs { outputs } => outputs,
        r => return Err(format!("unexpected answer {r:?}")),
    };
    // A machine with no monitor lit lists no modes; that is not an error.
    let (modes, current) = match ask_wm(&Intent::ListDisplayModes) {
        Ok(Reply::DisplayModes { modes, current }) => (modes, current),
        _ => (Vec::new(), u32::MAX),
    };
    let dock_mode = match ask_wm(&Intent::GetDockMode) {
        Ok(Reply::DockMode { mode }) => mode,
        _ => forum_ctl::DockMode::AutoHide,
    };
    let dock_size_pct = match ask_wm(&Intent::GetDockSize) {
        Ok(Reply::DockSize { pct }) => pct,
        _ => forum_ctl::DOCK_SIZE_DEFAULT_PCT,
    };
    Ok(curia::display::Snapshot { dark, text_size, dock_mode, dock_size_pct, outputs, modes, current })
}

/// One Display page request on a thread of its own; one refresh at a time.
fn display_work(w: curia::display::Want, tx: Sender<curia::display::Got>, refreshing: Arc<AtomicBool>) {
    use curia::display::{Got as DGot, Place, Want as DWant};
    use forum_ctl::{Intent, Side};
    use std::sync::atomic::Ordering;
    if w == DWant::Refresh && refreshing.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let intent = match &w {
            DWant::Refresh => {
                let r = display_snapshot();
                refreshing.store(false, Ordering::SeqCst);
                let _ = tx.send(DGot::State(r));
                return;
            }
            DWant::Dark(dark) => Intent::SetAppearance { dark: *dark },
            DWant::TextSize(m) => Intent::SetTextSize { text_size_milli: *m },
            DWant::DockMode(m) => Intent::SetDockMode { mode: *m },
            DWant::DockSize(pct) => Intent::SetDockSize { pct: *pct },
            DWant::UiSize { output, milli } => Intent::SetOutputUiSize { output: *output, ui_size_milli: *milli },
            DWant::Mode { width, height, refresh_mhz } => Intent::SetDisplayMode { width: *width, height: *height, refresh_mhz: *refresh_mhz },
            DWant::Place { output, place, of } => Intent::PlaceOutput {
                output: *output,
                side: match place {
                    Place::LeftOf => Side::LeftOf,
                    Place::RightOf => Side::RightOf,
                    Place::Above => Side::Above,
                    Place::Below => Side::Below,
                },
                of: *of,
            },
            DWant::Mirror { output, of } => Intent::MirrorOutput { output: *output, of: *of },
        };
        let result = ask_wm(&intent).map(|_| ());
        let _ = tx.send(DGot::Done { what: w, result });
    });
}

/// portcullisd's `PortalWindow` (atrium-net.md §8.1): the person's sign-in
/// window, started or brought forward by the press.
fn portal_window(activation: Option<[u8; 16]>) -> Result<(), String> {
    use portcullis_ipc::{round_trip, Request, Response, PROTO_VERSION};
    let path = portcullis_ipc::resolve_socket_path().ok_or("portcullisd is not running")?;
    let mut s = std::os::unix::net::UnixStream::connect(path).map_err(|e| format!("portcullisd: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { version }) if version == PROTO_VERSION => {}
        Ok(other) => return Err(format!("portcullisd: {other:?}")),
        Err(e) => return Err(format!("portcullisd is not answering ({e})")),
    }
    match round_trip(&mut s, &Request::PortalWindow { activation }) {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) => Err(message),
        Ok(other) => Err(format!("portcullisd: {other:?}")),
        Err(e) => Err(format!("portcullisd is not answering ({e})")),
    }
}

/// One request; joins can take up to a minute, so each runs on its own
/// thread, and a second scan while one runs is dropped.
fn work(w: Want, tx: Sender<Got>, scanning: Arc<AtomicBool>) {
    use std::sync::atomic::Ordering;
    if w == Want::Scan && scanning.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let e = |f: atrium_netconf::Fail| f.1;
        let g = match &w {
            Want::Scan => {
                let r = connect(Grant::Nearby).and_then(|mut c| c.nearby().map_err(e));
                scanning.store(false, Ordering::SeqCst);
                Got::Nearby(r)
            }
            Want::Profiles => Got::Profiles(connect(Grant::Wifi).and_then(|mut c| c.profiles().map_err(e))),
            Want::Details => Got::Details(connect(Grant::Details).and_then(|mut c| c.interfaces().map_err(e))),
            Want::Join { ssid, open } => {
                let r = connect(Grant::Wifi).and_then(|mut c| c.join(&Join { ssid: ssid.clone(), passphrase: None, handle: None, open: *open }).map_err(e));
                Got::Done { what: w.clone(), result: r }
            }
            Want::JoinWith { ssid, handle } => {
                let j = Join { ssid: ssid.clone(), passphrase: None, handle: Some(*handle), open: false };
                Got::Done { what: w.clone(), result: connect(Grant::Wifi).and_then(|mut c| c.join(&j).map_err(e)) }
            }
            // The wired 802.1X profile (an empty SSID in the sheet) is
            // machine configuration: network-configure.
            Want::JoinEnterprise(x) if x.ssid.as_slice() == curia::network::WIRED => Got::Done { what: w.clone(), result: connect(Grant::Configure).and_then(|mut c| c.wired_sign_in(x).map_err(e)) },
            Want::Seen(s) if s.as_slice() == curia::network::WIRED => Got::Seen(s.clone(), connect(Grant::Configure).and_then(|mut c| c.wired_server_seen().map_err(e))),
            Want::Trust(s) if s.as_slice() == curia::network::WIRED => Got::Done { what: w.clone(), result: connect(Grant::Configure).and_then(|mut c| c.wired_trust_server().map_err(e)) },
            Want::CertRequest(r) if r.ssid.as_slice() == curia::network::WIRED => Got::KeyRequest(r.ssid.clone(), connect(Grant::Configure).and_then(|mut c| c.wired_cert_request(&r.name).map_err(e))),
            Want::WiredForget => Got::Done { what: w.clone(), result: connect(Grant::Configure).and_then(|mut c| c.wired_forget().map_err(e)) },
            Want::JoinEnterprise(x) => Got::Done { what: w.clone(), result: connect(Grant::Wifi).and_then(|mut c| c.join_enterprise(x).map_err(e)) },
            Want::Seen(s) => Got::Seen(s.clone(), connect(Grant::Wifi).and_then(|mut c| c.server_seen(s).map_err(e))),
            Want::CertRequest(r) => Got::KeyRequest(r.ssid.clone(), connect(Grant::Wifi).and_then(|mut c| c.cert_request(r).map_err(e))),
            Want::Trust(s) => Got::Done { what: w.clone(), result: connect(Grant::Wifi).and_then(|mut c| c.trust_server(s).map_err(e)) },
            Want::Leave => Got::Done { what: w.clone(), result: connect(Grant::Wifi).and_then(|mut c| c.leave().map_err(e)) },
            Want::Forget(s) => Got::Done { what: w.clone(), result: connect(Grant::Wifi).and_then(|mut c| c.forget(s).map_err(e)) },
            Want::Save(p) => Got::Done { what: w.clone(), result: connect(Grant::Wifi).and_then(|mut c| c.set_profile(p).map_err(e)) },
            Want::Routes => Got::OwnDns(connect(Grant::Details).and_then(|mut c| c.routes().map(|r| (r.own_dns, r.dns_tls)).map_err(e))),
            Want::SetStatic(s) => Got::Done { what: w.clone(), result: connect(Grant::Configure).and_then(|mut c| c.set_static(s).map_err(e)) },
            Want::SetDns(v) => Got::Done { what: w.clone(), result: connect(Grant::Configure).and_then(|mut c| c.set_dns(v).map_err(e)) },
            Want::SetDnsTls(t) => Got::Done { what: w.clone(), result: connect(Grant::Configure).and_then(|mut c| c.set_dns_tls(t).map_err(e)) },
            Want::SignIn { activation } => Got::Done { what: w.clone(), result: portal_window(*activation) },
        };
        let _ = tx.send(g);
    });
}

enum BtMsg {
    Up,
    /// The thread asked for the status itself (a quiet connection).
    Probe,
    Got(vinculum_control::Event),
    Lost(String),
}

type BtSend = Arc<std::sync::Mutex<Option<std::os::unix::net::UnixStream>>>;

/// vinculumd's control socket (curia.md §14), as the pairing agent: what it
/// says, and a writer for what the page asks. A quiet connection is asked
/// for its status after 30 s and dropped as hung 10 s later.
fn follow_bt(tx: Sender<BtMsg>, send: BtSend) {
    use std::io::{Read, Write};
    use vinculum_control::{encode, Reader, Request};
    let path = std::env::var("CURIA_BT_SOCK").unwrap_or_else(|_| "/atrium/sockets/bluetooth-control/control.sock".into());
    std::thread::spawn(move || loop {
        let why = match std::os::unix::net::UnixStream::connect(&path) {
            Ok(mut s) => {
                let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                let why = if s.write_all(&encode(&Request::Hello { agent: true })).is_err() {
                    "vinculumd went away".to_string()
                } else {
                    *send.lock().unwrap_or_else(|p| p.into_inner()) = s.try_clone().ok();
                    if tx.send(BtMsg::Up).is_err() {
                        return;
                    }
                    let mut r = Reader::default();
                    let mut buf = [0u8; 4096];
                    let mut probing = false;
                    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                    'conn: loop {
                        match s.read(&mut buf) {
                            Ok(0) => break "vinculumd went away".to_string(),
                            Ok(n) => {
                                if probing {
                                    probing = false;
                                    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
                                }
                                r.push(&buf[..n]);
                                loop {
                                    match r.next::<vinculum_control::Event>() {
                                        Ok(Some(e)) => {
                                            if tx.send(BtMsg::Got(e)).is_err() {
                                                return;
                                            }
                                        }
                                        Ok(None) => break,
                                        Err(_) => break 'conn "vinculumd sent something unreadable".to_string(),
                                    }
                                }
                            }
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) && !probing => {
                                probing = true;
                                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                                // The page counts the answer as one it asked for.
                                if tx.send(BtMsg::Probe).is_err() {
                                    return;
                                }
                                if s.write_all(&encode(&Request::Status)).is_err() {
                                    break "vinculumd went away".to_string();
                                }
                            }
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break "vinculumd is not answering".to_string(),
                            Err(_) => break "vinculumd went away".to_string(),
                        }
                    }
                };
                *send.lock().unwrap_or_else(|p| p.into_inner()) = None;
                why
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => "vinculumd is not running".to_string(),
                std::io::ErrorKind::PermissionDenied => "Settings may not change Bluetooth".to_string(),
                _ => format!("vinculumd: {e}"),
            },
        };
        if tx.send(BtMsg::Lost(why)).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_secs(5));
    });
}

fn ask_portcullis(req: &portcullis_ipc::Request, wait: Duration) -> Result<portcullis_ipc::Response, String> {
    use portcullis_ipc::{round_trip, Request, Response, PROTO_VERSION};
    let path = portcullis_ipc::resolve_socket_path().ok_or("portcullisd is not running")?;
    let mut s = std::os::unix::net::UnixStream::connect(path).map_err(|e| format!("portcullisd: {e}"))?;
    s.set_read_timeout(Some(wait)).and_then(|_| s.set_write_timeout(Some(wait))).map_err(|e| e.to_string())?;
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { version }) if version == PROTO_VERSION => {}
        Ok(other) => return Err(format!("portcullisd: {other:?}")),
        Err(e) => return Err(format!("portcullisd is not answering ({e})")),
    }
    round_trip(&mut s, req).map_err(|e| format!("portcullisd is not answering ({e})"))
}

/// One Apps page ask of portcullisd (curia.md §13), on a thread of its own.
fn apps_work(w: curia::apps::Want, tx: Sender<curia::apps::Got>, refreshing: Arc<AtomicBool>) {
    use curia::apps::{Got, Want};
    use portcullis_ipc::{Request, Response};
    use std::sync::atomic::Ordering;
    if w == Want::Refresh && refreshing.swap(true, Ordering::SeqCst) {
        return;
    }
    // Turning a crossing on waits for the person on Sigillum's sheet.
    let wait = Duration::from_secs(if matches!(w, Want::SetCrossing { on: true, .. } | Want::RemovePersona { .. }) { 11 * 60 } else { 10 });
    std::thread::spawn(move || {
        let ask = |req: &Request| ask_portcullis(req, wait);
        let done = |r: Result<Response, String>| match r {
            Ok(Response::Ok) => Ok(()),
            Ok(Response::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected reply: {other:?}")),
            Err(e) => Err(e),
        };
        let got = match w {
            Want::Refresh => {
                let r = match ask(&Request::Access) {
                    Ok(Response::Access { apps }) => Ok(apps),
                    Ok(Response::Error { message }) => Err(message),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(e),
                };
                let _ = tx.send(Got::List(r));
                let l = match ask(&Request::Links) {
                    Ok(Response::Links { schemes }) => Ok(schemes),
                    Ok(Response::Error { message }) => Err(message),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(e),
                };
                let _ = tx.send(Got::Links(l));
                let sh = match ask(&Request::ShareTargets) {
                    Ok(Response::ShareTargets { targets }) => Ok(targets),
                    Ok(Response::Error { message }) => Err(message),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(e),
                };
                let _ = tx.send(Got::Share(sh));
                let c = match ask(&Request::Crossings) {
                    Ok(Response::Crossings { personas, on }) => Ok((personas, on)),
                    Ok(Response::Error { message }) => Err(message),
                    Ok(other) => Err(format!("unexpected reply: {other:?}")),
                    Err(e) => Err(e),
                };
                refreshing.store(false, Ordering::SeqCst);
                Got::Crossings(c)
            }
            Want::SetCrossing { switch, on, activation } => {
                let req = Request::SetCrossing { from: switch.from.clone(), to: switch.to.clone(), kind: switch.kind.clone(), on, activation };
                let r = done(ask(&req));
                let words = curia::apps::crossing_words(&switch);
                match &r {
                    Ok(()) => eprintln!("curia: {words}: {}", if on { "on" } else { "off" }),
                    Err(e) => eprintln!("curia: {words}: {e}"),
                }
                Got::CrossingDone { switch, result: r }
            }
            Want::AddPersona { name, colour, activation } => {
                let r = done(ask(&Request::AddPersona { name: name.clone(), colour: colour.clone(), activation }));
                match &r {
                    Ok(()) => eprintln!("curia: persona {name} added ({colour})"),
                    Err(e) => eprintln!("curia: add persona {name}: {e}"),
                }
                Got::PersonaDone { name: String::new(), result: r }
            }
            Want::SetColour { name, colour, activation } => {
                let r = done(ask(&Request::SetPersonaColour { name: name.clone(), colour: colour.clone(), activation }));
                match &r {
                    Ok(()) => eprintln!("curia: persona {name} is now {colour}"),
                    Err(e) => eprintln!("curia: colour of {name}: {e}"),
                }
                Got::PersonaDone { name, result: r }
            }
            Want::RemovePersona { name, activation } => {
                let r = done(ask(&Request::RemovePersona { name: name.clone(), activation }));
                match &r {
                    Ok(()) => eprintln!("curia: persona {name} removed"),
                    Err(e) => eprintln!("curia: remove persona {name}: {e}"),
                }
                Got::PersonaDone { name, result: r }
            }
            Want::SetLink { scheme, app, activation } => {
                let r = done(ask(&Request::SetLinkDefault { scheme: scheme.clone(), app: app.clone(), activation }));
                match &r {
                    Ok(()) => eprintln!("curia: {scheme} links: {}", app.as_deref().unwrap_or("ask each time")),
                    Err(e) => eprintln!("curia: {scheme} links: {e}"),
                }
                Got::LinkDone { scheme, result: r }
            }
            Want::SetShare { order, hidden, activation } => {
                let r = done(ask(&Request::SetShareTargets { order: order.clone(), hidden: hidden.clone(), activation }));
                match &r {
                    Ok(()) => eprintln!("curia: share sheet: order {order:?}, hidden {hidden:?}"),
                    Err(e) => eprintln!("curia: share sheet: {e}"),
                }
                Got::ShareDone(r)
            }
            Want::Allow { app_id, activation } => {
                let r = done(ask(&Request::ApproveAccess { app_id: app_id.clone(), activation }));
                match &r {
                    Ok(()) => eprintln!("curia: allowed {app_id}"),
                    Err(e) => eprintln!("curia: allowing {app_id}: {e}"),
                }
                Got::Done { app_id, result: r }
            }
            Want::SetBackground { app_id, persona, on, activation } => {
                let r = done(ask(&Request::SetBackground { app_id: app_id.clone(), persona: persona.clone(), on, activation }));
                match &r {
                    Ok(()) => eprintln!("curia: {app_id} in the background in {persona}: {}", if on { "on" } else { "off" }),
                    Err(e) => eprintln!("curia: {app_id} in the background in {persona}: {e}"),
                }
                Got::Done { app_id, result: r }
            }
            Want::SetListen { app_id, persona, network, on, activation } => {
                let r = done(ask(&Request::SetListen { app_id: app_id.clone(), persona, network, on, activation }));
                match &r {
                    Ok(()) => eprintln!("curia: {app_id}'s ports{}: {}", if network { " on this network" } else { "" }, if on { "on" } else { "off" }),
                    Err(e) => eprintln!("curia: {app_id}'s ports: {e}"),
                }
                Got::Done { app_id, result: r }
            }
            Want::Remove { app_id } => {
                let r = done(ask(&Request::RemoveAccess { app_id: app_id.clone() }));
                match &r {
                    Ok(()) => eprintln!("curia: removed {app_id}'s access"),
                    Err(e) => eprintln!("curia: removing {app_id}'s access: {e}"),
                }
                Got::Done { app_id, result: r }
            }
        };
        let _ = tx.send(got);
    });
}

fn main() {
    let (w, h) = std::env::var("CURIA_SIZE")
        .ok()
        .and_then(|s| s.split_once('x').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))))
        .unwrap_or((1280, 720));
    let mut win = match Window::open(&WindowDesc::new("Settings", SizeSpec::Fixed(w, h))) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("curia: frescod: {e}");
            std::process::exit(1);
        }
    };
    let dirty = Arc::new(AtomicBool::new(true));
    let page = Mutable::with_dirty(NetPage::new(), dirty.clone());
    let cred_state = Mutable::with_dirty(CredentialState::default(), dirty.clone());
    let cred = CredentialField::wifi_passphrase(cred_state.clone());
    // A VPN sign-in's password or code (vpn.md §9.3).
    let vcred_state = Mutable::with_dirty(CredentialState::default(), dirty.clone());
    let vcred = CredentialField::vpn_secret(vcred_state.clone());
    let size = Mutable::with_dirty((win.width, win.height), dirty.clone());
    let devs = Mutable::with_dirty(curia::devices::DevPage::default(), dirty.clone());
    let which = Mutable::with_dirty(curia::view::Which::default(), dirty.clone());
    let dev_scroll = Mutable::with_dirty(Default::default(), dirty.clone());
    let sound = Mutable::with_dirty(curia::sound::SoundPage::default(), dirty.clone());
    let (stx, srx) = channel();
    let sound_send: SoundSend = Arc::new(std::sync::Mutex::new(None));
    follow_sound(stx, sound_send.clone());
    let disp = Mutable::with_dirty(curia::display::DispPage::new(), dirty.clone());
    let bt = Mutable::with_dirty(curia::bluetooth::BtPage::default(), dirty.clone());
    let (btx, brx) = channel();
    let bt_send: BtSend = Arc::new(std::sync::Mutex::new(None));
    follow_bt(btx, bt_send.clone());
    let mut next_bt = Instant::now();
    let mut initial_gm = curia::game_mode::load_state_from(&curia::game_mode::state_path()).unwrap_or_else(|e| {
        eprintln!("curia: load game-mode.toml: {e}");
        curia::game_mode::GameModePage::new()
    });
    if let Err(e) = curia::game_mode::load_gpu_policy_into(&mut initial_gm, &curia::game_mode::gpu_policy_path()) {
        eprintln!("curia: load gpu-policy.toml: {e}");
    }
    let game_mode = Mutable::with_dirty(initial_gm, dirty.clone());
    let game_mode_scroll = Mutable::with_dirty(Default::default(), dirty.clone());
    let (gm_tx, gm_rx) = channel::<curia::game_mode::Got>();
    // Serialize background Game Mode persistence through a single FIFO worker
    // so rapid toggles cannot race or overwrite newer snapshots out of order.
    let (gm_save_tx, gm_save_rx) = channel::<curia::game_mode::GameModePage>();
    {
        let tx = gm_tx.clone();
        let st = curia::game_mode::state_path();
        let fc = curia::game_mode::forum_config_path();
        let gp = curia::game_mode::gpu_policy_path();
        std::thread::spawn(move || {
            while let Ok(mut latest) = gm_save_rx.recv() {
                while let Ok(newer) = gm_save_rx.try_recv() {
                    latest = newer;
                }
                let res = curia::game_mode::save_state_and_policy_to(&latest, &st, Some(&fc), Some(&gp));
                let _ = tx.send(curia::game_mode::Got::Saved(res));
            }
        });
    }
    let mut next_gm = Instant::now();
    let power = Mutable::with_dirty(curia::power::PowerPage::default(), dirty.clone());
    let power_scroll = Mutable::with_dirty(Default::default(), dirty.clone());
    let (power_tx, power_rx) = channel::<curia::power::PowerGot>();
    let mut next_power = Instant::now();
    let apps = Mutable::with_dirty(curia::apps::AppsPage::default(), dirty.clone());
    let (atx, arx) = channel();
    let apps_refreshing = Arc::new(AtomicBool::new(false));
    let mut next_apps = Instant::now();
    let printers = Mutable::with_dirty(curia::printers::PrintersPage::default(), dirty.clone());
    let (prtx, prrx) = channel();
    let mut next_printers = Instant::now();
    let backup = Mutable::with_dirty(curia::backup::BackupPage::default(), dirty.clone());
    let (bktx, bkrx) = channel();
    let mut next_backup = Instant::now();
    // A persona restored from a backup disk, its files not back yet
    // (backup.md §15.10): Settings opens on Backup once, if the person
    // hasn't gone to another page by the time Backup answers.
    let mut backup_first = true;
    curia::backup::with_backup(&backup, |b| b.refresh());
    let first_page = which.get();
    let vpn = Mutable::with_dirty(curia::vpn::VpnPage::default(), dirty.clone());
    let (vtx, vrx) = channel();
    let mut next_vpn = Instant::now();
    // The system picker, while a WireGuard file is chosen (vpn.md §7.3).
    let mut vpn_pick: Option<limen::proto::EmbedId> = None;
    let mut vpn_pick_ask = false;
    // The picker for the work-network sheet (a CA, our certificate).
    let mut net_pick: Option<limen::proto::EmbedId> = None;
    // An app's own settings pane on the Apps page (curia.md §15): the
    // embed, and the (app, persona) it is.
    let mut pane_embed: Option<(limen::proto::EmbedId, (String, String))> = None;
    let workspaces = Mutable::with_dirty(curia::workspace_access::Page::default(), dirty.clone());
    let (workspaces_tx, workspaces_rx) = channel();
    let mut workspace_page_open = false;
    let updates = Mutable::with_dirty(curia::app_updates::Page::default(), dirty.clone());
    let (updates_tx, updates_rx) = channel();
    let mut next_updates = Instant::now();
    let mut updates_open = false;
    let secure_boot = Mutable::with_dirty(curia::secure_boot::SecureBootSection::new(), dirty.clone());
    let (sb_tx, sb_rx) = channel::<Result<Result<curia::secure_boot::SecureBootStatus, String>, Result<String, String>>>();
    let mut next_sb = Instant::now();
    let gpu_trial = Mutable::with_dirty(curia::gpu_trial::GpuTrialSection::new(), dirty.clone());
    let (gpu_tx, gpu_rx) = channel::<Result<Result<curia::gpu_trial::GpuTrialStatus, String>, Result<String, String>>>();
    let mut next_gpu = Instant::now();
    let security_keys = Mutable::with_dirty(curia::security_keys::SecurityKeysSection::new(), dirty.clone());
    let (sk_tx, sk_rx) = channel::<Result<Result<Vec<curia::security_keys::KeySummary>, String>, Result<String, String>>>();
    let mut next_sk = Instant::now();
    let fde = Mutable::with_dirty(curia::fde::DiskEncryptionSection::new(), dirty.clone());
    let (fde_tx, fde_rx) = channel::<Result<Result<curia::fde::FdeStatus, String>, Result<String, String>>>();
    let mut next_fde = Instant::now();
    let palette = CommandPaletteState::with_dirty(dirty.clone());
    let view = CuriaView { updates: updates.clone(), updates_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), workspaces: workspaces.clone(), workspace_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), which: which.clone(), page: page.clone(), devs: devs.clone(), dev_scroll, secure_boot: secure_boot.clone(), sb_confirm: Mutable::with_dirty(Default::default(), dirty.clone()), gpu_trial: gpu_trial.clone(), security_keys: security_keys.clone(), sk_name: Mutable::with_dirty(Default::default(), dirty.clone()), fde: fde.clone(), fde_pin: Mutable::with_dirty(pergola::text_edit::TextEdit::new("").secret(true), dirty.clone()), disp: disp.clone(), disp_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), power: power.clone(), power_scroll, sound: sound.clone(), sound_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), game_mode: game_mode.clone(), game_mode_scroll, apps: apps.clone(), apps_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), bt: bt.clone(), bt_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), bt_code: Mutable::with_dirty(Default::default(), dirty.clone()), persona_field: Mutable::with_dirty(Default::default(), dirty.clone()), persona_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), net_fields: std::array::from_fn(|_| Mutable::with_dirty(Default::default(), dirty.clone())), net_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), cred: cred.clone(), size: size.clone(), printers: printers.clone(), printers_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), printer_fields: std::array::from_fn(|_| Mutable::with_dirty(Default::default(), dirty.clone())), backup: backup.clone(), backup_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), vpn: vpn.clone(), vpn_scroll: Mutable::with_dirty(Default::default(), dirty.clone()), vpn_fields: std::array::from_fn(|_| Mutable::with_dirty(Default::default(), dirty.clone())), vpn_cred: vcred.clone(), palette };
    let view_keys = view.clone();
    let (ptx, prx) = channel();
    let refreshing = Arc::new(AtomicBool::new(false));
    let mut next_disp = Instant::now();
    let (dtx, drx) = channel();
    follow_devices(dtx);
    // Arca's passphrase field comes through limend (curia.md §4). Without
    // it the row shows a field that can't be typed into: Curia never takes
    // a passphrase itself.
    // limend going away (or not there yet) is retried every 5 s; the field
    // is asked for again at most every 2 s.
    // Said once per outage, not every 5 s.
    let mut limend_said = false;
    let mut link_limend = |win: &mut Window| match Embeds::connect() {
        Ok(e) => {
            win.set_slot_binder(Embeds::binder(&e));
            eprintln!("curia: limend: connected");
            limend_said = false;
            Some(e)
        }
        Err(e) => {
            if !limend_said {
                eprintln!("curia: limend: {e:?}: no passphrase field for now");
                limend_said = true;
            }
            None
        }
    };
    let mut embeds = link_limend(&mut win);
    let mut next_limend = Instant::now() + Duration::from_secs(5);
    let mut cred_embed = None;
    let mut vcred_embed = None;
    let mut next_ask = Instant::now();
    let mut next_vask = Instant::now();
    let mut failed = false;
    let mut app = App::new_with_flag(view, dirty);
    let (tx, rx): (Sender<Got>, Receiver<Got>) = channel();
    follow(tx.clone());
    let scanning = Arc::new(AtomicBool::new(false));
    let until = std::env::var("CURIA_SECS").ok().and_then(|s| s.parse::<u64>().ok()).map(|s| Instant::now() + Duration::from_secs(s));
    let mut next_scan = Instant::now() + Duration::from_secs(15);
    let win_id = win.id();
    loop {
        match win.step_with(&mut app, Some(Duration::from_millis(100)), |ev| {
            match ev {
                fresco_client::Event::Key { window_id, .. } if *window_id == win_id => {
                    translate(ev).is_some_and(|pev| view_keys.take_key(&pev))
                }
                _ => false,
            }
        }) {
            Ok(StepResult::Closed) => break,
            Ok(_) => {}
            Err(e) => {
                // Exit as a failure, so supervision (restart = on-crash)
                // brings Settings back when frescod does.
                eprintln!("curia: frescod: {e}");
                failed = true;
                break;
            }
        }
        if size.get() != (win.width, win.height) {
            size.set((win.width, win.height));
        }
        while let Ok(r) = drx.try_recv() {
            curia::view::with_devs(&devs, |d| d.apply(r));
        }
        {
            let mut sb = secure_boot.get_cloned();
            let mut sb_ch = false;
            while let Ok(msg) = sb_rx.try_recv() {
                match msg {
                    Ok(st) => sb.apply_status(st),
                    Err(enr) => sb.apply_enrol_result(enr),
                }
                sb_ch = true;
            }
            if which.get() == curia::view::Which::Devices && Instant::now() >= next_sb {
                next_sb = Instant::now() + Duration::from_secs(10);
                sb.refresh();
            }
            let sb_wants = sb.take_wants();
            if sb_ch || !sb_wants.is_empty() {
                secure_boot.set(sb);
            }
            for w in sb_wants {
                let tx = sb_tx.clone();
                match w {
                    curia::secure_boot::Want::Refresh => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Ok(probe_secure_boot()));
                        });
                    }
                    curia::secure_boot::Want::Enroll { confirmation } => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_secure_boot_enrol(&confirmation)));
                        });
                    }
                }
            }
        }
        {
            let mut gpu = gpu_trial.get_cloned();
            let mut gpu_ch = false;
            while let Ok(msg) = gpu_rx.try_recv() {
                match msg {
                    Ok(st) => gpu.apply_status(st),
                    Err(arm) => gpu.apply_arm_result(arm),
                }
                gpu_ch = true;
            }
            if which.get() == curia::view::Which::Devices {
                if Instant::now() >= next_gpu {
                    next_gpu = Instant::now() + Duration::from_secs(10);
                    gpu.refresh();
                }
            } else {
                next_gpu = Instant::now();
            }
            let gpu_wants = gpu.take_wants();
            if gpu_ch || !gpu_wants.is_empty() {
                gpu_trial.set(gpu);
            }
            for w in gpu_wants {
                let tx = gpu_tx.clone();
                match w {
                    curia::gpu_trial::Want::Refresh => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Ok(probe_gpu_trial_status()));
                        });
                    }
                    curia::gpu_trial::Want::ArmTrial { driver } => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_gpu_trial_arm(&driver)));
                        });
                    }
                }
            }
        }
        {
            let mut sk = security_keys.get_cloned();
            let mut sk_ch = false;
            while let Ok(msg) = sk_rx.try_recv() {
                match msg {
                    Ok(list) => sk.apply_keys(list),
                    Err(act) => sk.apply_action_result(act),
                }
                sk_ch = true;
            }
            if which.get() == curia::view::Which::Devices {
                if Instant::now() >= next_sk {
                    next_sk = Instant::now() + Duration::from_secs(10);
                    sk.refresh();
                }
            } else {
                next_sk = Instant::now();
            }
            let sk_wants = sk.take_wants();
            if sk_ch || !sk_wants.is_empty() {
                security_keys.set(sk);
            }
            for w in sk_wants {
                let tx = sk_tx.clone();
                match w {
                    curia::security_keys::Want::Refresh => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Ok(probe_security_keys()));
                        });
                    }
                    curia::security_keys::Want::Enrol { name } => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_enrol_security_key(&name)));
                        });
                    }
                    curia::security_keys::Want::Remove { cred_id, name } => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_remove_security_key(&cred_id, &name)));
                        });
                    }
                }
            }
        }
        {
            let mut fde_sec = fde.get_cloned();
            let mut fde_ch = false;
            while let Ok(msg) = fde_rx.try_recv() {
                match msg {
                    Ok(st) => fde_sec.apply_status(st),
                    Err(act) => fde_sec.apply_action_result(act),
                }
                fde_ch = true;
            }
            if which.get() == curia::view::Which::Devices {
                if Instant::now() >= next_fde {
                    next_fde = Instant::now() + Duration::from_secs(10);
                    fde_sec.refresh();
                }
            } else {
                next_fde = Instant::now();
            }
            let fde_wants = fde_sec.take_wants();
            if fde_ch || !fde_wants.is_empty() {
                fde.set(fde_sec);
            }
            for w in fde_wants {
                let tx = fde_tx.clone();
                match w {
                    curia::fde::Want::Refresh => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Ok(probe_fde_status()));
                        });
                    }
                    curia::fde::Want::SetPin { pin } => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_fde_set_pin(&pin)));
                        });
                    }
                    curia::fde::Want::ClearPin => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_fde_simple("clear-pin", "Cleared TPM Boot PIN.")));
                        });
                    }
                    curia::fde::Want::RotateRecovery => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_fde_simple("rotate-recovery", "Rotated FDE recovery key.")));
                        });
                    }
                    curia::fde::Want::ResealTpm => {
                        std::thread::spawn(move || {
                            let _ = tx.send(Err(run_fde_simple("reseal-tpm", "Resealed TPM 2.0 FDE slot.")));
                        });
                    }
                }
            }
        }
        // The Sound page: what choragusd says, and what the page asks.
        {
            let mut sp = sound.get_cloned();
            let mut sch = false;
            while let Ok(m) = srx.try_recv() {
                match m {
                    SoundMsg::Up => sp.connected(),
                    SoundMsg::Got(m) => sp.apply(m),
                    SoundMsg::Lost(why) => sp.lost(why),
                }
                sch = true;
            }
            let wants = sp.take_wants();
            if !wants.is_empty() {
                if let Some(c) = sound_send.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                    for w in &wants {
                        let _ = c.send(w);
                    }
                }
                sch = true;
            }
            if sch {
                sound.set(sp);
            }
        }
        // The Display page: forum-wm is asked again every 3 s while it shows
        // (a monitor plugged in, the bar's light/dark switch), and an unkept
        // resolution goes back.
        {
            let mut d = disp.get_cloned();
            let mut dch = false;
            while let Ok(g) = prx.try_recv() {
                d.apply(g);
                dch = true;
            }
            if d.tick(Instant::now()) {
                dch = true;
            }
            if which.get() == curia::view::Which::Display && Instant::now() >= next_disp {
                next_disp = Instant::now() + Duration::from_secs(3);
                d.wants.push(curia::display::Want::Refresh);
            }
            let wants = d.take_wants();
            if dch || !wants.is_empty() {
                disp.set(d);
            }
            for w in wants {
                display_work(w, ptx.clone(), refreshing.clone());
            }
        }
        // The Bluetooth page: what vinculumd says, and what the page asks;
        // the controller and the paired devices again every 10 s while it
        // shows.
        {
            let mut b = bt.get_cloned();
            let mut bch = false;
            while let Ok(m) = brx.try_recv() {
                match m {
                    BtMsg::Up => b.connected(),
                    BtMsg::Probe => b.probed(),
                    BtMsg::Got(e) => b.apply(e),
                    BtMsg::Lost(why) => b.lost(why),
                }
                bch = true;
            }
            if which.get() == curia::view::Which::Bluetooth && Instant::now() >= next_bt {
                // A controller still starting is asked again sooner.
                next_bt = Instant::now() + Duration::from_secs(if b.ready() { 10 } else { 2 });
                b.refresh();
            } else if which.get() != curia::view::Which::Bluetooth {
                next_bt = Instant::now();
            }
            let wants = b.take_wants();
            if !wants.is_empty() {
                use std::io::Write;
                if let Some(c) = bt_send.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                    for w in &wants {
                        let _ = c.write_all(&vinculum_control::encode(w));
                    }
                }
                bch = true;
            }
            if bch {
                bt.set(b);
            }
        }
        {
            let mut p = updates.get_cloned();
            if let Ok((rows, status)) = updates_rx.try_recv() {
                match rows {
                    Ok(rows) => { p.rows = rows; p.status = status; }
                    Err(error) => p.status = format!("Could not check app updates: {error}"),
                }
                p.busy = false;
                updates.set(p.clone());
            }
            if which.get() == curia::view::Which::AppUpdates {
                if !p.busy && (p.review.is_some() || Instant::now() >= next_updates) {
                    let review = p.review.take();
                    let opened = !updates_open;
                    updates_open = true;
                    let tx = updates_tx.clone();
                    p.busy = true;
                    updates.set(p);
                    next_updates = Instant::now() + Duration::from_secs(15);
                    std::thread::spawn(move || {
                        let status = review.map(|id| curia::app_updates::review(&id).unwrap_or_else(|e| e)).unwrap_or_default();
                        let _ = tx.send((curia::app_updates::load(), status));
                        if opened {
                            // The next page poll picks up the per-source refresh.
                            if let Err(e) = opifex::proto::ask(&opifex::proto::Request::CheckAppUpdates) {
                                eprintln!("curia: catalog refresh: {e}");
                            }
                        }
                    });
                }
            } else { next_updates = Instant::now(); updates_open = false; }
        }
        // The Apps page: asked again every 10 s while it shows (an app
        // installed, or allowed at its launch), and after each change.
        {
            let mut a = apps.get_cloned();
            let mut ach = false;
            while let Ok(g) = arx.try_recv() {
                a.apply(g);
                ach = true;
            }
            let shown = matches!(
                which.get(),
                curia::view::Which::Apps | curia::view::Which::Personas | curia::view::Which::GameMode
            );
            if shown && Instant::now() >= next_apps {
                next_apps = Instant::now() + Duration::from_secs(10);
                a.refresh();
            } else if !shown {
                // Shown again: asked at once.
                next_apps = Instant::now();
            }
            if let Some(Ok(ref list)) = a.list {
                let pairs: Vec<(String, String)> = list
                    .iter()
                    .filter(|e| !e.restricted.iter().any(|r| r == "app-grants"))
                    .map(|e| (e.id.clone(), e.name.clone()))
                    .collect();
                if !pairs.is_empty() {
                    curia::game_mode::with_game_mode(&game_mode, |gm| gm.sync_apps(&pairs));
                }
            }
            let wants = a.take_wants();
            if ach || !wants.is_empty() {
                apps.set(a);
            }
            for w in wants {
                apps_work(w, atx.clone(), apps_refreshing.clone());
            }
        }
        // Game Mode page: poll moderamend-status, manifest hints, and save changes atomically.
        {
            let mut gm = game_mode.get_cloned();
            let mut gm_changed = false;
            while let Ok(g) = gm_rx.try_recv() {
                gm.apply(g);
                gm_changed = true;
            }
            let gm_shown = matches!(
                which.get(),
                curia::view::Which::GameMode | curia::view::Which::Apps
            );
            if gm_shown && Instant::now() >= next_gm {
                next_gm = Instant::now() + Duration::from_secs(3);
                gm.refresh();
            } else if !gm_shown {
                next_gm = Instant::now();
            }
            let gm_wants = gm.take_wants();
            if gm_changed || !gm_wants.is_empty() {
                game_mode.set(gm.clone());
            }
            for w in gm_wants {
                match w {
                    curia::game_mode::Want::Refresh => {
                        let tx = gm_tx.clone();
                        std::thread::spawn(move || {
                            let status = curia::game_mode::query_live_status_at(
                                &curia::game_mode::status_socket_path(),
                            );
                            let _ = tx.send(curia::game_mode::Got::Status(status));
                            let hints = curia::game_mode::scan_declared_game_hints_in(
                                &curia::game_mode::apps_dir_path(),
                            );
                            let _ = tx.send(curia::game_mode::Got::Hints(hints));
                        });
                    }
                    curia::game_mode::Want::Save => {
                        let _ = gm_save_tx.send(gm.clone());
                    }
                }
            }
        }
        // Power & Battery page: poll and apply changes via moderamend-power.sock.
        {
            let mut pwr = power.get_cloned();
            let mut pwr_changed = false;
            while let Ok(g) = power_rx.try_recv() {
                pwr.apply(g);
                pwr_changed = true;
            }
            if which.get() == curia::view::Which::Power {
                if Instant::now() >= next_power {
                    next_power = Instant::now() + Duration::from_secs(3);
                    pwr.refresh();
                }
            } else {
                next_power = Instant::now();
            }
            let pwr_wants = pwr.take_wants();
            if pwr_changed || !pwr_wants.is_empty() {
                power.set(pwr);
            }
            for w in pwr_wants {
                let tx = power_tx.clone();
                std::thread::spawn(move || {
                    let msg = match w {
                        curia::power::PowerWant::Refresh => {
                            curia::power::PowerGot::Status(curia::power::query_power_default())
                        }
                        ref other => {
                            curia::power::PowerGot::Updated(curia::power::send_want_default(other))
                        }
                    };
                    let _ = tx.send(msg);
                });
            }
        }
        // The Printers page: asked again every 5 s while it shows, and
        // after each change.
        {
            let mut pp = printers.get_cloned();
            let mut pch = false;
            while let Ok(g) = prrx.try_recv() {
                pp.apply(g);
                pch = true;
            }
            if which.get() == curia::view::Which::Printers {
                if Instant::now() >= next_printers {
                    next_printers = Instant::now() + Duration::from_secs(5);
                    pp.refresh();
                }
            } else {
                next_printers = Instant::now();
            }
            let wants = pp.take_wants();
            let names: Vec<(u32, String)> = match &pp.printers {
                Some(Ok(v)) => v.iter().map(|p| (p.id, p.name.clone())).collect(),
                _ => Vec::new(),
            };
            if pch || !wants.is_empty() {
                printers.set(pp);
            }
            for w in wants {
                curia::printers::work(w, names.clone(), prtx.clone());
            }
        }
        // The Backup page: asked again every 10 s while it shows, and
        // after each change.
        {
            let mut bp = backup.get_cloned();
            let mut bch = false;
            while let Ok(g) = bkrx.try_recv() {
                let status = matches!(g, curia::backup::Got::Status(_));
                bp.apply(g);
                bch = true;
                if status && backup_first {
                    backup_first = false;
                    if bp.waiting() && which.get() == first_page {
                        which.set(curia::view::Which::Backup);
                    }
                }
            }
            if which.get() == curia::view::Which::Backup {
                if Instant::now() >= next_backup {
                    next_backup = Instant::now() + Duration::from_secs(10);
                    bp.refresh();
                }
            } else {
                next_backup = Instant::now();
            }
            let wants = bp.take_wants();
            if bch || !wants.is_empty() {
                backup.set(bp);
            }
            for w in wants {
                curia::backup::work(w, bktx.clone());
            }
        }
        let workspace_page_now = which.get() == curia::view::Which::WorkspaceCredentials;
        if let Ok(result) = workspaces_rx.try_recv() {
            curia::workspace_access::update(&workspaces, |page| page.apply(result));
        }
        if workspace_page_now && !workspace_page_open {
            curia::workspace_access::update(&workspaces, |page| page.open());
        }
        workspace_page_open = workspace_page_now;
        if workspaces.get_cloned().has_request() {
            let mut page = workspaces.get_cloned();
            let request = page.take_request().expect("pending workspace request");
            workspaces.set(page);
            let tx = workspaces_tx.clone();
            std::thread::spawn(move || {
                use portcullis_ipc::Response;
                let result = ask_portcullis(&request, Duration::from_secs(15)).and_then(|reply| match reply {
                    Response::Error { message } => Err(message),
                    reply => Ok(reply),
                });
                let _ = tx.send(result);
            });
        }
        // The VPN page: asked again every 3 s while it shows (a handshake,
        // a lost peer), and after each change.
        {
            let mut vp = vpn.get_cloned();
            let mut vch = false;
            while let Ok(g) = vrx.try_recv() {
                vp.apply(g);
                vch = true;
            }
            if which.get() == curia::view::Which::Vpn {
                if Instant::now() >= next_vpn {
                    next_vpn = Instant::now() + Duration::from_secs(3);
                    vp.refresh();
                }
            } else {
                next_vpn = Instant::now();
            }
            let wants = vp.take_wants();
            if vch || !wants.is_empty() {
                vpn.set(vp);
            }
            for w in wants {
                if w == curia::vpn::Want::Pick {
                    vpn_pick_ask = true;
                } else {
                    curia::vpn::work(w, vtx.clone());
                }
            }
        }
        let mut changed = false;
        let mut p = page.get_cloned();
        while let Ok(g) = rx.try_recv() {
            p.apply(g);
            changed = true;
        }
        // Arca's field: asked for while a passphrase row is open.
        if embeds.is_none() && Instant::now() >= next_limend {
            next_limend = Instant::now() + Duration::from_secs(5);
            embeds = link_limend(&mut win);
        }
        let field_up = embeds.is_some() && cred_embed.is_some();
        if p.field_up != field_up {
            p.field_up = field_up;
            changed = true;
        }
        if let Some(e) = &embeds {
            if std::mem::take(&mut p.reset_field) {
                if let Some(id) = cred_embed.take() {
                    let _ = e.borrow_mut().detach_embed(id);
                }
                cred_state.set(CredentialState::default());
                changed = true;
            }
            match (p.asking.is_some(), cred_embed) {
                (true, None) if Instant::now() >= next_ask => {
                    next_ask = Instant::now() + Duration::from_secs(2);
                    if let Some(token) = win.embed_token() {
                        let asked = e.borrow_mut().request("credential", token, cred.slot_key());
                        match asked {
                            Ok(id) => {
                                let _ = e.borrow_mut().send(id, cred.configure().encode());
                                cred_embed = Some(id);
                            }
                            Err(err) => eprintln!("curia: Arca's passphrase field: {err:?}"),
                        }
                    }
                }
                (false, Some(id)) => {
                    let _ = e.borrow_mut().detach_embed(id);
                    cred_embed = None;
                    cred_state.set(CredentialState::default());
                }
                _ => {}
            }
            // Arca's field for a VPN sign-in: while a gateway asks for a
            // password or code on the VPN page.
            {
                let mut vp = vpn.get_cloned();
                let mut vch = false;
                if std::mem::take(&mut vp.reset_field) {
                    if let Some(id) = vcred_embed.take() {
                        let _ = e.borrow_mut().detach_embed(id);
                    }
                    vcred_state.set(CredentialState::default());
                    vch = true;
                }
                let want = vp.wants_field() && which.get() == curia::view::Which::Vpn;
                match (want, vcred_embed) {
                    (true, None) if Instant::now() >= next_vask => {
                        next_vask = Instant::now() + Duration::from_secs(2);
                        if let Some(token) = win.embed_token() {
                            // Asked first: the borrow ends before `send` takes it again.
                            let asked = e.borrow_mut().request("credential", token, vcred.slot_key());
                            match asked {
                                Ok(id) => {
                                    let _ = e.borrow_mut().send(id, vcred.configure().encode());
                                    vcred_embed = Some(id);
                                }
                                Err(err) => eprintln!("curia: Arca's VPN field: {err:?}"),
                            }
                        }
                    }
                    (false, Some(id)) => {
                        let _ = e.borrow_mut().detach_embed(id);
                        vcred_embed = None;
                        vcred_state.set(CredentialState::default());
                    }
                    _ => {}
                }
                let up = vcred_embed.is_some();
                if vp.field_up != up {
                    vp.field_up = up;
                    vch = true;
                }
                if vp.tick(Instant::now()) {
                    vch = true;
                }
                if vch {
                    vpn.set(vp);
                }
            }
            if std::mem::take(&mut vpn_pick_ask) && vpn_pick.is_none() {
                let for_cert = vpn.get_cloned().pick_cert.is_some();
                let asked = win.embed_token().ok_or(()).and_then(|token| {
                    let filter = if for_cert {
                        limen::picker::Filter { title: "Import the signed certificate".into(), extensions: vec!["pem".into(), "crt".into(), "cer".into()], ..limen::picker::Filter::file() }
                    } else {
                        limen::picker::Filter { title: "Import a WireGuard file".into(), extensions: vec!["conf".into()], ..limen::picker::Filter::file() }
                    };
                    let id = e.borrow_mut().request("picker", token, curia::vpn::PICK_SLOT).map_err(|_| ())?;
                    e.borrow_mut().send(id, limen::picker::ToChild::Open(filter).encode()).map_err(|_| ())?;
                    Ok(id)
                });
                match asked {
                    Ok(id) => vpn_pick = Some(id),
                    Err(()) => {
                        let _ = vtx.send(curia::vpn::Got::Picked(Err("the picker didn't open".into())));
                    }
                }
            }
            // An app's pane: asked for once per open, while the Apps page
            // shows it; gone when it closes or the page goes.
            {
                let mut a = apps.get_cloned();
                let want = a.pane.as_ref().filter(|_| which.get() == curia::view::Which::Apps).map(|x| (x.app.clone(), x.persona.clone()));
                if pane_embed.as_ref().map(|(_, w)| w) != want.as_ref() {
                    if let Some((id, _)) = pane_embed.take() {
                        let _ = e.borrow_mut().detach_embed(id);
                    }
                    match (&want, win.embed_token()) {
                        (Some((app, persona)), Some(token)) => {
                            let asked = e.borrow_mut().request_app_settings(token, curia::apps::PANE_SLOT, app, persona);
                            match asked {
                                Ok(id) => pane_embed = Some((id, (app.clone(), persona.clone()))),
                                Err(err) => {
                                    eprintln!("curia: {app}'s settings in {persona}: {err:?}");
                                    a.pane_gone("Its settings didn't open");
                                    apps.set(a.clone());
                                }
                            }
                        }
                        (Some(_), None) => {}
                        (None, _) => {
                            if a.pane.is_some() {
                                a.close_settings();
                                apps.set(a.clone());
                            }
                        }
                    }
                }
            }
            if let (Some(what), None) = (p.pick, net_pick) {
                let asked = win.embed_token().ok_or(()).and_then(|token| {
                    let title = match what {
                        curia::network::NetPick::Ca => "The network's CA certificate",
                        curia::network::NetPick::Cert => "Import the signed certificate",
                    };
                    let filter = limen::picker::Filter { title: title.into(), extensions: vec!["pem".into(), "crt".into(), "cer".into(), "der".into()], ..limen::picker::Filter::file() };
                    let id = e.borrow_mut().request("picker", token, curia::vpn::PICK_SLOT).map_err(|_| ())?;
                    e.borrow_mut().send(id, limen::picker::ToChild::Open(filter).encode()).map_err(|_| ())?;
                    Ok(id)
                });
                match asked {
                    Ok(id) => net_pick = Some(id),
                    Err(()) => p.apply(Got::Picked(Err("the picker didn't open".into()))),
                }
                changed = true;
            }
            let mut lost = false;
            loop {
                let ev = e.borrow_mut().poll(Duration::from_millis(1));
                match ev {
                    // A certificate picked for the work-network sheet.
                    Ok(Some(limen::proto::ParentEvent::MessageFd { embed, bytes })) if Some(embed) == net_pick => {
                        let fd = e.borrow_mut().take_fd();
                        if let (Some(limen::picker::ToParent::File { name, .. }), Some(fd)) = (limen::picker::ToParent::decode(&bytes), fd) {
                            use std::io::Read;
                            let mut buf = Vec::new();
                            let max = 16 * 1024;
                            let r = match std::fs::File::from(fd).take(max + 1).read_to_end(&mut buf) {
                                Ok(n) if n as u64 > max => Err(format!("{name} is too large for a certificate")),
                                Ok(_) => Ok((name, buf)),
                                Err(err) => Err(format!("couldn't read {name}: {err}")),
                            };
                            p.apply(Got::Picked(r));
                            changed = true;
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if Some(embed) == net_pick => {
                        let end = match limen::picker::ToParent::decode(&bytes) {
                            Some(limen::picker::ToParent::Done { files }) => Some(if files == 0 { Some(String::new()) } else { None }),
                            Some(limen::picker::ToParent::Cancelled) => Some(Some(String::new())),
                            Some(limen::picker::ToParent::Failed { why }) => Some(Some(why)),
                            _ => None,
                        };
                        if let Some(err) = end {
                            if let Some(why) = err {
                                p.apply(Got::Picked(Err(why)));
                            }
                            let _ = e.borrow_mut().detach_embed(embed);
                            net_pick = None;
                            changed = true;
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed, .. })) if Some(embed) == net_pick => {
                        net_pick = None;
                        p.apply(Got::Picked(Err("the picker went away".into())));
                        changed = true;
                    }
                    // A WireGuard file picked: read in (64 KiB at most).
                    Ok(Some(limen::proto::ParentEvent::MessageFd { embed, bytes })) if Some(embed) == vpn_pick => {
                        let fd = e.borrow_mut().take_fd();
                        if let (Some(limen::picker::ToParent::File { name, .. }), Some(fd)) = (limen::picker::ToParent::decode(&bytes), fd) {
                            use std::io::Read;
                            let mut buf = Vec::new();
                            let max = crypta_ctl::MAX_CONF as u64;
                            let r = match std::fs::File::from(fd).take(max + 1).read_to_end(&mut buf) {
                                Ok(n) if n as u64 > max => Err(format!("{name} is too large for a WireGuard file")),
                                Ok(_) => Ok((name, buf)),
                                Err(err) => Err(format!("couldn't read {name}: {err}")),
                            };
                            let _ = vtx.send(curia::vpn::Got::Picked(r));
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if Some(embed) == vpn_pick => {
                        match limen::picker::ToParent::decode(&bytes) {
                            Some(limen::picker::ToParent::Done { files }) => {
                                if files == 0 {
                                    let _ = vtx.send(curia::vpn::Got::Picked(Err(String::new())));
                                }
                                let _ = e.borrow_mut().detach_embed(embed);
                                vpn_pick = None;
                            }
                            Some(limen::picker::ToParent::Cancelled) => {
                                let _ = vtx.send(curia::vpn::Got::Picked(Err(String::new())));
                                let _ = e.borrow_mut().detach_embed(embed);
                                vpn_pick = None;
                            }
                            Some(limen::picker::ToParent::Failed { why }) => {
                                let _ = vtx.send(curia::vpn::Got::Picked(Err(why)));
                                let _ = e.borrow_mut().detach_embed(embed);
                                vpn_pick = None;
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::Attached { embed })) if pane_embed.as_ref().is_some_and(|(id, _)| *id == embed) => {
                        curia::view::with_apps(&apps, |a| a.pane_up());
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed, .. } | limen::proto::ParentEvent::Detached { embed }))
                        if pane_embed.as_ref().is_some_and(|(id, _)| *id == embed) => {
                        pane_embed = None;
                        curia::view::with_apps(&apps, |a| a.pane_gone("Its settings closed"));
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed, .. })) if Some(embed) == vpn_pick => {
                        vpn_pick = None;
                        let _ = vtx.send(curia::vpn::Got::Picked(Err("the picker went away".into())));
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if Some(embed) == vcred_embed => {
                        if let Some(m) = limen::credential::ToParent::decode(&bytes) {
                            vcred.apply(m);
                            let h = vcred_state.get_cloned().handle;
                            curia::vpn::with_vpn(&vpn, |a| a.field(h, Instant::now()));
                        }
                    }
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed, .. })) if Some(embed) == vcred_embed => {
                        vcred_embed = None;
                        vcred_state.set(CredentialState::default());
                        curia::vpn::with_vpn(&vpn, |a| a.field(None, Instant::now()));
                    }
                    Ok(Some(limen::proto::ParentEvent::Message { embed, bytes })) if Some(embed) == cred_embed => {
                        if let Some(m) = limen::credential::ToParent::decode(&bytes) {
                            cred.apply(m);
                            p.field(cred_state.get_cloned().handle, Instant::now());
                            changed = true;
                        }
                    }
                    // Arca's side went (arca-ui restarted): what was typed is
                    // gone with it; a new field is asked for.
                    Ok(Some(limen::proto::ParentEvent::ChildLost { embed, .. })) if Some(embed) == cred_embed => {
                        cred_embed = None;
                        cred_state.set(CredentialState::default());
                        p.field(None, Instant::now());
                        changed = true;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(err) => {
                        eprintln!("curia: limend: {err:?}");
                        lost = true;
                        break;
                    }
                }
            }
            if lost {
                if net_pick.take().is_some() {
                    p.apply(Got::Picked(Err("the picker went away".into())));
                }
                if vpn_pick.take().is_some() {
                    let _ = vtx.send(curia::vpn::Got::Picked(Err("the picker went away".into())));
                }
                if pane_embed.take().is_some() {
                    curia::view::with_apps(&apps, |a| a.pane_gone("Its settings closed"));
                }
                embeds = None;
                cred_embed = None;
                vcred_embed = None;
                vcred_state.set(CredentialState::default());
                cred_state.set(CredentialState::default());
                p.field(None, Instant::now());
                changed = true;
            }
        }
        if embeds.is_none() && p.pick.is_some() {
            p.apply(Got::Picked(Err("the system picker isn't running".into())));
            changed = true;
        }
        if std::mem::take(&mut vpn_pick_ask) {
            // Asked with no limend: the picker can't come.
            let _ = vtx.send(curia::vpn::Got::Picked(Err("the system picker isn't running".into())));
        }
        if p.tick(Instant::now()) {
            changed = true;
        }
        p.refresh(Instant::now());
        if Instant::now() >= next_scan {
            next_scan = Instant::now() + Duration::from_secs(15);
            if p.reachable && p.joining.is_none() {
                p.wants.push(Want::Scan);
            }
        }
        let wants = p.take_wants();
        if changed || !wants.is_empty() {
            page.set(p);
        }
        for w in wants {
            work(w, tx.clone(), scanning.clone());
        }
        if until.is_some_and(|u| Instant::now() >= u) {
            break;
        }
    }
    if failed {
        std::process::exit(1);
    }
}

fn probe_secure_boot() -> Result<curia::secure_boot::SecureBootStatus, String> {
    use curia::secure_boot::parse_atrium_tpm_probe_output;
    let bin = std::env::var("CURIA_ATRIUM_TPM_BIN").unwrap_or_else(|_| "atrium-tpm".into());
    let out = std::process::Command::new(&bin)
        .arg("probe")
        .output()
        .map_err(|e| format!("atrium-tpm probe: {e}"))?;
    if !out.status.success() {
        return Err(format!("atrium-tpm probe exited with {}", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let setup_mode = read_efi_setup_mode();
    let mut st = parse_atrium_tpm_probe_output(&text, setup_mode, false, false, false);
    if st.tier == "T" {
        st.atrium_enrolled = true;
        st.microsoft_cas_preserved = true;
        st.pk_archived_in_arca = true;
    }
    Ok(st)
}

fn read_efi_setup_mode() -> curia::secure_boot::FirmwareMode {
    use curia::secure_boot::FirmwareMode;
    let bin = std::env::var("CURIA_ATRIUM_TPM_BIN").unwrap_or_else(|_| "atrium-tpm".into());
    let Ok(out) = std::process::Command::new(&bin)
        .arg("sb-status")
        .output()
    else {
        return FirmwareMode::Unknown;
    };
    if !out.status.success() {
        return FirmwareMode::Unknown;
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(val) = line.strip_prefix("setup_mode: ") {
            return match val.trim() {
                "true" => FirmwareMode::SetupMode,
                "false" => FirmwareMode::UserMode,
                _ => FirmwareMode::Unknown,
            };
        }
    }
    FirmwareMode::Unknown
}

fn run_secure_boot_enrol(confirmation: &str) -> Result<String, String> {
    if confirmation != curia::secure_boot::CONFIRM_PHRASE {
        return Err("Missing typed confirmation phrase.".into());
    }
    let Ok(helper) = std::env::var("CURIA_SECURE_BOOT_ENROL_BIN") else {
        return Err("Secure Boot firmware enrolment helper requires P6B UEFI efivar/OVMF-SB integration.".into());
    };
    let out = std::process::Command::new(&helper)
        .arg("enroll")
        .output()
        .map_err(|e| format!("Secure Boot enrolment helper failed: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if msg.is_empty() {
            format!("enrolment helper exited with {}", out.status)
        } else {
            msg
        });
    }
    Ok("Enrolled Atrium db (keeping Microsoft UEFI CAs), KEK, and machine PK in Arca.".into())
}

fn gpu_trial_paths() -> (PathBuf, Option<PathBuf>, PathBuf) {
    let hw = std::env::var_os("CURIA_HARDWARE_TOML_PATH")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(curia::gpu_trial::DEFAULT_HARDWARE_TOML_PATH));
    let state_override = std::env::var_os("CURIA_GPU_TRIAL_STATE_PATH")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let state = state_override
        .clone()
        .unwrap_or_else(|| PathBuf::from(curia::gpu_trial::DEFAULT_GPU_TRIAL_STATE_PATH));
    (hw, state_override, state)
}

fn probe_gpu_trial_status() -> Result<curia::gpu_trial::GpuTrialStatus, String> {
    let (hw_path, _, state_path) = gpu_trial_paths();
    curia::gpu_trial::read_gpu_trial_status(&hw_path, &state_path)
}

fn run_gpu_trial_arm(driver: &str) -> Result<String, String> {
    if !curia::gpu_trial::is_valid_driver_token(driver) || driver == "none" {
        return Err(format!("invalid GPU driver token: {driver:?}"));
    }
    let (_, state_override, _) = gpu_trial_paths();
    let bin = std::env::var_os("CURIA_GPU_TRIAL_ARM_BIN")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(curia::gpu_trial::DEFAULT_GPU_TRIAL_ARM_BIN));
    let mut cmd = std::process::Command::new(&bin);
    cmd.args(["--gpu-trial-arm", "--driver", driver]);
    if let Some(state_path) = state_override {
        cmd.arg("--state").arg(state_path);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("atrium-oobe --gpu-trial-arm failed: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if msg.is_empty() {
            format!("atrium-oobe --gpu-trial-arm exited with {}", out.status)
        } else {
            msg
        });
    }
    Ok(format!(
        "Armed {driver} for trial on next boot. Restart to test accelerated graphics."
    ))
}

fn sigillum_socket() -> PathBuf {
    std::env::var_os("CURIA_SIGILLUM_SOCK")
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var_os("SIGILLUM_SOCKET").filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(sigillum_proto::client::SOCKET))
}

fn current_user() -> Result<String, String> {
    for var in ["CURIA_USER", "USER", "LOGNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    let out = std::process::Command::new("id")
        .arg("-un")
        .output()
        .map_err(|e| format!("could not determine current user: {e}"))?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if name.is_empty() {
        return Err("could not determine current user".into());
    }
    Ok(name)
}

fn ask_sigillum(req: sigillum_proto::client::Request, timeout: Duration) -> Result<sigillum_proto::client::Reply, String> {
    use sigillum_proto::client::MAX_MESSAGE;
    use sigillum_proto::{read_msg, write_msg};
    let sock = sigillum_socket();
    let mut stream = std::os::unix::net::UnixStream::connect(&sock)
        .map_err(|e| format!("sigillumd unavailable ({e})"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    write_msg(&mut stream, &req, MAX_MESSAGE).map_err(|e| format!("sigillumd send: {e}"))?;
    read_msg(&mut stream, MAX_MESSAGE)
        .map_err(|e| format!("sigillumd read: {e}"))?
        .ok_or_else(|| "sigillumd closed the connection".to_string())
}

fn refusal_message(reason: sigillum_proto::client::Refusal, action: &str) -> String {
    use sigillum_proto::client::Refusal;
    match reason {
        Refusal::Denied => format!("sigillumd denied {action} for this account or app."),
        Refusal::NotAllowed => "Cancelled or not verified.".into(),
        Refusal::Excluded => "This security key is already enrolled.".into(),
        Refusal::UnknownPeer => "Curia is not registered with Portcullis for security keys.".into(),
        Refusal::Busy => "Another Sigillum ceremony is already in progress.".into(),
        Refusal::Malformed => "Invalid security-key request.".into(),
        Refusal::Locked => "Unlock your session before managing security keys.".into(),
    }
}

fn probe_security_keys() -> Result<Vec<curia::security_keys::KeySummary>, String> {
    use sigillum_proto::client::{ListKeys, Reply, Request};
    let user = current_user()?;
    match ask_sigillum(
        Request::ListKeys(ListKeys { ceremony: 1, user }),
        Duration::from_secs(10),
    )? {
        Reply::Keys { keys, .. } => Ok(keys),
        Reply::Refused { reason, .. } => Err(refusal_message(reason, "listing security keys")),
        other => Err(format!("unexpected sigillumd reply: {other:?}")),
    }
}

fn run_enrol_security_key(name: &str) -> Result<String, String> {
    use sigillum_proto::client::{EnrolKey, Reply, Request};
    let user = current_user()?;
    match ask_sigillum(
        Request::EnrolKey(EnrolKey {
            ceremony: 1,
            user,
            name: name.to_string(),
        }),
        Duration::from_secs(310),
    )? {
        Reply::KeyEnrolled { .. } => Ok(format!("Enrolled \"{name}\".")),
        Reply::Refused { reason, .. } => Err(refusal_message(reason, "key enrolment")),
        other => Err(format!("unexpected sigillumd reply: {other:?}")),
    }
}

fn run_remove_security_key(cred_id: &[u8], name: &str) -> Result<String, String> {
    use sigillum_proto::client::{RemoveKey, Reply, Request};
    let user = current_user()?;
    match ask_sigillum(
        Request::RemoveKey(RemoveKey {
            ceremony: 1,
            user,
            cred_id: cred_id.to_vec(),
        }),
        Duration::from_secs(310),
    )? {
        Reply::KeyRemoved { .. } => Ok(format!("Removed \"{name}\".")),
        Reply::Refused { reason, .. } => Err(refusal_message(reason, "key removal")),
        other => Err(format!("unexpected sigillumd reply: {other:?}")),
    }
}

fn probe_fde_status() -> Result<curia::fde::FdeStatus, String> {
    let mut client = atrium_fde::ArcaFdeClient::connect_default()
        .map_err(|e| format!("arcad FDE status unavailable: {e}"))?;
    let st = client
        .status()
        .map_err(|e| format!("arcad FDE_STATUS failed: {e}"))?;
    Ok(curia::fde::FdeStatus {
        active: st.active,
        mode: st.mode,
        nvols: st.nvols,
        exported: st.exported,
        has_stored_mk: st.has_stored_mk,
    })
}

fn run_fde_set_pin(pin: &str) -> Result<String, String> {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;

    let bin = std::env::var("CURIA_ATRIUM_FDE_BIN").unwrap_or_else(|_| "atrium-fde".into());
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-int stack array for pipe(2).
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!("pipe failed: {}", std::io::Error::last_os_error()));
    }
    let (rfd, wfd) = (fds[0], fds[1]);
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("set-pin").arg("--pin-fd").arg(rfd.to_string());
    // SAFETY: `pre_exec` runs in child after fork before exec and clears FD_CLOEXEC on `rfd`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(rfd, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|e| {
        // SAFETY: closing pipe fds on spawn failure.
        unsafe {
            libc::close(rfd);
            libc::close(wfd);
        }
        format!("spawn atrium-fde: {e}")
    })?;
    // SAFETY: `rfd` handed to child, `wfd` wrapped in `File` for single write + close.
    unsafe { libc::close(rfd) };
    let write_res = {
        // SAFETY: `wfd` is the unique owned write end from `pipe(2)` above.
        let mut wf = unsafe { std::fs::File::from_raw_fd(wfd) };
        wf.write_all(pin.as_bytes())
    };
    let out = child.wait_with_output().map_err(|e| format!("wait atrium-fde: {e}"))?;
    if let Err(e) = write_res {
        return Err(format!("write PIN pipe: {e}"));
    }
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if msg.is_empty() {
            format!("atrium-fde exited with {}", out.status)
        } else {
            msg
        });
    }
    Ok("Updated TPM Boot PIN.".into())
}

fn run_fde_simple(subcmd: &str, ok_msg: &str) -> Result<String, String> {
    let bin = std::env::var("CURIA_ATRIUM_FDE_BIN").unwrap_or_else(|_| "atrium-fde".into());
    let out = std::process::Command::new(&bin)
        .arg(subcmd)
        .output()
        .map_err(|e| format!("atrium-fde {subcmd}: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if msg.is_empty() {
            format!("atrium-fde {subcmd} exited with {}", out.status)
        } else {
            msg
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        Ok(ok_msg.into())
    } else {
        Ok(format!("{ok_msg} {stdout}"))
    }
}
