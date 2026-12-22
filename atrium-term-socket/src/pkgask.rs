//! A workspace console's requests (homes.md §5.5), which only a press of
//! the person's can grant. stoa-term takes them (`take_ask`); the
//! workspace is always the tab's, never the request's.
//!
//! - `ESC ] 7770 ; pkg ; <words> BEL` from `/atrium/bin/pkg`: "<workspace>
//!   asks to run: pkg <words>" with Install and Cancel. Install sends
//!   portcullisd `WorkspaceAdmin` with the press and shows pkg's output over
//!   the tab, then answers `ok;<status>`.
//! - `ESC ] 7770 ; run ; <folder> BEL` from `/atrium/bin/atrium-run` (`make
//!   run`): "<workspace> asks to Run <folder>" with Run and Cancel. Run
//!   sends `WorkspaceRun` with the press and answers `ok;0`, or shows the
//!   error and answers `ok;1`.
//! - `ESC ] 7770 ; debug ; <folder> BEL` from `atrium-run --debug`:
//!   "<workspace> asks to Debug <folder>" with Debug and Cancel. Debug sends
//!   `WorkspaceDebug` with the press and answers `dbg;<address>;<program>`
//!   (lldb's `gdb-remote` address on the workspace's own loopback, and the
//!   program's path), or `ok;1` with the error shown. The app starts when
//!   the debugger connects (dev-tools.md §7.3).
//!
//! - `ESC ] 7770 ; pass ; <words> BEL` from `/atrium/bin/arca-pass`
//!   (passwords.md §12): "<workspace> asks to list your sign-ins" (or to
//!   save a new one, or delete one) with the verb and Cancel. The verb sends
//!   portcullisd `WorkspaceAsk` for arcad with the press, off the window's
//!   thread (a delete waits for arcad's own sheet), and answers in
//!   `arca_pass::frames`. These answers carry the person's data, so they
//!   are typed only while the pty reads quietly (`stoa::quiet`) and the
//!   process group that asked still has it (`stoa::foreground`), checked
//!   when the request comes and again for each frame (stoad checks for a
//!   Stoa tab); a request from a pty that echoes is dropped unanswered, and
//!   `more` must carry the answer's random token.
//!
//! Cancel (or Esc) answers `cancel`. Answers go on the pty's input.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

use portcullis_ipc::{round_trip, write_request, Request, Response, PROTO_VERSION};

/// The answer to Cancel (and to an ask the Terminal can't take).
pub const CANCEL: &[u8] = b"\x1b]7770;cancel\x07\r";

/// The answer once pkg has run.
pub fn ok_reply(status: i32) -> Vec<u8> {
    format!("\x1b]7770;ok;{status}\x07\r").into_bytes()
}

/// The workspace a console's app id names (`workspace/<name>`).
pub fn workspace_of(app: Option<&str>) -> Option<&str> {
    app?.strip_prefix("workspace/").filter(|w| !w.is_empty())
}

/// A request: pkg with its words, or Run with its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    Pkg(String),
    Run(String),
    Debug(String),
    Pass(arca_pass::PassOp),
}

impl Ask {
    /// From stoa-term's `"<kind> <argument>"`.
    pub fn parse(s: &str) -> Option<Ask> {
        match s.split_once(' ')? {
            ("pkg", w) => Some(Ask::Pkg(w.to_string())),
            ("run", f) => Some(Ask::Run(f.to_string())),
            ("debug", f) => Some(Ask::Debug(f.to_string())),
            ("pass", w) => Some(Ask::Pass(arca_pass::PassOp::parse(w.as_bytes())?)),
            _ => None,
        }
    }

    /// What the person is asked, and the button that says yes.
    pub fn question(&self, ws: &str) -> (String, &'static str) {
        match self {
            Ask::Pkg(words) => (format!("{ws} asks to run: pkg {words}"), "Install"),
            Ask::Run(folder) => (format!("{ws} asks to Run {folder}"), "Run"),
            Ask::Debug(folder) => (format!("{ws} asks to Debug {folder}"), "Debug"),
            Ask::Pass(op) => op.question(ws),
        }
    }
}

/// Run `folder` of workspace `ws` as a dev app, spending the press.
pub fn run(ws: &str, folder: &str, activation: [u8; 16]) -> Result<String, String> {
    let mut s = connect()?;
    match round_trip(&mut s, &Request::WorkspaceRun { name: ws.into(), project: folder.into(), activation }) {
        Ok(Response::WorkspaceRan { app_id, .. }) => Ok(app_id),
        Ok(Response::Error { message }) => Err(message),
        other => Err(format!("{other:?}")),
    }
}

/// The answer to a Debug: where lldb connects and the program to load.
/// Only characters the wrapper's checks pass go out.
pub fn debug_reply(address: &str, program: &str) -> Option<Vec<u8>> {
    let addr_ok = address.split_once(':').is_some_and(|(h, p)| h == "127.0.0.1" && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let prog_ok = program.starts_with('/') && !program.split('/').any(|c| c == "..")
        && program.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b));
    (addr_ok && prog_ok).then(|| format!("\x1b]7770;dbg;{address};{program}\x07\r").into_bytes())
}

/// Debug `folder` of workspace `ws`, spending the press: the debugger's
/// address and the program's path.
pub fn debug(ws: &str, folder: &str, activation: [u8; 16]) -> Result<(String, String, String), String> {
    let mut s = connect()?;
    match round_trip(&mut s, &Request::WorkspaceDebug { name: ws.into(), project: folder.into(), activation }) {
        Ok(Response::WorkspaceDebugging { app_id, address, program, .. }) => Ok((app_id, address, program)),
        Ok(Response::Error { message }) => Err(message),
        other => Err(format!("{other:?}")),
    }
}

/// An `arca-pass` ask on its way to arcad, off the window's thread: the
/// answer's frames come back on `rx`, and a byte on `wake` says so.
pub struct PassJob {
    pub wake: std::os::unix::net::UnixStream,
    pub rx: std::sync::mpsc::Receiver<Vec<Vec<u8>>>,
}

impl PassJob {
    pub fn fd(&self) -> i32 {
        self.wake.as_raw_fd()
    }

    /// Ask arcad, through portcullisd, for `op` of workspace `ws`, spending
    /// the press `activation`.
    pub fn start(ws: &str, op: arca_pass::PassOp, activation: [u8; 16], token: [u8; 16]) -> std::io::Result<PassJob> {
        let (wake, mut tell) = std::os::unix::net::UnixStream::pair()?;
        let (tx, rx) = std::sync::mpsc::channel();
        let ws = ws.to_string();
        std::thread::spawn(move || {
            let frames = match op {
                arca_pass::PassOp::Show(id) | arca_pass::PassOp::Copy(id) => open_passwords(&id, activation, &token),
                op => pass_answer(&ws, &op, activation, &token),
            };
            let _ = tx.send(frames);
            let _ = std::io::Write::write_all(&mut tell, b"!");
        });
        Ok(PassJob { wake, rx })
    }
}

/// Where Monstrator listens in the Terminal's jail (`open-uri`).
const MONSTRATOR: &str = "/atrium/sockets/monstrator/monstrator.sock";

/// Open Passwords on sign-in `id` (its `[[links]]` scheme, through
/// Monstrator, spending the press): the value never comes here.
fn open_passwords(id: &[u8; 16], activation: [u8; 16], token: &[u8; 16]) -> Vec<Vec<u8>> {
    use std::io::{BufRead, BufReader, Write};
    let url = format!("org.atrium.passwords:item/{}", arca_pass::hex(id));
    let ask = serde_json::json!({ "OpenLink": { "url": url, "activation": activation, "choose": false } });
    let asked = (|| -> std::io::Result<String> {
        let mut s = std::os::unix::net::UnixStream::connect(MONSTRATOR)?;
        s.set_read_timeout(Some(Duration::from_secs(130)))?;
        let mut line = ask.to_string().into_bytes();
        line.push(b'\n');
        s.write_all(&line)?;
        let mut back = String::new();
        BufReader::new(s).take(16 * 1024).read_line(&mut back)?;
        Ok(back)
    })();
    let (status, words) = match asked.as_deref().map(|l| serde_json::from_str::<serde_json::Value>(l.trim())) {
        Ok(Ok(v)) if v == serde_json::json!("Opened") => (0, "opened in Passwords: Show or Copy it there\n".to_string()),
        Ok(Ok(v)) => {
            let why = v.pointer("/NotOpened/why").and_then(|w| w.as_str()).map(arca_pass::clean).unwrap_or_default();
            (1, format!("Passwords didn't open: {why}\n"))
        }
        Ok(Err(_)) => (1, "Passwords didn't open: an odd answer\n".to_string()),
        Err(e) => {
            eprintln!("atrium-term-socket: Monstrator: {e}");
            (1, "Passwords didn't open: links can't be opened from here\n".to_string())
        }
    };
    arca_pass::frames(status, token, words.as_bytes())
}

/// A fresh random token for an answer.
pub fn token() -> [u8; 16] {
    let mut t = [0u8; 16];
    // SAFETY: arc4random_buf fills exactly `t.len()` bytes of a live buffer.
    unsafe { libc::arc4random_buf(t.as_mut_ptr().cast(), t.len()) };
    t
}

/// The frames that answer `op`: arcad's status and what it gave, in words.
fn pass_answer(ws: &str, op: &arca_pass::PassOp, activation: [u8; 16], token: &[u8; 16]) -> Vec<Vec<u8>> {
    use arca_pass::{hex, list_json, list_text, parse_list, status_words, PassOp, TRUNCATED};
    let frames = |status, body: &[u8]| arca_pass::frames(status, token, body);
    let Some((code, body)) = op.request() else {
        return frames(12, b"not here: open Passwords for that\n");
    };
    let asked = connect().and_then(|mut s| {
        let _ = s.set_read_timeout(Some(Duration::from_secs(310)));
        let req = Request::WorkspaceAsk { name: ws.into(), service: "arca".into(), service_op: code, body, activation };
        match round_trip(&mut s, &req) {
            Ok(Response::WorkspaceAsked { status, body }) => Ok((status, body)),
            Ok(Response::Error { message }) => Err(message),
            other => Err(format!("{other:?}")),
        }
    });
    let (status, body) = match asked {
        Ok(v) => v,
        Err(e) => {
            eprintln!("atrium-term-socket: arca-pass in {ws}: {e}");
            return frames(7, b"portcullisd refused the request\n");
        }
    };
    if status != arca_pass::wire::OK {
        return frames(status, format!("{}\n", status_words(status)).as_bytes());
    }
    let (status, text) = match op {
        PassOp::List { json } => match parse_list(&body) {
            Some((rows, more)) => {
                let text = if *json { list_json(&rows, more) } else { list_text(&rows) };
                (if more { TRUNCATED } else { 0 }, text)
            }
            None => return frames(7, b"an odd answer from Arca\n"),
        },
        PassOp::New { .. } => match <[u8; 16]>::try_from(body.as_slice()) {
            Ok(id) => (0, format!("{}\n", hex(&id)).into_bytes()),
            Err(_) => return frames(7, b"an odd answer from Arca\n"),
        },
        PassOp::Delete(_) => (0, b"deleted: it stays in Passwords' Recently deleted for 30 days\n".to_vec()),
        _ => (0, Vec::new()),
    };
    frames(status, &text)
}

fn connect() -> Result<std::os::unix::net::UnixStream, String> {
    let path = portcullis_ipc::resolve_socket_path().ok_or("portcullisd is not reachable")?;
    let mut s = std::os::unix::net::UnixStream::connect(path).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    match round_trip(&mut s, &Request::Hello { version: PROTO_VERSION }) {
        Ok(Response::Hello { .. }) => Ok(s),
        other => Err(format!("handshake: {other:?}")),
    }
}

/// pkg's status from its output, which ends `pkg: exit <status>`.
pub fn status_of(out: &str) -> Option<i32> {
    out.lines().rev().find_map(|l| l.trim().strip_prefix("pkg: exit ")?.trim().parse().ok())
}

/// pkg running in the workspace: its output, drawn over the tab.
pub struct Admin {
    _pd: Option<OwnedFd>,
    _stdin: File,
    out: File,
    /// The output, as a terminal shows it.
    pub view: stoa_term::Terminal,
    /// The output's text, for the status.
    text: String,
    /// The status once it has ended (`None` while it runs).
    pub done: Option<i32>,
}

impl Admin {
    /// Ask portcullisd to run `pkg <words>` in workspace `ws`, spending the
    /// press `activation`.
    pub fn start(ws: &str, words: &str, activation: [u8; 16], cols: u16, rows: u16) -> Result<Admin, String> {
        let mut s = connect()?;
        let mut argv = vec!["pkg".to_string()];
        argv.extend(words.split(' ').map(str::to_string));
        write_request(&mut s, &Request::WorkspaceAdmin { name: ws.into(), argv, activation }).map_err(|e| e.to_string())?;
        match portcullis_ipc::read_response_unbuffered(&mut s) {
            Ok(Response::WorkspaceExecStarted { .. }) => {}
            Ok(Response::Error { message }) => return Err(message),
            other => return Err(format!("{other:?}")),
        }
        let mut fds = portcullis_ipc::recv_fds(&s, 3).map_err(|e| format!("recv_fds: {e}"))?;
        if fds.len() != 3 {
            return Err(format!("{} descriptors", fds.len()));
        }
        let out = File::from(fds.pop().unwrap());
        let stdin = File::from(fds.pop().unwrap());
        // SAFETY: `out` is an owned file descriptor returned by `recv_fds`.
        unsafe {
            let fl = libc::fcntl(out.as_raw_fd(), libc::F_GETFL);
            if fl >= 0 {
                libc::fcntl(out.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
        let mut view = stoa_term::Terminal::new(cols, rows);
        view.feed(format!("$ pkg {words}\r\n").as_bytes());
        Ok(Admin { _pd: fds.pop(), _stdin: stdin, out, view, text: String::new(), done: None })
    }

    pub fn fd(&self) -> i32 {
        self.out.as_raw_fd()
    }

    /// Take what pkg wrote. True when it has ended (`done` is then set).
    pub fn read(&mut self, buf: &mut [u8]) -> bool {
        loop {
            match self.out.read(buf) {
                Ok(0) => break,
                Ok(n) => {
                    // pkg writes bare newlines: a terminal needs CR too.
                    let mut b = Vec::with_capacity(n + 16);
                    for &c in &buf[..n] {
                        if c == b'\n' {
                            b.push(b'\r');
                        }
                        b.push(c);
                    }
                    self.view.feed(&b);
                    self.text.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if self.text.len() > 1 << 16 {
                        let cut = self.text.len() - (1 << 15);
                        let cut = (cut..self.text.len()).find(|&i| self.text.is_char_boundary(i)).unwrap_or(0);
                        self.text.drain(..cut);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let status = status_of(&self.text).unwrap_or(1);
        self.view.feed(b"\r\n[pkg finished: any key goes back to the shell]");
        self.done = Some(status);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_and_names() {
        assert_eq!(ok_reply(0), b"\x1b]7770;ok;0\x07\r");
        assert_eq!(CANCEL, b"\x1b]7770;cancel\x07\r");
        assert_eq!(workspace_of(Some("workspace/scratch")), Some("scratch"));
        assert_eq!(workspace_of(Some("empty")), None);
        assert_eq!(workspace_of(Some("workspace/")), None);
        assert_eq!(workspace_of(None), None);
        assert_eq!(Ask::parse("pkg install helix"), Some(Ask::Pkg("install helix".into())));
        assert_eq!(Ask::parse("run app"), Some(Ask::Run("app".into())));
        assert_eq!(Ask::parse("rm x"), None);
        assert_eq!(Ask::parse("debug app"), Some(Ask::Debug("app".into())));
        assert_eq!(Ask::Debug("app".into()).question("proj"), ("proj asks to Debug app".into(), "Debug"));
        assert_eq!(debug_reply("127.0.0.1:4711", "/var/lib/atrium/apps/dev.a.b.c/app").unwrap(),
                   b"\x1b]7770;dbg;127.0.0.1:4711;/var/lib/atrium/apps/dev.a.b.c/app\x07\r");
        assert_eq!(debug_reply("10.0.0.1:4711", "/x"), None);
        assert_eq!(debug_reply("127.0.0.1:4711", "/x;rm"), None);
        assert_eq!(debug_reply("127.0.0.1:4711", "x"), None);
        assert_eq!(Ask::Pkg("install helix".into()).question("scratch"), ("scratch asks to run: pkg install helix".into(), "Install"));
        assert_eq!(Ask::Run(".".into()).question("proj"), ("proj asks to Run .".into(), "Run"));
        assert_eq!(status_of("Installing helix...\npkg: exit 0\n"), Some(0));
        assert_eq!(status_of("pkg: No packages available\npkg: exit 70"), Some(70));
        assert_eq!(status_of("nothing"), None);
    }
}
