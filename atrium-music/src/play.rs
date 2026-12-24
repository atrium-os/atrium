//! Playing the queue (music.md §3): songs from their workers' rings into
//! one Lyra stream of role Music, the next song's worker started while the
//! last of this one plays, so songs of the same format follow with no gap.
//!
//! [`Deck`] is generic over where the sound goes ([`Out`]) and how a song
//! is opened, so the gapless hand-over is tested on the host.

use std::io;
use std::path::PathBuf;

use lyra_protocol::client::{Client, Stream};
use lyra_protocol::wire::{Role, StreamParams};

use crate::worker::{Failed, Playing};

/// The most songs in the queue.
pub const MAX_QUEUE: usize = 10_000;
/// The most songs one `pump` skips over because they wouldn't open.
pub const MAX_SKIPS: usize = 8;
/// Where choragusd listens inside an app's jail (lyra-v1.md §5).
pub const AUDIO_SOCKET: &str = "/atrium/sockets/audio/audio.sock";
const BUFFER_MS: u32 = 200;
const PIECE: usize = 4096;
/// The longest wait for a stream to play out before the next one opens.
pub const DRAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A song's sound as it comes.
pub trait Pcm {
    fn rate(&self) -> u32;
    fn channels(&self) -> u16;
    /// Up to `out.len()` samples (whole frames); 0 when none are ready.
    fn read(&mut self, out: &mut [f32]) -> Result<usize, Failed>;
    /// The worker has put all of the song in its ring.
    fn ended(&self) -> bool;
    /// And all of it has been read.
    fn finished(&self) -> bool;
}

impl Pcm for Playing {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.channels }
    fn read(&mut self, out: &mut [f32]) -> Result<usize, Failed> {
        self.poll()?;
        let n = self.ring.read(out).map_err(|_| Failed::Broke("the worker broke its ring"))?;
        Ok(n * self.channels as usize)
    }
    fn ended(&self) -> bool { self.ended.is_some() }
    fn finished(&self) -> bool { Playing::finished(self) }
}

/// Where the sound goes.
pub trait Out {
    fn rate(&self) -> u32;
    fn channels(&self) -> u16;
    /// Frames of room.
    fn writable(&self) -> u64;
    /// Interleaved samples; frames taken.
    fn write(&mut self, pcm: &[f32]) -> u64;
    /// Everything written has been played out.
    fn drained(&self) -> bool;
    /// Drop what is written and not yet heard (a jump to another song).
    fn flush(&mut self) {}
}

/// A Lyra stream of role Music.
pub struct Lyra {
    client: Client,
    stream: Stream,
    started: bool,
    /// The ring's room when empty.
    empty: u64,
}

impl Lyra {
    pub fn open(socket: &str, rate: u32, channels: u16) -> io::Result<Lyra> {
        let mut client = Client::connect(socket, None)?;
        let stream = client.open(StreamParams { role: Role::Music, rate, channels: channels as u8, buffer_ms: BUFFER_MS, label: "Music".into() })?;
        let empty = stream.writable();
        Ok(Lyra { client, stream, started: false, empty })
    }

    pub fn pause(&mut self) -> io::Result<()> {
        self.started = false;
        self.client.pause(&self.stream)
    }
}

impl Out for Lyra {
    fn rate(&self) -> u32 { self.stream.rate }
    fn channels(&self) -> u16 { self.stream.channels as u16 }
    fn writable(&self) -> u64 { self.stream.writable() }
    fn write(&mut self, pcm: &[f32]) -> u64 {
        let n = self.stream.write(pcm);
        if n > 0 && !self.started && self.client.start(&self.stream).is_ok() {
            self.started = true;
        }
        n
    }
    fn drained(&self) -> bool { self.stream.writable() >= self.empty }
    fn flush(&mut self) { let _ = self.client.flush(&self.stream); }
}

/// What a `pump` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Happened {
    /// The song at this place in the queue began to be heard.
    Started(usize),
    /// The song at this place wouldn't play, and why.
    Refused(usize, String),
    /// The queue ran out.
    End,
}

/// The queue and what is playing from it.
pub struct Deck<O, P> {
    queue: Vec<PathBuf>,
    /// The song playing (or to play).
    at: usize,
    now: Option<P>,
    /// The next song, opened while the last of this one plays.
    next: Option<P>,
    out: Option<O>,
    /// The place looked ahead to (once per song).
    looked: Option<usize>,
    /// Since when a new format has waited for the old stream to play out.
    waiting: Option<std::time::Instant>,
    buf: Vec<f32>,
}

impl<O: Out, P: Pcm> Deck<O, P> {
    /// A queue of at most [`MAX_QUEUE`] songs (the rest are left off).
    pub fn new(mut queue: Vec<PathBuf>, at: usize) -> Deck<O, P> {
        queue.truncate(MAX_QUEUE);
        Deck { at: at.min(queue.len()), queue, now: None, next: None, out: None, looked: None, waiting: None, buf: vec![0f32; PIECE * 8] }
    }

    pub fn at(&self) -> usize { self.at }

    pub fn len(&self) -> usize { self.queue.len() }
    pub fn is_empty(&self) -> bool { self.queue.is_empty() }
    /// The song at `at` in the queue.
    pub fn song(&self, at: usize) -> Option<&PathBuf> { self.queue.get(at) }

    /// Play `queue` from `at` now, cutting off what is playing.
    pub fn replace(&mut self, mut queue: Vec<PathBuf>, at: usize) {
        queue.truncate(MAX_QUEUE);
        self.queue = queue;
        self.jump(at);
    }

    /// Go to the song at `at` now (past the end: stop).
    pub fn jump(&mut self, at: usize) {
        self.at = at.min(self.queue.len());
        self.now = None;
        self.next = None;
        self.looked = None;
        if let Some(o) = self.out.as_mut() {
            o.flush();
        }
    }

    /// The stream, once one is open.
    pub fn out_mut(&mut self) -> Option<&mut O> { self.out.as_mut() }

    /// Move the sound on: open what is needed, and write what fits.
    /// `open(path)` starts a song's worker; `out(rate, channels)` opens the
    /// stream for a format.
    pub fn pump(&mut self, open: &mut dyn FnMut(&PathBuf) -> Result<P, Failed>, out: &mut dyn FnMut(u32, u16) -> io::Result<O>) -> Vec<Happened> {
        let mut said = Vec::new();
        let mut skips = 0;
        loop {
            if self.now.is_none() {
                if self.at >= self.queue.len() {
                    if !said.contains(&Happened::End) { said.push(Happened::End); }
                    return said;
                }
                match self.next.take().map(Ok).unwrap_or_else(|| open(&self.queue[self.at])) {
                    Ok(p) => {
                        self.now = Some(p);
                        said.push(Happened::Started(self.at));
                    }
                    Err(e) => {
                        said.push(Happened::Refused(self.at, e.to_string()));
                        self.at += 1;
                        skips += 1;
                        if skips >= MAX_SKIPS { return said; }
                        continue;
                    }
                }
            }
            let Some(p) = self.now.as_mut() else { return said };
            let (rate, ch) = (p.rate(), p.channels());
            if self.out.as_ref().is_none_or(|o| (o.rate(), o.channels()) != (rate, ch)) {
                // Another format: a new stream (the one gap there is), once
                // the last of the old one has been heard.
                // At most DRAIN_WAIT: a stream that never says so is let go.
                let since = *self.waiting.get_or_insert_with(std::time::Instant::now);
                if self.out.as_ref().is_some_and(|o| !o.drained()) && since.elapsed() < DRAIN_WAIT {
                    return said;
                }
                self.waiting = None;
                match out(rate, ch) {
                    Ok(o) => self.out = Some(o),
                    Err(e) => {
                        said.push(Happened::Refused(self.at, format!("no sound: {e}")));
                        return said;
                    }
                }
            }
            let Some(o) = self.out.as_mut() else { return said };
            let room = (o.writable() as usize).min(PIECE) * ch as usize;
            if room == 0 {
                return said;
            }
            let n = match p.read(&mut self.buf[..room]) {
                Ok(n) => n,
                Err(e) => {
                    said.push(Happened::Refused(self.at, e.to_string()));
                    self.now = None;
                    self.at += 1;
                    continue;
                }
            };
            if n > 0 {
                o.write(&self.buf[..n]);
            }
            if p.ended() && self.looked != Some(self.at + 1) && self.at + 1 < self.queue.len() {
                self.looked = Some(self.at + 1);
                // Opened now, it has its first sound ready when this one ends.
                // One that won't open is found again (and said) in its turn.
                if let Ok(n) = open(&self.queue[self.at + 1]) {
                    self.next = Some(n);
                }
            }
            if p.finished() {
                self.now = None;
                self.at += 1;
                continue;
            }
            if n == 0 {
                return said; // the worker has nothing yet
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A song of `frames` frames whose samples count up, `ready` frames at
    /// a time, as a worker would give them.
    struct Fake { rate: u32, left: u64, next: f32, ready: u64 }

    impl Pcm for Fake {
        fn rate(&self) -> u32 { self.rate }
        fn channels(&self) -> u16 { 1 }
        fn read(&mut self, out: &mut [f32]) -> Result<usize, Failed> {
            let n = (out.len() as u64).min(self.left).min(self.ready) as usize;
            for o in &mut out[..n] { *o = self.next; self.next += 1.0; }
            self.left -= n as u64;
            Ok(n)
        }
        fn ended(&self) -> bool { self.left <= self.ready }
        fn finished(&self) -> bool { self.left == 0 }
    }

    #[derive(Default)]
    struct Sink { rate: u32, got: Vec<f32>, room: u64 }

    impl Out for Sink {
        fn rate(&self) -> u32 { self.rate }
        fn channels(&self) -> u16 { 1 }
        fn writable(&self) -> u64 { self.room }
        fn write(&mut self, pcm: &[f32]) -> u64 {
            let n = (pcm.len() as u64).min(self.room);
            self.got.extend_from_slice(&pcm[..n as usize]);
            self.room -= n;
            n
        }
        fn drained(&self) -> bool { self.got.is_empty() && self.room != u64::MAX - 1 }
    }

    #[test]
    fn songs_of_one_format_follow_in_one_stream_with_nothing_between() {
        let q: Vec<PathBuf> = ["a", "b", "bad", "c48"].iter().map(PathBuf::from).collect();
        let mut deck: Deck<Sink, Fake> = Deck::new(q, 0);
        let mut opened = Vec::new();
        let mut streams = Vec::new();
        let mut all = Vec::new();
        let mut said = Vec::new();
        for _ in 0..1000 {
            let mut open = |p: &PathBuf| {
                opened.push(p.clone());
                match p.to_str() {
                    Some("bad") => Err(Failed::Refused("not a song".into())),
                    Some("c48") => Ok(Fake { rate: 48_000, left: 500, next: 0.0, ready: 300 }),
                    _ => Ok(Fake { rate: 44_100, left: 10_000, next: 0.0, ready: 300 }),
                }
            };
            let mut out = |rate, _| { streams.push(rate); Ok(Sink { rate, ..Default::default() }) };
            let h = deck.pump(&mut open, &mut out);
            if let Some(s) = deck.out.as_mut() {
                all.extend(s.got.drain(..).map(|v| (s.rate, v)));
                s.room = 700;
            }
            said.extend(h);
            if said.last() == Some(&Happened::End) { break; }
        }
        // One stream for a and b, a second for c's other rate.
        assert_eq!(streams, [44_100, 48_000]);
        // a then b back to back: 20 000 samples, b's first right after a's last.
        let first: Vec<f32> = all.iter().filter(|(r, _)| *r == 44_100).map(|(_, v)| *v).collect();
        assert_eq!(first.len(), 20_000);
        assert_eq!(&first[9_998..10_002], &[9_998.0, 9_999.0, 0.0, 1.0]);
        assert_eq!(all.iter().filter(|(r, _)| *r == 48_000).count(), 500);
        assert_eq!(said.iter().filter(|h| matches!(h, Happened::Started(_))).count(), 3);
        assert!(said.contains(&Happened::Refused(2, "not a song".into())));
        assert_eq!(said.last(), Some(&Happened::End));
        // b was opened before a finished (gapless), each song once, bad twice
        // at most (looked ahead to, then in its turn).
        assert_eq!(opened.iter().filter(|p| p.to_str() == Some("b")).count(), 1);
        assert!(opened.iter().filter(|p| p.to_str() == Some("bad")).count() <= 2);
    }

    #[test]
    fn a_stream_that_never_plays_out_is_let_go_after_the_wait() {
        let q: Vec<PathBuf> = ["a", "c48"].iter().map(PathBuf::from).collect();
        let mut deck: Deck<Sink, Fake> = Deck::new(q, 0);
        let mut rates = Vec::new();
        let start = std::time::Instant::now();
        while rates.len() < 2 {
            assert!(start.elapsed() < DRAIN_WAIT * 2, "never moved on");
            let mut open = |p: &PathBuf| Ok(Fake { rate: if p.to_str() == Some("c48") { 48_000 } else { 44_100 }, left: 100, next: 0.0, ready: 100 });
            // A sink that says it never drains (its room is the marker).
            deck.pump(&mut open, &mut |rate, _| { rates.push(rate); Ok(Sink { rate, room: u64::MAX - 1, ..Default::default() }) });
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(start.elapsed() >= DRAIN_WAIT);
        assert_eq!(rates, [44_100, 48_000]);
    }

    #[test]
    fn with_nothing_to_play_every_control_is_a_no_op() {
        let mut opened = 0;
        let mut streams = 0;
        // An empty queue, and one where every song is refused.
        for q in [Vec::new(), (0..3).map(|i| PathBuf::from(i.to_string())).collect::<Vec<_>>()] {
            let n = q.len();
            let mut deck: Deck<Sink, Fake> = Deck::new(q, 0);
            let mut said = Vec::new();
            // Play, Next, Next past the end, Previous, Previous at 0, play again:
            // as the window's loop does them.
            for step in [None, Some(1usize), Some(usize::MAX), Some(0), Some(0), None] {
                if let Some(at) = step {
                    deck.jump(at);
                }
                if let Some(o) = deck.out_mut() {
                    o.flush();
                }
                for _ in 0..3 {
                    said.extend(deck.pump(&mut |_| { opened += 1; Err(Failed::Refused("not a song".into())) }, &mut |r, _| { streams += 1; Ok(Sink { rate: r, ..Default::default() }) }));
                }
                assert!(deck.at() <= n);
                assert!(deck.out_mut().is_none(), "no stream for nothing");
            }
            assert!(said.contains(&Happened::End));
            assert!(!said.iter().any(|h| matches!(h, Happened::Started(_))));
            assert_eq!(said.iter().filter(|h| matches!(h, Happened::Refused(..))).count() > 0, n > 0);
        }
        assert_eq!(streams, 0);
        assert!(opened > 0);
    }

    #[test]
    fn the_queue_is_bounded_and_a_run_of_bad_songs_yields() {
        let q: Vec<PathBuf> = (0..MAX_QUEUE + 5).map(|i| PathBuf::from(i.to_string())).collect();
        let deck: Deck<Sink, Fake> = Deck::new(q, usize::MAX);
        assert_eq!(deck.at(), MAX_QUEUE);
        let q: Vec<PathBuf> = (0..20).map(|i| PathBuf::from(i.to_string())).collect();
        let mut deck: Deck<Sink, Fake> = Deck::new(q, 0);
        let h = deck.pump(&mut |_| Err(Failed::Broke("x")), &mut |r, _| Ok(Sink { rate: r, ..Default::default() }));
        assert_eq!(h.len(), MAX_SKIPS);
        assert_eq!(deck.at(), MAX_SKIPS);
    }
}
