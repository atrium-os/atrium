//! The long-lived Ludus scene worker for a development host. Its standard
//! input is the owner's private channel, a connected Unix stream socket.
//!
//!   ludus-worker --token HEX32 --generation N --scene-limit BYTES
//!       --shaders DIR [--assets DIR] [--extent WxH] [--shadow-side N] [--shadow-distance METRES|none]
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
//! Started by limend as the `scene` role (limen.md), the same standard
//! output is the private channel to the game that asked, and standard input
//! is limend's. The game opens with `SCENE <token> <generation> <scene
//! bytes> <assets|none> <WIDTHxHEIGHT>` in place of `START`, and passes its
//! assets directory the same way. The compositor connection comes from
//! limend, the window is announced to limend, and after `READY` the scene
//! contract runs on that same channel. The scene limit a game names is
//! capped at [`GAME_SCENE_LIMIT`].
//!
//! `--shaders` is the directory `shaders/build.sh` wrote its `.spv` files
//! to. `--dump-last` writes the last presented frame when the owner quits:
//! width and height as `u32`s, then four little-endian `f32`s a pixel.

#![deny(clippy::undocumented_unsafe_blocks)]
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use ludus_render::display::Display;
use ludus_render::vulkan::Vulkan;
use ludus_render::input::Queue;
use ludus_render::worker::{serve_shown, Config, Show};
use ludus_render::{Frame, Renderer};

fn err(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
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
    /// Started for a game through limend: the channel that said so carries
    /// the scene too, and limend's is standard input.
    embedded: bool,
}

/// The most scene a game may ask its worker to hold. A supervisor's own
/// figure is taken as given; a game's is a request.
const GAME_SCENE_LIMIT: usize = 256 << 20;
/// The largest side of a frame a game may ask for.
const GAME_EXTENT_LIMIT: u32 = 4096;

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
    let mut embedded = false;
    let (token, generation, grant, assets, display) = match words.as_slice() {
        ["START", token, generation, grant, assets] => (token, generation, grant, assets, None),
        ["START", token, generation, grant, assets, "display", extent] => {
            let size = extent.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
            (token, generation, grant, assets, Some(size.ok_or(err("bad display extent"))?))
        }
        ["SCENE", token, generation, grant, assets, extent] => {
            let size: Option<(u32, u32)> =
                extent.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
            let size = size
                .filter(|&(w, h)| (1..=GAME_EXTENT_LIMIT).contains(&w) && (1..=GAME_EXTENT_LIMIT).contains(&h))
                .ok_or(err("bad scene extent"))?;
            embedded = true;
            (token, generation, grant, assets, Some(size))
        }
        _ => return Err(err("expected START or SCENE")),
    };
    if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(err("bad token"));
    }
    let token = u128::from_str_radix(token, 16).map_err(|_| err("bad token"))?.to_be_bytes();
    let generation = generation.parse().map_err(|_| err("bad generation"))?;
    let grant: usize = grant.parse().map_err(|_| err("bad scene limit"))?;
    let grant = if embedded { grant.min(GAME_SCENE_LIMIT) } else { grant };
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
        Some(_) if embedded => None,
        Some(_) => {
            control.write_all(b"SEND_DISPLAY\n")?;
            Some(atrium_fdpass::recv_fd(control.as_raw_fd())?)
        }
        None => None,
    };
    Ok(Start { token, generation, grant, assets, display, extent, embedded })
}

fn limen_err(e: limen::client::Error) -> io::Error {
    io::Error::other(format!("limend: {e:?}"))
}

/// The worker's place under limend: take the compositor connection it
/// hands over first, and wait for the embed this worker was started for.
fn attached() -> io::Result<(limen::client::Child, limen::proto::EmbedId, UnixStream)> {
    use limen::proto::ChildEvent;
    let (mut child, compositor) = limen::client::Child::embedded().map_err(limen_err)?;
    let until = std::time::Instant::now() + START_TIMEOUT;
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "limend attached no scene"));
        }
        match child.poll(left).map_err(limen_err)? {
            Some(ChildEvent::Attach { embed, role, .. }) if role == "scene" => return Ok((child, embed, compositor)),
            Some(ChildEvent::Attach { .. }) => return Err(err("limend attached another role")),
            _ => {}
        }
    }
}

/// Watch limend's channel for the rest of the worker's life: when the embed
/// is detached or limend is gone, there is nobody to draw for.
fn leave_with(mut child: limen::client::Child, embed: limen::proto::EmbedId) {
    use limen::proto::ChildEvent;
    std::thread::spawn(move || loop {
        match child.poll(std::time::Duration::from_secs(3600)) {
            Ok(Some(ChildEvent::Detaching { embed: gone })) if gone == embed => std::process::exit(0),
            Ok(_) => {}
            Err(_) => std::process::exit(0),
        }
    });
}

/// The frames a probing worker draws as usual first, by when the yard's
/// ball rolls, its crates have landed and its fountain is full.
const PROBE_FROM: usize = 150;
/// How many frames in a row it draws with a part left out.
const PROBE_RUN: usize = 20;

/// Where this worker's frames go: its window, if it has one, and the last
/// one's colour kept for a dump.
struct Out {
    display: Option<Display>,
    keep: bool,
    last: Option<Vec<[f32; 4]>>,
}

impl Show for Out {
    fn frame(&mut self, version: u64, frame: &Frame) -> io::Result<()> {
        if self.keep {
            self.last = Some(frame.colour.clone());
        }
        self.display.as_mut().map_or(Ok(()), |display| display.frame(version, frame))
    }
    fn input(&mut self) -> Option<&mut Queue> {
        self.display.as_mut()?.input()
    }
    fn speaks(&self) -> Option<(RawFd, bool)> {
        self.display.as_ref()?.speaks()
    }
    fn lost(&self) -> bool {
        self.display.as_ref().is_some_and(Show::lost)
    }
    fn listen(&mut self) {
        if let Some(display) = self.display.as_mut() {
            display.listen();
        }
    }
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
                | "--shadow-distance"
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
                embedded: false,
            }
        }
    };
    let Start { token, generation, grant, assets, display, extent, embedded } = start;
    let (width, height) = match opts.get("--extent") {
        None => extent.unwrap_or((1280, 720)),
        Some(extent) => {
            let (w, h) = extent.split_once('x').ok_or(err("bad extent"))?;
            (w.parse().map_err(|_| err("bad extent"))?, h.parse().map_err(|_| err("bad extent"))?)
        }
    };
    // A bundle made for a measurement holds the file `readback-compare`:
    // empty, both readbacks by turns, timed; holding `hand-over`, the
    // shown readback alone with the parts of its hand-over timed; with a
    // number after that, a shadow map of that side instead of the usual.
    let measure = std::env::current_exe().ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("readback-compare")))
        .and_then(|mark| std::fs::read(mark).ok());
    let measured_side = measure.as_deref().and_then(|m| std::str::from_utf8(m).ok())
        .and_then(|m| m.strip_prefix("hand-over ")).map(str::trim);
    let shadow_side: u32 = match opts.get("--shadow-side").copied().or(measured_side) {
        None => 4096,
        Some(side) => side.parse().ok().filter(|n| (64..=8192).contains(n)).ok_or(err("bad shadow side"))?,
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

    let shaders = ludus_render::ShaderFiles::read(Path::new(need("--shaders")?))?;
    let device = Vulkan::new(width, height).map_err(io::Error::other)?;
    let mut renderer = Renderer::new(
        device,
        &shaders.shaders(),
        shadow_side,
    )
    .map_err(io::Error::other)?;

    // Which adapter draws is evidence: a result without it means little.
    let adapter = {
        use ludus_render::device::Device;
        renderer.device().name()
    };
    eprintln!("ludus-worker: adapter: {adapter}");
    let display = match display {
        None if embedded => {
            let (mut child, embed, compositor) = attached()?;
            let (display, window) = Display::open(compositor, width, height, generation)?;
            child.ready(embed, window).map_err(limen_err)?;
            leave_with(child, embed);
            Some(display)
        }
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
    let stream = match (&supervised, embedded) {
        (Some(wire), true) => {
            // The start's timeouts were for the start.
            wire.set_read_timeout(None)?;
            wire.set_write_timeout(None)?;
            wire.try_clone()?
        }
        _ => UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?),
    };
    let keep = opts.contains_key("--dump-last");
    // A frame that is only shown is read back as it is shown; one that is
    // kept for a check or a dump, as drawn and with its visibility.
    if display.is_some() && !keep {
        renderer.set_readback(ludus_render::device::Readback::Shown);
    }
    let hand_over = measure.as_deref().is_some_and(|m| m.starts_with(b"hand-over"));
    if measure.is_some() && !hand_over && display.is_some() && !keep {
        renderer.compare_readbacks(30);
    }
    match opts.get("--shadow-distance").copied() {
        None => {}
        Some("none") => renderer.set_shadow_distance(None),
        Some(metres) => renderer.set_shadow_distance(Some(
            metres.parse().ok().filter(|m: &f32| (1.0..=10_000.0).contains(m)).ok_or(err("bad shadow distance"))?,
        )),
    }
    if hand_over {
        renderer.time_parts();
    }
    // And one that holds the file `scene-probe`, naming this worker's own
    // extent as WIDTHxHEIGHT, times its scene passes with parts of their
    // stages left out in turn (`Renderer::probe`): wrong pictures of a
    // still view on purpose, for a measurement alone. A worker of any
    // other extent draws as usual, so one bundle serves a gate's other
    // plays. The stages with a part left out are beside the usual ones,
    // where only a measurement's build leaves them.
    let probe = std::env::current_exe().ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("scene-probe")))
        .and_then(|mark| std::fs::read_to_string(mark).ok())
        .is_some_and(|extent| extent.trim() == format!("{width}x{height}"));
    if probe {
        let plain = Path::new(need("--shaders")?);
        renderer.probe(plain, &plain.join("probe"), PROBE_FROM, PROBE_RUN)?;
        eprintln!("ludus-worker: probing the scene pass at {width}x{height} from frame {PROBE_FROM}");
    }
    let mut out = Out { display, keep, last: None };
    serve_shown(stream, Config { token, generation, grant, assets }, &mut renderer, &mut out)?;
    let Out { display, last, .. } = out;
    if let (true, Some(display)) = (hand_over, display.as_ref()) {
        let (frames, [copy, write, wait]) = display.hand_over();
        let [c, w, t] = [copy, write, wait].map(|[low, median, high]| format!("{median} p10 {low} p90 {high}"));
        eprintln!("ludus-worker: hand-over-us frames {frames} copy {c} write {w} wait {t}");
    }
    if hand_over {
        let (drawn, kept) = renderer.shadow_passes();
        eprintln!("ludus-worker: shadow-map side {shadow_side} drawn {drawn} kept {kept}");
        eprintln!(
            "ludus-worker: shown-frame R8G8B8A8_UNORM (sRGB-encoded by the shader) {width}x{height}, {} bytes read a frame",
            u64::from(width) * u64::from(height) * 4
        );
    }
    if let Some([(shadows, shadow), (scenes, scene), (copies, copy), (reads, read)]) = renderer.parts() {
        let [shadow, scene, copy, read] =
            [shadow, scene, copy, read].map(|[low, median, high]| format!("median {median} p10 {low} p90 {high}"));
        eprintln!(
            "ludus-worker: parts-us shadow {shadows} {shadow} scene {scenes} {scene} copy {copies} {copy} read {reads} {read}"
        );
    }
    // Which frames were the longest, and whether pipelines were made in them.
    if let Some((frames, longest)) = renderer.longest() {
        let each: Vec<String> =
            longest.iter().map(|l| format!("frame {} us {} pipelines {}", l.frame, l.micros, l.made)).collect();
        eprintln!("ludus-worker: longest-draws of {frames}: {}", each.join(", "));
    }
    // Every time of every run, for whoever reads them to judge by.
    for (run, (arm, times)) in renderer.probed().unwrap_or_default().iter().enumerate() {
        let times: Vec<String> = times.iter().map(u64::to_string).collect();
        eprintln!("ludus-worker: probe-run {run} {} {}", ludus_render::PROBES[*arm], times.join(" "));
    }
    if let Some([(checks, [c10, c50, c90]), (showns, [s10, s50, s90])]) = renderer.compared() {
        eprintln!(
            "ludus-worker: readback-us check {checks} p10 {c10} median {c50} p90 {c90} shown {showns} p10 {s10} median {s50} p90 {s90}"
        );
    }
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
