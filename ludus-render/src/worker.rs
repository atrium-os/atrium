//! The long-lived scene worker: one owner's private channel, served for as
//! long as the owner stays, drawing with the real-time renderer. It speaks
//! the records of the `fresco-3d` scene contract. What an owner can make it
//! hold is bounded by the grant; nothing else about a connection is counted.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use aqueduct::{envelope, flag, Header};
use fresco_3d::{Assets, Hit, Session, ACCEPT, DATA, FRAME, HELLO, INPUT, LIMITS, MAX_RECORD, PICK, QUIT, ROWS};
use fresco_protocol::{control, SceneNodeClearPayload, CLASS_DISPLAY};

use crate::device::{Device, Error};
use crate::input::Queue;
use crate::{Frame, Renderer};

/// Ask for this worker's counts: frames presented, the version of the last
/// one, the bytes sent to the device so far, and what the last frame's
/// picture lacks (lights past a cell's most, blended objects past a
/// scene's), as five `u64`s.
pub const STATS: u16 = 8;

/// Ask how long this worker's recent frames took: the count measured, then
/// the median, 95th and 99th percentile and the longest, in microseconds,
/// as five `u64`s. Three such groups follow each other: the whole frame,
/// the drawing alone, and the handing over to whoever shows it.
pub const TIMES: u16 = 9;

/// Draw the newest accepted version now, if it was not drawn, and only
/// then answer: the version last shown, a `u64`. Until the answer an owner
/// need not start what is to be seen from its first frame on. A version the
/// renderer refuses leaves the one before it on show, and the answer says so.
pub const SETTLE: u16 = 11;

/// How many of the latest frames the worker keeps times for.
pub const TIMED_FRAMES: usize = 4096;

/// The time each of the latest frames took, oldest dropped first.
#[derive(Default)]
pub struct Times {
    micros: Vec<u32>,
    next: usize,
}

impl Times {
    pub fn note(&mut self, took: Duration) {
        let micros = u32::try_from(took.as_micros()).unwrap_or(u32::MAX);
        if self.micros.len() < TIMED_FRAMES {
            self.micros.push(micros);
        } else if let Some(slot) = self.micros.get_mut(self.next) {
            *slot = micros;
        }
        self.next = (self.next + 1) % TIMED_FRAMES;
    }

    /// Count, median, 95th, 99th percentile and longest. A percentile is
    /// the smallest kept time that at least that share of frames met.
    pub fn summary(&self) -> [u64; 5] {
        let mut sorted = self.micros.clone();
        sorted.sort_unstable();
        let at = |percent: usize| -> u64 {
            let rank = (sorted.len() * percent).div_ceil(100).max(1);
            sorted.get(rank - 1).copied().map_or(0, u64::from)
        };
        [sorted.len() as u64, at(50), at(95), at(99), at(100)]
    }
}

/// How long the owner may take to finish a record it has begun, or to read
/// what the worker sends, before the worker gives the connection up.
const STALL: Duration = Duration::from_secs(10);

pub struct Config {
    pub token: [u8; 16],
    pub generation: u64,
    /// Scene bytes the owner may make the worker hold.
    pub grant: usize,
    pub assets: Option<Assets>,
}

fn err(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Wait until a read of `fd` would return, for at most `timeout_ms`. An error or hangup counts as readable, so that
/// the read reports it.
fn readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        // SAFETY: `poll` is one valid pollfd and the count is one.
        match unsafe { libc::poll(&mut poll, 1, timeout_ms) } {
            0 => return Ok(false),
            n if n > 0 => return Ok(true),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// Who shows the worker's frames, and through whose window input comes. A
/// closure shows frames and has no window.
pub trait Show {
    /// See a frame as it is presented, with the scene version it shows. An
    /// error ends the worker, as a failed device does.
    fn frame(&mut self, version: u64, frame: &Frame) -> io::Result<()>;
    /// Where input for the owner waits, if there is a window it comes to.
    fn input(&mut self) -> Option<&mut Queue> {
        None
    }
    /// What to wait on for word from whoever shows the window, and whether
    /// some of it has come already.
    fn speaks(&self) -> Option<(RawFd, bool)> {
        None
    }
    /// Whether the window has gone, which the next frame will fail with.
    fn lost(&self) -> bool {
        false
    }
    /// Take what there is of that word, without waiting for more.
    fn listen(&mut self) {}
}

/// The [`Show`] of a closure.
struct Seen<F>(F);

impl<F: FnMut(u64, &Frame) -> io::Result<()>> Show for Seen<F> {
    fn frame(&mut self, version: u64, frame: &Frame) -> io::Result<()> {
        (self.0)(version, frame)
    }
}

/// Wait until the owner has sent something. Until then, and once if it has
/// already, what the window's compositor says is heard, and input goes to
/// the owner if it has let a batch come.
fn attend(stream: &mut UnixStream, show: &mut impl Show, may_tell: &mut bool) -> io::Result<()> {
    loop {
        if *may_tell {
            if let Some(batch) = show.input().and_then(Queue::batch) {
                *may_tell = false;
                send(stream, INPUT, 0, &batch)?;
            }
        }
        let speaks = show.speaks();
        let (window, waiting) = speaks.unwrap_or((-1, false));
        // `poll` passes over a negative descriptor.
        let mut polls = [stream.as_raw_fd(), window].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        // SAFETY: `polls` is two valid pollfds and the count is two.
        if unsafe { libc::poll(polls.as_mut_ptr(), 2, if waiting { 0 } else { -1 }) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let [owner, window] = polls;
        if waiting || window.revents != 0 {
            show.listen();
        }
        if owner.revents != 0 {
            return Ok(());
        }
    }
}

fn send(stream: &mut UnixStream, op: u16, flags: u16, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| err("reply size"))?;
    envelope::write_message(stream, Header::new(CLASS_DISPLAY, op, flags, len), payload)?;
    stream.flush()
}

#[derive(Default)]
struct Counts {
    frames: u64,
    version: u64,
    uploaded: u64,
    /// What the last frame's picture lacks: lights past a cell's most,
    /// and blended objects past a scene's.
    lights_left_out: u64,
    blended_left_out: u64,
    /// Frames the renderer would not draw, and why the last one.
    skipped: u64,
    skipped_for: &'static str,
    times: Times,
    drawing: Times,
    showing: Times,
}

/// Draw the newest accepted version, if one is owed, and announce it. A
/// scene the renderer cannot draw is skipped and the last frame stays; a
/// device that fails ends the worker.
fn present<D: Device>(
    scene: &mut Session,
    renderer: &mut Renderer<D>,
    counts: &mut Counts,
    stream: &mut UnixStream,
    show: &mut impl Show,
) -> io::Result<()> {
    let (version, snapshot) = match scene.take_frame_due() {
        Ok(Some(due)) => due,
        Ok(None) | Err(_) => return Ok(()),
    };
    let began = Instant::now();
    let unshown = renderer.unshown();
    let frame = match renderer.render(&snapshot) {
        Ok(frame) => {
            if unshown == 0 && renderer.unshown() > 0 {
                eprintln!(
                    "ludus-worker: this device cannot sample its colour target: frames are shown without their particles"
                );
            }
            frame
        }
        Err(Error::Device(what)) => return Err(io::Error::other(what)),
        Err(Error::Unsupported(what) | Error::Invalid(what)) => {
            // Said when the reason is not the one said last, so that a
            // scene skipped every frame says it once.
            counts.skipped = counts.skipped.saturating_add(1);
            if what != counts.skipped_for {
                eprintln!("ludus-worker: a frame was not drawn and the last one stays: {what}");
                counts.skipped_for = what;
            }
            return Ok(());
        }
    };
    let drawn = began.elapsed();
    counts.frames = counts.frames.saturating_add(1);
    counts.version = version;
    counts.uploaded = counts.uploaded.saturating_add(frame.uploaded_bytes);
    counts.lights_left_out = frame.lights_left_out;
    counts.blended_left_out = frame.blended_left_out;
    show.frame(version, &frame)?;
    let whole = began.elapsed();
    counts.times.note(whole);
    counts.drawing.note(drawn);
    counts.showing.note(whole.saturating_sub(drawn));
    let mut payload = version.to_le_bytes().to_vec();
    payload.extend_from_slice(&counts.frames.to_le_bytes());
    send(stream, FRAME, 0, &payload)
}

/// Serve one owner until it sends QUIT or leaves. `on_frame` sees each frame
/// as it is presented, with the scene version it shows; its error ends the
/// worker, as a failed device does.
pub fn serve<D: Device>(
    stream: UnixStream,
    config: Config,
    renderer: &mut Renderer<D>,
    on_frame: impl FnMut(u64, &Frame) -> io::Result<()>,
) -> io::Result<()> {
    serve_shown(stream, config, renderer, &mut Seen(on_frame))
}

/// Is the other end gone? One that ends with bytes unread resets the stream.
fn left(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
}

/// [`serve`] for a worker with a window: its frames go to `show`, and what
/// the player does there comes from it.
pub fn serve_shown<D: Device>(
    mut stream: UnixStream,
    config: Config,
    renderer: &mut Renderer<D>,
    show: &mut impl Show,
) -> io::Result<()> {
    stream.set_read_timeout(Some(STALL))?;
    stream.set_write_timeout(Some(STALL))?;
    let fd = stream.as_raw_fd();
    let mut scene = Session::new_for_connection(config.grant, config.token, config.generation)
        .map_err(err)?;
    if let Some(assets) = config.assets {
        scene.set_assets(assets);
    }
    let generation = config.generation.to_le_bytes();
    let mut counts = Counts::default();
    let mut greeted = false;
    // The owner has let a batch of input come and it was not sent yet.
    let mut may_tell = false;
    let mut buf = [0u8; MAX_RECORD];
    loop {
        // An owner that keeps sending is at most one accepted version ahead
        // of the frame on show.
        if scene.frame_due() && (scene.frames_behind() > 1 || !readable(fd, 0)?) {
            present(&mut scene, renderer, &mut counts, &mut stream, show)?;
        }
        // Idle owners cost nothing; the stall clock starts with a record.
        attend(&mut stream, show, &mut may_tell)?;
        let (h, p) = match envelope::read_message(&mut stream, &mut buf) {
            Ok(message) => message,
            Err(e) if left(&e) => return Ok(()),
            Err(e) => return Err(e),
        };
        let oneway = matches!(h.op, control::OP_SCENE_NODE_SET | control::OP_SCENE_NODE_CLEAR | DATA | ROWS);
        // The first `INPUT` is answered; those after it let a batch come.
        let oneway = oneway || (h.op == INPUT && h.flags == 0);
        let expected = if oneway { 0 } else { flag::RESPONSE_EXPECTED };
        let reply: Result<Vec<u8>, &str> = if h.opcode_class != CLASS_DISPLAY || h.flags != expected {
            scene.invalidate();
            Err("invalid")
        } else if h.op == HELLO && p.is_empty() && !greeted {
            greeted = true;
            let mut payload = config.token.to_vec();
            payload.extend_from_slice(&generation);
            Ok(payload)
        } else if !greeted {
            Err("unsupported")
        } else {
            match h.op {
                control::OP_SCENE_NODE_SET => {
                    match fresco_3d::decode_set(p) {
                        Ok(set) => {
                            let _ = scene.set(&set);
                        }
                        Err(_) => scene.invalidate(),
                    }
                    continue;
                }
                control::OP_SCENE_NODE_CLEAR => {
                    match fresco_3d::decode_exact::<SceneNodeClearPayload>(p) {
                        Ok(clear) => {
                            let _ = scene.clear(clear.node_id);
                        }
                        Err(_) => scene.invalidate(),
                    }
                    continue;
                }
                DATA => {
                    let _ = scene.data(p);
                    continue;
                }
                ROWS => {
                    let _ = scene.rows(p);
                    continue;
                }
                INPUT if h.flags == 0 => {
                    if p.is_empty() && show.input().is_some_and(|queue| queue.wanted()) {
                        may_tell = true;
                    } else {
                        scene.invalidate();
                    }
                    continue;
                }
                // Asked by an owner to know whether there is a window: the
                // refusal of a worker without one leaves the scene as it is.
                INPUT if p.is_empty() => match show.input() {
                    Some(queue) => {
                        queue.want();
                        may_tell = true;
                        let (width, height) = renderer.device().extent();
                        Ok([width.to_le_bytes(), height.to_le_bytes()].concat())
                    }
                    None => Err("unsupported"),
                },
                // A question about the scene, so one that cannot be answered
                // leaves the scene as it is too.
                PICK if show.lost() => Err("unavailable"),
                PICK => {
                    let (width, height) = renderer.device().extent();
                    match p.as_chunks::<4>() {
                        ([x, y], []) => scene
                            .pick(width, height, f32::from_le_bytes(*x), f32::from_le_bytes(*y))
                            .map(|(version, hit)| Hit::to_wire(version, hit).to_vec()),
                        _ => Err("invalid"),
                    }
                }
                LIMITS if p.is_empty() => Ok(scene.limits().to_wire().to_vec()),
                STATS if p.is_empty() => {
                    let mut payload = counts.frames.to_le_bytes().to_vec();
                    payload.extend_from_slice(&counts.version.to_le_bytes());
                    payload.extend_from_slice(&counts.uploaded.to_le_bytes());
                    payload.extend_from_slice(&counts.lights_left_out.to_le_bytes());
                    payload.extend_from_slice(&counts.blended_left_out.to_le_bytes());
                    Ok(payload)
                }
                TIMES if p.is_empty() => Ok([&counts.times, &counts.drawing, &counts.showing]
                    .iter()
                    .flat_map(|times| times.summary())
                    .flat_map(|word| word.to_le_bytes())
                    .collect()),
                // Both forms of commit accept at once here: this worker
                // never makes an owner wait for pixels. Its frames follow as
                // FRAME events.
                ACCEPT | control::OP_SCENE_FRAME_END => {
                    let version = p.get(24..).and_then(|b| <[u8; 8]>::try_from(b).ok());
                    match version {
                        Some(version)
                            if p.get(..16) == Some(config.token.as_slice())
                                && p.get(16..24) == Some(generation.as_slice()) =>
                        {
                            scene
                                .accept_for(
                                    &config.token,
                                    config.generation,
                                    u64::from_le_bytes(version),
                                )
                                .map(|v| {
                                    // The older commit's reply carries the
                                    // version twice; keep its shape.
                                    let words = if h.op == ACCEPT { 1 } else { 2 };
                                    v.to_le_bytes().repeat(words)
                                })
                        }
                        _ => {
                            scene.rollback();
                            Err("unavailable")
                        }
                    }
                }
                SETTLE if p.is_empty() => {
                    present(&mut scene, renderer, &mut counts, &mut stream, show)?;
                    Ok(counts.version.to_le_bytes().to_vec())
                }
                QUIT if p.is_empty() => {
                    // The last accepted version is drawn before the worker goes.
                    present(&mut scene, renderer, &mut counts, &mut stream, show)?;
                    Ok(Vec::new())
                }
                _ => {
                    scene.invalidate();
                    Err("unsupported")
                }
            }
        };
        let done = h.op == QUIT && reply.is_ok();
        let sent = match reply {
            Ok(payload) => send(&mut stream, h.op, flag::IS_RESPONSE, &payload),
            Err(reason) => send(&mut stream, h.op, flag::IS_RESPONSE | flag::IS_ERROR, reason.as_bytes()),
        };
        match sent {
            // An owner that left without its answer has left.
            Err(e) if left(&e) => return Ok(()),
            sent => sent?,
        }
        if done {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_times_report_percentiles_of_the_latest_frames_only() {
        let mut times = Times::default();
        assert_eq!(times.summary(), [0; 5]);
        for micros in 1..=100u64 {
            times.note(Duration::from_micros(micros));
        }
        assert_eq!(times.summary(), [100, 50, 95, 99, 100]);
        // One slow frame moves the longest and nothing below it.
        times.note(Duration::from_micros(9_000));
        assert_eq!(times.summary(), [101, 51, 96, 100, 9_000]);
        // Older frames fall out once the store is full.
        for _ in 0..TIMED_FRAMES {
            times.note(Duration::from_micros(7));
        }
        assert_eq!(times.summary(), [TIMED_FRAMES as u64, 7, 7, 7, 7]);
    }
}
