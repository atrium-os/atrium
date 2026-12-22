//! Export and Import through the system picker (notes.md §4). The binary
//! takes each message's descriptor off limend's queue as the message comes
//! and hands both here, so a descriptor is only ever paired with its own
//! message; anything not for the open request is given back to be closed.

use limen::picker::ToParent;
use limen::proto::EmbedId;

use crate::store::Id;

/// What the picker is up for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picking {
    Import,
    /// Export of note `id`, with its text as it was when asked.
    Export { id: Id, text: String },
    /// Answered: any more descriptors are closed.
    Spent,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer<F> {
    /// Read this file as a new note.
    Import { name: String, file: F },
    /// Write `text` over this new file.
    Export { id: Id, text: String, name: String, file: F },
    /// The place chosen for Export can't be written.
    ExportReadOnly,
    /// Not for the open request: close the descriptor (if any).
    Drop { file: Option<F>, why: &'static str },
}

pub fn route<F>(picking: &mut Option<(EmbedId, Picking)>, embed: EmbedId, msg: Option<ToParent>, fd: Option<F>) -> Answer<F> {
    let Some((pid, what)) = picking.as_mut() else {
        return Answer::Drop { file: fd, why: "no request open" };
    };
    if *pid != embed {
        return Answer::Drop { file: fd, why: "from another embed" };
    }
    let what = std::mem::replace(what, Picking::Spent);
    match (msg, fd, what) {
        (Some(ToParent::File { name, .. }), Some(file), Picking::Import) => Answer::Import { name, file },
        (Some(ToParent::File { name, write: true, .. }), Some(file), Picking::Export { id, text }) => Answer::Export { id, text, name, file },
        (Some(ToParent::File { write: false, .. }), file, Picking::Export { .. }) => {
            drop(file);
            Answer::ExportReadOnly
        }
        (_, file, Picking::Spent) => Answer::Drop { file, why: "a second descriptor for one request" },
        (_, file, _) => Answer::Drop { file, why: "an odd message with a descriptor" },
    }
}

/// A file name for a note's export: its title with nothing a place could
/// take as a path or a control, at most 60 characters, and `.md`.
pub fn export_name(title: &str) -> String {
    let t: String = title
        .chars()
        .map(|c| if c == '/' || c == '\\' || c == ':' || c.is_control() || atrium_chrome::is_bidi_control(c) { '-' } else { c })
        .take(60)
        .collect();
    let t = t.trim().trim_start_matches('.').trim();
    if t.is_empty() { "Note.md".into() } else { format!("{t}.md") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, write: bool) -> Option<ToParent> {
        Some(ToParent::File { name: name.into(), size: 1, write })
    }

    #[test]
    fn answers_pair_only_with_their_request() {
        let mut p = None;
        assert_eq!(route(&mut p, 7, file("old.md", true), Some("stray")), Answer::Drop { file: Some("stray"), why: "no request open" });
        p = Some((8, Picking::Export { id: [1; 16], text: "x".into() }));
        assert_eq!(route(&mut p, 9, file("o.md", true), Some("foreign")), Answer::Drop { file: Some("foreign"), why: "from another embed" });
        assert_eq!(route(&mut p, 8, file("c.md", true), Some("c")), Answer::Export { id: [1; 16], text: "x".into(), name: "c.md".into(), file: "c" });
        assert_eq!(route(&mut p, 8, file("a.md", true), Some("a")), Answer::Drop { file: Some("a"), why: "a second descriptor for one request" });
        let mut p = Some((3, Picking::Export { id: [2; 16], text: String::new() }));
        assert_eq!(route(&mut p, 3, file("ro.md", false), Some(1)), Answer::ExportReadOnly);
        let mut p = Some((4, Picking::Import));
        assert_eq!(route(&mut p, 4, file("in.md", false), Some(2)), Answer::Import { name: "in.md".into(), file: 2 });
    }

    #[test]
    fn export_names() {
        assert_eq!(export_name("Trip: Goa/Kerala"), "Trip- Goa-Kerala.md");
        assert_eq!(export_name("..hidden"), "hidden.md");
        assert_eq!(export_name("\u{202e}"), "-.md");
        assert_eq!(export_name(""), "Note.md");
        assert_eq!(export_name(&"x".repeat(100)).len(), 63);
    }
}
