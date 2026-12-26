//! Trusted launcher binds one worker socket to an application and provides
//! the capability on a separate bootstrap descriptor. Captures stay private.

#![deny(clippy::undocumented_unsafe_blocks)]
use aqueduct::{envelope, flag, Header, HEADER_LEN};
use fresco_3d::{Session, Snapshot, HELLO, MAX_RECORD, QUIT};
use fresco_protocol::{control, scene_ops, SceneNodeClearPayload, CLASS_DISPLAY};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
#[path = "renderer/viewport.rs"]
mod viewport;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use viewport::Viewport;

fn err(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
#[path = "renderer/extension.rs"]
mod extension;
use extension::Extensions;

struct Config {
    extensions: Extensions,
    path: PathBuf,
    token: [u8; 16],
    generation: u64,
    limit: usize,
    /// The title's cooked assets, if it was started with any.
    assets: Option<fresco_3d::Assets>,
}
fn configuration(path: PathBuf, token: &str, generation: &str, limit: &str) -> io::Result<Config> {
    if token.len() != 32 || !token.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(err("bad token"));
    }
    let token = u128::from_str_radix(token, 16)
        .map_err(|_| err("bad token"))?
        .to_be_bytes();
    let generation = generation.parse().map_err(|_| err("bad generation"))?;
    if generation == 0 {
        return Err(err("zero generation"));
    }
    let limit = limit.parse().map_err(|_| err("bad grant"))?;
    Ok(Config {
        extensions: Extensions::default(),
        path,
        token,
        generation,
        limit,
        assets: None,
    })
}
fn private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}
/// Tee only bytes the OS reports as transferred. Partial packets remain in
/// the capture even when a subsequent syscall fails or the peer disconnects.
struct Capture<T, W> {
    io: T,
    raw: W,
    transferred: u64,
}
impl<T, W> Capture<T, W> {
    fn new(io: T, raw: W) -> Self {
        Self {
            io,
            raw,
            transferred: 0,
        }
    }
}
impl<T: Read, W: Write> Read for Capture<T, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.io.read(buf)?;
        self.transferred += n as u64;
        self.raw.write_all(&buf[..n])?;
        Ok(n)
    }
}
impl<T: Write, W: Write> Write for Capture<T, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.io.write(buf)?;
        self.transferred += n as u64;
        self.raw.write_all(&buf[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()?;
        self.raw.flush()
    }
}

struct Evidence {
    path: PathBuf,
    requests: File,
    replies: File,
    ledger: File,
    viewport: Option<Viewport>,
}
impl Evidence {
    fn open(path: PathBuf) -> io::Result<Self> {
        let requests = private(&path.join("requests.aq"))?;
        let replies = private(&path.join("replies.aq"))?;
        let mut ledger = private(&path.join("receiver.tsv"))?;
        writeln!(ledger, "direction\top\tbytes\tversion\tmesh_bytes")?;
        Ok(Self {
            path,
            requests,
            replies,
            ledger,
            viewport: None,
        })
    }
    fn record(
        &mut self,
        incoming: bool,
        h: Header,
        p: &[u8],
        version: u64,
        mesh_bytes: usize,
    ) -> io::Result<()> {
        let direction = if incoming { "in" } else { "out" };
        writeln!(
            self.ledger,
            "{}\t{}\t{}\t{}\t{}",
            direction,
            h.op,
            HEADER_LEN + p.len(),
            version,
            mesh_bytes
        )
    }
    fn frame(
        &mut self,
        v: u64,
        scene: &Snapshot,
        graph: &[u8],
        px: &[[f32; 4]],
        created: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        // The supervisor consumes these files after a completed commit. Each
        // file is synced before the version or its success reply is published.
        let mut create = |name: String| -> io::Result<File> {
            let path = self.path.join(name);
            let file = private(&path)?;
            created.push(path);
            Ok(file)
        };
        let mut graph_file = create(format!("graph-{v}.aq"))?;
        graph_file.write_all(graph)?;
        graph_file.sync_all()?;
        let mut scene_file = create(format!("scene-{v}.postcard"))?;
        let bytes = fresco_protocol::encode(scene).map_err(|_| err("scene encode"))?;
        scene_file.write_all(&bytes)?;
        scene_file.sync_all()?;
        let mut frame = create(format!("frame-{v}.rgba32f-le"))?;
        let mut buf = io::BufWriter::new(&mut frame);
        for channel in px.iter().flatten() {
            buf.write_all(&channel.to_le_bytes())?;
        }
        buf.flush()?;
        drop(buf);
        frame.sync_all()
    }
}

fn send_reply(
    writer: &mut impl Write,
    evidence: &mut Evidence,
    op: u16,
    flags: u16,
    data: &[u8],
    version: u64,
) -> io::Result<()> {
    let h = Header::new(
        CLASS_DISPLAY,
        op,
        flags,
        u32::try_from(data.len()).map_err(|_| err("reply size"))?,
    );
    envelope::write_message(writer, h, data)?;
    writer.flush()?;
    evidence.record(false, h, data, version, 0)
}

/// Publish the durable frame and advance the scene before touching the app
/// socket. A failed acknowledgement ends this session: it cannot revoke an
/// already committed version, even if some success bytes reached the peer.
fn commit_and_ack(
    scene: &mut Session,
    owner_token: &[u8; 16],
    generation: u64,
    expected: u64,
    evidence: &mut Evidence,
    replies: &mut impl Write,
    extensions: &mut Extensions,
) -> io::Result<Result<(), &'static str>> {
    let mut display_rgba = None;
    let result = scene.commit_for(
        owner_token,
        generation,
        expected,
        |s, gain, v| extensions.render(s, gain, v),
        |v, s, graph, px| {
            if evidence.viewport.is_some() {
                display_rgba = Some(viewport::encode(px)?);
            }
            let mut created = Vec::new();
            if let Err(e) = evidence.frame(v, s, graph, px, &mut created) {
                for path in created {
                    fs::remove_file(path)?;
                }
                return Err(e);
            }
            Ok(())
        },
    );
    let version = match result {
        Ok(v) => v,
        Err("output") => return Err(err("frame publication failed")),
        Err("device") => return Err(err("physical device submission failed")),
        Err(reason) => return Ok(Err(reason)),
    };
    if let (Some(display), Some(rgba)) = (&mut evidence.viewport, display_rgba) {
        display.present(version, rgba)?;
    }
    let mut payload = version.to_le_bytes().to_vec();
    payload.extend(version.to_le_bytes());
    send_reply(
        replies,
        evidence,
        control::OP_SCENE_FRAME_END,
        flag::IS_RESPONSE,
        &payload,
        version,
    )?;
    Ok(Ok(()))
}

/// Publish the frame of the newest accepted version and tell the owner which
/// version it shows. A frame that cannot be drawn is skipped; one that cannot
/// be published ends the worker, as it does for a waiting commit.
fn present_accepted(
    scene: &mut Session,
    frames: &mut u64,
    evidence: &mut Evidence,
    replies: &mut impl Write,
    extensions: &mut Extensions,
) -> io::Result<()> {
    let mut display_rgba = None;
    let result = scene.present(
        |s, gain, v| extensions.render(s, gain, v),
        |v, s, graph, px| {
            if evidence.viewport.is_some() {
                display_rgba = Some(viewport::encode(px)?);
            }
            let mut created = Vec::new();
            if let Err(e) = evidence.frame(v, s, graph, px, &mut created) {
                for path in created {
                    fs::remove_file(path)?;
                }
                return Err(e);
            }
            Ok(())
        },
    );
    let version = match result {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(()),
        Err("output") => return Err(err("frame publication failed")),
        Err("device") => return Err(err("physical device submission failed")),
        Err(_) => return Ok(()),
    };
    if let (Some(display), Some(rgba)) = (&mut evidence.viewport, display_rgba) {
        display.present(version, rgba)?;
    }
    *frames = frames.checked_add(1).ok_or(err("frame count"))?;
    let mut payload = version.to_le_bytes().to_vec();
    payload.extend(frames.to_le_bytes());
    send_reply(replies, evidence, fresco_3d::FRAME, 0, &payload, version)
}

/// Whether a read of `fd` would return now. An error or hangup counts, so
/// that the read reports it.
fn input_ready(fd: std::os::fd::RawFd) -> io::Result<bool> {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        // SAFETY: `poll` is one valid pollfd, the count is one, and a zero
        // timeout returns without blocking.
        match unsafe { libc::poll(&mut poll, 1, 0) } {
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

/// Once a displayed worker starts receiving an edit, its owner cannot leave
/// a half-record pending and indefinitely prevent compositor event handling.
struct DisplayRead<'a> {
    app: &'a mut Capture<File, File>,
    socket: &'a UnixStream,
    deadline: std::time::Instant,
}
impl Read for DisplayRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.socket.set_read_timeout(Some(remaining))?;
        self.app.read(buf)
    }
}

fn serve(
    app: File,
    replies: impl Write,
    mut config: Config,
    mut evidence: Evidence,
) -> io::Result<()> {
    let display_socket = if evidence.viewport.is_some() {
        Some(UnixStream::from(app.as_fd().try_clone_to_owned()?))
    } else {
        None
    };
    let mut app = Capture::new(app, evidence.requests.try_clone()?);
    let mut replies = Capture::new(replies, evidence.replies.try_clone()?);
    let mut scene =
        Session::new_for_connection(config.limit, config.token, config.generation).map_err(err)?;
    if let Some(assets) = config.assets.take() {
        scene.set_assets(assets);
    }
    let mut negotiated = false;
    let mut buf = [0; MAX_RECORD];
    // Bounded diagnostic captures. At most 64 completed output pairs.
    let mut frames = 0u64;
    for _ in 0..4096 {
        // An owner that keeps sending is at most one accepted version ahead
        // of the frame on show.
        if scene.frame_due() && (scene.frames_behind() > 1 || !input_ready(app.io.as_raw_fd())?) {
            present_accepted(
                &mut scene,
                &mut frames,
                &mut evidence,
                &mut replies,
                &mut config.extensions,
            )?;
        }
        if let Some(viewport) = &mut evidence.viewport {
            viewport.wait_for_app(app.io.as_raw_fd())?;
        }
        let before = app.transferred;
        let received = if let Some(socket) = &display_socket {
            let mut input = DisplayRead {
                app: &mut app,
                socket,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
            };
            envelope::read_message(&mut input, &mut buf)
        } else {
            envelope::read_message(&mut app, &mut buf)
        };
        let (h, p) = match received {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && app.transferred == before => {
                return Ok(())
            }
            Err(e) => return Err(e),
        };
        let set = if h.op == control::OP_SCENE_NODE_SET {
            fresco_3d::decode_set(p).ok()
        } else {
            None
        };
        let mesh_bytes = if h.op == fresco_3d::DATA {
            p.len()
        } else {
            set.as_ref()
                .filter(|s| {
                    s.op_id == scene_ops::ATRIUM_CORE_MESH || s.op_id == fresco_3d::GEOMETRY
                })
                .map_or(0, |s| s.params.len())
        };
        evidence.record(true, h, p, scene.version, mesh_bytes)?;
        let oneway = matches!(
            h.op,
            control::OP_SCENE_NODE_SET | control::OP_SCENE_NODE_CLEAR | fresco_3d::DATA | fresco_3d::ROWS
        );
        let expected_flags = if oneway { 0 } else { flag::RESPONSE_EXPECTED };
        let reply: Result<Vec<u8>, &str> = if h.opcode_class != CLASS_DISPLAY
            || h.flags != expected_flags
        {
            scene.invalidate();
            Err("invalid")
        } else if h.op == HELLO && p.is_empty() && !negotiated {
            negotiated = true;
            let mut payload = config.token.to_vec();
            payload.extend(config.generation.to_le_bytes());
            Ok(payload)
        } else if !negotiated {
            Err("unsupported")
        } else {
            match h.op {
                fresco_3d::NEGOTIATE => config
                    .extensions
                    .negotiate(&config.token, config.generation, p)
                    .and_then(|binding| {
                        let key = binding.key;
                        scene.bind_operation(binding)?;
                        Ok(key.to_vec())
                    }),
                control::OP_SCENE_NODE_SET => {
                    match set {
                        Some(s) => {
                            let _ = scene.set(&s);
                        }
                        None => scene.invalidate(),
                    }
                    continue;
                }
                fresco_3d::LIMITS if p.is_empty() => Ok(scene.limits().to_wire().to_vec()),
                fresco_3d::DATA => {
                    let _ = scene.data(p);
                    continue;
                }
                fresco_3d::ROWS => {
                    let _ = scene.rows(p);
                    continue;
                }
                control::OP_SCENE_NODE_CLEAR => {
                    match fresco_3d::decode_exact::<SceneNodeClearPayload>(p) {
                        Ok(c) => {
                            let _ = scene.clear(c.node_id);
                        }
                        Err(_) => scene.invalidate(),
                    }
                    continue;
                }
                control::OP_SCENE_FRAME_END => {
                    // Check the capability and generation before looking up a version.
                    let cap = config.token;
                    let generation = config.generation.to_le_bytes();
                    if p.len() != 32
                        || p.get(..16) != Some(cap.as_slice())
                        || p.get(16..24) != Some(generation.as_slice())
                    {
                        scene.rollback();
                        Err("unavailable")
                    } else if scene.version >= 64 {
                        scene.rollback();
                        Err("capacity")
                    } else {
                        let expected = u64::from_le_bytes(
                            p.get(24..)
                                .and_then(|b| b.try_into().ok())
                                .ok_or(err("bad commit"))?,
                        );
                        match commit_and_ack(
                            &mut scene,
                            &config.token,
                            config.generation,
                            expected,
                            &mut evidence,
                            &mut replies,
                            &mut config.extensions,
                        )? {
                            Ok(()) => continue,
                            Err(e) => Err(e),
                        }
                    }
                }
                fresco_3d::ACCEPT => {
                    let cap = config.token;
                    let generation = config.generation.to_le_bytes();
                    let expected = p.get(24..).and_then(|b| <[u8; 8]>::try_from(b).ok());
                    match expected {
                        Some(expected)
                            if p.get(..16) == Some(cap.as_slice())
                                && p.get(16..24) == Some(generation.as_slice()) =>
                        {
                            if scene.version >= 64 {
                                scene.rollback();
                                Err("capacity")
                            } else {
                                scene
                                    .accept_for(
                                        &config.token,
                                        config.generation,
                                        u64::from_le_bytes(expected),
                                    )
                                    .map(|v| v.to_le_bytes().to_vec())
                            }
                        }
                        _ => {
                            scene.rollback();
                            Err("unavailable")
                        }
                    }
                }
                QUIT if p.is_empty() => {
                    // The last accepted version is drawn before the worker goes.
                    present_accepted(
                        &mut scene,
                        &mut frames,
                        &mut evidence,
                        &mut replies,
                        &mut config.extensions,
                    )?;
                    Ok(Vec::new())
                }
                _ => {
                    scene.invalidate();
                    Err("unsupported")
                }
            }
        };
        let (flags, data) = match reply {
            Ok(data) => (flag::IS_RESPONSE, data),
            Err(e) => (flag::IS_RESPONSE | flag::IS_ERROR, e.as_bytes().to_vec()),
        };
        send_reply(
            &mut replies,
            &mut evidence,
            h.op,
            flags,
            &data,
            scene.version,
        )?;
        if h.op == QUIT && flags == flag::IS_RESPONSE {
            return Ok(());
        }
    }
    Err(err("diagnostic record budget exhausted"))
}
/// Guest stdin is the duplex app socket. A stalled ACK reader must release
/// the worker and its embedded window just as a disconnected owner would.
fn serve_socket(
    app: UnixStream,
    write_timeout: std::time::Duration,
    config: Config,
    evidence: Evidence,
) -> io::Result<()> {
    app.set_write_timeout(Some(write_timeout))?;
    let input = File::from(app.as_fd().try_clone_to_owned()?);
    serve(input, app, config, evidence)
}

#[cfg(feature = "vulkan-extension")]
fn install_bundle(
    config: &mut Config,
    file: File,
    digest: &str,
    storage: &str,
    namespace: Option<&str>,
) -> io::Result<()> {
    if digest.len() != 64 || !digest.is_ascii() {
        return Err(err("invalid artifact digest"));
    }
    let mut expected = [0; 32];
    for (b, pair) in expected.iter_mut().zip(digest.as_bytes().chunks_exact(2)) {
        *b = u8::from_str_radix(std::str::from_utf8(pair).map_err(|_| err("digest"))?, 16)
            .map_err(|_| err("digest"))?;
    }
    let limit = storage.parse().map_err(|_| err("invalid storage grant"))?;
    let scope = match namespace {
        None | Some("org.atrium.fresco.colour") => fresco_3d::OperationScope::Public,
        Some(_) => fresco_3d::OperationScope::VendorShared,
    };
    config.extensions.install(
        file,
        expected,
        limit,
        &config.path,
        namespace,
        config.token,
        config.generation,
        scope,
    )
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args.as_slice(), [key, _] if key == "--broker-evidence") {
        let mut broker = File::from(io::stdout().as_fd().try_clone_to_owned()?);
        let mut bootstrap = String::new();
        BufReader::new((&broker).take(385)).read_line(&mut bootstrap)?;
        if !bootstrap.ends_with('\n') || bootstrap.len() > 384 {
            return Err(err("bad bootstrap length"));
        }
        let fields: Vec<_> = bootstrap.split_ascii_whitespace().collect();
        let [mode @ ("START" | "START_DISPLAY"), token, generation, limit, extension @ ..] =
            fields.as_slice()
        else {
            return Err(err("bad bootstrap"));
        };
        let config = configuration(
            args.get(1)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp/fresco3d-evidence")),
            token,
            generation,
            limit,
        )?;
        Session::new(config.limit).map_err(err)?;
        fs::DirBuilder::new().mode(0o700).create(&config.path)?;
        let mut evidence = Evidence::open(config.path.clone())?;
        let config = match extension {
            [] => config,
            #[cfg(feature = "vulkan-extension")]
            [digest, storage, namespace] => {
                let control = UnixStream::from(broker.as_fd().try_clone_to_owned()?);
                control.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
                broker.write_all(b"SEND_BUNDLE\n")?;
                let file = File::from(atrium_fdpass::recv_fd(control.as_raw_fd())?);
                let mut config = config;
                install_bundle(&mut config, file, digest, storage, Some(namespace))?;
                config
            }
            _ => return Err(err("unavailable extension bootstrap")),
        };
        if *mode == "START_DISPLAY" {
            broker.write_all(b"SEND_FRESCO\n")?;
            let control = UnixStream::from(broker.as_fd().try_clone_to_owned()?);
            control.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
            let socket = UnixStream::from(atrium_fdpass::recv_fd(control.as_raw_fd())?);
            let (viewport, token) = Viewport::open(
                socket,
                config.generation,
                private(&config.path.join("viewport.tsv"))?,
            )?;
            evidence.viewport = Some(viewport);
            writeln!(broker, "READY {:032x}", u128::from_be_bytes(token))?;
        } else {
            broker.write_all(b"READY\n")?;
        }
        serve_socket(
            UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?),
            std::time::Duration::from_secs(10),
            config,
            evidence,
        )
    } else {
        let mut opts = std::collections::HashMap::new();
        let mut pairs = args.chunks_exact(2);
        for pair in &mut pairs {
            if !matches!(
                pair[0].as_str(),
                "--output-dir"
                    | "--token"
                    | "--generation"
                    | "--scene-limit"
                    | "--assets"
                    | "--bundle"
                    | "--digest"
                    | "--storage-limit"
            ) || opts.insert(pair[0].as_str(), pair[1].as_str()).is_some()
            {
                return Err(err("invalid argument"));
            }
        }
        if !pairs.remainder().is_empty() {
            return Err(err("missing argument value"));
        }
        let opt = |k: &str| opts.get(k).copied().ok_or(err("missing argument"));
        let config = configuration(
            PathBuf::from(opt("--output-dir")?),
            opt("--token")?,
            opt("--generation")?,
            opts.get("--scene-limit").copied().unwrap_or("65536"),
        )?;
        let mut config = config;
        if let Some(dir) = opts.get("--assets") {
            let dir = File::open(dir)?;
            if !dir.metadata()?.is_dir() {
                return Err(err("assets is not a directory"));
            }
            config.assets = Some(fresco_3d::Assets::new(dir.into()));
        }
        let config = if ["--bundle", "--digest", "--storage-limit"]
            .iter()
            .any(|key| opts.contains_key(key))
        {
            #[cfg(not(feature = "vulkan-extension"))]
            return Err(err("worker lacks Vulkan extension support"));
            #[cfg(feature = "vulkan-extension")]
            {
                let mut config = config;
                install_bundle(
                    &mut config,
                    File::open(opt("--bundle")?)?,
                    opt("--digest")?,
                    opt("--storage-limit")?,
                    None,
                )?;
                config
            }
        } else {
            config
        };
        let evidence = Evidence::open(config.path.clone())?;
        serve(
            File::from(io::stdin().as_fd().try_clone_to_owned()?),
            File::from(io::stdout().as_fd().try_clone_to_owned()?),
            config,
            evidence,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Every test owns a newly created directory; concurrent test processes
    // must never open or remove another run's evidence.
    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            loop {
                let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("fresco-3d-test-{}-{id}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create private evidence: {e}"),
                }
            }
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn candidate() -> Session {
        use fresco_3d::{
            PhysicalCameraParams, PhysicalEnvironmentParams, PhysicalSurfaceParams, CAMERA,
            ENVIRONMENT, SURFACE,
        };
        use fresco_protocol::{encode, mesh::MeshParams, SceneNodeSetPayload};
        let mut scene = Session::new(4096).unwrap();
        let mesh = MeshParams {
            positions: vec![[2., 0., 0.], [3., 0., 0.], [2., 1., 0.]],
            triangles: vec![[0, 1, 2]],
        };
        let surface = PhysicalSurfaceParams {
            mesh: 1,
            reflectance: [1.; 3],
        };
        let light = PhysicalEnvironmentParams { radiance: [0.5; 3] };
        let camera = PhysicalCameraParams {
            origin: [0., 0., 1.],
            lower_left: [0., 0., 0.],
            horizontal: [1., 0., 0.],
            vertical: [0., 1., 0.],
        };
        for (id, kind, params) in [
            (1, scene_ops::ATRIUM_CORE_MESH, encode(&mesh)),
            (2, SURFACE, encode(&surface)),
            (3, ENVIRONMENT, encode(&light)),
            (4, CAMERA, encode(&camera)),
        ] {
            scene
                .set(&SceneNodeSetPayload {
                    node_id: id,
                    op_id: kind,
                    params: params.unwrap(),
                })
                .unwrap();
        }
        scene
    }

    #[test]
    fn failed_ack_cannot_revoke_a_committed_frame() {
        let ack: Vec<u8> = Header::new(
            CLASS_DISPLAY,
            control::OP_SCENE_FRAME_END,
            flag::IS_RESPONSE,
            16,
        )
        .encode()
        .into_iter()
        .chain(1u64.to_le_bytes())
        .chain(1u64.to_le_bytes())
        .collect();
        // Physical socket breaks mid-payload, diagnostic capture fails after
        // the socket accepted all bytes, or semantic ledger fails after both.
        for (socket_budget, capture_budget, ledger_fails) in
            [(13, 26, false), (26, 13, false), (26, 26, true)]
        {
            let dir = TestDir::new();
            let mut evidence = Evidence::open(dir.0.clone()).unwrap();
            if ledger_fails {
                evidence.ledger = File::open(dir.0.join("receiver.tsv")).unwrap();
            }
            let mut scene = candidate();
            // A sufficiently large sink accepts the entire ACK in two writes. The
            // capture fault then happens after the socket accepted the payload.
            let mut socket = vec![0u8; socket_budget];
            let mut stored = vec![0u8; capture_budget];
            let mut writer = Capture::new(
                io::Cursor::new(socket.as_mut_slice()),
                io::Cursor::new(stored.as_mut_slice()),
            );
            assert!(commit_and_ack(
                &mut scene,
                &[0; 16],
                1,
                0,
                &mut evidence,
                &mut writer,
                &mut Extensions::default()
            )
            .is_err());
            let transferred = writer.transferred as usize;
            let captured = writer.raw.position() as usize;
            assert_eq!(&socket[..transferred], &ack[..socket_budget]);
            assert_eq!(
                &stored[..captured],
                &ack[..socket_budget.min(capture_budget)]
            );
            assert_eq!(scene.version, 1);
            assert!(scene.used() > 0);
            let px = fs::read(dir.0.join("frame-1.rgba32f-le")).unwrap();
            assert_eq!(px.len(), fresco_3d::WIDTH * fresco_3d::HEIGHT * 16);
            assert_eq!(&px[..4], &0.5f32.to_le_bytes());
            assert!(
                fresco_3d::decode_snapshot(&fs::read(dir.0.join("scene-1.postcard")).unwrap())
                    .is_ok()
            );
            assert!(!fs::read(dir.0.join("graph-1.aq")).unwrap().is_empty());
        }
    }

    #[test]
    fn failed_read_keeps_header_and_partial_payload_in_capture() {
        let mut wire = Header::new(
            CLASS_DISPLAY,
            control::OP_SCENE_FRAME_END,
            flag::RESPONSE_EXPECTED,
            32,
        )
        .encode()
        .to_vec();
        wire.extend_from_slice(&[9; 7]);
        let mut reader = Capture::new(std::io::Cursor::new(&wire), Vec::new());
        let mut data = [0; MAX_RECORD];
        assert_eq!(
            envelope::read_message(&mut reader, &mut data)
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(reader.raw, wire);
        assert_eq!(reader.transferred, 17);
    }

    #[test]
    fn app_that_never_reads_acks_releases_worker() {
        use std::time::Duration;
        let dir = TestDir::new();
        let config = Config {
            extensions: Extensions::default(),
            path: dir.0.clone(),
            token: [1; 16],
            generation: 1,
            limit: 65536,
            assets: None,
        };
        let evidence = Evidence::open(dir.0.clone()).unwrap();
        let (mut app, mut worker) = UnixStream::pair().unwrap();
        worker.set_nonblocking(true).unwrap();
        // Saturate just the outgoing direction, first in bulk, then consume
        // any tail space below the stream's low-water mark.
        for fill in [&[0; 8192][..], &[0][..]] {
            loop {
                match worker.write(fill) {
                    Ok(0) => panic!("unexpected zero write"),
                    Ok(_) => (),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("fill send buffer: {e}"),
                }
            }
        }
        worker.set_nonblocking(false).unwrap();
        let hello = Header::new(CLASS_DISPLAY, HELLO, flag::RESPONSE_EXPECTED, 0).encode();
        app.write_all(&hello).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            let result = serve_socket(worker, Duration::from_millis(60), config, evidence);
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(3));
        drop(app);
        join.join().unwrap();
        let error = result.unwrap().unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        assert_eq!(fs::read(dir.0.join("requests.aq")).unwrap(), hello);
        assert!(fs::read(dir.0.join("replies.aq")).unwrap().is_empty());
    }

    fn wire_rpc(
        sock: &mut UnixStream,
        op: u16,
        payload: &[u8],
        expect_error: bool,
    ) -> Vec<u8> {
        let h = Header::new(
            CLASS_DISPLAY,
            op,
            flag::RESPONSE_EXPECTED,
            u32::try_from(payload.len()).unwrap(),
        );
        envelope::write_message(sock, h, payload).unwrap();
        sock.flush().unwrap();
        let mut buf = [0u8; MAX_RECORD];
        let (rh, rp) = envelope::read_message(sock, &mut buf).unwrap();
        assert_eq!(rh.opcode_class, CLASS_DISPLAY);
        assert_eq!(rh.op, op);
        let expected_flags = if expect_error {
            flag::IS_RESPONSE | flag::IS_ERROR
        } else {
            flag::IS_RESPONSE
        };
        assert_eq!(rh.flags, expected_flags, "{}", String::from_utf8_lossy(rp));
        rp.to_vec()
    }

    fn wire_set<T: serde::Serialize>(sock: &mut UnixStream, node_id: u32, op_id: u32, val: T) {
        let payload = fresco_protocol::encode(&fresco_protocol::SceneNodeSetPayload {
            node_id,
            op_id,
            params: fresco_protocol::encode(&val).unwrap(),
        })
        .unwrap();
        let h = Header::new(
            CLASS_DISPLAY,
            control::OP_SCENE_NODE_SET,
            0,
            u32::try_from(payload.len()).unwrap(),
        );
        envelope::write_message(sock, h, &payload).unwrap();
    }

    fn wire_seed_scene(sock: &mut UnixStream, radiance: [f32; 3]) {
        use fresco_3d::{
            PhysicalCameraParams, PhysicalEnvironmentParams, PhysicalSurfaceParams, CAMERA,
            ENVIRONMENT, SURFACE,
        };
        use fresco_protocol::mesh::MeshParams;
        wire_set(
            sock,
            1,
            scene_ops::ATRIUM_CORE_MESH,
            MeshParams {
                positions: vec![[2., 0., 0.], [3., 0., 0.], [2., 1., 0.]],
                triangles: vec![[0, 1, 2]],
            },
        );
        wire_set(
            sock,
            2,
            SURFACE,
            PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [1.; 3],
            },
        );
        wire_set(
            sock,
            3,
            ENVIRONMENT,
            PhysicalEnvironmentParams { radiance },
        );
        wire_set(
            sock,
            4,
            CAMERA,
            PhysicalCameraParams {
                origin: [0., 0., 1.],
                lower_left: [0., 0., 0.],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
        );
    }

    fn wire_commit(
        sock: &mut UnixStream,
        handle: &[u8; 24],
        expected_version: u64,
        expect_error: bool,
    ) -> Vec<u8> {
        let mut payload = Vec::with_capacity(32);
        payload.extend_from_slice(handle);
        payload.extend_from_slice(&expected_version.to_le_bytes());
        wire_rpc(sock, control::OP_SCENE_FRAME_END, &payload, expect_error)
    }

    fn wire_data(sock: &mut UnixStream, node_id: u32, stream: u8, bytes: &[u8]) {
        for chunk in bytes.chunks(4080) {
            let mut payload = node_id.to_le_bytes().to_vec();
            payload.push(stream);
            payload.extend_from_slice(chunk);
            let h = Header::new(
                CLASS_DISPLAY,
                fresco_3d::DATA,
                0,
                u32::try_from(payload.len()).unwrap(),
            );
            envelope::write_message(sock, h, &payload).unwrap();
        }
    }

    #[test]
    fn worker_wire_reports_limits_and_loads_a_mesh_past_the_old_caps() {
        use fresco_3d::{
            GeometryParams, PhysicalCameraParams, PhysicalEnvironmentParams,
            PhysicalSurfaceParams, CAMERA, ENVIRONMENT, GEOMETRY, LIMITS, STREAM_POSITIONS,
            STREAM_TRIANGLES, SURFACE,
        };
        use std::time::Duration;

        let dir = TestDir::new();
        let config = Config {
            extensions: Extensions::default(),
            path: dir.0.clone(),
            token: [0x51; 16],
            generation: 1,
            limit: 1 << 20,
            assets: None,
        };
        let evidence = Evidence::open(dir.0.clone()).unwrap();
        let (mut app, worker) = UnixStream::pair().unwrap();
        app.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let t = std::thread::spawn(move || {
            serve_socket(worker, Duration::from_secs(20), config, evidence).unwrap();
        });
        let handle: [u8; 24] = wire_rpc(&mut app, HELLO, &[], false).try_into().unwrap();

        let limits = wire_rpc(&mut app, LIMITS, &[], false);
        assert_eq!(limits.len(), 28);
        assert_eq!(u32::from_le_bytes(limits[..4].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(limits[8..16].try_into().unwrap()), 1 << 20);

        // A 40 x 40 grid: 1,681 vertices and 3,200 triangles, both far past
        // the 256-vertex and 128-triangle records.
        let n = 40u32;
        let mut positions = Vec::new();
        for y in 0..=n {
            for x in 0..=n {
                for v in [x as f32 / n as f32, y as f32 / n as f32, 0.0] {
                    positions.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        let mut triangles = Vec::new();
        for y in 0..n {
            for x in 0..n {
                let a = y * (n + 1) + x;
                for i in [a, a + 1, a + n + 2, a, a + n + 2, a + n + 1] {
                    triangles.extend_from_slice(&i.to_le_bytes());
                }
            }
        }
        wire_set(
            &mut app,
            1,
            GEOMETRY,
            GeometryParams { vertices: (n + 1) * (n + 1), triangles: n * n * 2, streams: 0 },
        );
        wire_data(&mut app, 1, STREAM_POSITIONS, &positions);
        wire_data(&mut app, 1, STREAM_TRIANGLES, &triangles);
        wire_set(&mut app, 2, SURFACE, PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] });
        wire_set(&mut app, 3, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [1.; 3] });
        wire_set(
            &mut app,
            4,
            CAMERA,
            PhysicalCameraParams {
                origin: [0.5, 0.5, 1.],
                lower_left: [0., 0., 0.],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
        );
        let ack = wire_commit(&mut app, &handle, 0, false);
        assert_eq!(&ack[..8], &1u64.to_le_bytes());

        // Data for a committed geometry poisons only the transaction it is in.
        wire_data(&mut app, 1, STREAM_POSITIONS, &positions[..12]);
        assert_eq!(wire_commit(&mut app, &handle, 1, true), b"invalid");
        let ack = wire_commit(&mut app, &handle, 1, false);
        assert_eq!(&ack[..8], &2u64.to_le_bytes());

        // A limits query takes no payload.
        assert_eq!(wire_rpc(&mut app, LIMITS, &[0], true), b"unsupported");
        wire_rpc(&mut app, QUIT, &[], false);
        t.join().unwrap();
    }

    #[test]
    fn worker_wire_takes_new_rows_for_a_batch_and_refuses_rows_it_does_not_have() {
        use fresco_3d::{
            BatchParams, GeometryParams, MaterialParams, PhysicalCameraParams, PhysicalEnvironmentParams, BATCH,
            CAMERA, ENVIRONMENT, GEOMETRY, MATERIAL, ROWS, STREAM_POSITIONS, STREAM_ROWS, STREAM_TRIANGLES,
        };
        use std::time::Duration;

        let dir = TestDir::new();
        let config = Config {
            extensions: Extensions::default(),
            path: dir.0.clone(),
            token: [0x52; 16],
            generation: 1,
            limit: 1 << 20,
            assets: None,
        };
        let evidence = Evidence::open(dir.0.clone()).unwrap();
        let (mut app, worker) = UnixStream::pair().unwrap();
        app.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let t = std::thread::spawn(move || {
            serve_socket(worker, Duration::from_secs(20), config, evidence).unwrap();
        });
        let handle: [u8; 24] = wire_rpc(&mut app, HELLO, &[], false).try_into().unwrap();

        let floats = |values: &[f32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
        // A row that puts the mesh at (x, 0, 0), untinted.
        let row = |x: f32| {
            let mut row = floats(&[1., 0., 0., x, 0., 1., 0., 0., 0., 0., 1., 0.]);
            row.extend_from_slice(&[255; 4]);
            row
        };
        let rows = |node: u32, first: u32, rows: &[Vec<u8>]| {
            let mut payload = node.to_le_bytes().to_vec();
            payload.extend_from_slice(&first.to_le_bytes());
            rows.iter().for_each(|row| payload.extend_from_slice(row));
            payload
        };
        let send_rows = |app: &mut UnixStream, payload: &[u8]| {
            let h = Header::new(CLASS_DISPLAY, ROWS, 0, u32::try_from(payload.len()).unwrap());
            envelope::write_message(app, h, payload).unwrap();
        };

        wire_set(&mut app, 1, GEOMETRY, GeometryParams { vertices: 3, triangles: 1, streams: 0 });
        wire_data(&mut app, 1, STREAM_POSITIONS, &floats(&[0., 0., 0., 0.1, 0., 0., 0., 0.1, 0.]));
        wire_data(&mut app, 1, STREAM_TRIANGLES, &[0u32, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>());
        wire_set(&mut app, 2, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 });
        wire_set(&mut app, 3, BATCH, BatchParams { geometry: 1, material: 2, rows: 3 });
        wire_data(&mut app, 3, STREAM_ROWS, &[row(0.1), row(0.3), row(0.5)].concat());
        wire_set(&mut app, 4, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [1.; 3] });
        wire_set(
            &mut app,
            5,
            CAMERA,
            PhysicalCameraParams {
                origin: [0.5, 0.5, 1.],
                lower_left: [0., 0., 0.],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
        );
        let ack = wire_commit(&mut app, &handle, 0, false);
        assert_eq!(&ack[..8], &1u64.to_le_bytes());

        // New rows for rows the batch has are a version like any other.
        send_rows(&mut app, &rows(3, 1, &[row(0.4), row(0.6)]));
        let ack = wire_commit(&mut app, &handle, 1, false);
        assert_eq!(&ack[..8], &2u64.to_le_bytes());

        // Each of these is refused at its commit, not dropped: rows for a
        // node that is no batch, for a node that is not there, past the
        // batch's last row, starting past it, a row cut short, and a row
        // that is not a placement. The transaction after each is whole.
        let mut flattened = row(0.2);
        flattened[..4].copy_from_slice(&0f32.to_le_bytes());
        let cut = rows(3, 0, &[row(0.2)]);
        let refused = [
            rows(1, 0, &[row(0.2)]),
            rows(99, 0, &[row(0.2)]),
            rows(3, 2, &[row(0.2), row(0.2)]),
            rows(3, 3, &[row(0.2)]),
            rows(3, u32::MAX, &[row(0.2), row(0.2)]),
            cut[..cut.len() - 1].to_vec(),
            rows(3, 0, &[flattened]),
            rows(3, 0, &[]),
            vec![3, 0, 0],
        ];
        for (i, payload) in refused.iter().enumerate() {
            send_rows(&mut app, payload);
            assert_eq!(wire_commit(&mut app, &handle, 2 + i as u64, true), b"invalid", "case {i}");
            // Nothing of the refused transaction is left: the same version
            // commits again with nothing staged, and goes no further.
            send_rows(&mut app, &rows(3, 0, &[row(0.1)]));
            let ack = wire_commit(&mut app, &handle, 2 + i as u64, false);
            assert_eq!(&ack[..8], &(3 + i as u64).to_le_bytes(), "case {i}");
        }
        wire_rpc(&mut app, QUIT, &[], false);
        t.join().unwrap();
    }

    #[test]
    fn worker_wire_loads_a_geometry_by_hash_from_its_asset_directory() {
        use fresco_3d::{
            cook_geometry, GeometryAssetParams, PhysicalSurfaceParams, GEOMETRY_ASSET, SURFACE,
        };
        use std::time::Duration;

        let store = TestDir::new();
        let cooked = cook_geometry(
            &[[2., 0., 0.], [3., 0., 0.], [2., 1., 0.], [3., 1., 0.]],
            &[[0, 1, 2], [1, 3, 2]],
            None,
            None,
        )
        .unwrap();
        let hash = aqueduct::cas::hash(&cooked);
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        fs::write(store.0.join(name), &cooked).unwrap();

        let dir = TestDir::new();
        let config = Config {
            extensions: Extensions::default(),
            path: dir.0.clone(),
            token: [0x53; 16],
            generation: 1,
            limit: 65536,
            assets: Some(fresco_3d::Assets::new(File::open(&store.0).unwrap().into())),
        };
        let evidence = Evidence::open(dir.0.clone()).unwrap();
        let (mut app, worker) = UnixStream::pair().unwrap();
        app.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let t = std::thread::spawn(move || {
            serve_socket(worker, Duration::from_secs(20), config, evidence).unwrap();
        });
        let handle: [u8; 24] = wire_rpc(&mut app, HELLO, &[], false).try_into().unwrap();

        // The seed scene's mesh node 1 is left unused; the surface names the asset.
        wire_seed_scene(&mut app, [1.; 3]);
        wire_set(&mut app, 7, GEOMETRY_ASSET, GeometryAssetParams { hash });
        wire_set(&mut app, 2, SURFACE, PhysicalSurfaceParams { mesh: 7, reflectance: [0.5; 3] });
        let ack = wire_commit(&mut app, &handle, 0, false);
        assert_eq!(&ack[..8], &1u64.to_le_bytes());
        // The record that asked for it is 37 bytes of parameters, not the mesh.
        let graph = fs::read(dir.0.join("graph-1.aq")).unwrap();
        assert!(graph.windows(32).any(|w| w == hash));
        assert!(graph.len() < 600, "{}", graph.len());

        // A hash the directory does not hold fails that commit only.
        wire_set(&mut app, 8, GEOMETRY_ASSET, GeometryAssetParams { hash: [9; 32] });
        assert_eq!(wire_commit(&mut app, &handle, 1, true), b"unavailable");
        let ack = wire_commit(&mut app, &handle, 1, false);
        assert_eq!(&ack[..8], &2u64.to_le_bytes());

        wire_rpc(&mut app, QUIT, &[], false);
        t.join().unwrap();
    }

    #[test]
    fn worker_wire_acknowledges_an_accept_before_its_frame() {
        use fresco_3d::{PhysicalEnvironmentParams, ACCEPT, ENVIRONMENT, FRAME};
        use std::time::Duration;

        let dir = TestDir::new();
        let config = Config {
            extensions: Extensions::default(),
            path: dir.0.clone(),
            token: [0x52; 16],
            generation: 1,
            limit: 65536,
            assets: None,
        };
        let evidence = Evidence::open(dir.0.clone()).unwrap();
        let (mut app, worker) = UnixStream::pair().unwrap();
        app.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let t = std::thread::spawn(move || {
            serve_socket(worker, Duration::from_secs(20), config, evidence).unwrap();
        });
        let handle: [u8; 24] = wire_rpc(&mut app, HELLO, &[], false).try_into().unwrap();
        let accept = |app: &mut UnixStream, expected: u64| {
            let mut payload = handle.to_vec();
            payload.extend_from_slice(&expected.to_le_bytes());
            let h = Header::new(CLASS_DISPLAY, ACCEPT, flag::RESPONSE_EXPECTED, 32);
            envelope::write_message(app, h, &payload).unwrap();
        };
        // The next message from the worker: (op, flags, payload as u64s).
        let next = |app: &mut UnixStream| {
            let mut buf = [0u8; MAX_RECORD];
            let (h, p) = envelope::read_message(app, &mut buf).unwrap();
            let words: Vec<u64> = p
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect();
            (h.op, h.flags, words)
        };

        // The acknowledgement comes first and no frame file exists for it to
        // have waited on; the frame event follows and names the version.
        wire_seed_scene(&mut app, [0.5; 3]);
        accept(&mut app, 0);
        assert_eq!(next(&mut app), (ACCEPT, flag::IS_RESPONSE, vec![1]));
        assert_eq!(next(&mut app), (FRAME, 0, vec![1, 1]));
        assert!(dir.0.join("frame-1.rgba32f-le").exists());

        // Three accepts sent together: each is acknowledged in order, and the
        // frames shown never go back and end at the newest version.
        for (expected, radiance) in [(1, 0.1), (2, 0.2), (3, 0.3)] {
            wire_set(&mut app, 3, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [radiance; 3] });
            accept(&mut app, expected);
        }
        let (mut acks, mut shown) = (Vec::new(), Vec::new());
        while shown.last() != Some(&4) {
            match next(&mut app) {
                (ACCEPT, f, v) if f == flag::IS_RESPONSE => acks.push(v[0]),
                (FRAME, 0, v) => {
                    assert!(dir.0.join(format!("frame-{}.rgba32f-le", v[0])).exists());
                    assert_eq!(v[1], 2 + shown.len() as u64);
                    shown.push(v[0]);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(acks, [2, 3, 4]);
        assert!(shown.windows(2).all(|w| w[0] < w[1]), "{shown:?}");

        // A stale or forged accept is refused and owes no frame.
        accept(&mut app, 1);
        let (op, flags, _) = next(&mut app);
        assert_eq!((op, flags), (ACCEPT, flag::IS_RESPONSE | flag::IS_ERROR));
        let h = Header::new(CLASS_DISPLAY, ACCEPT, flag::RESPONSE_EXPECTED, 32);
        envelope::write_message(&mut app, h, &[0; 32]).unwrap();
        let (op, flags, _) = next(&mut app);
        assert_eq!((op, flags), (ACCEPT, flag::IS_RESPONSE | flag::IS_ERROR));

        // An accept still undrawn at QUIT is drawn before the worker goes.
        wire_set(&mut app, 3, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [0.9; 3] });
        accept(&mut app, 4);
        let h = Header::new(CLASS_DISPLAY, QUIT, flag::RESPONSE_EXPECTED, 0);
        envelope::write_message(&mut app, h, &[]).unwrap();
        assert_eq!(next(&mut app), (ACCEPT, flag::IS_RESPONSE, vec![5]));
        let mut last = next(&mut app);
        if last.0 == FRAME {
            assert_eq!(last.2[0], 5);
            last = next(&mut app);
        }
        assert_eq!((last.0, last.1), (QUIT, flag::IS_RESPONSE));
        t.join().unwrap();
        assert!(dir.0.join("frame-5.rgba32f-le").exists());
    }

    #[test]
    fn worker_wire_enforces_title_boundary_public_only_and_generation_roll() {
        use fresco_3d::{
            AuthorizedOperation, ColourParams, OperationScope, OperationTable, COLOUR, HEIGHT,
            NEGOTIATE, WIDTH,
        };
        use std::time::Duration;

        let public_op = AuthorizedOperation::new(
            [0x11; 32],
            "org.atrium.fresco.colour",
            COLOUR,
            1,
            OperationScope::Public,
        )
        .unwrap();
        let restricted_op = AuthorizedOperation::new(
            [0x22; 32],
            "com.vendor.preserve",
            COLOUR,
            1,
            OperationScope::VendorShared,
        )
        .unwrap();

        let owner_token = [0x42; 16];

        // Start generation-1 worker authorized ONLY for the public swizzle op.
        let mut table_g1 = OperationTable::new(owner_token, 1).unwrap();
        table_g1.register(public_op.clone()).unwrap();
        // Attempting to register the colliding restricted op on the same worker fails.
        assert!(table_g1.register(restricted_op.clone()).is_err());

        let ext_g1 = Extensions::with_test_table(table_g1, |s, gain, _| {
            let [r, g, b] = s.environment.radiance.map(|c| c * gain);
            Ok(vec![[b, g, r, 1.0]; WIDTH * HEIGHT])
        });
        assert_eq!(ext_g1.discover(), &[public_op.clone()]);

        let dir1 = TestDir::new();
        let config1 = Config {
            extensions: ext_g1,
            path: dir1.0.clone(),
            token: owner_token,
            generation: 1,
            limit: 65536,
            assets: None,
        };
        let evidence1 = Evidence::open(dir1.0.clone()).unwrap();
        let (mut app1, worker1) = UnixStream::pair().unwrap();
        app1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t1 = std::thread::spawn(move || {
            serve_socket(worker1, Duration::from_secs(5), config1, evidence1).unwrap();
        });

        let handle_g1: [u8; 24] = wire_rpc(&mut app1, HELLO, &[], false)
            .try_into()
            .unwrap();
        assert_eq!(&handle_g1[..16], &owner_token);
        assert_eq!(&handle_g1[16..], &1u64.to_le_bytes());

        // Public-only worker refuses restricted digest on NEGOTIATE.
        assert_eq!(
            wire_rpc(&mut app1, NEGOTIATE, &restricted_op.negotiate_request(), true),
            b"unavailable"
        );
        // Public digest succeeds.
        let binding_g1: [u8; 32] =
            wire_rpc(&mut app1, NEGOTIATE, &public_op.negotiate_request(), false)
                .try_into()
                .unwrap();

        // Commit frame 1 using the authorized public binding.
        wire_seed_scene(&mut app1, [0.75, 0.5, 0.25]);
        wire_set(
            &mut app1,
            5,
            COLOUR,
            ColourParams {
                binding: binding_g1,
                gain: 0.5,
            },
        );
        let ack1 = wire_commit(&mut app1, &handle_g1, 0, false);
        assert_eq!(&ack1[..8], &1u64.to_le_bytes());
        let frame1 = fs::read(dir1.0.join("frame-1.rgba32f-le")).unwrap();
        // Swizzle output: [b, g, r, 1] = [0.125, 0.25, 0.375, 1.0].
        assert_eq!(&frame1[0..4], &0.125f32.to_le_bytes());
        assert_eq!(&frame1[4..8], &0.25f32.to_le_bytes());
        assert_eq!(&frame1[8..12], &0.375f32.to_le_bytes());

        // Now try a restricted/forged binding + radiance edit -> rejected without scene mutation.
        wire_set(
            &mut app1,
            3,
            fresco_3d::ENVIRONMENT,
            fresco_3d::PhysicalEnvironmentParams {
                radiance: [0.9, 0.1, 0.1],
            },
        );
        wire_set(
            &mut app1,
            5,
            COLOUR,
            ColourParams {
                binding: [0xee; 32],
                gain: 1.0,
            },
        );
        assert_eq!(wire_commit(&mut app1, &handle_g1, 1, true), b"unavailable");
        assert!(!dir1.0.join("frame-2.rgba32f-le").exists());

        // Subsequent commit with no new edits re-renders original committed scene unchanged!
        let ack2 = wire_commit(&mut app1, &handle_g1, 1, false);
        assert_eq!(&ack2[..8], &2u64.to_le_bytes());
        let frame2 = fs::read(dir1.0.join("frame-2.rgba32f-le")).unwrap();
        assert_eq!(frame2, frame1);

        assert!(wire_rpc(&mut app1, QUIT, &[], false).is_empty());
        t1.join().unwrap();

        // Start generation-2 replacement worker (same owner_token, generation rolled to 2).
        let mut table_g2 = OperationTable::new(owner_token, 2).unwrap();
        table_g2.register(public_op.clone()).unwrap();
        let ext_g2 = Extensions::with_test_table(table_g2, |s, gain, _| {
            let [r, g, b] = s.environment.radiance.map(|c| c * gain);
            Ok(vec![[b, g, r, 1.0]; WIDTH * HEIGHT])
        });
        let dir2 = TestDir::new();
        let config2 = Config {
            extensions: ext_g2,
            path: dir2.0.clone(),
            token: owner_token,
            generation: 2,
            limit: 65536,
            assets: None,
        };
        let evidence2 = Evidence::open(dir2.0.clone()).unwrap();
        let (mut app2, worker2) = UnixStream::pair().unwrap();
        app2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t2 = std::thread::spawn(move || {
            serve_socket(worker2, Duration::from_secs(5), config2, evidence2).unwrap();
        });

        let handle_g2: [u8; 24] = wire_rpc(&mut app2, HELLO, &[], false)
            .try_into()
            .unwrap();
        assert_eq!(&handle_g2[..16], &owner_token);
        assert_eq!(&handle_g2[16..], &2u64.to_le_bytes());

        // Old generation-1 commit handle is rejected.
        assert_eq!(wire_commit(&mut app2, &handle_g1, 0, true), b"unavailable");

        // Negotiate fresh generation-2 binding (distinct from generation 1).
        let binding_g2: [u8; 32] =
            wire_rpc(&mut app2, NEGOTIATE, &public_op.negotiate_request(), false)
                .try_into()
                .unwrap();
        assert_ne!(binding_g2, binding_g1);

        // Old generation-1 binding submitted on generation 2 is rejected without scene changes.
        wire_seed_scene(&mut app2, [0.75, 0.5, 0.25]);
        wire_set(
            &mut app2,
            5,
            COLOUR,
            ColourParams {
                binding: binding_g1,
                gain: 0.5,
            },
        );
        assert_eq!(wire_commit(&mut app2, &handle_g2, 0, true), b"unavailable");
        assert!(!dir2.0.join("frame-1.rgba32f-le").exists());

        // Fresh generation-2 binding succeeds and produces the expected frame.
        wire_seed_scene(&mut app2, [0.75, 0.5, 0.25]);
        wire_set(
            &mut app2,
            5,
            COLOUR,
            ColourParams {
                binding: binding_g2,
                gain: 0.5,
            },
        );
        let ack_g2 = wire_commit(&mut app2, &handle_g2, 0, false);
        assert_eq!(&ack_g2[..8], &1u64.to_le_bytes());
        assert_eq!(fs::read(dir2.0.join("frame-1.rgba32f-le")).unwrap(), frame1);

        assert!(wire_rpc(&mut app2, QUIT, &[], false).is_empty());
        t2.join().unwrap();
    }
}
