//! opifex-sheetd, the install sheet (docs/spec/opifex.md §7.1, build step C3).
//!
//! Runs jailed as `_opifexsheet` (65042), with no network and none of
//! anyone's files. For each asker (peer uid), one app at a time: asks
//! opifexd what the catalog says of it, shows the sheet (its own window on
//! frescod, the rows its guard), and on a counted press on *Install* asks
//! opifexd to install exactly the release it showed (`InstallApproved`,
//! which opifexd takes only from this uid). The asker hears `Installed`,
//! `Declined` or `Failed`.
//!
//! `opifex-sheetd ask <id>` asks a running one, as any caller would.
//!
//! Settings: `OPIFEX_SHEET_SOCKET` (where to listen), `OPIFEX_SOCKET`
//! (opifexd), `OPIFEX_SHEET_ACTIVATION` (frescod's activation socket).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opifex::proto::{Request, Response};
use opifex_sheet::sheet::{Adding, Outcome, Sheet};
use opifex_sheet::{Answer, Ask, MAX_LINE};

#[cfg(not(target_os = "linux"))]
fn peer_uid(s: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid on a connected socket we own, into two locals.
    (unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(s: &UnixStream) -> Option<u32> {
    // SAFETY: `libc::ucred` is a plain C struct valid when zero-initialized.
    let mut c: libc::ucred = unsafe { std::mem::zeroed() };
    let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt into a ucred we own, its size given.
    (unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut c as *mut libc::ucred).cast(), &mut n) } == 0).then_some(c.uid)
}

/// One request to opifexd.
fn opifexd(r: &Request, wait: Duration) -> Result<Response, String> { opifexd_with(r, wait, None) }

/// One request to opifexd, with a file beside it (fdpass).
fn opifexd_with(r: &Request, wait: Duration, file: Option<std::os::fd::RawFd>) -> Result<Response, String> {
    let path = std::env::var_os("OPIFEX_SOCKET").map(PathBuf::from).unwrap_or_else(|| opifex::proto::SOCKET.into());
    let s = UnixStream::connect(&path).map_err(|e| format!("opifexd: {e}"))?;
    s.set_read_timeout(Some(wait)).ok();
    let mut line = serde_json::to_vec(r).map_err(|e| e.to_string())?;
    line.push(b'\n');
    opifex::fdpass::write_line(&s, &line, file).map_err(|e| format!("opifexd: {e}"))?;
    let mut back = String::new();
    const MAX_REPLY: usize = 16 * 1024 * 1024;
    BufReader::new(s).take((MAX_REPLY + 1) as u64).read_line(&mut back).map_err(|e| format!("opifexd: {e}"))?;
    if back.len() > MAX_REPLY || !back.ends_with('\n') {
        return Err("opifexd: incomplete or oversized reply".into());
    }
    serde_json::from_str(back.trim_end()).map_err(|e| format!("opifexd: {e}"))
}

/// A catalog id: the only thing an asker sends, checked before anything.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.contains('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

/// What happens to one ask, with `show` putting the sheet in front of the
/// person (a parameter so tests can stand in for them).
fn decide(asker: u32, id: &str, show: impl FnOnce(Sheet) -> Result<Outcome, String>) -> Answer {
    if !plain_id(id) {
        return Answer::Failed { why: "not an app id".into() };
    }
    let app = match opifexd(&Request::Describe { id: id.into(), for_uid: Some(asker) }, Duration::from_secs(10)) {
        Ok(Response::Described { app }) => app,
        Ok(Response::Error { message }) => return Answer::Failed { why: message },
        Ok(other) => return Answer::Failed { why: format!("opifexd: {other:?}") },
        Err(why) => return Answer::Failed { why },
    };
    // Apps and fonts are anyone's to install; layers, drivers and firmware
    // are an administrator's (opifex.md decision 11), not the sheet's.
    if app.kind != "app" && app.kind != "font" {
        return Answer::Failed { why: format!("{id} is a {}, not an app or a font", app.kind) };
    }
    if !app.runtime_only && app.installed.as_deref() == Some(app.latest.as_str()) {
        return Answer::Installed;
    }
    let manifest_sha256 = app.manifest_sha256.clone();
    match show(Sheet::new(app)) {
        Ok(Outcome::NotNow) => Answer::Declined,
        Err(why) => Answer::Failed { why },
        Ok(Outcome::Install) => {
            let r = Request::InstallApproved { id: id.into(), manifest_sha256, for_uid: asker };
            match opifexd(&r, Duration::from_secs(300)) {
                Ok(Response::Done { .. }) => Answer::Installed,
                Ok(Response::Error { message }) => Answer::Failed { why: message },
                Ok(other) => Answer::Failed { why: format!("opifexd: {other:?}") },
                Err(why) => Answer::Failed { why },
            }
        }
        Ok(Outcome::RebuildFromSource) => {
            let r = Request::RebuildSourceApproved { id: id.into(), manifest_sha256, for_uid: asker };
            // Strictly layered: client install() 2000s > Describe (10s) + SHEET_FOR (110s) +
            // opifex-sheetd 1860s (1980s), and 1860s > opifexd 1800s default so diagnostics surface.
            match opifexd(&r, REBUILD_OP_TIMEOUT) {
                Ok(Response::Done { .. }) => Answer::Installed,
                Ok(Response::Error { message }) => Answer::Failed { why: message },
                Ok(other) => Answer::Failed { why: format!("opifexd: {other:?}") },
                Err(why) => Answer::Failed { why },
            }
        }
    }
}

/// Adding a catalog for the asker (opifex.md §6.5): opifexd fetches its
/// root.toml, the sheet shows its name, address and the warning, and a
/// counted press adds exactly the root.toml that was shown.
fn decide_catalog(asker: u32, url: &str, show: impl FnOnce(Sheet) -> Result<Outcome, String>) -> Answer {
    if !opifex::fetch::plain_https(url) || url.len() > 512 {
        return Answer::Failed { why: "not an https address".into() };
    }
    let (name, root_sha256, warning) = match opifexd(&Request::PreviewCatalog { url: url.into() }, Duration::from_secs(60)) {
        Ok(Response::CatalogPreview { name, root_sha256, warning, .. }) => (name, root_sha256, warning),
        Ok(Response::Error { message }) => return Answer::Failed { why: message },
        Ok(other) => return Answer::Failed { why: format!("opifexd: {other:?}") },
        Err(why) => return Answer::Failed { why },
    };
    let sha = root_sha256.clone();
    match show(Sheet::catalog(Adding { name, url: url.into(), root_sha256, warning })) {
        Ok(Outcome::NotNow) => Answer::Declined,
        Ok(Outcome::RebuildFromSource) => Answer::Failed { why: "catalogs cannot be rebuilt from source".into() },
        Err(why) => Answer::Failed { why },
        Ok(Outcome::Install) => {
            let r = Request::AddCatalog { url: url.into(), root_sha256: sha, machine: false, for_uid: asker };
            match opifexd(&r, Duration::from_secs(300)) {
                Ok(Response::CatalogAdded { name, .. }) => Answer::Added { name },
                Ok(Response::Error { message }) => Answer::Failed { why: message },
                Ok(other) => Answer::Failed { why: format!("opifexd: {other:?}") },
                Err(why) => Answer::Failed { why },
            }
        }
    }
}

/// A file the person opened (Scrinium hands it over): opifexd checks and
/// holds a copy, the sheet shows it as from a file, and a counted press
/// installs exactly that copy for the asker (opifex.md §7.4).
fn decide_local(asker: u32, file: Option<std::os::fd::OwnedFd>, show: impl FnOnce(Sheet) -> Result<Outcome, String>) -> Answer {
    let Some(file) = file else {
        return Answer::Failed { why: "no file came with the request".into() };
    };
    let r = Request::PreviewLocal { for_uid: asker };
    let (token, app) = match opifexd_with(&r, Duration::from_secs(120), Some(file.as_raw_fd())) {
        Ok(Response::LocalPreview { token, app }) => (token, app),
        Ok(Response::Error { message }) => return Answer::Failed { why: message },
        Ok(other) => return Answer::Failed { why: format!("opifexd: {other:?}") },
        Err(why) => return Answer::Failed { why },
    };
    drop(file);
    let manifest_sha256 = app.manifest_sha256.clone();
    match show(Sheet::new(app)) {
        Ok(Outcome::NotNow) => Answer::Declined,
        Ok(Outcome::RebuildFromSource) => Answer::Failed { why: "local files cannot be rebuilt from source".into() },
        Err(why) => Answer::Failed { why },
        Ok(Outcome::Install) => {
            let r = Request::InstallLocalApproved { token, manifest_sha256, for_uid: asker };
            match opifexd(&r, Duration::from_secs(300)) {
                Ok(Response::Done { .. }) => Answer::Installed,
                Ok(Response::Error { message }) => Answer::Failed { why: message },
                Ok(other) => Answer::Failed { why: format!("opifexd: {other:?}") },
                Err(why) => Answer::Failed { why },
            }
        }
    }
}

const ACTIVATION: &str = "/atrium/sockets/fresco-activation/fresco-activation.sock";
const SHEET_FOR: Duration = Duration::from_secs(110);
/// After a Not now, the same asker waits this long before asking again.
const QUIET_AFTER_DECLINE: Duration = Duration::from_secs(30);
/// Read timeout waiting on `opifexd` for `Request::RebuildSourceApproved`
/// (exceeds `opifexd`'s 1800s default ceiling while `Describe` 10s + `SHEET_FOR` 110s + 1860s = 1980s < `INSTALL_TIMEOUT` 2000s).
const REBUILD_OP_TIMEOUT: Duration = Duration::from_secs(1860);

/// Spend `token`, a press on Install, as `PROMPT`: frescod counts it only
/// if the guard (the rows) was seen whole, uncovered and still before it.
fn counted(token: [u8; 16], page: Option<([u8; 16], u64)>) -> bool {
    use fresco_protocol::activation::{op, purpose, Consume, ConsumeResult};
    if token == fresco_protocol::activation::NONE {
        return false;
    }
    let path = std::env::var("OPIFEX_SHEET_ACTIVATION").unwrap_or_else(|_| ACTIVATION.into());
    let ask = || -> std::io::Result<ConsumeResult> {
        let bad = |e: String| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
        let mut c = aqueduct::Connection::connect(&path)?;
        // SAFETY: getuid cannot fail.
        let me = unsafe { libc::getuid() };
        let (op, payload) = match page {
            Some((window, commit)) => {
                use fresco_protocol::activation::{ConsumeFramePrompt, ConsumeWindow};
                let prompt = ConsumeWindow { window, press: token, presenter_uid: me };
                (op::CONSUME_FRAME_PROMPT, postcard::to_stdvec(&ConsumeFramePrompt { prompt, commit }))
            }
            None => (op::CONSUME, postcard::to_stdvec(&Consume { token, presenter_uid: me, purpose: purpose::PROMPT })),
        };
        let payload = payload.map_err(|e| bad(e.to_string()))?;
        c.send_message(aqueduct::classes::CLASS_DISPLAY, op, aqueduct::flag::RESPONSE_EXPECTED, &payload)?;
        c.set_read_timeout(Some(Duration::from_millis(500)))?;
        let m = c.recv_message()?;
        postcard::from_bytes(&m.payload).map_err(|e| bad(e.to_string()))
    };
    match ask() {
        Ok(ConsumeResult::Ok { .. }) => true,
        Ok(r) => {
            eprintln!("opifex-sheetd: a press on Install not counted: {r:?}");
            false
        }
        Err(e) => {
            eprintln!("opifex-sheetd: frescod's activation socket: {e}");
            false
        }
    }
}

/// One sheet on screen at a time, whoever asks.
static SHEET: Mutex<()> = Mutex::new(());

/// Discard local input queued during page changes. For a runtime consent page
/// the activation broker also checks which scene commit reached the display.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PageInput { NeedsDraw, Draining, Ready }

impl PageInput {
    fn submitted(&mut self, draw: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
        *self = Self::NeedsDraw;
        draw()?;
        *self = Self::Draining;
        Ok(())
    }

    fn drained(&mut self) {
        if *self == Self::Draining { *self = Self::Ready; }
    }

    fn dispatch(&mut self, sheet: &mut Sheet, action: opifex_sheet::sheet::Do, count: impl FnOnce([u8;16]) -> bool) -> opifex_sheet::sheet::Do {
        use opifex_sheet::sheet::Do;
        let action = match action {
            Do::Spend { token } if *self == Self::Ready => sheet.spent(count(token)),
            Do::Spend { .. } => Do::Nothing,
            other => other,
        };
        if action == Do::NextPage { *self = Self::NeedsDraw; }
        action
    }

    fn accept(&self, press: impl FnOnce() -> opifex_sheet::sheet::Do) -> opifex_sheet::sheet::Do {
        if *self == Self::Ready { press() } else { opifex_sheet::sheet::Do::Nothing }
    }
}

/// The sheet in front of the person: opifex-sheetd's own window on frescod.
fn show(mut s: Sheet) -> Result<Outcome, String> {
    use fresco_client::{Connection, Event};
    use fresco_protocol::{WindowHints, WmRole};
    use opifex_sheet::sheet::{Do, Key};
    use opifex_sheet::view;
    let _one = SHEET.lock().unwrap_or_else(|e| e.into_inner());
    // Room for every line and the notice, fixed now so the guard never moves.
    let lines = s.lines().len() + 1;
    let row_count = s.rows().len();
    let fresco = fresco_client::default_socket_path();
    let mut win = Connection::connect(&fresco).map_err(|e| format!("frescod ({}): {e}", fresco.display()))?;
    let appearance = win.appearance().ok();
    let text = appearance.map(|a| a.text_scale()).unwrap_or(1.0);
    let mut theme = appearance.map(|a| view::theme_for_scheme(a.scheme)).unwrap_or(pergola::theme::Semantic::LIGHT);
    let (w, h) = view::size_for(lines, row_count, text);
    let hints = WindowHints { role: Some(WmRole::Dialog), server_decorations: Some(false), min_size: Some((w.ceil() as u32, h.ceil() as u32)), ..Default::default() };
    let id = win.window_create(w.ceil() as u32, h.ceil() as u32, s.window_title(), hints).map_err(|e| format!("frescod: {e}"))?;
    win.set_default_window(id as u16);
    let font = view::Font::open(&mut win);
    let icon_font = view::open_icon_font(&mut win);
    let (mut size, mut k) = ((w, h), win.window_scale(id));
    if font.id == 0 { return Err("install sheet font unavailable".into()); }
    let runtime_pages = !s.app.runtime_updates.is_empty();
    if runtime_pages { win.track_presentation().map_err(|e| format!("install sheet presentation: {e}"))?; }
    let mut window_token = [0; 16];
    let mut scene_commit = 0u64;
    let mut page_commit = 0u64;
    let guard = |win: &mut Connection, size: (f32, f32), k: f32| {
        let g = view::guard_for(lines, row_count, size.0, text);
        let g = if runtime_pages { view::Rect { x: 0.0, y: 0.0, w: size.0, h: size.1 } } else { g };
        let r = [(g.x * k).ceil() as i32, (g.y * k).ceil() as i32, (g.w * k).floor() as i32, (g.h * k).floor() as i32];
        win.window_guard(id, Some(r))
    };
    let at = |r: view::Rect| (((r.x + 24.0) * k) as i32, ((r.y + r.h / 2.0) * k) as i32);
    let rs = view::rows_for(lines, row_count, size.0, text);
    let target = s.adding.as_ref().map(|c| c.url.as_str()).unwrap_or(&s.app.id);
    if rs.len() == 3 {
        let (a, rb, b) = (at(rs[0]), at(rs[1]), at(rs[2]));
        eprintln!("opifex-sheetd: asking about {target} {} (install={},{} rebuild={},{} notnow={},{})", s.app.latest, a.0, a.1, rb.0, rb.1, b.0, b.1);
    } else {
        let (a, b) = (at(rs[0]), at(rs[1]));
        eprintln!("opifex-sheetd: asking about {target} {} (install={},{} notnow={},{})", s.app.latest, a.0, a.1, b.0, b.1);
    }
    let until = Instant::now() + SHEET_FOR;
    let mut dirty = true;
    let mut input = PageInput::NeedsDraw;
    let out = 'run: loop {
        if Instant::now() > until {
            eprintln!("opifex-sheetd: the sheet timed out");
            break Outcome::NotNow;
        }
        if dirty {
            dirty = false;
            scene_commit = scene_commit.checked_add(1).ok_or("too many sheet frames")?;
            let result = if input == PageInput::NeedsDraw {
                page_commit = scene_commit;
                input.submitted(|| {
                    win.window_guard(id,None)?;
                    view::draw(&mut win, font, icon_font, theme, &s, lines, size.0, size.1, k, text)?;
                    guard(&mut win,size,k)
                })
            } else { view::draw(&mut win, font, icon_font, theme, &s, lines, size.0, size.1, k, text) };
            if let Err(e) = result { return Err(format!("install sheet presentation: {e}")); }
        }
        loop {
            if Instant::now() >= until { break 'run Outcome::NotNow; }
            let ev = match win.poll_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => { input.drained(); break; }
                Err(e) => {
                    eprintln!("opifex-sheetd: frescod: {e}");
                    break 'run Outcome::NotNow;
                }
            };
            let d = match ev {
                Event::EmbedToken { window_id, token } if window_id == id => {
                    window_token = token;
                    Do::Nothing
                }
                Event::Resized { width, height, scale, .. } => {
                    size = (width, height);
                    if scale > 0.0 {
                        k = scale;
                    }
                    input = PageInput::NeedsDraw;
                    Do::Redraw
                }
                Event::Appearance(a) => {
                    let next = view::theme_for_scheme(a.scheme);
                    if next != theme {
                        theme = next;
                        Do::Redraw
                    } else {
                        Do::Nothing
                    }
                }
                Event::Key { window_id, hid_usage, pressed: true, repeat: false, activation, .. } if window_id == id => input.accept(|| s.key(Key::from_hid(hid_usage), activation)),
                Event::PointerButton { window_id, x, y, pressed: true, activation, .. } if window_id == id => match view::hit_for(lines, row_count, size.0, text, x, y) {
                    Some(i) => input.accept(|| s.press(i, activation)),
                    None => Do::Nothing,
                },
                Event::BudgetRefused { window_id, .. } if window_id == id => return Err("install sheet frame refused".into()),
                Event::FillsDropped { window_id, dropped } if window_id == id && !dropped.is_empty() => return Err("install sheet frame incomplete".into()),
                Event::CloseRequested { .. } => Do::Done(Outcome::NotNow),
                _ => Do::Nothing,
            };
            match input.dispatch(&mut s, d, |token| counted(token, runtime_pages.then_some((window_token, page_commit)))) {
                Do::Done(o) => break 'run o,
                Do::NextPage | Do::Redraw => dirty = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = win.window_destroy(id);
    Ok(out)
}

#[derive(Default)]
struct Askers {
    busy: HashSet<u32>,
    declined: HashMap<u32, Instant>,
}

/// The uids that may ask for another app (`Ask::Install::for_uid`):
/// `OPIFEX_SHEET_FOR_OTHERS`, default `_monstrator` (65038).
fn for_others() -> Vec<u32> {
    std::env::var("OPIFEX_SHEET_FOR_OTHERS").unwrap_or_else(|_| "65038".into())
        .split(',').filter_map(|u| u.trim().parse().ok()).collect()
}

/// Who an ask is for: the asker, or the app it asks for when the asker is
/// trusted with that.
fn asked_for(peer: u32, for_uid: Option<u32>, trusted: &[u32]) -> Result<u32, String> {
    match for_uid {
        None => Ok(peer),
        Some(f) if trusted.contains(&peer) => Ok(f),
        Some(_) => Err("only Monstrator asks for another app".into()),
    }
}

fn serve(s: UnixStream, askers: Arc<Mutex<Askers>>) {
    let Some(peer) = peer_uid(&s) else { return };
    let answer = |mut s: &UnixStream, a: Answer| {
        let mut line = serde_json::to_vec(&a).unwrap_or_default();
        line.push(b'\n');
        let _ = s.write_all(&line);
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    // A side-load comes with the file itself (fdpass).
    let (line, file) = opifex::fdpass::read_line(&s, MAX_LINE).unwrap_or_default();
    let Some(ask) = serde_json::from_str::<Ask>(line.trim_end()).ok() else {
        return answer(&s, Answer::Failed { why: "not a request".into() });
    };
    // Whom it is for (the asker, or Monstrator's asker for an install):
    // their declines and their one ask at a time.
    let uid = match &ask {
        Ask::Install { for_uid, .. } => match asked_for(peer, *for_uid, &for_others()) {
            Ok(u) => u,
            Err(why) => return answer(&s, Answer::Failed { why }),
        },
        Ask::AddCatalog { .. } | Ask::SideLoad => peer,
    };
    {
        let mut a = askers.lock().unwrap();
        if a.declined.get(&uid).is_some_and(|t| t.elapsed() < QUIET_AFTER_DECLINE) {
            return answer(&s, Answer::Declined);
        }
        if !a.busy.insert(uid) {
            return answer(&s, Answer::Failed { why: "one install at a time".into() });
        }
    }
    let by = if uid != peer { format!(" (asked by uid {peer})") } else { String::new() };
    let a = match ask {
        Ask::Install { id, .. } => {
            let a = decide(uid, &id, show);
            eprintln!("opifex-sheetd: {id} for uid {uid}{by}: {a:?}");
            a
        }
        Ask::AddCatalog { url } => {
            let a = decide_catalog(uid, &url, show);
            eprintln!("opifex-sheetd: catalog {url} for uid {uid}: {a:?}");
            a
        }
        Ask::SideLoad => {
            let a = decide_local(uid, file, show);
            eprintln!("opifex-sheetd: a file for uid {uid}: {a:?}");
            a
        }
    };
    {
        let mut st = askers.lock().unwrap();
        if a == Answer::Declined {
            st.declined.insert(uid, Instant::now());
        }
        st.busy.remove(&uid);
    }
    answer(&s, a);
}

fn main() {
    // `opifex-sheetd ask <id>`: a caller, for tests and scripts.
    let args: Vec<String> = std::env::args().collect();
    if let [_, ask, id] = &args[..] {
        if ask == "ask" || ask == "add-catalog" || ask == "side-load" {
            let r = match ask.as_str() {
                "ask" => opifex_sheet::install(id),
                "add-catalog" => opifex_sheet::add_catalog(id),
                // The file opened here, by the asker, and handed over (§7.4).
                _ => std::fs::File::open(id).and_then(|f| opifex_sheet::side_load(&f)),
            };
            match r {
                Ok(a) => println!("{a:?}"),
                Err(e) => {
                    eprintln!("opifex-sheetd: {e}");
                    std::process::exit(1)
                }
            }
            return;
        }
    }
    let path = opifex_sheet::socket();
    let _ = std::fs::remove_file(&path);
    let l = UnixListener::bind(&path).unwrap_or_else(|e| {
        eprintln!("opifex-sheetd: {}: {e}", path.display());
        std::process::exit(1)
    });
    // Anyone may ask; the person decides.
    if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)) {
        eprintln!("opifex-sheetd: {}: {e}", path.display());
        std::process::exit(1);
    }
    // SAFETY: `getuid()` cannot fail.
    let uid = unsafe { libc::getuid() };
    eprintln!("opifex-sheetd: listening on {} (uid {uid})", path.display());
    let askers = Arc::new(Mutex::new(Askers::default()));
    for s in l.incoming().flatten() {
        let askers = askers.clone();
        let _ = std::thread::Builder::new().name("ask".into()).spawn(move || serve(s, askers));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opifex::proto::Described;

    /// A stand-in opifexd: answers each request in turn with `answers`, and
    /// gives back what it was asked.
    /// What came beside the requests the fake opifexd took.
    static FILES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn fake(tag: &str, answers: Vec<Response>) -> (PathBuf, std::thread::JoinHandle<Vec<Request>>) {
        let d = std::env::temp_dir().join(format!("opifex-sheet-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("opifex.sock");
        let l = UnixListener::bind(&p).unwrap();
        let h = std::thread::spawn(move || {
            let mut got = Vec::new();
            for a in answers {
                let (s, _) = l.accept().unwrap();
                let (line, file) = opifex::fdpass::read_line(&s, 64 * 1024).unwrap();
                if let Some(f) = file {
                    let mut t = String::new();
                    std::io::Read::read_to_string(&mut std::fs::File::from(f), &mut t).unwrap();
                    FILES.lock().unwrap().push(t);
                }
                got.push(serde_json::from_str(line.trim_end()).unwrap());
                let mut out = serde_json::to_vec(&a).unwrap();
                out.push(b'\n');
                (&s).write_all(&out).unwrap();
            }
            got
        });
        (p, h)
    }

    fn app(installed: Option<&str>) -> Described {
        Described {
            id: "org.atrium.hello".into(), kind: "app".into(), name: "Hello".into(), description: String::new(),
            latest: "1.1".into(), publisher: "k".into(), catalog: "Atrium".into(), capabilities: vec![],
            archive_size: 1, installed: installed.map(Into::into), manifest_sha256: "ab".repeat(32), added: vec![],
            ..Default::default()
        }
    }

    #[test]
    fn queued_presses_and_failed_frames_cannot_approve_the_next_page() {
        use opifex_sheet::sheet::Do;
        let mut s = Sheet::new(Described { runtime_updates: vec!["runtime 1".into(); 7], ..app(None) });
        let mut input = PageInput::NeedsDraw;
        let press = |input: &mut PageInput,s: &mut Sheet| {
            let action = input.accept(|| s.press(0,[1;16]));
            input.dispatch(s,action,|_| true)
        };
        input.submitted(|| Ok(())).unwrap();
        input.drained();
        assert_eq!(press(&mut input,&mut s),Do::NextPage);
        assert_eq!(press(&mut input,&mut s),Do::Nothing);
        assert!(input.submitted(|| Err(std::io::Error::other("frame refused"))).is_err());
        input.drained();
        assert_eq!(press(&mut input,&mut s),Do::Nothing);
        input.submitted(|| Ok(())).unwrap();
        assert_eq!(press(&mut input,&mut s),Do::Nothing);
        input.drained();
        assert_eq!(press(&mut input,&mut s),Do::Done(Outcome::Install));
    }

    #[test]
    fn rebuild_from_source_press_requires_ready_page_and_counted_token() {
        use opifex_sheet::sheet::Do;
        let mut a = app(None);
        a.source_summary = Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into());
        let mut s = Sheet::new(a);
        assert_eq!(s.rows().len(), 3);
        assert_eq!(s.focus, 2);
        let mut input = PageInput::NeedsDraw;
        // Before draw completes, clicks on RebuildFromSource are dropped.
        let action = input.accept(|| s.press(1, [9; 16]));
        assert_eq!(input.dispatch(&mut s, action, |_| true), Do::Nothing);
        input.submitted(|| Ok(())).unwrap();
        // While draining queued input, clicks are still dropped.
        let action = input.accept(|| s.press(1, [9; 16]));
        assert_eq!(input.dispatch(&mut s, action, |_| true), Do::Nothing);
        input.drained();
        // Uncounted token never approves rebuild.
        let action = input.accept(|| s.press(1, [9; 16]));
        assert_eq!(action, Do::Spend { token: [9; 16] });
        assert_eq!(input.dispatch(&mut s, action, |_| false), Do::Redraw);
        // Counted token approves Outcome::RebuildFromSource.
        let action = input.accept(|| s.press(1, [7; 16]));
        assert_eq!(action, Do::Spend { token: [7; 16] });
        assert_eq!(input.dispatch(&mut s, action, |_| true), Do::Done(Outcome::RebuildFromSource));
    }

    // One test: OPIFEX_SOCKET is process-wide.
    #[test]
    fn only_monstrator_asks_for_another_app() {
        assert_eq!(asked_for(50001, None, &[65038]), Ok(50001));
        assert_eq!(asked_for(65038, Some(50007), &[65038]), Ok(50007), "an atrium-app: link's asker");
        assert!(asked_for(50001, Some(50007), &[65038]).is_err());
        let ask: Ask = serde_json::from_str(r#"{"Install":{"id":"org.atrium.hello"}}"#).unwrap();
        assert_eq!(ask, Ask::Install { id: "org.atrium.hello".into(), for_uid: None }, "an old asker's line");
    }

    #[test]
    fn the_person_decides_and_opifexd_installs_what_was_shown() {
        let mut app_with_src = app(None);
        app_with_src.source_summary = Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)".into());
        let (p, h) = fake("yes", vec![
            Response::Described { app: app_with_src.clone() },
            Response::Done { id: "org.atrium.hello".into(), version: "1.1".into() },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        let mut shown = None;
        let mut shown_src = None;
        assert_eq!(decide(1001, "org.atrium.hello", |a| {
            shown = Some(a.app.latest.clone());
            shown_src = a.source_line();
            Ok(Outcome::Install)
        }), Answer::Installed);
        assert_eq!(shown.as_deref(), Some("1.1"));
        assert_eq!(shown_src.as_deref(), Some("Source: github.com/atrium-os/atrium@a1b2c3d4e5f6 (cargo)"));
        let got = h.join().unwrap();
        assert_eq!(got[1], Request::InstallApproved { id: "org.atrium.hello".into(), manifest_sha256: "ab".repeat(32), for_uid: 1001 });

        // Rebuild from source: forwards Request::RebuildSourceApproved to opifexd (never runs fabrica in sheet).
        let (p, h) = fake("rebuild-ok", vec![
            Response::Described { app: app_with_src.clone() },
            Response::Done { id: "org.atrium.hello".into(), version: "1.1".into() },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        assert_eq!(decide(1001, "org.atrium.hello", |s| {
            assert_eq!(s.rows().len(), 3);
            assert_eq!(s.focus, 2, "Not now keeps default focus");
            Ok(Outcome::RebuildFromSource)
        }), Answer::Installed);
        let got = h.join().unwrap();
        assert_eq!(got[1], Request::RebuildSourceApproved { id: "org.atrium.hello".into(), manifest_sha256: "ab".repeat(32), for_uid: 1001 });

        // Diverged source rebuild error from opifexd propagates as Answer::Failed.
        let (p, h) = fake("rebuild-div", vec![
            Response::Described { app: app_with_src },
            Response::Error { message: "org.atrium.hello: source rebuild diverged from the published release".into() },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        assert!(matches!(
            decide(1001, "org.atrium.hello", |_| Ok(Outcome::RebuildFromSource)),
            Answer::Failed { why } if why.contains("diverged")
        ));
        let got = h.join().unwrap();
        assert_eq!(got[1], Request::RebuildSourceApproved { id: "org.atrium.hello".into(), manifest_sha256: "ab".repeat(32), for_uid: 1001 });

        // Not now: opifexd is asked nothing more; missing provenance shows "Source: not published" and 2 rows.
        let (p, h) = fake("no", vec![Response::Described { app: app(None) }]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        assert_eq!(decide(1001, "org.atrium.hello", |s| {
            assert_eq!(s.source_line().as_deref(), Some("Source: not published"));
            assert_eq!(s.rows().len(), 2);
            Ok(Outcome::NotNow)
        }), Answer::Declined);
        assert_eq!(h.join().unwrap().len(), 1);

        // Already at the newest: no sheet.
        let (p, h) = fake("have", vec![Response::Described { app: app(Some("1.1")) }]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        assert_eq!(decide(1001, "org.atrium.hello", |_| panic!("no sheet")), Answer::Installed);
        h.join().unwrap();

        // Not an app or a font (a layer, say): no sheet.
        let (p, h) = fake("layer", vec![Response::Described { app: Described { kind: "layer".into(), ..app(None) } }]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        assert!(matches!(decide(1001, "org.atrium.hello", |_| panic!("no sheet")), Answer::Failed { why } if why.contains("not an app")));
        h.join().unwrap();

        // A catalog: the sheet shows what opifexd previewed; the press adds that root.toml, for the asker.
        let (p, h) = fake("cat", vec![
            Response::CatalogPreview { url: "https://apps.example.com/".into(), name: "Example Apps".into(),
                                       root_sha256: "cd".repeat(32), warning: "w".into() },
            Response::CatalogAdded { slug: "apps.example.com".into(), name: "Example Apps".into(), summary: String::new() },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        let a = decide_catalog(1001, "https://apps.example.com/", |s| {
            assert_eq!(s.title(), "Add the catalog Example Apps?");
            assert_eq!(s.rows().len(), 2);
            Ok(Outcome::Install)
        });
        assert_eq!(a, Answer::Added { name: "Example Apps".into() });
        let got = h.join().unwrap();
        assert_eq!(got[1], Request::AddCatalog { url: "https://apps.example.com/".into(), root_sha256: "cd".repeat(32), machine: false, for_uid: 1001 });
        assert_eq!(decide_catalog(1001, "http://x/", |_| panic!("no sheet")), Answer::Failed { why: "not an https address".into() });

        // Catalog addition fails closed if Outcome::RebuildFromSource is ever returned.
        let (p, h) = fake("cat-rb", vec![
            Response::CatalogPreview { url: "https://apps.example.com/".into(), name: "Example Apps".into(),
                                       root_sha256: "cd".repeat(32), warning: "w".into() },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        assert!(matches!(
            decide_catalog(1001, "https://apps.example.com/", |_| Ok(Outcome::RebuildFromSource)),
            Answer::Failed { why } if why.contains("cannot be rebuilt")
        ));
        assert_eq!(h.join().unwrap().len(), 1);

        // A file: handed to opifexd as a descriptor, shown as from a file, the held copy installed.
        let local = Described { local: true, catalog: String::new(), ..app(None) };
        let (p, h) = fake("file", vec![
            Response::LocalPreview { token: "ef".repeat(16), app: local.clone() },
            Response::Done { id: "org.atrium.hello".into(), version: "1.1".into() },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        let f = std::env::temp_dir().join(format!("opifex-sheet-{}-hello.insula", std::process::id()));
        std::fs::write(&f, "the bundle's bytes").unwrap();
        let fd = std::os::fd::OwnedFd::from(std::fs::File::open(&f).unwrap());
        let a = decide_local(1001, Some(fd), |s| {
            assert!(s.lines().iter().any(|(x, _)| x.contains("from a file, signed by key")));
            assert!(s.lines().iter().any(|(x, _)| x.starts_with("Not from a catalog")));
            assert_eq!(s.rows().len(), 2);
            Ok(Outcome::Install)
        });
        assert_eq!(a, Answer::Installed);
        let got = h.join().unwrap();
        assert_eq!(got[0], Request::PreviewLocal { for_uid: 1001 });
        assert_eq!(got[1], Request::InstallLocalApproved { token: "ef".repeat(16), manifest_sha256: "ab".repeat(32), for_uid: 1001 });
        assert_eq!(FILES.lock().unwrap().as_slice(), ["the bundle's bytes"], "the file itself went to opifexd, once");

        // Local file fails closed if Outcome::RebuildFromSource is ever returned.
        let (p, h) = fake("file-rb", vec![
            Response::LocalPreview { token: "ef".repeat(16), app: local },
        ]);
        std::env::set_var("OPIFEX_SOCKET", &p);
        let fd2 = std::os::fd::OwnedFd::from(std::fs::File::open(&f).unwrap());
        assert!(matches!(
            decide_local(1001, Some(fd2), |_| Ok(Outcome::RebuildFromSource)),
            Answer::Failed { why } if why.contains("cannot be rebuilt")
        ));
        assert_eq!(h.join().unwrap().len(), 1);
        assert_eq!(decide_local(1001, None, |_| panic!("no sheet")), Answer::Failed { why: "no file came with the request".into() });
        let _ = std::fs::remove_file(&f);

        // Junk ids never reach opifexd.
        std::env::set_var("OPIFEX_SOCKET", "/nonexistent/opifex.sock");
        for id in ["", "../etc", "a b.c", "noddot"] {
            assert_eq!(decide(1001, id, |_| panic!("no sheet")), Answer::Failed { why: "not an app id".into() });
        }
    }

    #[test]
    fn rebuild_timeout_is_strictly_layered() {
        let daemon_default = opifex::daemon::SourceRebuildConfig::default().timeout;
        assert_eq!(REBUILD_OP_TIMEOUT, Duration::from_secs(1860));
        assert_eq!(opifex_sheet::INSTALL_TIMEOUT, Duration::from_secs(2000));
        assert!(
            REBUILD_OP_TIMEOUT > daemon_default,
            "sheetd timeout ({REBUILD_OP_TIMEOUT:?}) must exceed opifexd default ({daemon_default:?})"
        );
        let worst_case_sheet_wait = Duration::from_secs(10) + SHEET_FOR + REBUILD_OP_TIMEOUT;
        assert!(
            worst_case_sheet_wait < opifex_sheet::INSTALL_TIMEOUT,
            "Describe + SHEET_FOR + REBUILD_OP_TIMEOUT ({worst_case_sheet_wait:?}) must fit below INSTALL_TIMEOUT ({:?})",
            opifex_sheet::INSTALL_TIMEOUT
        );
    }
}
