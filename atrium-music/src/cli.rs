//! The `music` command (music.md §3), in Music's own console. It reads and
//! clears Music's own data only (the index); the songs are the window's to
//! walk, through the read-only mount the console doesn't have.
//!
//!   music songs [ARTIST]   every song the index knows, by artist and album
//!   music artists          the artists, with how many albums and songs
//!   music refused          the songs the worker wouldn't play, and why
//!   music forget           clear the index (the window reads the tags again)
//!
//! Every name is shown by the shared rule (atrium-shown), each path name
//! by itself, so a tag or file name can't move the terminal.

use std::io::Write;
use std::path::Path;

use crate::library::{Index, Song};
use crate::ui::length;

pub const USAGE: &str = "usage: music songs [ARTIST] | music artists | music refused | music forget";

/// What a run did: its exit status and what to say on stderr.
pub struct Done {
    pub status: i32,
    pub said: String,
}

fn fail(said: impl Into<String>) -> Done {
    Done { status: 1, said: said.into() }
}

fn shown(s: &str) -> String {
    atrium_shown::shown(s).to_string()
}

fn shown_path(p: &str) -> String {
    p.split('/').map(shown).collect::<Vec<_>>().join("/")
}

fn load(index: &Path) -> Result<Index, Done> {
    match Index::load(index) {
        Ok(ix) => Ok(ix),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
        Err(e) => Err(fail(format!("the index: {e}"))),
    }
}

fn song_line(s: &Song) -> String {
    format!("{}\t{}\t{}\t{}\t{}", shown(s.listed_artist()), shown(s.album()), s.tags.track.map_or(String::new(), |t| t.to_string()), shown(s.title()), length(s.tags.millis))
}

pub fn run(args: &[String], data: &Path, out: &mut dyn Write) -> Done {
    let index = data.join("index");
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut w = |line: String| writeln!(out, "{line}").is_ok();
    let ok = Done { status: 0, said: String::new() };
    match args.as_slice() {
        ["songs"] | ["songs", _] => {
            let ix = match load(&index) { Ok(ix) => ix, Err(d) => return d };
            let artist = args.get(1).copied();
            for a in ix.albums(artist) {
                for s in &a.songs {
                    if !w(song_line(s)) { return fail("output closed"); }
                }
            }
            ok
        }
        ["artists"] => {
            let ix = match load(&index) { Ok(ix) => ix, Err(d) => return d };
            for a in ix.artists() {
                let albums = ix.albums(Some(a));
                let songs: usize = albums.iter().map(|al| al.songs.len()).sum();
                if !w(format!("{}\t{} albums\t{} songs", shown(a), albums.len(), songs)) { return fail("output closed"); }
            }
            ok
        }
        ["refused"] => {
            let ix = match load(&index) { Ok(ix) => ix, Err(d) => return d };
            for s in ix.songs.values() {
                if let Some(why) = &s.refused {
                    if !w(format!("{}\t{}", shown_path(&s.path), shown(why))) { return fail("output closed"); }
                }
            }
            ok
        }
        ["forget"] => match std::fs::remove_file(&index) {
            Ok(()) => Done { status: 0, said: "the index is cleared; Music reads the tags again when it next opens".into() },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ok,
            Err(e) => fail(format!("the index: {e}")),
        },
        _ => Done { status: 2, said: USAGE.into() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Tags;
    use atrium_library::{Found, Identity};

    fn put(ix: &mut Index, path: &str, title: &str, artist: &str, refused: Option<&str>) {
        let f = Found { path: path.into(), id: Identity { dev: 1, ino: path.len() as u64, birth: 0 }, size: 1, mtime: 0 };
        let t = Tags { title: Some(title.into()), artist: Some(artist.into()), album: Some("LP".into()), track: Some(1), millis: Some(61_000), ..Tags::default() };
        ix.put(&f, t, refused.map(String::from));
    }

    fn run_on(dir: &Path, args: &[&str]) -> (i32, String, String) {
        let mut out = Vec::new();
        let d = run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), dir, &mut out);
        (d.status, String::from_utf8(out).unwrap(), d.said)
    }

    #[test]
    fn lists_show_names_without_controls_and_forget_clears_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = Index::default();
        put(&mut ix, "a/1.mp3", "Song", "Band", None);
        put(&mut ix, "b/x\u{1b}[2J.mp3", "Bad", "Band", Some("not a song"));
        ix.save(&dir.path().join("index")).unwrap();
        let (st, out, _) = run_on(dir.path(), &["songs"]);
        assert_eq!((st, out.as_str()), (0, "Band\tLP\t1\tSong\t1:01\n"));
        assert_eq!(run_on(dir.path(), &["artists"]).1, "Band\t1 albums\t1 songs\n");
        let refused = run_on(dir.path(), &["refused"]).1;
        assert!(refused.contains("not a song") && !refused.contains('\u{1b}'), "{refused:?}");
        assert_eq!(run_on(dir.path(), &["songs", "Nobody"]).1, "");
        assert_eq!(run_on(dir.path(), &["play"]).0, 2);
        assert_eq!(run_on(dir.path(), &["forget"]).0, 0);
        assert!(!dir.path().join("index").exists());
        assert_eq!(run_on(dir.path(), &["songs"]), (0, String::new(), String::new()));
    }
}
