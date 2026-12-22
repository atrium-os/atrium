//! The `notes` command (notes.md §6 (a)): in Notes' own console, on the
//! same store, under the same lock and bounds as the window.
//!
//!   notes list [--deleted]       id prefix, date, title
//!   notes show ID                the note's text
//!   notes new TEXT… | notes new -   a new note (from standard input with -)
//!   notes import FILE…           each file as a new note
//!   notes export ID              the note's text, as is
//!   notes delete ID              to Recently deleted
//!   notes restore ID             back from Recently deleted
//!
//! ID is the id shown by `list`, or any unique start of it (at least 4).
//! Text going to a terminal has its control characters shown, never sent:
//! a note can't drive the terminal. To a file or a pipe it goes as is.

use std::io::{Read, Write};

use crate::store::{hex, Id, Refused, Store, MAX_NOTE};
use crate::ui::when;

pub const USAGE: &str = "usage: notes list [--deleted] | show ID | new TEXT…|- | import FILE… | export ID | delete ID | restore ID";

/// How a command ended: the exit status and what was said on stderr.
#[derive(Debug, PartialEq, Eq)]
pub struct Done {
    pub status: i32,
    pub said: String,
}

impl Done {
    fn ok() -> Done {
        Done { status: 0, said: String::new() }
    }
    fn no(why: impl Into<String>) -> Done {
        Done { status: 1, said: why.into() }
    }
}

/// `s` with every control character but newline and tab shown as `^X` or
/// `\u{…}`, and bidi controls shown too.
pub fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            c if (c as u32) < 0x20 => {
                out.push('^');
                out.push(char::from(b'@' + c as u8));
            }
            c if c.is_control() || atrium_chrome::is_bidi_control(c) => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The one note, live or deleted, whose id starts with `p`.
fn find(store: &Store, p: &str) -> Result<Id, String> {
    let p = p.to_ascii_lowercase();
    if p.len() < 4 || p.len() > 32 || !p.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("{}: not a note id (4 to 32 hex digits)", visible(&p)));
    }
    let mut hits = store.list(false).into_iter().chain(store.list(true)).filter(|m| hex(&m.id).starts_with(&p)).map(|m| m.id);
    match (hits.next(), hits.next()) {
        (Some(id), None) => Ok(id),
        (None, _) => Err(format!("{p}: no such note")),
        (Some(_), Some(_)) => Err(format!("{p}: more than one note starts so; give more of the id")),
    }
}

/// At most [`MAX_NOTE`] bytes of `r` as text.
fn read_note(r: &mut dyn Read) -> Result<String, String> {
    let mut b = Vec::new();
    r.take(MAX_NOTE as u64 + 1).read_to_end(&mut b).map_err(|e| e.to_string())?;
    crate::store::check_text(&b).map(str::to_string).map_err(str::to_string)
}

/// Runs `args` (after the program name) on `store`.
pub fn run(args: &[String], store: &mut Store, now: u64, stdin: &mut dyn Read, out: &mut dyn Write, tty: bool) -> Done {
    let words = |e: Refused| Done::no(e.words());
    let Some(cmd) = args.first() else { return Done::no(USAGE) };
    let rest = &args[1..];
    let writes = matches!(cmd.as_str(), "new" | "import" | "delete" | "restore");
    if writes && store.read_only() {
        return words(Refused::ReadOnly);
    }
    let put = |out: &mut dyn Write, s: &str| -> Done {
        let s = if tty { visible(s) } else { s.to_string() };
        match out.write_all(s.as_bytes()).and_then(|_| out.flush()) {
            Ok(()) => Done::ok(),
            Err(e) => Done::no(e.to_string()),
        }
    };
    match (cmd.as_str(), rest) {
        ("list", [] ) | ("list", [_]) => {
            let deleted = match rest.first().map(String::as_str) {
                None => false,
                Some("--deleted") => true,
                Some(_) => return Done::no(USAGE),
            };
            let mut s = String::new();
            for m in store.list(deleted) {
                let t = if let Some(why) = m.unreadable { format!("(can't be opened: {why})") } else if m.title.is_empty() { "(empty)".into() } else { m.title.clone() };
                s.push_str(&format!("{}  {}  {}{}\n", &hex(&m.id)[..12], when(m.deleted.unwrap_or(m.changed)), if m.pinned { "* " } else { "" }, t));
            }
            put(out, &s)
        }
        ("show" | "export", [p]) => {
            let id = match find(store, p) {
                Ok(id) => id,
                Err(e) => return Done::no(e),
            };
            match store.read(&id) {
                Ok(t) => put(out, &t),
                Err(e) => words(e),
            }
        }
        ("new", [dash]) if dash == "-" => match read_note(stdin) {
            Ok(t) => match store.create(&t, now) {
                Ok(id) => put(out, &format!("{}\n", &hex(&id)[..12])),
                Err(e) => words(e),
            },
            Err(e) => Done::no(format!("standard input: {e}")),
        },
        ("new", ws) if !ws.is_empty() => match store.create(&ws.join(" "), now) {
            Ok(id) => put(out, &format!("{}\n", &hex(&id)[..12])),
            Err(e) => words(e),
        },
        ("import", files) if !files.is_empty() => {
            let mut done = Done::ok();
            let mut made = String::new();
            for f in files {
                let got = std::fs::File::open(f).map_err(|e| e.to_string()).and_then(|mut f| read_note(&mut f));
                match got.and_then(|t| store.create(&t, now).map_err(|e| e.words())) {
                    Ok(id) => made.push_str(&format!("{}  {}\n", &hex(&id)[..12], visible(f))),
                    Err(e) => {
                        done.status = 1;
                        done.said.push_str(&format!("{}: not imported: {e}\n", visible(f)));
                    }
                }
            }
            let shown = put(out, &made);
            if shown.status != 0 { shown } else { done }
        }
        ("delete" | "restore", [p]) => {
            let id = match find(store, p) {
                Ok(id) => id,
                Err(e) => return Done::no(e),
            };
            let got = if cmd == "delete" {
                if store.get(&id).is_some_and(|m| m.deleted.is_some()) {
                    return Done::no("it is already in Recently deleted");
                }
                store.delete(&id, now)
            } else {
                store.restore(&id)
            };
            got.map_or_else(words, |()| Done::ok())
        }
        _ => Done::no(USAGE),
    }
}
