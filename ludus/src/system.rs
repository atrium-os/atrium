//! A game asking Atrium for its scene.
//!
//! The game holds a window and no GPU. It asks limend for the `scene` role
//! in that window (limen.md): the system starts the scene worker in its own
//! jail, with a window of its own bound into the game's, and hands the game
//! one end of a channel only the two of them hold. On that channel the game
//! first says what it wants drawn into (`SCENE ...`, ludus.md §9.8), passes
//! its cooked assets as a directory descriptor, and from `READY` on speaks
//! the scene contract.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use limen::client::Parent;
use limen::proto::{EmbedId, ParentEvent};
use ludus_scene::Scene;

/// How long the system may take to start the worker, and the worker to
/// bring up its device.
const START: Duration = Duration::from_secs(120);
/// The longest line a worker may answer with.
const LINE: usize = 160;

/// A scene the system granted.
pub struct Granted {
    pub scene: Scene,
    /// The embed to place in the window, with [`Parent::place`].
    pub embed: EmbedId,
    /// The adapter the worker draws with, as it names it.
    pub adapter: String,
}

/// What the game asks for.
pub struct Ask<'a> {
    /// The embed token of the game's window.
    pub window: [u8; 16],
    /// The cooked assets, files named by hash; `None` for a scene of
    /// records alone.
    pub assets: Option<&'a Path>,
    /// The frame's size in pixels.
    pub extent: (u32, u32),
    /// How many bytes of scene the game wants to hold; the worker caps it.
    pub scene_limit: usize,
    /// The scene goes right below the window and shows where that is
    /// transparent, so that the game can draw over it; else right above.
    pub under: bool,
    /// Which of several scenes in one window is over which: the higher.
    pub z: u8,
}

fn limen_err(e: limen::client::Error) -> io::Error {
    io::Error::other(format!("limend: {e:?}"))
}

/// One line from the worker, read a byte at a time so nothing after it is
/// consumed, and refused past [`LINE`] bytes.
fn line(mut wire: &UnixStream) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        wire.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            break;
        }
        if line.len() == LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the worker's answer is too long"));
        }
        line.push(byte[0]);
    }
    String::from_utf8(line).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the worker's answer is not text"))
}

/// Ask limend, over `parent`, for a scene in the game's window.
pub fn scene(parent: &mut Parent, ask: &Ask<'_>) -> io::Result<Granted> {
    let embed = if ask.under { parent.request_scene_under(ask.window, ask.z) } else { parent.request_scene(ask.window, ask.z) };
    let embed = embed.map_err(limen_err)?;
    let until = Instant::now() + START;
    let wire = loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "limend sent no scene channel"));
        }
        match parent.poll(left).map_err(limen_err)? {
            Some(ParentEvent::SceneWire { embed: its }) if its == embed => {
                break parent.take_scene_wire(embed).ok_or_else(|| io::Error::other("no scene channel"))?;
            }
            Some(ParentEvent::ChildLost { embed: its }) if its == embed => {
                return Err(io::Error::other("the scene worker ended before it started"));
            }
            _ => {}
        }
    };
    wire.set_read_timeout(Some(START))?;
    wire.set_write_timeout(Some(START))?;
    let mut token = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut token)?;
    writeln!(
        &wire,
        "SCENE {:032x} 1 {} {} {}x{}",
        u128::from_be_bytes(token),
        ask.scene_limit,
        if ask.assets.is_some() { "assets" } else { "none" },
        ask.extent.0,
        ask.extent.1
    )?;
    if let Some(dir) = ask.assets {
        if line(&wire)? != "SEND_ASSETS" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the worker did not ask for the assets"));
        }
        let dir = File::open(dir)?;
        atrium_fdpass::send_fd(wire.as_raw_fd(), dir.as_raw_fd())?;
    }
    let ready = line(&wire)?;
    let adapter = ready
        .strip_prefix("READY ")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the worker is not ready"))?
        .to_owned();
    let scene = Scene::connect(wire).map_err(|e| io::Error::other(format!("the worker did not answer: {e}")))?;
    Ok(Granted { scene, embed, adapter })
}
