//! Per-app executor jails (docs/spec/tier2-robust-access.md §4).
//!
//! App GPU work is app-supplied code (Tier-2 shaders run as native
//! code) and app-supplied resource ids, so apps must not share an
//! executor. In broker mode (`--transport broker`) this process only
//! accepts connections: it never reads a byte from a client. Each
//! connection is handed, as stdin, to a worker of its own:
//!
//! - by default a one-shot jail of [`WORKER_APP`] from portcullisd
//!   (the system policy's worker rule picks its uid; its bundle sets
//!   its memory cap). If portcullisd can't start it, the client is
//!   refused: the broker fails closed, never runs an unconfined worker;
//! - `AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined` runs this binary again
//!   with `--transport stdin` and the broker's other arguments, for
//!   development and tests only.
//!
//! With `AQUEDUCT_GPU_WORKER_DEVICE=minted` a jailed worker also gets a
//! GPU device descriptor of its own at fd 3, minted for the client's uid
//! from the control node, which only the broker can open. The worker's
//! jail has no GPU node in its `/dev`. If the mint fails the client is
//! refused. The descriptor is minted with limits on its buffers, queues,
//! address spaces and objects ([`ClientLimits`], or
//! `AQUEDUCT_GPU_CLIENT_LIMITS=BYTES,QUEUES,VMS,OBJECTS`).
//!
//! Every mint names the client's uid and its jail, and a driver that does
//! not report `FEAT_RESET_CHARGED` and `FEAT_ACCOUNT_PER_JAIL` gets no
//! client: the mint is refused. One person holds at most
//! [`MAX_WORKERS_PER_UID`] jails' devices at once.
//!
//! Which of the two a broker uses is chosen once, when it starts
//! ([`choose_device`]): the GPU where its driver isolates its clients and
//! minted descriptors have been proven ([`PROVEN_GPUS`]), the CPU executor
//! otherwise, with the reason logged. `AQUEDUCT_GPU_WORKER_DEVICE=minted`
//! insists on the GPU and `=cpu` on the CPU executor. A client is never
//! moved from one to the other: where the GPU was chosen, a failed mint
//! refuses the client.
//!
//! A worker (`--transport stdin`) serves exactly one session on fd 0
//! and exits when the client hangs up, which ends its jail.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::collections::HashMap;

use anyhow::{Context, Result};

/// The worker bundle the broker asks portcullisd for by default.
pub const WORKER_APP: &str = "org.atrium.aqueduct.gpu";

/// The bundle whose jails are the per-app executors on the GPU itself,
/// each on a device descriptor minted for its client.
pub const DEVICE_WORKER_APP: &str = "org.atrium.aqueduct.gpu-direct";

/// The GPUs on which minted descriptors have been run through the gate
/// (limits, charged resets, a held-back game): instruction set family and
/// the architecture's revision, as the driver reports them. A driver for
/// anything else is not asked for a client, whatever features it claims.
pub const PROVEN_GPUS: &[(u32, u32)] = &[(4, 0x1036)];

/// What the broker's workers draw with.
#[derive(Debug, PartialEq, Eq)]
pub enum Chosen {
    /// The GPU, each worker on a descriptor minted for its client.
    Device,
    /// The CPU executor, and why not the GPU.
    Cpu(String),
}

/// Choose, once, when the broker starts. `asked` is
/// `AQUEDUCT_GPU_WORKER_DEVICE`: unset takes the GPU when `probe` finds
/// one whose driver isolates its clients and the CPU executor otherwise;
/// `minted` insists on the GPU and is an error without it; `cpu` insists
/// on the CPU executor and does not probe. There is no choice per client:
/// once the GPU is chosen, a client whose mint fails is refused, never
/// moved to the CPU.
pub fn choose_device(asked: Option<&str>, probe: impl FnOnce() -> std::result::Result<(), String>) -> std::result::Result<Chosen, String> {
    match asked {
        Some("cpu") => Ok(Chosen::Cpu("AQUEDUCT_GPU_WORKER_DEVICE=cpu".into())),
        Some("minted") => probe()
            .map(|()| Chosen::Device)
            .map_err(|why| format!("AQUEDUCT_GPU_WORKER_DEVICE=minted, but {why}")),
        Some("") | None => Ok(probe().map_or_else(Chosen::Cpu, |()| Chosen::Device)),
        Some(other) => Err(format!("AQUEDUCT_GPU_WORKER_DEVICE={other}: expected minted, cpu or unset")),
    }
}

/// Whether minted descriptors have been proven on a GPU of this family
/// and revision.
pub fn proven_gpu(family: u32, revision: u32) -> bool {
    PROVEN_GPUS.contains(&(family, revision))
}

/// Whether this machine has a GPU the broker may mint from: its control
/// node opens, the driver says it isolates its clients, and the GPU is
/// one minted descriptors were proven on.
#[cfg(target_os = "freebsd")]
pub fn probe_device() -> std::result::Result<(), String> {
    use atrium_gpu::amd::{GpuCtl, ISA_AMD_RDNA2};
    const _: () = assert!(PROVEN_GPUS[0].0 == ISA_AMD_RDNA2);
    let ctl = GpuCtl::open().map_err(|e| format!("the GPU control node does not open ({e})"))?;
    let caps = ctl.caps().map_err(|e| format!("the GPU driver does not say what it isolates ({e})"))?;
    isolates_clients(caps.features)?;
    if !proven_gpu(caps.isa_family, caps.isa_revision) {
        return Err(format!(
            "minted descriptors are not proven on this GPU ({}, family {}, revision {:#x})",
            caps.isa_name, caps.isa_family, caps.isa_revision
        ));
    }
    Ok(())
}

/// Whether this machine has a GPU the broker may mint from: FreeBSD's
/// driver only.
#[cfg(not(target_os = "freebsd"))]
pub fn probe_device() -> std::result::Result<(), String> {
    Err("minting a GPU device descriptor needs the FreeBSD GPU driver".into())
}

/// Most workers alive at once.
pub const MAX_WORKERS: usize = 64;
/// Most workers alive at once for one client uid.
pub const MAX_WORKERS_PER_UID: usize = 16;

/// How a worker is started.
#[derive(Debug, Clone)]
pub enum WorkerLaunch {
    /// One-shot jail of this bundle id from portcullisd (production).
    Portcullisd {
        /// The worker bundle's app id.
        app: String,
        /// Mint each worker a GPU device descriptor and pass it at fd 3.
        device: bool,
        /// What a minted descriptor may hold.
        limits: ClientLimits,
        /// Why workers get no device, when they get none.
        why_not: Option<String>,
    },
    /// This binary with these arguments (unconfined; development only).
    Unconfined {
        /// The binary to run.
        exe: PathBuf,
        /// Its arguments.
        args: Vec<String>,
    },
}

/// What one client's minted device descriptor may hold; the driver
/// refuses anything past it. Every field is asked for: the broker never
/// leaves a limit to the driver's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientLimits {
    /// Bytes of buffers.
    pub bytes: u64,
    /// Queues.
    pub queues: u32,
    /// Address spaces.
    pub vms: u32,
    /// Driver objects of every kind.
    pub objects: u32,
}

impl Default for ClientLimits {
    fn default() -> Self {
        ClientLimits { bytes: 1 << 30, queues: 4, vms: 2, objects: 4096 }
    }
}

impl std::fmt::Display for ClientLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes, {} queues, {} address spaces, {} objects", self.bytes, self.queues, self.vms, self.objects)
    }
}

impl ClientLimits {
    /// `BYTES,QUEUES,VMS,OBJECTS`, each a positive number: zero would ask
    /// the driver for its default, which is not a limit the broker chose.
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.split(',').collect();
        let [bytes, queues, vms, objects] = parts.as_slice() else {
            anyhow::bail!("expected BYTES,QUEUES,VMS,OBJECTS");
        };
        let limits = ClientLimits {
            bytes: bytes.parse().context("bytes")?,
            queues: queues.parse().context("queues")?,
            vms: vms.parse().context("address spaces")?,
            objects: objects.parse().context("objects")?,
        };
        if limits.bytes == 0 || limits.queues == 0 || limits.vms == 0 || limits.objects == 0 {
            anyhow::bail!("every limit must be more than zero");
        }
        Ok(limits)
    }
}

impl WorkerLaunch {
    /// From the environment, see the module docs. `worker_args` are the
    /// arguments an unconfined worker gets.
    pub fn from_env(worker_args: Vec<String>) -> Result<Self> {
        match std::env::var("AQUEDUCT_GPU_WORKER_LAUNCHER").ok().as_deref() {
            Some("unconfined") => {
                let exe = std::env::current_exe().context("current_exe")?;
                log::warn!("broker: workers are NOT confined \
                            (AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined)");
                Ok(WorkerLaunch::Unconfined { exe, args: worker_args })
            }
            Some("") | None => {
                let asked = std::env::var("AQUEDUCT_GPU_WORKER_DEVICE").ok().filter(|s| !s.is_empty());
                let named = std::env::var("AQUEDUCT_GPU_WORKER_APP").ok().filter(|s| !s.is_empty());
                let chosen = match (asked.as_deref(), &named) {
                    // A worker bundle named without a word about a device
                    // takes none: the broker does not guess that a bundle
                    // it did not choose wants a descriptor at fd 3.
                    (None, Some(app)) => Chosen::Cpu(format!(
                        "AQUEDUCT_GPU_WORKER_APP={app} is set and AQUEDUCT_GPU_WORKER_DEVICE is not")),
                    (asked, _) => choose_device(asked, probe_device).map_err(anyhow::Error::msg)?,
                };
                let (device, why_not) = match chosen {
                    Chosen::Device => (true, None),
                    Chosen::Cpu(why) => {
                        // Said aloud: a seat that draws on the CPU when it
                        // has a GPU should be able to find out why.
                        log::warn!("broker: workers get no GPU device: {why}");
                        (false, Some(why))
                    }
                };
                let app = named.unwrap_or_else(|| if device { DEVICE_WORKER_APP } else { WORKER_APP }.to_string());
                match portcullis_ipc::resolve_socket_path() {
                    Some(p) => log::info!("broker: workers are {app} jails from portcullisd ({p})"),
                    None => log::warn!("broker: portcullisd's socket is missing; \
                                        every client is refused until it is there"),
                }
                if device {
                    log::info!("broker: each worker gets a minted GPU device descriptor at fd 3");
                }
                let limits = match std::env::var("AQUEDUCT_GPU_CLIENT_LIMITS") {
                    Ok(text) if !text.is_empty() => ClientLimits::parse(&text)
                        .with_context(|| format!("AQUEDUCT_GPU_CLIENT_LIMITS={text}"))?,
                    _ => ClientLimits::default(),
                };
                if device {
                    log::info!("broker: a minted descriptor may hold {limits}");
                }
                Ok(WorkerLaunch::Portcullisd { app, device, limits, why_not })
            }
            Some(other) => anyhow::bail!(
                "AQUEDUCT_GPU_WORKER_LAUNCHER={other}: expected unconfined or unset"),
        }
    }
}

/// The file beside the broker's socket that says, in one line, what its
/// workers draw with: a person, or a settings page, reads it there.
pub const DRAWING_FILE: &str = "drawing";

impl WorkerLaunch {
    /// One line on what this broker's workers draw with, and why not the
    /// GPU when they do not.
    pub fn drawing(&self) -> String {
        match self {
            WorkerLaunch::Portcullisd { app, device: true, limits, .. } => {
                format!("gpu: each app's executor is a jail of {app} on its own device descriptor ({limits})")
            }
            WorkerLaunch::Portcullisd { app, why_not, .. } => format!(
                "cpu: each app's executor is a jail of {app} with no GPU device: {}",
                why_not.as_deref().unwrap_or("none was asked for")
            ),
            WorkerLaunch::Unconfined { .. } => "unconfined: workers are plain processes (development only)".into(),
        }
    }
}

/// Write `line` as the broker's [`DRAWING_FILE`] beside `socket`: a fresh
/// file moved into place, so a reader never sees half of one. The
/// directory is the broker's own.
fn say_drawing(socket: &Path, line: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = socket.parent().ok_or_else(|| io::Error::other("the socket has no directory"))?;
    let fresh = dir.join(format!(".{DRAWING_FILE}.{}", std::process::id()));
    let _ = std::fs::remove_file(&fresh);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&fresh)?;
    writeln!(file, "{line}")?;
    std::fs::rename(&fresh, dir.join(DRAWING_FILE))
}

/// A running worker.
enum Proc {
    Child(Child),
    /// portcullisd answers on `sock` when the jail ends, and ends the
    /// jail if we hang up on it.
    Jail { sock: UnixStream, exited: Arc<AtomicBool> },
}

impl Proc {
    fn spawn(launch: &WorkerLaunch, instance: &str, uid: u32, client: UnixStream) -> io::Result<Proc> {
        match launch {
            WorkerLaunch::Unconfined { exe, args } => {
                let mut cmd = Command::new(exe);
                cmd.args(args)
                    .stdin(Stdio::from(OwnedFd::from(client)))
                    .stdout(Stdio::null());
                #[cfg(target_os = "freebsd")]
                let minted_gpu = if args.iter().any(|a| a == "rdna4-direct") {
                    match atrium_gpu::amd::GpuCtl::open().and_then(|ctl| {
                        let quota = atrium_gpu::amd::Quota::default();
                        ctl.client_open(uid as i32, 0, 100, quota)
                    }) {
                        Ok(gpu) => {
                            let fd = gpu.as_raw_fd();
                            // SAFETY: `fd` is a valid owned device fd open in this process;
                            // clearing FD_CLOEXEC passes the minted ClientFile across execve
                            // before this parent drops its copy right after spawn.
                            let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
                            if rc >= 0 {
                                cmd.env("ATRIUM_GPU_DEVICE_FD", fd.to_string())
                                    .env("ATRIUM_GPU_CAPSICUM", "1");
                                Some(gpu)
                            } else {
                                log::warn!(
                                    "broker: fcntl(F_SETFD, 0) failed for minted GPU fd: {}",
                                    io::Error::last_os_error()
                                );
                                cmd.env("ATRIUM_GPU_CAPSICUM", "1");
                                None
                            }
                        }
                        Err(e) => {
                            log::warn!(
                                "broker: GpuCtl client_open(uid={uid}) failed ({e}); \
                                 worker will open device directly before Capsicum"
                            );
                            cmd.env("ATRIUM_GPU_CAPSICUM", "1");
                            None
                        }
                    }
                } else {
                    None
                };
                #[cfg(not(target_os = "freebsd"))]
                let _ = uid;
                let child = cmd.spawn()?;
                #[cfg(target_os = "freebsd")]
                drop(minted_gpu);
                Ok(Proc::Child(child))
            }
            WorkerLaunch::Portcullisd { app, device, limits, .. } => {
                let minted = if *device {
                    // The device is accounted to the client's jail (GPU
                    // ABI: the accounting jail), which the client cannot
                    // choose. A client whose jail can't be read gets none.
                    let jail = portcullis_ipc::peer_jid(&client).ok_or_else(|| {
                        io::Error::other(format!("uid {uid}: the client's jail could not be read"))
                    })?;
                    // Jail 0 is the host and the broker's own account:
                    // a client there would draw outside every per-jail
                    // limit, and a reused pid reads as the host too.
                    if jail == 0 {
                        return Err(io::Error::other(format!("uid {uid}: the client is not in a jail")));
                    }
                    // The driver holds a person back by uid, so a mint
                    // names the client's own: never root's, whose account
                    // the host's own mints share.
                    if uid == 0 {
                        return Err(io::Error::other("uid 0: no minted device for root"));
                    }
                    Some(mint_device(uid, jail, *limits)?)
                } else {
                    None
                };
                jail(app, instance, client.into(), minted)
            }
        }
    }

    fn describe(&self) -> String {
        match self {
            Proc::Child(c) => format!("pid {}", c.id()),
            Proc::Jail { .. } => "jail".into(),
        }
    }

    /// Block until the worker is gone.
    fn wait(&mut self) {
        match self {
            Proc::Child(c) => { let _ = c.wait(); }
            Proc::Jail { exited, sock } => {
                while !exited.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                let _ = sock.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

/// A minted GPU device descriptor, closed here once it is passed on.
pub type Minted = Box<dyn AsRawFd>;

/// What a driver must report before the broker mints from it: it charges
/// a reset to the client that caused it (bit 5) and keeps one account per
/// client jail (bit 6).
pub const ISOLATING_FEATURES: u32 = 1 << 5 | 1 << 6;

/// Whether a driver reporting `features` keeps one client from taking the
/// GPU from the others. Without either bit there is no minted device.
pub fn isolates_clients(features: u32) -> Result<(), String> {
    if features & ISOLATING_FEATURES == ISOLATING_FEATURES {
        Ok(())
    } else {
        Err(format!(
            "the GPU driver lacks charged resets or per-jail accounts (features {features:#x}): no minted device"
        ))
    }
}

/// Runs `step` until it answers anything but `EBUSY`, pausing between
/// tries, for at most `wait`. The driver answers `EBUSY` while it holds a
/// client back after a reset, so that is a wait and not a failure; once
/// `wait` has passed the `EBUSY` is the answer.
pub fn wait_out_busy<T>(
    wait: std::time::Duration,
    pause: std::time::Duration,
    mut step: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let started = std::time::Instant::now();
    let mut said = false;
    loop {
        match step() {
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && started.elapsed() < wait => {
                if !said {
                    log::warn!("the GPU driver is holding this client back (EBUSY); waiting");
                    said = true;
                }
                std::thread::sleep(pause);
            }
            other => return other,
        }
    }
}

/// A GPU device descriptor for one client, from the control node,
/// accounted to the jail the client runs in (0: the host), and to the
/// person `uid`. Refused when the driver does not isolate its clients.
#[cfg(target_os = "freebsd")]
pub fn mint_device(uid: u32, jail: i32, limits: ClientLimits) -> io::Result<Minted> {
    use atrium_gpu::amd::{GpuCtl, Quota, FEAT_ACCOUNT_PER_JAIL, FEAT_RESET_CHARGED};
    let quota = Quota {
        system_bytes: limits.bytes,
        max_queues: limits.queues,
        max_vms: limits.vms,
        max_syncobjs: limits.objects,
        ..Default::default()
    };
    let ctl = GpuCtl::open()
        .map_err(|e| io::Error::other(format!("minting a GPU device descriptor for uid {uid}, jail {jail}: {e}")))?;
    // A driver that does not charge a reset to the app that caused it, or
    // that keeps limits per descriptor and not per jail, lets one app take
    // the GPU from everyone. It is asked before anything is minted, and a
    // driver that does not answer is one that lacks them.
    const _: () = assert!(ISOLATING_FEATURES == FEAT_RESET_CHARGED | FEAT_ACCOUNT_PER_JAIL);
    let caps = ctl.caps().map_err(|e| {
        io::Error::other(format!("the GPU driver does not say what it isolates ({e}): no minted device"))
    })?;
    isolates_clients(caps.features).map_err(io::Error::other)?;
    if !proven_gpu(caps.isa_family, caps.isa_revision) {
        return Err(io::Error::other(format!(
            "minted descriptors are not proven on this GPU ({}, family {}, revision {:#x}): no minted device",
            caps.isa_name, caps.isa_family, caps.isa_revision
        )));
    }
    // The person is named so that a reset their app causes is charged to
    // them, not to each of their jails in turn.
    let gpu = ctl.client_open_owned(jail, Some(uid), 0, 100, quota).map_err(|e| {
        if e.raw_os_error() == Some(libc::EBUSY) {
            // Not retried here: the client is refused and may come back.
            io::Error::other(format!(
                "uid {uid}, jail {jail}: the driver is holding this app or person back for up to a minute \
                 after a reset it caused"))
        } else {
            io::Error::other(format!("minting a GPU device descriptor for uid {uid}, jail {jail}: {e}"))
        }
    })?;
    log::info!("broker: uid {uid}: device minted for jail {jail} ({limits})");
    Ok(Box::new(gpu))
}

#[cfg(not(target_os = "freebsd"))]
/// A GPU device descriptor for one client: FreeBSD's driver only.
pub fn mint_device(_uid: u32, _jail: i32, _limits: ClientLimits) -> io::Result<Minted> {
    Err(io::Error::other("minting a GPU device descriptor needs the FreeBSD GPU driver"))
}

/// Ask portcullisd to run `app` as `instance` with `stdin` (the client
/// socket) as its stdin and `device`, when given, at fd 3. Same protocol
/// as frescod's renderer jails.
fn jail(app: &str, instance: &str, stdin: OwnedFd, device: Option<Minted>) -> io::Result<Proc> {
    use portcullis_ipc::{read_response, round_trip, send_fds, write_request, Request, Response};
    let path = portcullis_ipc::resolve_socket_path()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "portcullisd's socket is not there"))?;
    let mut s = UnixStream::connect(path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    match round_trip(&mut s, &Request::Hello { version: portcullis_ipc::PROTO_VERSION })? {
        Response::Hello { .. } => {}
        other => return Err(io::Error::other(format!("hello: {other:?}"))),
    }
    write_request(&mut s, &Request::ExecInstance {
        app_id: app.to_string(),
        instance: Some(instance.to_string()),
        // The worker writes no files (its shader cache is in memory);
        // this is portcullisd's usual scratch layer.
        tmpfs_mb: 64,
        memory_mb: None,
        cpu_pct: None,
        // The bundle's [resources] set the caps; a machine without
        // racct refuses rather than runs a worker uncapped.
        require_memory_limit: true,
        serves: None,
        persona: None,
        workspace: None,
    })?;
    match read_response(&mut s)? {
        Response::ReadyForFds => {}
        Response::LaunchFailed { stage, message } => return Err(io::Error::other(format!("{stage}: {message}"))),
        Response::Error { message } => return Err(io::Error::other(message)),
        other => return Err(io::Error::other(format!("unexpected reply: {other:?}"))),
    }
    // stdout and stderr both go to our stderr (the service log): a
    // worker prints nothing on stdout, and the broker's jail has no
    // /dev/null to offer.
    match &device {
        Some(d) => send_fds(&s, &[stdin.as_raw_fd(), 2, 2, d.as_raw_fd()])?,
        None => send_fds(&s, &[stdin.as_raw_fd(), 2, 2])?,
    }
    drop((stdin, device));
    s.set_read_timeout(None)?;
    let exited = Arc::new(AtomicBool::new(false));
    {
        let (mut r, exited, name) = (s.try_clone()?, exited.clone(), format!("{app}/{instance}"));
        std::thread::Builder::new().name(format!("gpu-jail-{instance}")).spawn(move || {
            match read_response(&mut r) {
                Ok(Response::LaunchExit { code }) => log::info!("broker: worker {name} exited ({code:?})"),
                Ok(Response::LaunchFailed { stage, message }) => log::error!("broker: worker {name} failed: {stage}: {message}"),
                Ok(other) => log::error!("broker: worker {name}: unexpected reply {other:?}"),
                Err(e) => log::info!("broker: worker {name}: portcullisd connection: {e}"),
            }
            exited.store(true, Ordering::Release);
        })?;
    }
    Ok(Proc::Jail { sock: s, exited })
}

/// The connecting process's uid.
pub(crate) fn peer_uid(s: &UnixStream) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: cred/len are a valid out buffer for SO_PEERCRED.
        let r = unsafe {
            libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED,
                &mut cred as *mut _ as *mut libc::c_void, &mut len)
        };
        (r == 0).then_some(cred.uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: two out-params.
        (unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
    }
}

/// Accept on `socket` forever, one worker per connection.
pub fn run(socket: &Path, launch: WorkerLaunch) -> Result<()> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("bind {}", socket.display()))?;
    // Any local process may connect: who can reach the socket is
    // decided by which jails mount its directory, and a connection
    // only gets a worker jail of its own.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666))
            .with_context(|| format!("chmod {}", socket.display()))?;
    }
    log::info!("broker: listening on {}", socket.display());
    // Not what decides anything: a broker that cannot say it still serves.
    if let Err(e) = say_drawing(socket, &launch.drawing()) {
        log::warn!("broker: could not write {DRAWING_FILE} beside the socket: {e}");
    }
    let live: Arc<Mutex<HashMap<u32, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut next: u64 = 1;
    for incoming in listener.incoming() {
        let client = match incoming {
            Ok(c) => c,
            Err(e) => { log::warn!("broker: accept: {e}"); continue; }
        };
        // Every cap and every mint is per uid: a client whose uid cannot
        // be read is dropped.
        let Some(uid) = peer_uid(&client) else {
            log::warn!("broker: REFUSED, the client's uid could not be read");
            continue;
        };
        {
            let mut l = live.lock().unwrap();
            let total: usize = l.values().sum();
            let mine = l.get(&uid).copied().unwrap_or(0);
            if total >= MAX_WORKERS || mine >= MAX_WORKERS_PER_UID {
                log::warn!("broker: uid {uid}: REFUSED, at the worker cap \
                            ({mine} of {MAX_WORKERS_PER_UID}, {total} of {MAX_WORKERS})");
                continue; // drops the client
            }
            *l.entry(uid).or_insert(0) += 1;
        }
        // Named by a counter that never repeats, so a slow-to-go jail
        // can't block the next client.
        let instance = format!("gpu{next}");
        next += 1;
        let mut proc_ = match Proc::spawn(&launch, &instance, uid, client) {
            Ok(p) => p,
            Err(e) => {
                log::error!("broker: uid {uid}: REFUSED, no worker: {e}");
                release(&live, uid);
                continue;
            }
        };
        log::info!("broker: uid {uid} -> worker {instance} ({})", proc_.describe());
        let live = live.clone();
        std::thread::Builder::new().name(format!("gpu-worker-{instance}")).spawn(move || {
            proc_.wait();
            release(&live, uid);
        })?;
    }
    Ok(())
}

fn release(live: &Mutex<HashMap<u32, usize>>, uid: u32) {
    let mut l = live.lock().unwrap();
    if let Some(n) = l.get_mut(&uid) {
        *n -= 1;
        if *n == 0 { l.remove(&uid); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_broker_says_what_it_draws_with_beside_its_socket() {
        let dir = std::env::temp_dir().join(format!("aq-gpu-drawing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("aqueduct-gpu.sock");
        let cpu = WorkerLaunch::Portcullisd {
            app: WORKER_APP.into(),
            device: false,
            limits: ClientLimits::default(),
            why_not: Some("the GPU control node does not open (No such file or directory)".into()),
        };
        say_drawing(&socket, &cpu.drawing()).unwrap();
        let said = std::fs::read_to_string(dir.join(DRAWING_FILE)).unwrap();
        assert!(said.starts_with("cpu: ") && said.contains("does not open") && said.ends_with('\n'), "{said}");
        let gpu = WorkerLaunch::Portcullisd {
            app: DEVICE_WORKER_APP.into(),
            device: true,
            limits: ClientLimits::default(),
            why_not: None,
        };
        // Said again over the old line, and nothing else is left behind.
        say_drawing(&socket, &gpu.drawing()).unwrap();
        let said = std::fs::read_to_string(dir.join(DRAWING_FILE)).unwrap();
        assert!(said.starts_with("gpu: ") && said.contains(DEVICE_WORKER_APP) && said.contains("4 queues"), "{said}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_gpu_is_the_default_only_where_it_is_proven_and_never_a_silent_fallback() {
        let found = || Ok(());
        let none = || Err("the GPU control node does not open (No such file or directory)".to_string());
        // Unset: the GPU when there is one to mint from, else the CPU with the reason.
        assert_eq!(choose_device(None, found), Ok(Chosen::Device));
        assert_eq!(choose_device(Some(""), found), Ok(Chosen::Device));
        assert!(matches!(choose_device(None, none), Ok(Chosen::Cpu(why)) if why.contains("does not open")));
        // Insisting on the GPU without one is an error, not the CPU.
        let refused = choose_device(Some("minted"), none).unwrap_err();
        assert!(refused.contains("minted") && refused.contains("does not open"), "{refused}");
        assert_eq!(choose_device(Some("minted"), found), Ok(Chosen::Device));
        // Insisting on the CPU does not look at the GPU at all.
        let chosen = choose_device(Some("cpu"), || -> std::result::Result<(), String> { panic!("probed") });
        assert!(matches!(chosen, Ok(Chosen::Cpu(_))));
        assert!(choose_device(Some("gpu"), found).is_err());
        // The iGPU the gate ran on, and nothing else: not the R9700.
        assert!(proven_gpu(4, 0x1036));
        assert!(!proven_gpu(1, 0x1201) && !proven_gpu(4, 0x1035) && !proven_gpu(0, 0));
    }

    #[test]
    fn a_driver_without_both_isolating_features_gets_no_mint() {
        assert!(isolates_clients(ISOLATING_FEATURES).is_ok());
        assert!(isolates_clients(ISOLATING_FEATURES | 0x1f).is_ok());
        for lacking in [0, 1 << 5, 1 << 6, 0x1f, !ISOLATING_FEATURES] {
            let refusal = isolates_clients(lacking).unwrap_err();
            assert!(refusal.contains("no minted device"), "{refusal}");
        }
    }

    #[test]
    fn a_held_back_step_is_tried_again_until_the_driver_lets_go() {
        use std::time::Duration;
        let busy = || io::Error::from_raw_os_error(libc::EBUSY);
        let mut tries = 0;
        let got = wait_out_busy(Duration::from_secs(5), Duration::from_millis(1), || {
            tries += 1;
            if tries < 4 { Err(busy()) } else { Ok(tries) }
        });
        assert_eq!(got.unwrap(), 4);

        // Any other error is the answer at once.
        let mut tries = 0;
        let got: io::Result<()> = wait_out_busy(Duration::from_secs(5), Duration::from_millis(1), || {
            tries += 1;
            Err(io::Error::from_raw_os_error(libc::EDQUOT))
        });
        assert_eq!((got.unwrap_err().raw_os_error(), tries), (Some(libc::EDQUOT), 1));

        // The wait is bounded: a driver that never lets go ends as EBUSY.
        let mut tries = 0;
        let got: io::Result<()> = wait_out_busy(Duration::from_millis(20), Duration::from_millis(5), || {
            tries += 1;
            Err(busy())
        });
        assert_eq!(got.unwrap_err().raw_os_error(), Some(libc::EBUSY));
        assert!((2..=8).contains(&tries), "{tries} tries");
    }

    #[test]
    fn client_limits_are_all_stated_and_never_zero() {
        assert_eq!(ClientLimits::parse("1048576,2,1,64").unwrap(),
            ClientLimits { bytes: 1 << 20, queues: 2, vms: 1, objects: 64 });
        for bad in ["", "1,2,3", "1,2,3,4,5", "0,2,1,64", "1,0,1,64", "1,2,0,64", "1,2,1,0", "x,2,1,64", "1,2,1,-4"] {
            assert!(ClientLimits::parse(bad).is_err(), "{bad:?}");
        }
        let d = ClientLimits::default();
        assert!(d.bytes > 0 && d.queues > 0 && d.vms > 0 && d.objects > 0);
    }
}
