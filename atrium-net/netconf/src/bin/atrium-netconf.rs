#![deny(clippy::undocumented_unsafe_blocks)]

//! atrium-netconf: network settings for apps (docs/spec/atrium-net.md §7.1).
//!
//! Serves `CLASS_NETCONF` on one socket per capability under `--dir`
//! (`/atrium/sockets/<capability>/<capability>.sock`) and turns each request
//! into atrium-net control lines. It holds two connections to atrium-net's
//! control socket, one for requests and one subscribed to its events, opened
//! as root; then it drops to its own uid and enters capability mode, so app
//! input is decoded by a process that can do nothing but talk to atrium-net.
//! If atrium-net goes away it exits (the service manager starts it again).
//!
//!   atrium-netconf [--ctl PATH] [--dir DIR] [--uid N] [--capsicum] [-v]

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_netconf::server::{serve, Backend};
use atrium_netconf::{lines, status, Fail, Grant, CertRequest, Enterprise, Iface, Join, KeyRequest, Nearby, Profile, Res, Routes, ServerSeen, SetStatic, Status, Target};
use aura_ipc::{Got, Line, Reader};

fn die(s: &str) -> ! {
    eprintln!("atrium-netconf: {s}");
    std::process::exit(1)
}

struct Peer {
    s: UnixStream,
    r: Reader,
    pending: Vec<Line>,
    /// Descriptors atrium-net sent with a reply (`mdns4`), oldest first.
    fds: Vec<OwnedFd>,
}

/// Reads with recvmsg so descriptors sent along are kept, not dropped.
struct WithFds<'a> {
    s: &'a UnixStream,
    fds: &'a mut Vec<OwnedFd>,
}

/// atrium-net sends descriptors only with an `mdns4` reply (two sockets), and
/// `print_discovery` clears them first; more than this waiting is a broken
/// peer.
const MAX_PENDING_FDS: usize = 4;

impl std::io::Read for WithFds<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let got = atrium_fdpass::recv(self.s.as_raw_fd(), buf, MAX_PENDING_FDS)?;
        if self.fds.len() + got.fds.len() > MAX_PENDING_FDS {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "too many descriptors pending from atrium-net"));
        }
        self.fds.extend(got.fds);
        Ok(got.n)
    }
}

impl Peer {
    /// Connects to atrium-net's control socket, waiting for it while
    /// atrium-net is not up yet (at boot it may still be waiting for a port):
    /// rc no longer waits for us (fast-boot.md §4.2), and dying here would
    /// only have daemon(8) restart us every 2 s. Our own sockets are already
    /// listening, so apps that connect meanwhile wait in the backlog.
    fn connect(p: &str) -> Peer {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        let mut pause = Duration::from_millis(5);
        let mut said = false;
        let s = loop {
            match UnixStream::connect(p) {
                Ok(s) => break s,
                Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => {
                    if !said { eprintln!("atrium-netconf: waiting for {p} ({e})"); said = true; }
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(500));
                }
                Err(e) => die(&format!("{p}: {e}")),
            }
        };
        Peer { s, r: Reader::default(), pending: Vec::new(), fds: Vec::new() }
    }

    /// The next line; atrium-net gone ends the process.
    fn next(&mut self) -> Option<Line> {
        loop {
            if !self.pending.is_empty() {
                return Some(self.pending.remove(0));
            }
            let mut rd = WithFds { s: &self.s, fds: &mut self.fds };
            match self.r.fill(&mut rd) {
                Ok(v) => self.pending.extend(v.into_iter().filter_map(|g| if let Got::Line(l) = g { Some(l) } else { None })),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return None,
                Err(_) => die("atrium-net closed its control socket"),
            }
        }
    }
}

struct Front {
    v: bool,
    calls: Mutex<Peer>,
    /// Everyone waiting for event lines (a join, a scan).
    waiters: Mutex<Vec<mpsc::Sender<Line>>>,
    subs: Mutex<Vec<mpsc::Sender<Status>>>,
    /// aura-mlme's last signal reading and when.
    rssi: Mutex<Option<(i32, Instant)>>,
    kick: Mutex<mpsc::Sender<()>>,
}

const RSSI_STALE: Duration = Duration::from_secs(15);

impl Front {
    fn log(&self, s: &str) {
        if self.v {
            eprintln!("atrium-netconf: {s}");
        }
    }

    /// A request to atrium-net: its reply lines, the last `ok` left out.
    fn call(&self, l: &Line) -> Res<Vec<Line>> {
        let mut p = self.calls.lock().unwrap();
        self.call_locked(&mut p, l)
    }

    fn call_locked(&self, p: &mut Peer, l: &Line) -> Res<Vec<Line>> {
        if l.send(&mut p.s).is_err() {
            die("atrium-net closed its control socket");
        }
        let end = Instant::now() + Duration::from_secs(15);
        let mut v = Vec::new();
        while Instant::now() < end {
            let Some(x) = p.next() else { continue };
            match x.verb.as_str() {
                "ok" => return Ok(v),
                "error" => {
                    let why = x.get("why").unwrap_or("?");
                    let st = if why == "no-wifi" { status::NO_WIFI } else { status::FAILED };
                    return Err(Fail::new(st, why));
                }
                _ => v.push(x),
            }
        }
        Err(Fail::new(status::UNAVAILABLE, "atrium-net did not answer"))
    }

    fn wait_lines(&self) -> mpsc::Receiver<Line> {
        let (tx, rx) = mpsc::channel();
        self.waiters.lock().unwrap().push(tx);
        rx
    }

    /// One event line from atrium-net.
    fn event(&self, l: Line) {
        if l.verb == "status" {
            if let Some(r) = l.num::<i32>("rssi") {
                *self.rssi.lock().unwrap() = Some((r, Instant::now()));
            }
        }
        if l.verb == "event" && l.get("what") == Some("roam-scan") {
            if let Some(r) = l.num::<i32>("rssi") {
                *self.rssi.lock().unwrap() = Some((r, Instant::now()));
            }
        }
        if l.verb == "state" && l.get("state") != Some("authorized") {
            *self.rssi.lock().unwrap() = None;
        }
        self.waiters.lock().unwrap().retain(|w| w.send(l.clone()).is_ok());
        let _ = self.kick.lock().unwrap().send(());
    }

    fn rssi(&self) -> Option<i32> {
        self.rssi.lock().unwrap().filter(|(_, t)| t.elapsed() < RSSI_STALE * 2).map(|(r, _)| r)
    }

    /// Ask aura-mlme for a fresh signal reading if ours is old, and wait a
    /// moment for it.
    fn refresh_rssi(&self) {
        if self.rssi.lock().unwrap().is_some_and(|(_, t)| t.elapsed() < RSSI_STALE) {
            return;
        }
        let rx = self.wait_lines();
        if self.call(&Line::new("wifi-status")).is_err() {
            return;
        }
        let end = Instant::now() + Duration::from_millis(1500);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(l) if l.verb == "status" => return,
                Ok(_) => {}
                Err(_) => return,
            }
        }
    }

    fn status_now(&self) -> Res<Status> {
        let v = self.call(&Line::new("status"))?;
        let s = lines::status(&v, None);
        if s.link == atrium_netconf::Link::Wifi {
            self.refresh_rssi();
            return Ok(lines::status(&v, self.rssi()));
        }
        Ok(s)
    }

    /// Subscribers hear the status after every event (and every 10 s).
    fn watch(self: Arc<Self>, kicks: mpsc::Receiver<()>) {
        let mut last: Option<Status> = None;
        loop {
            let _ = kicks.recv_timeout(Duration::from_secs(10));
            while kicks.try_recv().is_ok() {}
            if self.subs.lock().unwrap().is_empty() {
                last = None;
                continue;
            }
            let Ok(s) = self.status_now() else { continue };
            if last.as_ref() == Some(&s) {
                continue;
            }
            self.subs.lock().unwrap().retain(|t| t.send(s.clone()).is_ok());
            last = Some(s);
        }
    }

    fn known(&self) -> Vec<Vec<u8>> {
        self.profiles().map(|v| v.into_iter().map(|p| p.ssid).collect()).unwrap_or_default()
    }
}

/// An 802.1X join waits for the network's RADIUS server too.
const ENTERPRISE_JOIN: Duration = Duration::from_secs(120);

/// The end of a join atrium-net was asked for: authorized, or why not.
fn joined(rx: &mpsc::Receiver<Line>, wait: Duration) -> Res<()> {
    let end = Instant::now() + wait;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok(x) = rx.recv_timeout(left) else { break };
        match (x.verb.as_str(), x.get("state")) {
            ("state", Some("authorized")) => return Ok(()),
            ("state", Some("failed")) => return Err(Fail::new(status::FAILED, x.get("why").unwrap_or("failed"))),
            _ => {}
        }
    }
    Err(Fail::new(status::FAILED, "timed out"))
}

/// The 802.1X profile fields of `e` on a remember line.
fn eap_line(mut r: Line, e: &Enterprise) -> Line {
    r = r.with("method", &e.method).with_hex("identity", e.identity.as_bytes()).with_hex("domain", e.domain.as_bytes());
    if let Some(h) = &e.handle {
        r = r.with_hex("handle", h);
    }
    if let Some(k) = &e.key {
        r = r.with_hex("key", k);
    }
    if let Some(c) = &e.cert {
        r = r.with_hex("cert", c);
    }
    if let Some(a) = &e.anonymous {
        r = r.with_hex("anonymous", a.as_bytes());
    }
    if let Some(c) = &e.ca {
        r = r.with_hex("ca", c);
    }
    if e.system_roots {
        r = r.with("roots", "system");
    }
    r
}

/// The certificate a first sign-in stopped at, from aura-keys' `seen`.
fn seen(v: &[Line]) -> Res<ServerSeen> {
    let Some(l) = v.iter().find(|l| l.verb == "seen") else { return Err(Fail::new(status::FAILED, "nothing-seen")) };
    let text = |k: &str| l.hex(k).map(|v| String::from_utf8_lossy(&v).into_owned()).unwrap_or_default();
    Ok(ServerSeen {
        names: l.get("names").filter(|n| *n != "-").map(|n| n.split(',').take(16).map(str::to_string).collect()).unwrap_or_default(),
        subject: text("subject"),
        issuer: text("issuer"),
        not_after: l.get("not_after").unwrap_or("").to_string(),
        sha256: l.hex("top_sha256").filter(|h| h.len() == 32).ok_or_else(|| Fail::new(status::FAILED, "bad-seen"))?,
    })
}

/// A new EAP-TLS key's id and certificate request, from aura-keys' `key`.
fn key_request(v: &[Line]) -> Res<KeyRequest> {
    let bad = || Fail::new(status::FAILED, "bad-key-answer");
    let l = v.iter().find(|l| l.verb == "key").ok_or_else(bad)?;
    let key = l.hex("id").and_then(|k| <[u8; 16]>::try_from(k.as_slice()).ok()).ok_or_else(bad)?;
    let csr = l.hex("csr").filter(|c| c.first() == Some(&0x30) && c.len() <= 1024).ok_or_else(bad)?;
    Ok(KeyRequest { key, csr })
}

impl Backend for Front {
    fn status(&self) -> Res<Status> {
        self.status_now()
    }

    fn subscribe(&self) -> Res<mpsc::Receiver<Status>> {
        let s = self.status_now()?;
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(s);
        self.subs.lock().unwrap().push(tx);
        Ok(rx)
    }

    fn interfaces(&self) -> Res<Vec<Iface>> {
        Ok(self.call(&Line::new("status"))?.iter().filter_map(lines::iface).collect())
    }

    fn routes(&self) -> Res<Routes> {
        Ok(lines::routes(&self.call(&Line::new("status"))?))
    }

    fn profiles(&self) -> Res<Vec<Profile>> {
        Ok(self.call(&Line::new("wifi-list"))?.iter().filter_map(lines::profile).collect())
    }

    fn join(&self, j: Join) -> Res<()> {
        self.log(&format!("join {:?}", String::from_utf8_lossy(&j.ssid)));
        if j.passphrase.is_some() || j.handle.is_some() || j.open {
            let mut r = Line::new("wifi-remember").with_hex("ssid", &j.ssid).with("open", j.open as u8);
            if let Some(pw) = &j.passphrase {
                r = r.with_hex("secret", pw.as_bytes());
            }
            if let Some(h) = &j.handle {
                r = r.with_hex("handle", h);
            }
            if j.passphrase.is_some() || j.handle.is_some() {
                // Saved only if this join works: a mistyped passphrase
                // never replaces one that worked.
                r = r.with("trial", 1);
            }
            self.call(&r)?;
        }
        let rx = self.wait_lines();
        let mut l = Line::new("wifi-join").with_hex("ssid", &j.ssid);
        if j.open {
            l = l.with("security", "open");
        }
        self.call(&l)?;
        joined(&rx, Duration::from_secs(60))
    }

    fn join_enterprise(&self, e: Enterprise) -> Res<()> {
        self.log(&format!("join 802.1X {:?} ({})", String::from_utf8_lossy(&e.ssid), e.method));
        self.call(&eap_line(Line::new("wifi-remember-eap").with_hex("ssid", &e.ssid), &e))?;
        let rx = self.wait_lines();
        self.call(&Line::new("wifi-join").with_hex("ssid", &e.ssid))?;
        joined(&rx, ENTERPRISE_JOIN)
    }

    fn server_seen(&self, ssid: Vec<u8>) -> Res<ServerSeen> {
        seen(&self.call(&Line::new("wifi-eap-seen").with_hex("ssid", &ssid))?)
    }

    fn cert_request(&self, r: CertRequest) -> Res<KeyRequest> {
        key_request(&self.call(&Line::new("wifi-eap-key").with_hex("ssid", &r.ssid).with_hex("cn", r.name.as_bytes()))?)
    }

    fn wired_sign_in(&self, e: Enterprise) -> Res<()> {
        self.log(&format!("wired 802.1X ({})", e.method));
        self.call(&eap_line(Line::new("wired-remember-eap"), &e)).map(|_| ())
    }

    fn wired_server_seen(&self) -> Res<ServerSeen> {
        seen(&self.call(&Line::new("wired-eap-seen"))?)
    }

    fn wired_trust_server(&self) -> Res<()> {
        self.call(&Line::new("wired-eap-trust")).map(|_| ())
    }

    fn wired_cert_request(&self, name: String) -> Res<KeyRequest> {
        key_request(&self.call(&Line::new("wired-eap-key").with_hex("cn", name.as_bytes()))?)
    }

    fn wired_forget(&self) -> Res<()> {
        self.call(&Line::new("wired-forget")).map(|_| ())
    }

    fn trust_server(&self, ssid: Vec<u8>) -> Res<()> {
        let rx = self.wait_lines();
        self.call(&Line::new("wifi-eap-trust").with_hex("ssid", &ssid))?;
        joined(&rx, ENTERPRISE_JOIN)
    }

    fn leave(&self) -> Res<()> {
        self.call(&Line::new("wifi-leave")).map(|_| ())
    }

    fn forget(&self, ssid: Vec<u8>) -> Res<()> {
        self.call(&Line::new("wifi-forget").with_hex("ssid", &ssid)).map(|_| ())
    }

    fn set_profile(&self, p: Profile) -> Res<()> {
        self.call(&lines::remember(&p)).map(|_| ())
    }

    fn nearby(&self) -> Res<Vec<Nearby>> {
        let known = self.known();
        let rx = self.wait_lines();
        self.call(&Line::new("wifi-scan"))?;
        let mut bss = Vec::new();
        let end = Instant::now() + Duration::from_secs(30);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let Ok(x) = rx.recv_timeout(left) else { break };
            match x.verb.as_str() {
                "bss" if bss.len() < 512 => bss.push(x),
                "scan-done" if x.get("for").is_none() => return Ok(lines::nearby(&bss, &known)),
                "error" if x.get("why") == Some("busy") => return Err(Fail::new(status::FAILED, "the radio is busy (joining)")),
                "state" if x.get("state") == Some("failed") && x.get("why") == Some("scan") => {
                    return Err(Fail::new(status::FAILED, "scan failed"));
                }
                _ => {}
            }
        }
        Err(Fail::new(status::FAILED, "scan timed out"))
    }

    fn set_country(&self, cc: String) -> Res<()> {
        self.call(&Line::new("country").with("cc", cc)).map(|_| ())
    }

    fn set_static(&self, s: SetStatic) -> Res<()> {
        let l = match &s.target {
            Target::Wifi(ssid) => Line::new("static").with_hex("ssid", ssid),
            Target::Wired(n) => Line::new("static").with("iface", n),
        };
        let l = match &s.manual {
            Some(m) => lines::with_manual(l, m),
            None => l,
        };
        self.log(&format!("static {:?} {}", s.target, if s.manual.is_some() { "fixed" } else { "dhcp" }));
        self.call(&l).map(|_| ())
    }

    fn set_dns(&self, servers: Vec<std::net::IpAddr>) -> Res<()> {
        let mut l = Line::new("dns");
        if !servers.is_empty() {
            l = l.with("servers", servers.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(","));
        }
        self.call(&l).map(|_| ())
    }

    fn set_dns_tls(&self, t: atrium_netconf::DnsTls) -> Res<()> {
        let l = Line::new("dns").with("servers", t.servers.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",")).with("tls", t.name);
        self.call(&l).map(|_| ())
    }

    fn portal_info(&self) -> Res<atrium_netconf::PortalInfo> {
        lines::portal(&self.call(&Line::new("status"))?).ok_or_else(|| Fail::new(status::FAILED, "no-network"))
    }

    fn portal_watch(&self, on: bool) -> Res<()> {
        self.log(&format!("portal-watch {}", if on { "on" } else { "off" }));
        self.call(&Line::new("portal-watch").with("on", on as u8)).map(|_| ())
    }

    fn print_discovery(&self) -> Res<(String, [OwnedFd; 2])> {
        // Holding the lock across the call: the fds that come belong to it.
        let mut p = self.calls.lock().unwrap();
        p.fds.clear();
        let v = self.call_locked(&mut p, &Line::new("mdns4"))?;
        let name = v.iter().find(|l| l.verb == "mdns4").and_then(|l| l.get("iface")).unwrap_or("?").to_string();
        if p.fds.len() != 2 {
            p.fds.clear();
            return Err(Fail::new(status::FAILED, "atrium-net sent no sockets"));
        }
        let w = p.fds.pop().unwrap();
        let r = p.fds.pop().unwrap();
        self.log(&format!("print-discovery: sockets on {name}"));
        Ok((name, [r, w]))
    }
}

fn listen(dir: &Path, g: Grant) -> UnixListener {
    let d = dir.join(g.name());
    std::fs::create_dir_all(&d).unwrap_or_else(|e| die(&format!("{}: {e}", d.display())));
    // print-discovery (prelumd) and network-portal (the portal launcher)
    // are root's alone: no jail gets them either.
    let root_only = g.root_only();
    /* For a root-only grant the mode is the access control: fail loudly
     * rather than serve with whatever mode the directory had. */
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(if root_only { 0o700 } else { 0o755 }))
        .unwrap_or_else(|e| die(&format!("chmod {}: {e}", d.display())));
    let p: PathBuf = d.join(format!("{}.sock", g.name()));
    let _ = std::fs::remove_file(&p);
    let l = UnixListener::bind(&p).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())));
    // Who reaches the socket is decided by which jails get its directory.
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(if root_only { 0o600 } else { 0o666 }))
        .unwrap_or_else(|e| die(&format!("chmod {}: {e}", p.display())));
    l
}

fn drop_to(uid: u32) {
    // SAFETY: plain system calls on integer IDs; uid/gid/groups are verified after dropping.
    unsafe {
        let g = uid as libc::gid_t;
        if libc::setgroups(1, &g) != 0 || libc::setgid(g) != 0 || libc::setuid(uid) != 0 {
            die("could not drop to its own uid");
        }
        let mut group = 0;
        if libc::getuid() != uid
            || libc::geteuid() != uid
            || libc::getgid() != g
            || libc::getegid() != g
            || libc::getgroups(1, &mut group) != 1
            || group != g
            || (uid != 0 && libc::setuid(0) == 0)
        {
            die("could not verify dropped uid/gid");
        }
    }
}

#[cfg(target_os = "freebsd")]
fn cap_enter() {
    // SAFETY: no arguments; after it only held descriptors work.
    if unsafe { libc::cap_enter() } != 0 {
        die("cap_enter failed");
    }
}

#[cfg(not(target_os = "freebsd"))]
fn cap_enter() {
    die("--capsicum needs FreeBSD");
}

fn main() {
    let mut ctl = "/atrium/sockets/atrium-net/ctl.sock".to_string();
    let mut dir = PathBuf::from("/atrium/sockets");
    let (mut uid, mut capsicum, mut v) = (None, false, false);
    let mut a = std::env::args().skip(1);
    while let Some(x) = a.next() {
        match x.as_str() {
            "--ctl" => ctl = a.next().unwrap_or_else(|| die("--ctl PATH")),
            "--dir" => dir = a.next().map(PathBuf::from).unwrap_or_else(|| die("--dir DIR")),
            "--uid" => uid = Some(a.next().and_then(|n| n.parse().ok()).unwrap_or_else(|| die("--uid N"))),
            "--capsicum" => capsicum = true,
            "-v" => v = true,
            _ => die("usage: atrium-netconf [--ctl PATH] [--dir DIR] [--uid N] [--capsicum] [-v]"),
        }
    }
    let listeners: Vec<(Grant, UnixListener)> = Grant::ALL.iter().map(|&g| (g, listen(&dir, g))).collect();
    let calls = Peer::connect(&ctl);
    let _ = calls.s.set_read_timeout(Some(Duration::from_secs(1)));
    let mut events = Peer::connect(&ctl);
    if Line::new("subscribe").send(&mut events.s).is_err() {
        die("subscribe");
    }
    if let Some(u) = uid {
        drop_to(u);
    }
    if capsicum {
        cap_enter();
    }
    let (kick, kicks) = mpsc::channel();
    let front = Arc::new(Front {
        v,
        calls: Mutex::new(calls),
        waiters: Mutex::new(Vec::new()),
        subs: Mutex::new(Vec::new()),
        rssi: Mutex::new(None),
        kick: Mutex::new(kick),
    });
    front.log(&format!("serving {} for {ctl}{}", dir.display(), if capsicum { ", in capability mode" } else { "" }));
    let f = front.clone();
    std::thread::spawn(move || loop {
        if let Some(l) = events.next() {
            f.event(l);
        }
    });
    let f = front.clone();
    std::thread::spawn(move || f.watch(kicks));
    let mut hs = Vec::new();
    for (g, l) in listeners {
        let f = front.clone();
        hs.push(std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else { continue };
                if g.root_only() && aura_ipc::sock::peer_uid(&s) != Some(0) {
                    continue;
                }
                let f = f.clone();
                std::thread::spawn(move || {
                    if let Ok(c) = aqueduct::Connection::wrap(s) {
                        let _ = serve(c, g, &*f);
                    }
                });
            }
        }));
    }
    for h in hs {
        let _ = h.join();
    }
}
