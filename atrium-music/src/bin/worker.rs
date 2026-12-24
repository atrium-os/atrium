//! atrium-music-worker (music.md §3, MU-M1): one job on one song, then exit.
//!
//! `atrium-music-worker <song fd> <socket fd> tags | play <from frame>`.
//! Before reading a byte of the song it closes every other descriptor,
//! caps its memory, descriptors, processes and CPU time, and enters
//! Capsicum capability mode. Everything it reads is hostile.
#![deny(unsafe_code)]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

use atrium_music::worker::{encode, FromWorker, Job, ToWorker, COVER_PIECE, MAX_COVER, MAX_WHY};
use atrium_music_decode::{Error, Song};
use atrium_player::ring::PcmRing;
use atrium_player::sys;

/// Address space for a job: the 17 MiB tag head, a decoder, the ring.
const MEMORY: u64 = 512 << 20;
/// CPU seconds: a tags job counts frames, it doesn't decode (but a FLAC
/// with no length in its STREAMINFO is decoded to measure it).
const TAGS_CPU: u64 = 60;
const PLAY_CPU: u64 = 4 * 3600;
const PIECE: usize = 4096;
/// How long to wait for the ring after `Opened`.
const RING_WAIT_MS: i32 = 10_000;

fn main() {
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(()) => 1,
    })
}

fn say(sock: &UnixStream, m: &FromWorker) -> Result<(), ()> {
    sys::send_frame(sock, &encode(m), &[]).map_err(|_| ())
}

fn refuse(sock: &UnixStream, e: Error) -> Result<(), ()> {
    let why = e.to_string();
    let why = atrium_shown::shown_within(&why, MAX_WHY).to_string();
    let _ = say(sock, &FromWorker::Refused { why });
    Err(())
}

fn run() -> Result<(), ()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(song), Some(sock)) = (args.first().and_then(|a| a.parse::<RawFd>().ok()), args.get(1).and_then(|a| a.parse::<RawFd>().ok())) else {
        return Err(());
    };
    let Some(job) = Job::parse(&args[2..]) else { return Err(()) };
    if song < 3 || sock < 3 || song == sock {
        return Err(());
    }
    keep_only(song, sock)?;
    is_kind(song, false)?;
    is_kind(sock, true)?;
    let nofile = song.max(sock) as u64 + 3; // and the ring's, later
    limit(libc::RLIMIT_NOFILE, nofile)?;
    limit(libc::RLIMIT_CPU, if job == Job::Tags { TAGS_CPU } else { PLAY_CPU })?;
    sys::limit_resources(MEMORY).map_err(|_| ())?;
    sys::enter_sandbox().map_err(|_| ())?;
    // SAFETY: both numbers were passed for this process to own (Worker::start),
    // checked distinct and above stdio; nothing else here holds them.
    #[allow(unsafe_code)]
    let (song, sock) = unsafe { (File::from(OwnedFd::from_raw_fd(song)), UnixStream::from(OwnedFd::from_raw_fd(sock))) };
    match job {
        Job::Tags => tags(song, &sock),
        Job::Play { from } => play(song, &sock, from),
    }
}

/// Whether `fd` is a regular file, or a socket.
fn is_kind(fd: RawFd, socket: bool) -> Result<(), ()> {
    // SAFETY: an all-zero stat is valid; fstat only writes into it.
    #[allow(unsafe_code)]
    let st = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(fd, &mut st) == 0).then_some(st)
    };
    let want = if socket { libc::S_IFSOCK } else { libc::S_IFREG };
    st.filter(|st| st.st_mode & libc::S_IFMT == want).map(|_| ()).ok_or(())
}

/// Close every descriptor but stdio, `a` and `b`.
fn keep_only(a: RawFd, b: RawFd) -> Result<(), ()> {
    let (lo, hi) = (a.min(b) as u32, a.max(b) as u32);
    for (from, to) in [(3, lo.wrapping_sub(1)), (lo + 1, hi - 1), (hi + 1, u32::MAX)] {
        if from > to {
            continue;
        }
        #[cfg(target_os = "freebsd")]
        // SAFETY: plain syscall; closes only descriptors this process doesn't use.
        #[allow(unsafe_code)]
        let r = unsafe { libc::close_range(from, to, 0) };
        #[cfg(target_os = "linux")]
        // SAFETY: plain syscall, as above.
        #[allow(unsafe_code)]
        let r = unsafe { libc::syscall(libc::SYS_close_range, from, to, 0) } as i32;
        if r != 0 {
            return Err(());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
type Resource = libc::__rlimit_resource_t;
#[cfg(not(target_os = "linux"))]
type Resource = libc::c_int;

fn limit(what: Resource, n: u64) -> Result<(), ()> {
    let r = libc::rlimit { rlim_cur: n as _, rlim_max: n as _ };
    // SAFETY: plain syscall on our own limits.
    #[allow(unsafe_code)]
    let ok = unsafe { libc::setrlimit(what, &r) } == 0;
    ok.then_some(()).ok_or(())
}

fn tags(mut song: File, sock: &UnixStream) -> Result<(), ()> {
    let len = song.metadata().map_err(|_| ())?.len();
    let mut head = Vec::new();
    (&mut song).take(atrium_music_tags::MAX_HEAD as u64).read_to_end(&mut head).map_err(|_| ())?;
    let mut tail = Vec::new();
    if len >= 128 {
        song.seek(SeekFrom::Start(len - 128)).map_err(|_| ())?;
        (&mut song).take(128).read_to_end(&mut tail).map_err(|_| ())?;
    }
    song.seek(SeekFrom::Start(0)).map_err(|_| ())?;
    let t = atrium_music_tags::read(&head, &tail);
    drop(head);
    let l = match atrium_music_decode::length(Box::new(song)) {
        Ok(l) => l,
        Err(e) => return refuse(sock, e),
    };
    let cover = t.cover.filter(|c| !c.is_empty() && c.len() <= MAX_COVER as usize).unwrap_or_default();
    say(sock, &FromWorker::Tags {
        title: t.title,
        artist: t.artist,
        album: t.album,
        album_artist: t.album_artist,
        track: t.track,
        disc: t.disc,
        year: t.year,
        frames: l.frames,
        rate: l.rate,
        cover: cover.len() as u32,
    })?;
    for piece in cover.chunks(COVER_PIECE) {
        say(sock, &FromWorker::Cover(piece.to_vec()))?;
    }
    Ok(())
}

fn play(song: File, sock: &UnixStream, from: u64) -> Result<(), ()> {
    let mut s = match Song::open(Box::new(song)) {
        Ok(s) => s,
        Err(e) => return refuse(sock, e),
    };
    let f = s.format();
    let ch = f.channels as usize;
    say(sock, &FromWorker::Opened { rate: f.rate, channels: f.channels })?;
    if !sys::readable(sock, RING_WAIT_MS) {
        return Err(());
    }
    let Ok(Some((bytes, mut fds))) = sys::recv_frame(sock) else { return Err(()) };
    let Ok(ToWorker::Ring { capacity }) = postcard::from_bytes(&bytes) else { return Err(()) };
    let (Some(fd), true) = (fds.pop(), fds.is_empty()) else { return Err(()) };
    if capacity == 0 || capacity > f.rate.saturating_mul(4) {
        return Err(());
    }
    let mut ring = PcmRing::open(&fd, capacity, f.channels).map_err(|_| ())?;
    let mut buf = vec![0f32; PIECE * ch];
    // Frames before `from` are decoded and dropped (they count toward 24 hours).
    while s.frames() < from {
        let want = ((from - s.frames()) as usize).min(PIECE) * ch;
        match s.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return refuse(sock, e),
        }
    }
    loop {
        let n = match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return refuse(sock, e),
        };
        let mut at = 0;
        while at < n {
            at += ring.write(&buf[at..n]) * ch;
            if at < n && sys::readable(sock, 10) {
                return Ok(()); // the app hung up (or spoke out of turn): stop
            }
        }
    }
    say(sock, &FromWorker::Ended { frames: ring.write_pos() })?;
    // Stay until the app hangs up, so the ring outlives the last frame read.
    while !sys::readable(sock, 60_000) {}
    Ok(())
}
