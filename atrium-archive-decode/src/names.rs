//! The rules an entry's name must keep before anything is written under
//! it (archive.md §5 Names). The decoder lists every name as the archive
//! has it; the app runs each through [`parts`] and skips, with the reason,
//! any that fail.

use std::fmt;

/// A name's bytes, at most.
pub const MAX_NAME: usize = 1024;
/// A name's parts, at most.
pub const MAX_PARTS: usize = 64;
/// One part's bytes, at most (a file name on the disk).
pub const MAX_PART: usize = 255;

/// Why a name is not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Empty,
    TooLong,
    TooDeep,
    PartTooLong,
    Absolute,
    DriveLetter,
    Parent,
    Control,
    Replacement,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refused::Empty => "it has no name",
            Refused::TooLong => "its name is too long",
            Refused::TooDeep => "it is too many folders deep",
            Refused::PartTooLong => "a part of its name is too long",
            Refused::Absolute => "its name starts at the top of the disk",
            Refused::DriveLetter => "its name starts with a drive",
            Refused::Parent => "its name climbs out with ..",
            Refused::Control => "its name has control characters",
            Refused::Replacement => "its name isn't readable text",
        })
    }
}

/// The parts of `name`, each safe to create as one file or folder name
/// under the folder Archive made. `.` parts are dropped (`./a` is `a`,
/// common in tarballs); anything climbing out, absolute, or with control
/// characters is refused. `backslash`: `\` separates parts too (zip).
pub fn parts(name: &str, backslash: bool) -> Result<Vec<&str>, Refused> {
    if name.len() > MAX_NAME {
        return Err(Refused::TooLong);
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(Refused::Control);
    }
    // The decoder's stand-in for bytes that weren't text: a name with it
    // would not be the archive's own.
    if name.contains('\u{FFFD}') {
        return Err(Refused::Replacement);
    }
    if name.starts_with('/') || (backslash && name.starts_with('\\')) {
        return Err(Refused::Absolute);
    }
    let split: Vec<&str> = if backslash { name.split(['/', '\\']).collect() } else { name.split('/').collect() };
    if let Some(first) = split.first() {
        let b = first.as_bytes();
        if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            return Err(Refused::DriveLetter);
        }
    }
    let mut out = Vec::new();
    for p in split {
        match p {
            "" | "." => continue,
            ".." => return Err(Refused::Parent),
            _ if p.len() > MAX_PART => return Err(Refused::PartTooLong),
            _ => out.push(p),
        }
    }
    if out.is_empty() {
        return Err(Refused::Empty);
    }
    if out.len() > MAX_PARTS {
        return Err(Refused::TooDeep);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_names_split_and_dot_parts_go() {
        assert_eq!(parts("a/b/c.txt", false), Ok(vec!["a", "b", "c.txt"]));
        assert_eq!(parts("./a/./b/", false), Ok(vec!["a", "b"]));
        assert_eq!(parts("a\\b", true), Ok(vec!["a", "b"]));
        assert_eq!(parts("a\\b", false), Ok(vec!["a\\b"]), "a tar name may hold a backslash");
        assert_eq!(parts("..a/b..", false), Ok(vec!["..a", "b.."]), "only a whole .. part climbs");
    }

    #[test]
    fn names_that_climb_or_hide_are_refused() {
        assert_eq!(parts("../x", false), Err(Refused::Parent));
        assert_eq!(parts("a/../../x", false), Err(Refused::Parent));
        assert_eq!(parts("a\\..\\x", true), Err(Refused::Parent));
        assert_eq!(parts("/etc/passwd", false), Err(Refused::Absolute));
        assert_eq!(parts("\\x", true), Err(Refused::Absolute));
        assert_eq!(parts("C:/x", true), Err(Refused::DriveLetter));
        assert_eq!(parts("c:x", false), Err(Refused::DriveLetter));
        assert_eq!(parts("a\nb", false), Err(Refused::Control));
        assert_eq!(parts("a\0b", false), Err(Refused::Control));
        assert_eq!(parts("a\u{FFFD}", false), Err(Refused::Replacement));
        assert_eq!(parts("./", false), Err(Refused::Empty));
        assert_eq!(parts("", false), Err(Refused::Empty));
        assert_eq!(parts(&"a/".repeat(65), false), Err(Refused::TooDeep));
        assert_eq!(parts(&"a".repeat(256), false), Err(Refused::PartTooLong));
        assert_eq!(parts(&"a".repeat(1025), false), Err(Refused::TooLong));
    }
}
