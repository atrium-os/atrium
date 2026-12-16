//! Monstrator, the link opener (docs/spec/opening-links.md).
//!
//! An app asks to open a link with [`open_link`]: one connection to
//! [`SOCKET`], one [`Ask`] line, one [`Answer`] line. The app must send the
//! frescod activation token of the press that asked for it, at once (the
//! token lives one second); portcullisd spends it, not Monstrator. The
//! answer says only whether the link was opened (D6), never in what.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod sheet;
pub mod view;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Where Monstrator listens (an app's jail sees it here too: `open-uri`).
pub const SOCKET: &str = "/atrium/sockets/monstrator/monstrator.sock";
/// Overrides [`SOCKET`].
pub const SOCKET_ENV: &str = "MONSTRATOR_SOCKET";
/// The longest request line.
pub const MAX_LINE: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ask {
    /// Open `url` in the app that takes it, on the press `activation`.
    OpenLink {
        url: String,
        activation: [u8; 16],
        /// Ask in the sheet even when an app is the default: the app's
        /// "Open with…" (another app, or another persona: personas.md §6).
        #[serde(default)]
        choose: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Opened,
    NotOpened { why: String },
}

/// Monstrator's socket, as configured.
pub fn socket() -> PathBuf {
    std::env::var_os(SOCKET_ENV).map(PathBuf::from).unwrap_or_else(|| SOCKET.into())
}

/// Ask Monstrator at `sock` to open `url` on the press `activation`.
/// `Ok(Err(why))`: it answered no.
pub fn open_link(sock: &Path, url: &str, activation: [u8; 16], wait: Duration) -> io::Result<Result<(), String>> {
    ask(sock, Ask::OpenLink { url: url.into(), activation, choose: false }, wait)
}

/// [`open_link`], always asking in the sheet: "Open with…", where the
/// person may also choose another persona (personas.md §6).
pub fn open_link_with(sock: &Path, url: &str, activation: [u8; 16], wait: Duration) -> io::Result<Result<(), String>> {
    ask(sock, Ask::OpenLink { url: url.into(), activation, choose: true }, wait)
}

pub(crate) fn bounded_line_len_ok(len: usize) -> bool {
    len > 0 && len <= MAX_LINE
}

fn ask(sock: &Path, a: Ask, wait: Duration) -> io::Result<Result<(), String>> {
    let mut s = UnixStream::connect(sock)?;
    s.set_read_timeout(Some(wait))?;
    let mut line = serde_json::to_vec(&a).map_err(io::Error::other)?;
    if !bounded_line_len_ok(line.len().saturating_add(1)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "request exceeds MAX_LINE"));
    }
    line.push(b'\n');
    s.write_all(&line)?;
    let mut r = BufReader::new(s).take((MAX_LINE as u64).saturating_add(1));
    let mut back = String::new();
    r.read_line(&mut back)?;
    if !bounded_line_len_ok(back.len()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "answer line out of bounds"));
    }
    match serde_json::from_str::<Answer>(back.trim_end()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))? {
        Answer::Opened => Ok(Ok(())),
        Answer::NotOpened { why } => Ok(Err(why)),
    }
}

/// Which app a link goes to without asking (§5): the default, else the
/// only app. `None`: the person must choose (the sheet, L3).
pub fn pick(apps: &[portcullis_ipc::LinkChoice]) -> Option<&str> {
    apps.iter().find(|a| a.default).or(if apps.len() == 1 { apps.first() } else { None }).map(|a| a.id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use portcullis_ipc::LinkChoice;

    fn c(id: &str, default: bool) -> LinkChoice {
        LinkChoice { id: id.into(), name: id.into(), default }
    }

    #[test]
    fn the_default_or_the_only_app() {
        assert_eq!(pick(&[c("a", false), c("b", true)]), Some("b"));
        assert_eq!(pick(&[c("a", false)]), Some("a"));
        assert_eq!(pick(&[c("a", false), c("b", false)]), None, "a choice: ask");
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn asks_and_answers_on_the_wire() {
        let a = Ask::OpenLink { url: "mailto:a@b".into(), activation: [7; 16], choose: true };
        let old: Ask = serde_json::from_str(r#"{"OpenLink":{"url":"mailto:a@b","activation":[7,7,7,7,7,7,7,7,7,7,7,7,7,7,7,7]}}"#).unwrap();
        assert_eq!(old, Ask::OpenLink { url: "mailto:a@b".into(), activation: [7; 16], choose: false }, "an older asker");
        let s = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<Ask>(&s).unwrap(), a);
        assert!(s.len() < MAX_LINE);
    }
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn line_bounds_sheet_cycle_and_view_guard_invariants() {
        assert!(bounded_line_len_ok(1));
        assert!(bounded_line_len_ok(MAX_LINE));
        assert!(!bounded_line_len_ok(0));
        assert!(!bounded_line_len_ok(MAX_LINE + 1));

        assert_eq!(sheet::cycle_index(0, 0, true), 0);
        assert_eq!(sheet::cycle_index(usize::MAX, 4, true), 0);
        assert_eq!(sheet::cycle_index(0, 4, false), 3);
        assert_eq!(sheet::cycle_index(2, 4, true), 3);

        let g0 = view::guard(0, 440.0, 1.0);
        assert_eq!(g0.h, 0.0);
        let (sw, sh) = view::checked_sheet_size(3, f32::NAN);
        assert!(sw.is_finite() && sw > 0.0);
        assert!(sh.is_finite() && sh > 0.0);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_bounded_line_len_ok_enforces_max_line() {
        let len: usize = kani::any();
        let ok = bounded_line_len_ok(len);
        assert_eq!(ok, len > 0 && len <= MAX_LINE);
    }

    #[kani::proof]
    fn prove_sheet_cycle_index_in_bounds_no_overflow() {
        let cur: usize = kani::any();
        let len: usize = kani::any();
        let forward: bool = kani::any();
        let next = sheet::cycle_index(cur, len, forward);
        if len == 0 {
            assert_eq!(next, 0);
        } else {
            assert!(next < len);
        }
    }

    #[kani::proof]
    fn prove_view_checked_sheet_size_and_guard_nonnegative_finite() {
        let rows: usize = kani::any();
        let w: f32 = kani::any();
        let text: f32 = kani::any();
        let (sw, sh) = view::checked_sheet_size(rows, text);
        assert!(sw.is_finite() && sw > 0.0);
        assert!(sh.is_finite() && sh > 0.0);
        let g = view::checked_guard_rect(rows, w, text);
        assert!(g.w.is_finite() && g.w >= 0.0);
        assert!(g.h.is_finite() && g.h >= 0.0);
        if rows == 0 {
            assert_eq!(g.h, 0.0);
        }
    }
}
