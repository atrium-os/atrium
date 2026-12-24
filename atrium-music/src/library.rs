//! The library (music.md §3, M2): a walk of the persona's Music
//! (atrium-library: links never followed, bounded), reconciled with the
//! tag index Music keeps in its own data. A record holds the song's
//! identity, size, change time and what the tag worker said of it, and is
//! kept only while the file at its path is the same one (PH-M2).
//!
//! The index is JSON, one record a line, at most [`MAX_INDEX_BYTES`] read;
//! a line that doesn't parse, or says more than the bounds allow, is
//! dropped and its song read again.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::Path;

use atrium_library::{Found, Identity, Kept, Walk, MAX_PATH};
use serde::{Deserialize, Serialize};

/// The kinds of file played, by name (music.md §4; no M4A in v1).
pub const KINDS: &[&str] = &["flac", "mp3", "wav", "ogg", "opus"];
/// The most songs indexed.
pub const MAX_SONGS: usize = 100_000;
/// The most bytes of the index read.
pub const MAX_INDEX_BYTES: u64 = 256 << 20;
/// The longest tag value kept (atrium-music-tags' bound).
pub const MAX_VALUE: usize = 1024;
/// The words for a song with no artist or album.
pub const UNKNOWN_ARTIST: &str = "Unknown artist";
pub const UNKNOWN_ALBUM: &str = "Unknown album";

/// Walk the persona's Music for the kinds played.
pub fn walk(root: &impl AsFd) -> Walk {
    atrium_library::walk(root, KINDS, MAX_SONGS)
}

/// What the tag worker said of a song: checked text, never the cover's
/// bytes (only whether there is one; it goes to the image decoder).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u32>,
    pub cover: bool,
    /// Length in milliseconds, when the worker could tell.
    pub millis: Option<u64>,
}

impl Tags {
    /// Whether every value is within the bounds the worker keeps to: a
    /// record that says otherwise was not written by Music.
    pub(crate) fn bounded(&self) -> bool {
        [&self.title, &self.artist, &self.album, &self.album_artist].iter()
            .all(|v| v.as_ref().is_none_or(|s| s.len() <= MAX_VALUE && atrium_shown::shown_within(s, MAX_VALUE) == **s))
    }
}

/// One song in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Song {
    pub path: String,
    pub id: Identity,
    pub size: u64,
    pub mtime: i64,
    pub tags: Tags,
    /// Why the worker refused it, if it did.
    pub refused: Option<String>,
}

impl Kept for Song {
    fn id(&self) -> Identity { self.id }
    fn size(&self) -> u64 { self.size }
    fn mtime(&self) -> i64 { self.mtime }
}

impl Song {
    /// What the walk saw of it, to open it by (`open_found` checks it is
    /// still that file).
    pub fn found(&self) -> Found {
        Found { path: self.path.clone(), id: self.id, size: self.size, mtime: self.mtime }
    }

    /// The artist it is listed under: the album artist, else the artist.
    pub fn listed_artist(&self) -> &str {
        self.tags.album_artist.as_deref().or(self.tags.artist.as_deref()).unwrap_or(UNKNOWN_ARTIST)
    }
    pub fn album(&self) -> &str {
        self.tags.album.as_deref().unwrap_or(UNKNOWN_ALBUM)
    }
    /// Its title: the tag, else its file name without the kind.
    pub fn title(&self) -> &str {
        self.tags.title.as_deref().unwrap_or_else(|| {
            let name = self.path.rsplit('/').next().unwrap_or(&self.path);
            name.rsplit_once('.').map_or(name, |(n, _)| n)
        })
    }
}

/// An album as listed: its artist, name, year and songs in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Album<'a> {
    pub artist: &'a str,
    pub name: &'a str,
    pub year: Option<u32>,
    pub songs: Vec<&'a Song>,
}

/// The index: songs by path.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Index {
    pub songs: BTreeMap<String, Song>,
}

/// Text sorted as a person reads it: case and a leading "The " ignored.
fn sort_key(s: &str) -> String {
    let l = s.to_lowercase();
    l.strip_prefix("the ").map(str::to_string).unwrap_or(l)
}

impl Index {
    /// Make the index agree with what the walk found; the songs to read.
    pub fn reconcile(&mut self, walk: &Walk) -> Vec<String> {
        atrium_library::reconcile(&mut self.songs, walk).to_read
    }

    /// Record what the worker said of `found`; `false` (nothing kept) past
    /// [`MAX_SONGS`]. Artists and albums are derived from the songs, so
    /// they are bounded with them.
    pub fn put(&mut self, found: &Found, tags: Tags, refused: Option<String>) -> bool {
        if self.songs.len() >= MAX_SONGS && !self.songs.contains_key(&found.path) {
            return false;
        }
        self.songs.insert(found.path.clone(), Song { path: found.path.clone(), id: found.id, size: found.size, mtime: found.mtime, tags, refused });
        true
    }

    /// The songs that play (the worker didn't refuse them).
    fn playable(&self) -> impl Iterator<Item = &Song> {
        self.songs.values().filter(|s| s.refused.is_none())
    }

    /// The artists, as listed, sorted.
    pub fn artists(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.playable().map(Song::listed_artist).collect();
        v.sort_by_cached_key(|a| (sort_key(a), a.to_string()));
        v.dedup();
        v
    }

    /// The albums (of `artist`, or all), by artist then year then name;
    /// each album's songs by disc, track, title, path.
    pub fn albums(&self, artist: Option<&str>) -> Vec<Album<'_>> {
        let mut by: BTreeMap<(String, String, String, String), Vec<&Song>> = BTreeMap::new();
        for s in self.playable().filter(|s| artist.is_none_or(|a| s.listed_artist() == a)) {
            by.entry((sort_key(s.listed_artist()), s.listed_artist().to_string(), sort_key(s.album()), s.album().to_string())).or_default().push(s);
        }
        let mut out: Vec<Album> = by.into_values().map(|mut songs| {
            songs.sort_by(|a, b| (a.tags.disc.unwrap_or(0), a.tags.track.unwrap_or(u32::MAX), sort_key(a.title()), &a.path)
                .cmp(&(b.tags.disc.unwrap_or(0), b.tags.track.unwrap_or(u32::MAX), sort_key(b.title()), &b.path)));
            let year = songs.iter().filter_map(|s| s.tags.year).min();
            Album { artist: songs[0].listed_artist(), name: songs[0].album(), year, songs }
        }).collect();
        out.sort_by(|a, b| (sort_key(a.artist), a.year.unwrap_or(u32::MAX), sort_key(a.name)).cmp(&(sort_key(b.artist), b.year.unwrap_or(u32::MAX), sort_key(b.name))));
        out
    }

    /// Songs whose title, artist or album holds `query` (any case).
    pub fn search(&self, query: &str) -> Vec<&Song> {
        let q = query.to_lowercase();
        self.playable().filter(|s| [s.title(), s.listed_artist(), s.album()].iter().any(|t| t.to_lowercase().contains(&q))).collect()
    }

    /// Read the index at `path` (a missing file is an empty index).
    pub fn load(path: &Path) -> std::io::Result<Index> {
        let file = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(MAX_INDEX_BYTES).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        let mut ix = Index::default();
        for line in text.lines().take(MAX_SONGS) {
            if let Ok(s) = serde_json::from_str::<Song>(line) {
                if s.path.len() <= MAX_PATH && s.tags.bounded() && s.refused.as_ref().is_none_or(|r| r.len() <= MAX_VALUE) {
                    ix.songs.insert(s.path.clone(), s);
                }
            }
        }
        Ok(ix)
    }

    /// Write the index to `path`, whole, by a new file (0600) renamed over it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = path.with_extension("new");
        let _ = fs::remove_file(&tmp);
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let mut buf = Vec::new();
        for s in self.songs.values() {
            serde_json::to_writer(&mut buf, s).map_err(std::io::Error::other)?;
            buf.push(b'\n');
        }
        f.write_all(&buf)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str, ino: u64) -> Found {
        Found { path: path.into(), id: Identity { dev: 1, ino, birth: 2 }, size: 10, mtime: 3 }
    }

    fn tags(title: &str, artist: &str, album: &str, track: u32, year: u32) -> Tags {
        Tags { title: Some(title.into()), artist: Some(artist.into()), album: Some(album.into()), track: Some(track), year: Some(year), ..Tags::default() }
    }

    fn library() -> Index {
        let mut ix = Index::default();
        ix.put(&found("b/2.flac", 1), tags("Second", "The Band", "Later", 2, 2001), None);
        ix.put(&found("b/1.flac", 2), tags("First", "The Band", "Later", 1, 2001), None);
        ix.put(&found("b/old.mp3", 3), tags("Old", "The Band", "Earlier", 1, 1999), None);
        ix.put(&found("a/x.mp3", 4), Tags { album_artist: Some("Various".into()), ..tags("Mix", "Someone", "Mix Tape", 1, 2010) }, None);
        ix.put(&found("loose/untagged song.wav", 5), Tags::default(), None);
        ix.put(&found("bad.mp3", 6), Tags::default(), Some("not a song".into()));
        ix
    }

    #[test]
    fn artists_albums_and_songs_in_a_reader_s_order() {
        let ix = library();
        assert_eq!(ix.artists(), ["The Band", UNKNOWN_ARTIST, "Various"]);
        let band = ix.albums(Some("The Band"));
        assert_eq!(band.iter().map(|a| (a.name, a.year)).collect::<Vec<_>>(), [("Earlier", Some(1999)), ("Later", Some(2001))]);
        assert_eq!(band[1].songs.iter().map(|s| s.title()).collect::<Vec<_>>(), ["First", "Second"]);
        let all = ix.albums(None);
        assert_eq!(all.len(), 4, "the refused song is in no album");
        let loose = all.iter().find(|a| a.artist == UNKNOWN_ARTIST).unwrap();
        assert_eq!((loose.name, loose.songs[0].title()), (UNKNOWN_ALBUM, "untagged song"));
        assert_eq!(ix.search("SECOND").len(), 1);
        assert_eq!(ix.search("various").len(), 1);
        assert!(ix.search("not a song").is_empty());
    }

    #[test]
    fn hostile_lines_between_good_ones_cost_only_themselves() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index");
        let ix = library();
        ix.save(&p).unwrap();
        let good: Vec<String> = fs::read_to_string(&p).unwrap().lines().map(String::from).collect();
        let mut bad = ix.songs["b/1.flac"].clone();
        bad.path = "control.flac".into();
        bad.tags.artist = Some("x\u{9b}31m".into());
        let control = serde_json::to_string(&bad).unwrap();
        bad.path = "long.flac".into();
        bad.tags.artist = None;
        bad.tags.album = Some("y".repeat(MAX_VALUE * 4));
        let long = serde_json::to_string(&bad).unwrap();
        let mut long_path = ix.songs["b/1.flac"].clone();
        long_path.path = "p/".repeat(MAX_PATH);
        let long_path = serde_json::to_string(&long_path).unwrap();
        let missing = r#"{"path":"fields.flac"}"#.to_string();
        let wrong = r#"{"path":"wrong.flac","id":"x","size":-1}"#.to_string();
        let mut lines = Vec::new();
        for (i, g) in good.iter().enumerate() {
            lines.push(g.clone());
            lines.push([&control, &long, &long_path, &missing, &wrong, &"\u{0}".to_string()][i % 6].clone());
        }
        fs::write(&p, lines.join("\n")).unwrap();
        let got = Index::load(&p).unwrap();
        assert_eq!(got, ix, "every good line kept, every hostile one dropped");
    }

    #[test]
    fn the_index_keeps_only_what_music_wrote() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index");
        let ix = library();
        ix.save(&p).unwrap();
        assert_eq!(Index::load(&p).unwrap(), ix);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        // A line with a control in a tag, or past the bounds, is dropped.
        let mut text = fs::read_to_string(&p).unwrap();
        let mut bad = ix.songs["b/1.flac"].clone();
        bad.path = "evil.flac".into();
        bad.tags.title = Some("a\u{1b}]52;c;x\u{7}".into());
        text.push_str(&serde_json::to_string(&bad).unwrap());
        text.push('\n');
        bad.path = "long.flac".into();
        bad.tags.title = Some("x".repeat(MAX_VALUE + 1));
        text.push_str(&serde_json::to_string(&bad).unwrap());
        text.push_str("\nnot json\n");
        fs::write(&p, text).unwrap();
        assert_eq!(Index::load(&p).unwrap(), ix);
        assert_eq!(Index::load(&t.path().join("none")).unwrap(), Index::default());
        // Spaces and combining marks are a tag's own: they round-trip.
        let mut ix = Index::default();
        ix.put(&found("s.flac", 9), Tags { title: Some(" Intro  ".into()), artist: Some("Bjo\u{308}rk".into()), ..Tags::default() }, None);
        ix.save(&p).unwrap();
        assert_eq!(Index::load(&p).unwrap(), ix);
    }

    #[test]
    fn a_walk_finds_the_kinds_played_and_the_index_follows_it() {
        let t = tempfile::tempdir().unwrap();
        for n in ["a.flac", "b.MP3", "c.m4a", "d.ogg", "e.jpg"] {
            fs::write(t.path().join(n), n).unwrap();
        }
        let root = std::fs::File::open(t.path()).unwrap();
        let w = walk(&root);
        assert_eq!(w.found.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a.flac", "b.MP3", "d.ogg"], "no M4A in v1");
        let mut ix = Index::default();
        let mut to_read = ix.reconcile(&w);
        to_read.sort();
        assert_eq!(to_read, ["a.flac", "b.MP3", "d.ogg"]);
        for f in &w.found {
            ix.put(f, Tags::default(), None);
        }
        assert!(ix.reconcile(&w).is_empty());
        fs::remove_file(t.path().join("a.flac")).unwrap();
        assert!(ix.reconcile(&walk(&root)).is_empty() && !ix.songs.contains_key("a.flac"));
    }
}
