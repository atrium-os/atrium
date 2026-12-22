//! Archive (`org.atrium.archive`, archive.md): open zip files and
//! tarballs, take out all or some of what's inside into a folder the
//! person picks, make new ones. Archives are only ever parsed by the
//! system's archive decoder in its own jail; this app checks what it
//! hears again and writes with [`extract`].

pub mod extract;
pub mod model;
pub mod pack;
pub mod ui;

pub use atrium_archive_decode::{Answer, Ask, Entry, Format, Kind};
