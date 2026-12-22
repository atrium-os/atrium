//! Import and Export through the system picker (contacts.md §5). The
//! binary takes each message's descriptor off limend's queue as the
//! message comes and hands both here, so a descriptor is only ever paired
//! with its own message; anything else is given back to be closed.

use album::card::Id;
use limen::picker::ToParent;
use limen::proto::EmbedId;

/// What the picker is up for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picking {
    Import { keep_both: bool },
    /// Export of one card, or all of them.
    Export { only: Option<Id> },
    /// Answered: any more descriptors are closed.
    Spent,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer<F> {
    Import { keep_both: bool, file: F },
    Export { only: Option<Id>, name: String, file: F },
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
        (Some(ToParent::File { .. }), Some(file), Picking::Import { keep_both }) => Answer::Import { keep_both, file },
        (Some(ToParent::File { name, write: true, .. }), Some(file), Picking::Export { only }) => Answer::Export { only, name, file },
        (Some(ToParent::File { write: false, .. }), file, Picking::Export { .. }) => {
            drop(file);
            Answer::ExportReadOnly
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
    fn answers_pair_only_with_their_request() {
        let mut p = None;
        assert_eq!(route(&mut p, 7, file("x.vcf", true), Some("stray")), Answer::Drop { file: Some("stray"), why: "no request open" });
        p = Some((8, Picking::Export { only: Some(3) }));
        assert_eq!(route(&mut p, 9, file("o.vcf", true), Some("foreign")), Answer::Drop { file: Some("foreign"), why: "from another embed" });
        assert_eq!(route(&mut p, 8, file("c.vcf", true), Some("c")), Answer::Export { only: Some(3), name: "c.vcf".into(), file: "c" });
        assert_eq!(route(&mut p, 8, file("a.vcf", true), Some("a")), Answer::Drop { file: Some("a"), why: "a second descriptor for one request" });
        let mut p = Some((3, Picking::Export { only: None }));
        assert_eq!(route(&mut p, 3, file("ro.vcf", false), Some(1)), Answer::ExportReadOnly);
        let mut p = Some((4, Picking::Import { keep_both: true }));
        assert_eq!(route(&mut p, 4, file("in.vcf", false), Some(2)), Answer::Import { keep_both: true, file: 2 });
    }

    #[test]
    fn export_names() {
        assert_eq!(crate::export_name("Ada: Lovelace/Byron"), "Ada- Lovelace-Byron.vcf");
        assert_eq!(crate::export_name("..x"), "x.vcf");
        assert_eq!(crate::export_name("\u{202e}"), "-.vcf");
        assert_eq!(crate::export_name(""), "Contact.vcf");
    }
}
