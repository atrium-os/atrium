//! Music's worker (music.md §3, MU-M1), the app's side: one process per
//! job (a song's tags, or playing it), started with only the song's
//! descriptor and a socket. The worker reads hostile bytes and is presumed
//! compromised once it has: every answer is bounded here before it is
//! kept, and a worker that breaks the protocol, says too much or takes too
//! long is killed and the song refused. The next job gets a fresh one.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use atrium_player::ring::PcmRing;
use atrium_player::sys;
use serde::{Deserialize, Serialize};

use crate::library::Tags;

/// The most cover bytes taken (they go on to the image decoder).
pub const MAX_COVER: u32 = 16 << 20;
/// One cover piece per frame; frames are at most 1 MiB.
pub const COVER_PIECE: usize = 512 << 10;
/// The longest refusal reason kept.
pub const MAX_WHY: usize = 200;
/// How long a tags job may take, wall clock (its CPU limit is less).
pub const TAGS_WAIT: Duration = Duration::from_secs(90);
/// How long a play job may take to open its song.
pub const OPEN_WAIT: Duration = Duration::from_secs(10);
/// The ring holds this much sound: the worker is never further ahead (§5).
pub const AHEAD_SECONDS: u32 = 2;
pub const MAX_CHANNELS: u16 = 8;
pub const RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;
pub const MAX_SECONDS: u64 = 24 * 3600;

/// What the worker is started to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// Read the tags, and decode the whole song to measure it.
    Tags,
    /// Play from this frame.
    Play { from: u64 },
}

impl Job {
    pub fn args(&self) -> Vec<String> {
        match self {
            Job::Tags => vec!["tags".into()],
            Job::Play { from } => vec!["play".into(), from.to_string()],
        }
    }

    pub fn parse(args: &[String]) -> Option<Job> {
        match args {
            [t] if t == "tags" => Some(Job::Tags),
            [p, from] if p == "play" => from.parse().ok().map(|from| Job::Play { from }),
            _ => None,
        }
    }
}

/// The worker to the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromWorker {
    /// A tags job's answer; `cover` bytes follow in [`FromWorker::Cover`] pieces.
    Tags {
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        album_artist: Option<String>,
        track: Option<u32>,
        disc: Option<u32>,
        year: Option<u32>,
        frames: u64,
        rate: u32,
        cover: u32,
    },
    Cover(Vec<u8>),
    /// A play job opened its song; the app answers with the ring.
    Opened { rate: u32, channels: u16 },
    /// All of the song is in the ring.
    Ended { frames: u64 },
    Refused { why: String },
}

/// The app to the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToWorker {
    /// The PCM ring (its descriptor rides with this), `capacity` frames.
    Ring { capacity: u32 },
}

pub fn encode<T: Serialize>(m: &T) -> Vec<u8> {
    postcard::to_stdvec(m).unwrap_or_default()
}

/// Why a job gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failed {
    /// The worker refused the song, saying why (shown as given, bounded).
    Refused(String),
    /// The worker broke off, broke the protocol or took too long.
    Broke(&'static str),
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failed::Refused(w) => f.write_str(w),
            Failed::Broke(w) => f.write_str(w),
        }
    }
}

/// A running worker; killed when dropped.
pub struct Worker {
    child: Child,
    sock: UnixStream,
}

impl Drop for Worker {
    fn drop(&mut self) {
        sys::kill(self.child.id());
        let _ = self.child.wait();
    }
}

impl Worker {
    /// Start `exe` for `job` on `song`. The worker inherits only the song
    /// and its end of the socket (by the numbers on its command line).
    pub fn start(exe: &Path, job: Job, song: &File) -> io::Result<Worker> {
        let (ours, theirs) = UnixStream::pair()?;
        let song = sys::restricted(&OwnedFd::from(song.try_clone()?), sys::Rights::Input)?;
        let mut cmd = Command::new(exe);
        cmd.arg(song.as_raw_fd().to_string()).arg(theirs.as_raw_fd().to_string()).args(job.args());
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).env_clear();
        sys::pass_fd(&mut cmd, song.as_raw_fd());
        sys::pass_fd(&mut cmd, theirs.as_raw_fd());
        let child = cmd.spawn()?;
        Ok(Worker { child, sock: ours })
    }

    /// The next answer, by `deadline`.
    fn answer(&self, deadline: Instant) -> Result<(FromWorker, Vec<OwnedFd>), Failed> {
        let left = deadline.saturating_duration_since(Instant::now());
        if !sys::readable(&self.sock, left.as_millis().min(i32::MAX as u128) as i32) {
            return Err(Failed::Broke(SLOW));
        }
        let Ok(Some((bytes, fds))) = sys::recv_frame(&self.sock) else {
            return Err(Failed::Broke("the worker stopped"));
        };
        let m: FromWorker = postcard::from_bytes(&bytes).map_err(|_| Failed::Broke("the worker said something else"))?;
        if let FromWorker::Refused { why } = m {
            return Err(Failed::Refused(atrium_shown::shown_within(&why, MAX_WHY).to_string()));
        }
        Ok((m, fds))
    }
}

/// What a tags job that took too long twice is kept as.
pub const TOO_SLOW: &str = "took too long to read";

/// A tags job: the song's tags (its length counted, not claimed) and its
/// cover's bytes. One that takes too long gets one more fresh worker, then
/// is refused for good as [`TOO_SLOW`], so a bad file costs this once.
pub fn tags(exe: &Path, song: &File) -> Result<(Tags, Option<Vec<u8>>), Failed> {
    match tags_once(exe, song) {
        Err(Failed::Broke(SLOW)) => match tags_once(exe, song) {
            Err(Failed::Broke(SLOW)) => Err(Failed::Refused(TOO_SLOW.into())),
            r => r,
        },
        r => r,
    }
}

const SLOW: &str = "the worker took too long";

fn tags_once(exe: &Path, song: &File) -> Result<(Tags, Option<Vec<u8>>), Failed> {
    let w = Worker::start(exe, Job::Tags, song).map_err(|_| Failed::Broke("no worker"))?;
    let deadline = Instant::now() + TAGS_WAIT;
    let (FromWorker::Tags { title, artist, album, album_artist, track, disc, year, frames, rate, cover }, fds) = w.answer(deadline)? else {
        return Err(Failed::Broke("the worker said something else"));
    };
    if !fds.is_empty() || cover > MAX_COVER || !RATES.contains(&rate) || frames > MAX_SECONDS * rate as u64 {
        return Err(Failed::Broke("the worker said something else"));
    }
    let tags = Tags { title, artist, album, album_artist, track, disc, year, cover: cover > 0, millis: Some(frames * 1000 / rate as u64) };
    if !tags.bounded() {
        return Err(Failed::Broke("the worker said something else"));
    }
    let mut bytes = Vec::new();
    while bytes.len() < cover as usize {
        let (FromWorker::Cover(piece), fds) = w.answer(deadline)? else {
            return Err(Failed::Broke("the worker said something else"));
        };
        if !fds.is_empty() || piece.is_empty() || piece.len() > COVER_PIECE || bytes.len() + piece.len() > cover as usize {
            return Err(Failed::Broke("the worker said something else"));
        }
        bytes.extend_from_slice(&piece);
    }
    Ok((tags, (cover > 0).then_some(bytes)))
}

/// A song playing: its worker fills `ring`.
pub struct Playing {
    worker: Worker,
    pub ring: PcmRing,
    pub rate: u32,
    pub channels: u16,
    /// Frames in the whole song, once the worker has said it ended.
    pub ended: Option<u64>,
}

impl Playing {
    /// Start playing `song` from frame `from`.
    pub fn start(exe: &Path, song: &File, from: u64) -> Result<Playing, Failed> {
        let worker = Worker::start(exe, Job::Play { from }, song).map_err(|_| Failed::Broke("no worker"))?;
        let (FromWorker::Opened { rate, channels }, fds) = worker.answer(Instant::now() + OPEN_WAIT)? else {
            return Err(Failed::Broke("the worker said something else"));
        };
        if !fds.is_empty() || !RATES.contains(&rate) || channels == 0 || channels > MAX_CHANNELS {
            return Err(Failed::Broke("the worker said something else"));
        }
        let capacity = rate * AHEAD_SECONDS;
        let (ring, fd) = PcmRing::create(capacity, channels).map_err(|_| Failed::Broke("no ring"))?;
        let fd = sys::restricted(&fd, sys::Rights::Shm).map_err(|_| Failed::Broke("no ring"))?;
        sys::send_frame(&worker.sock, &encode(&ToWorker::Ring { capacity }), &[fd.as_raw_fd()]).map_err(|_| Failed::Broke("the worker stopped"))?;
        Ok(Playing { worker, ring, rate, channels, ended: None })
    }

    /// Look for the worker's last word without waiting: `Ok` while it
    /// plays or once it has ended; an error once it refused or broke.
    pub fn poll(&mut self) -> Result<(), Failed> {
        if self.ended.is_some() || !sys::readable(&self.worker.sock, 0) {
            return Ok(());
        }
        match self.worker.answer(Instant::now())? {
            (FromWorker::Ended { frames }, fds) if fds.is_empty() && frames <= MAX_SECONDS * self.rate as u64 && frames == self.ring.write_pos() => {
                self.ended = Some(frames);
                Ok(())
            }
            _ => Err(Failed::Broke("the worker said something else")),
        }
    }

    /// Whether everything the song had has been read from the ring.
    pub fn finished(&self) -> bool {
        self.ended.is_some_and(|n| self.ring.read_pos() >= n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_go_through_their_arguments_and_nothing_else_parses() {
        for j in [Job::Tags, Job::Play { from: 0 }, Job::Play { from: u64::MAX }] {
            assert_eq!(Job::parse(&j.args()), Some(j));
        }
        for bad in [vec![], vec!["play".to_string()], vec!["play".into(), "-1".into()], vec!["tags".into(), "x".into()], vec!["rm".into()]] {
            assert_eq!(Job::parse(&bad), None);
        }
    }
}
