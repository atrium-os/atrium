//! The rule for names, for those of clients and those from a disk.

use crate::calls::{MOST_DEEP, MOST_NAME, MOST_PATH};

/// Whether this can be the name of something in a directory: it has a
/// length that is allowed, no `/` and no NUL, and means no other directory.
#[must_use]
pub fn is_name(name: &[u8]) -> bool {
    (1..=MOST_NAME).contains(&name.len())
        && name != b"."
        && name != b".."
        && !name.iter().any(|byte| matches!(byte, b'/' | 0))
}

/// The names of a path, if all of it is as it has to be. It neither begins
/// nor ends with a `/`, and has at least one name.
#[must_use]
pub fn names(path: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    let names = || path.split(|byte| *byte == b'/');
    let good = path.len() <= MOST_PATH && names().count() <= MOST_DEEP && names().all(is_name);
    good.then(names)
}
