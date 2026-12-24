//! The long-lived Ludus scene worker for a development host. Its standard
//! input is the owner's private channel, a connected Unix stream socket.
//!
//!   ludus-worker --token HEX32 --generation N --scene-limit BYTES
//!       --shaders DIR [--assets DIR] [--extent WxH] [--shadow-side N]
//!       [--dump-last FILE]
//!   ludus-worker --supervised stdout --shaders DIR [--extent WxH] ...
//!
//! Supervised, its standard output is a second Unix socket to whoever
//! started it. It waits there for `START <token> <generation> <scene bytes>
//! <assets|none>`, takes the assets directory as a passed descriptor after
//! answering `SEND_ASSETS`, and answers `READY <adapter>` once it can draw.
//! With two more words, `display WIDTHxHEIGHT`, it also asks `SEND_DISPLAY` for a connection
//! to the compositor, opens a window there that waits to be embedded in its
//! owner's, and says `EMBED <token>` before `READY`: whoever started it
//! binds that token to the owner's window. Each frame then goes to that
//! window (ludus_render::display).
//!
//! `--shaders` is the directory `shaders/build.sh` wrote its `.spv` files
//! to. `--dump-last` writes the last presented frame when the owner quits:
//! width and height as `u32`s, then four little-endian `f32`s a pixel.

#![deny(clippy::undocumented_unsafe_blocks)]
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use ludus_render::display::Display;
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::{Renderer, Shaders};

fn err(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn spirv(dir: &Path, name: &str) -> io::Result<Vec<u32>> {
    let bytes = std::fs::read(dir.join(name))?;
    if bytes.len() % 4 != 0 || bytes.len() > 1 << 20 {
        return Err(err("shader is not SPIR-V"));
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect())
}

/// What a worker is told before it serves: whose it is, how much scene it
/// may hold, and the title's cooked assets.
struct Start {
    token: [u8; 16],
    generation: u64,
    grant: usize,
    assets: Option<OwnedFd>,
    display: Option<OwnedFd>,
    /// The frame's size, when the supervisor names one for the display.
    extent: Option<(u32, u32)>,
}

/// How long the supervisor may take over each step of the start.
const START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// Read `START <token: 32 hex> <generation> <scene bytes> <assets|none>` from
/// the supervisor, and with `assets`, ask for the directory and take it as a
/// descriptor. The line is read a byte at a time so that nothing after it is
/// consumed, and is refused past 128 bytes.
fn start_from(mut control: &UnixStream) -> io::Result<Start> {
    use std::io::Read;
    control.set_read_timeout(Some(START_TIMEOUT))?;
    control.set_write_timeout(Some(START_TIMEOUT))?;
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        control.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            break;
        }
        if line.len() == 128 {
            return Err(err("start line is too long"));
        }
        line.push(byte[0]);
    }
    let line = std::str::from_utf8(&line).map_err(|_| err("start line is not text"))?;
    let words: Vec<&str> = line.split(' ').collect();
    let (token, generation, grant, assets, display) = match words.as_slice() {
        ["START", token, generation, grant, assets] => (token, generation, grant, assets, None),
        ["START", token, generation, grant, assets, "display", extent] => {
            let size = extent.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
            (token, generation, grant, assets, Some(size.ok_or(err("bad display extent"))?))
        }
        _ => return Err(err("expected START")),
    };
    if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(err("bad token"));
    }
    let token = u128::from_str_radix(token, 16).map_err(|_| err("bad token"))?.to_be_bytes();
    let generation = generation.parse().map_err(|_| err("bad generation"))?;
    let grant = grant.parse().map_err(|_| err("bad scene limit"))?;
    let assets = match *assets {
        "none" => None,
        "assets" => {
            control.write_all(b"SEND_ASSETS\n")?;
            Some(atrium_fdpass::recv_fd(control.as_raw_fd())?)
        }
        _ => return Err(err("expected assets or none")),
    };
    let extent: Option<(u32, u32)> = display;
    let display = match extent {
        Some(_) => {
            control.write_all(b"SEND_DISPLAY\n")?;
            Some(atrium_fdpass::recv_fd(control.as_raw_fd())?)
        }
        None => None,
    };
    Ok(Start { token, generation, grant, assets, display, extent })
}

fn main() -> io::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        // A signed bundle's entry takes no arguments: supervised, with the
        // shaders in the bundle beside the program's directory.
        // In its jail the bundle is the root, which is also the answer
        // when the system cannot name the program's own path.
        let exe = std::env::current_exe().unwrap_or_else(|_| "/bin/ludus-worker".into());
        let bundle = exe.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
        args = vec![
            "--supervised".into(),
            "stdout".into(),
            "--shaders".into(),
            bundle.join("shaders").display().to_string(),
        ];
    }
    let mut opts = HashMap::new();
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        let known = matches!(
            pair[0].as_str(),
            "--token"
                | "--generation"
                | "--scene-limit"
                | "--shaders"
                | "--assets"
                | "--extent"
                | "--shadow-side"
                | "--dump-last"
                | "--supervised"
        );
        if !known || opts.insert(pair[0].as_str(), pair[1].as_str()).is_some() {
            return Err(err("invalid argument"));
        }
    }
    if !pairs.remainder().is_empty() {
        return Err(err("missing argument value"));
    }
    let need = |key: &str| opts.get(key).copied().ok_or(err("missing argument"));

    let supervised = match opts.get("--supervised").copied() {
        None => None,
        Some("stdout") => Some(UnixStream::from(io::stdout().as_fd().try_clone_to_owned()?)),
        Some(_) => return Err(err("--supervised takes stdout")),
    };
    let start = match &supervised {
        Some(control) => {
            if ["--token", "--generation", "--scene-limit", "--assets"].iter().any(|k| opts.contains_key(k)) {
                return Err(err("a supervised worker is told its owner on its control channel"));
            }
            start_from(control)?
        }
        None => {
            let token = need("--token")?;
            if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(err("bad token"));
            }
            let assets = match opts.get("--assets") {
                None => None,
                Some(dir) => Some(File::open(dir)?.into()),
            };
            Start {
                token: u128::from_str_radix(token, 16).map_err(|_| err("bad token"))?.to_be_bytes(),
                generation: need("--generation")?.parse().map_err(|_| err("bad generation"))?,
                grant: need("--scene-limit")?.parse().map_err(|_| err("bad scene limit"))?,
                assets,
                display: None,
                extent: None,
            }
        }
    };
    let Start { token, generation, grant, assets, display, extent } = start;
    let (width, height) = match opts.get("--extent") {
        None => extent.unwrap_or((1280, 720)),
        Some(extent) => {
            let (w, h) = extent.split_once('x').ok_or(err("bad extent"))?;
            (w.parse().map_err(|_| err("bad extent"))?, h.parse().map_err(|_| err("bad extent"))?)
        }
    };
    let shadow_side: u32 = match opts.get("--shadow-side") {
        None => 4096,
        Some(side) => side.parse().map_err(|_| err("bad shadow side"))?,
    };
    let assets = match assets {
        None => None,
        Some(dir) => {
            if !File::from(dir.try_clone()?).metadata()?.is_dir() {
                return Err(err("assets is not a directory"));
            }
            Some(fresco_3d::Assets::new(dir))
        }
    };

    let shaders = Path::new(need("--shaders")?);
    let (vertex, fragment, shadow) = (
        spirv(shaders, "scene.vert.spv")?,
        spirv(shaders, "scene.frag.spv")?,
        spirv(shaders, "shadow.vert.spv")?,
    );
    let device = Vulkan::new(width, height).map_err(io::Error::other)?;
    let mut renderer = Renderer::new(
        device,
        &Shaders { scene_vertex: &vertex, scene_fragment: &fragment, shadow_vertex: &shadow },
        shadow_side,
    )
    .map_err(io::Error::other)?;

    // Which adapter draws is evidence: a result without it means little.
    let adapter = {
        use ludus_render::device::Device;
        renderer.device().name()
    };
    eprintln!("ludus-worker: adapter: {adapter}");
    let mut display = match display {
        None => None,
        Some(socket) => {
            let (display, embed) = Display::open(UnixStream::from(socket), width, height, generation)?;
            if let Some(mut control) = supervised.as_ref() {
                writeln!(control, "EMBED {:032x}", u128::from_be_bytes(embed))?;
            }
            Some(display)
        }
    };
    if let Some(mut control) = supervised.as_ref() {
        writeln!(control, "READY {adapter}")?;
    }
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut last: Option<Vec<[f32; 4]>> = None;
    let keep = opts.contains_key("--dump-last");
    serve(stream, Config { token, generation, grant, assets }, &mut renderer, |_, frame| {
        if keep {
            last = Some(frame.colour.clone());
        }
        match display.as_mut() {
            Some(display) => display.present(&frame.colour),
            None => Ok(()),
        }
    })?;
    if let (Some(path), Some(colour)) = (opts.get("--dump-last"), last) {
        let mut out = io::BufWriter::new(File::create(path)?);
        out.write_all(&width.to_le_bytes())?;
        out.write_all(&height.to_le_bytes())?;
        for channel in colour.iter().flatten() {
            out.write_all(&channel.to_le_bytes())?;
        }
        out.flush()?;
    }
    Ok(())
}
