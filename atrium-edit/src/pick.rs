//! Matching the system picker's answers to the request that is open. The
//! binary takes each message's descriptor off limend's queue as the message
//! comes and hands both here, so a descriptor can only ever be paired with
//! its own message; anything not for the open request is given back to be
//! closed.

use limen::picker::ToParent;
use limen::proto::EmbedId;

/// What the picker is up for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picking {
    Open,
    /// Save As of document `id`, with the bytes taken when it was asked.
    SaveAs { id: u64, bytes: Vec<u8> },
    /// Answered: any more descriptors are closed.
    Spent,
}

/// What to do with one descriptor-carrying message.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer<F> {
    /// Open this file as a document.
    Open { name: String, write: bool, file: F },
    /// Write document `id`'s bytes over this new file.
    SaveAs { id: u64, bytes: Vec<u8>, name: String, file: F },
    /// The place chosen for Save As can't be written.
    SaveAsReadOnly { id: u64, bytes: Vec<u8> },
    /// Not for the open request: close the descriptor (if any).
    Drop { file: Option<F>, why: &'static str },
}

/// `msg` and `fd` came together from embed `embed`; `picking` is the open
/// request, if any. A matching answer spends the request.
pub fn route<F>(picking: &mut Option<(EmbedId, Picking)>, embed: EmbedId, msg: Option<ToParent>, fd: Option<F>) -> Answer<F> {
    let Some((pid, what)) = picking.as_mut() else {
        return Answer::Drop { file: fd, why: "no request open" };
    };
    if *pid != embed {
        return Answer::Drop { file: fd, why: "from another embed" };
    }
    let what = std::mem::replace(what, Picking::Spent);
    match (msg, fd, what) {
        (Some(ToParent::File { name, write, .. }), Some(file), Picking::Open) => Answer::Open { name, write, file },
        (Some(ToParent::File { name, write: true, .. }), Some(file), Picking::SaveAs { id, bytes }) => Answer::SaveAs { id, bytes, name, file },
        (Some(ToParent::File { write: false, .. }), file, Picking::SaveAs { id, bytes }) => {
            drop(file);
            Answer::SaveAsReadOnly { id, bytes }
        }
        (_, file, Picking::Spent) => Answer::Drop { file, why: "a second descriptor for one request" },
        (_, file, _) => Answer::Drop { file, why: "an odd message with a descriptor" },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, write: bool) -> Option<ToParent> {
        Some(ToParent::File { name: name.into(), size: 1, write })
    }

    #[test]
    fn a_stray_descriptor_is_never_paired_with_a_later_answer() {
        let mut p = None;
        // A descriptor with no request open is given back to be closed...
        assert_eq!(route(&mut p, 7, file("old.txt", true), Some("stray")), Answer::Drop { file: Some("stray"), why: "no request open" });
        // ...so the real answer to Save As carries its own.
        p = Some((8, Picking::SaveAs { id: 1, bytes: b"x".to_vec() }));
        assert_eq!(route(&mut p, 9, file("other.txt", true), Some("foreign")), Answer::Drop { file: Some("foreign"), why: "from another embed" });
        assert_eq!(
            route(&mut p, 8, file("chosen.txt", true), Some("chosen")),
            Answer::SaveAs { id: 1, bytes: b"x".to_vec(), name: "chosen.txt".into(), file: "chosen" }
        );
        // A second descriptor for the same request is not written to.
        assert_eq!(route(&mut p, 8, file("again.txt", true), Some("again")), Answer::Drop { file: Some("again"), why: "a second descriptor for one request" });
    }

    #[test]
    fn open_and_a_read_only_save_as() {
        let mut p = Some((3, Picking::Open));
        assert_eq!(route(&mut p, 3, file("a.md", false), Some(1)), Answer::Open { name: "a.md".into(), write: false, file: 1 });
        let mut p = Some((4, Picking::SaveAs { id: 2, bytes: vec![] }));
        assert_eq!(route(&mut p, 4, file("ro.txt", false), Some(5)), Answer::SaveAsReadOnly { id: 2, bytes: vec![] });
        let mut p = Some((4, Picking::Open));
        assert_eq!(route(&mut p, 4, Some(ToParent::Cancelled), Some(6)), Answer::Drop { file: Some(6), why: "an odd message with a descriptor" });
    }
}
