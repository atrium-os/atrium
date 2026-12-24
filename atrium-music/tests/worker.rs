//! The worker run for real: tags (with a cover), playback through the
//! ring, a start part-way in, refusals, and a worker that breaks off.

use std::fs::File;
use std::path::{Path, PathBuf};

use atrium_music::worker::{self, Failed, Playing};

fn exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_atrium-music-worker"))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Every frame the worker plays, read from the ring as the app would.
fn played(p: &mut Playing) -> Vec<f32> {
    let mut out = Vec::new();
    let mut buf = vec![0f32; 1024 * p.channels as usize];
    let start = std::time::Instant::now();
    while !p.finished() {
        assert!(start.elapsed().as_secs() < 30, "played too long");
        p.poll().unwrap();
        let n = p.ring.read(&mut buf).unwrap();
        out.extend_from_slice(&buf[..n * p.channels as usize]);
        if n == 0 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    out
}

fn decoded(name: &str) -> Vec<f32> {
    let mut s = atrium_music_decode::Song::open(Box::new(File::open(fixture(name)).unwrap())).unwrap();
    let mut out = Vec::new();
    let mut buf = vec![0f32; 4096];
    loop {
        match s.read(&mut buf).unwrap() {
            0 => return out,
            n => out.extend_from_slice(&buf[..n]),
        }
    }
}

#[test]
fn tags_come_back_with_the_measured_length_and_the_cover() {
    let (t, cover) = worker::tags(exe(), &File::open(fixture("tagged.mp3")).unwrap()).unwrap();
    assert_eq!(t.title.as_deref(), Some("A Sine"));
    assert_eq!(t.artist.as_deref(), Some("The Testers"));
    assert_eq!(t.album.as_deref(), Some("Tones"));
    assert_eq!((t.track, t.year), (Some(3), Some(2026)));
    let ms = t.millis.unwrap();
    assert!((240..=300).contains(&ms), "{ms} ms");
    let cover = cover.unwrap();
    assert!(t.cover && cover.starts_with(b"\x89PNG"), "{:?}", &cover[..8.min(cover.len())]);
    for name in ["sine.wav", "sine.opus"] {
        let (t, cover) = worker::tags(exe(), &File::open(fixture(name)).unwrap()).unwrap();
        assert_eq!((t.title, t.millis, cover), (None, Some(250), None), "{name}");
    }
}

#[test]
fn a_song_plays_through_the_ring_whole_and_from_part_way() {
    let want = decoded("sine.wav");
    let mut p = Playing::start(exe(), &File::open(fixture("sine.wav")).unwrap(), 0).unwrap();
    assert_eq!((p.rate, p.channels), (44_100, 2));
    let got = played(&mut p);
    assert_eq!(got, want);
    assert_eq!(p.ended, Some(want.len() as u64 / 2));
    let mut p = Playing::start(exe(), &File::open(fixture("sine.wav")).unwrap(), 5000).unwrap();
    assert_eq!(played(&mut p), want[5000 * 2..]);
    for name in ["tagged.mp3", "sine.opus"] {
        let mut p = Playing::start(exe(), &File::open(fixture(name)).unwrap(), 0).unwrap();
        assert_eq!(played(&mut p), decoded(name), "{name}");
    }
}

#[test]
fn what_is_not_a_song_is_refused_in_words() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.mp3");
    std::fs::write(&junk, vec![0x42u8; 50_000]).unwrap();
    for r in [worker::tags(exe(), &File::open(&junk).unwrap()).map(|_| ()), Playing::start(exe(), &File::open(&junk).unwrap(), 0).map(|_| ())] {
        assert!(matches!(&r, Err(Failed::Refused(w)) if !w.is_empty()), "{r:?}");
    }
}

#[test]
fn a_worker_that_breaks_off_or_talks_nonsense_is_a_broken_job() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    for (name, said, body) in [("quits", "the worker stopped", "exit 0"), ("babbles", "the worker said something else", "exec python3 -c 'import os,sys,time; os.write(int(sys.argv[1]), bytes([4,0,0,0,0,0,0,0,255,255,255,255])); time.sleep(1)' \"$2\"")] {
        let fake = dir.path().join(name);
        std::fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let song = File::open(fixture("sine.wav")).unwrap();
        assert_eq!(worker::tags(&fake, &song).map(|_| ()), Err(Failed::Broke(said)), "{name}");
        assert_eq!(Playing::start(&fake, &song, 0).map(|_| ()), Err(Failed::Broke(said)), "{name}");
    }
}

struct Sink { rate: u32, channels: u16, got: Vec<f32> }

impl atrium_music::play::Out for Sink {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.channels }
    fn writable(&self) -> u64 { 4096 }
    fn write(&mut self, pcm: &[f32]) -> u64 { self.got.extend_from_slice(pcm); (pcm.len() / self.channels as usize) as u64 }
    fn drained(&self) -> bool { true }
}

#[test]
fn the_deck_plays_two_songs_through_real_workers_back_to_back() {
    use atrium_music::play::{Deck, Happened};
    let mut deck: Deck<Sink, Playing> = Deck::new(vec![fixture("sine.wav"), fixture("sine.wav")], 0);
    let mut said = Vec::new();
    let start = std::time::Instant::now();
    let mut got = Vec::new();
    while said.last() != Some(&Happened::End) {
        assert!(start.elapsed().as_secs() < 30);
        let h = deck.pump(&mut |p| Playing::start(exe(), &File::open(p).map_err(|_| Failed::Broke("open"))?, 0), &mut |rate, channels| Ok(Sink { rate, channels, got: Vec::new() }));
        said.extend(h);
        std::thread::sleep(std::time::Duration::from_millis(1));
        got = deck_out(&mut deck, got);
    }
    let one = decoded("sine.wav");
    assert_eq!(got.len(), one.len() * 2);
    assert_eq!(got[..one.len()], one[..]);
    assert_eq!(got[one.len()..], one[..]);
    assert_eq!(said, [Happened::Started(0), Happened::Started(1), Happened::End]);
}

fn deck_out(deck: &mut atrium_music::play::Deck<Sink, Playing>, mut got: Vec<f32>) -> Vec<f32> {
    if let Some(s) = deck.out_mut() {
        got.append(&mut s.got);
    }
    got
}
