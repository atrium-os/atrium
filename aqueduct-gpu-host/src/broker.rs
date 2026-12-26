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
//! (or `--worker-device minted`, for a service file) insists on the GPU and
//! `cpu` on the CPU executor. A client is never
//! moved from one to the other: where the GPU was chosen, a failed mint
//! refuses the client.
//!
//! Who a client is comes from the socket it connected to, never from its
//! pid: the broker runs in a jail and cannot see other jails' processes.
//! Each app jail has a door of its own (`portcullis-doors`), a listening
//! socket portcullisd makes when the jail starts and hands to this broker
//! with the jail's id and uid ([`Came::Door`]). Only a client that came in
//! through a door gets a device, minted for that door's jail and uid; one
//! whose uid is not the door's is refused. The broker's own socket
//! ([`Came::Shared`]) is for a development host and gets no device.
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
        Self::from_settings(worker_args, None)
    }

    /// [`WorkerLaunch::from_env`], with `device` (`--worker-device`) in
    /// place of `AQUEDUCT_GPU_WORKER_DEVICE` when it is given.
    pub fn from_settings(worker_args: Vec<String>, device: Option<String>) -> Result<Self> {
        match std::env::var("AQUEDUCT_GPU_WORKER_LAUNCHER").ok().as_deref() {
            Some("unconfined") => {
                let exe = std::env::current_exe().context("current_exe")?;
                log::warn!("broker: workers are NOT confined \
                            (AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined)");
                Ok(WorkerLaunch::Unconfined { exe, args: worker_args })
            }
            Some("") | None => {
                let asked = device.or_else(|| std::env::var("AQUEDUCT_GPU_WORKER_DEVICE").ok()).filter(|s| !s.is_empty());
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

/// Where a client came in, which is all the broker knows of who it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Came {
    /// On the broker's own socket: a development host. No jail is known.
    Shared,
    /// Through the door portcullisd made for one jail.
    Door {
        /// The jail's id, from jaild when it made the jail.
        jid: i32,
        /// The uid the jail's program runs as.
        uid: u32,
        /// The jail's name, for the log.
        jail: String,
    },
}

/// The jail a device is minted for when `came` is a client of `uid`:
/// `None` where workers get no device at all. Where they do, only a door
/// gives one. The broker's own socket gives none, whatever is set: nothing
/// says which jail such a client is in. Jail 0 is the host and the
/// broker's own account, and the driver's hold on root is shared by
/// every root, so neither is minted for.
pub fn device_for(device: bool, came: &Came, uid: u32) -> std::result::Result<Option<i32>, String> {
    if !device {
        return Ok(None);
    }
    let Came::Door { jid, .. } = came else {
        return Err(format!("uid {uid}: came in on the broker's own socket, not a jail's door: no device"));
    };
    if *jid <= 0 {
        return Err(format!("uid {uid}: jail {jid} is not an app's jail"));
    }
    if uid == 0 {
        return Err("uid 0: no minted device for root".into());
    }
    Ok(Some(*jid))
}

/// Ends a worker: hanging up on portcullisd removes a jail.
enum Stopper {
    Pid(u32),
    Hangup(UnixStream),
}

impl Stopper {
    fn stop(&self) {
        match self {
            // SAFETY: kill takes a pid and a signal; a pid that is gone is an error it reports.
            Stopper::Pid(pid) => { let _ = unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) }; }
            Stopper::Hangup(sock) => { let _ = sock.shutdown(std::net::Shutdown::Both); }
        }
    }
}

/// A running worker.
enum Proc {
    Child(Child),
    /// portcullisd answers on `sock` when the jail ends, and ends the
    /// jail if we hang up on it.
    Jail { sock: UnixStream, exited: Arc<AtomicBool> },
}

impl Proc {
    fn spawn(launch: &WorkerLaunch, instance: &str, uid: u32, came: &Came, client: UnixStream) -> io::Result<Proc> {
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
                // The device is accounted to the client's jail (GPU ABI:
                // the accounting jail) and held back by its uid, neither
                // of which the client can choose: both are its door's.
                let minted = match device_for(*device, came, uid).map_err(io::Error::other)? {
                    Some(jail) => Some(mint_device(uid, jail, *limits)?),
                    None => None,
                };
                jail(app, instance, client.into(), minted)
            }
        }
    }

    /// What ends this worker from another thread.
    fn stopper(&self) -> io::Result<Stopper> {
        Ok(match self {
            Proc::Child(c) => Stopper::Pid(c.id()),
            Proc::Jail { sock, .. } => Stopper::Hangup(sock.try_clone()?),
        })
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
/// a reset to the client that caused it (bit 5), keeps one account per
/// client jail (bit 6), and lets no data cross between clients through the
/// GPU's caches (bit 7).
pub const ISOLATING_FEATURES: u32 = 1 << 5 | 1 << 6 | 1 << 7;

/// Whether a driver reporting `features` keeps one client from taking the
/// GPU from the others or reading their data. Without every bit there is
/// no minted device.
pub fn isolates_clients(features: u32) -> Result<(), String> {
    if features & ISOLATING_FEATURES == ISOLATING_FEATURES {
        Ok(())
    } else {
        Err(format!(
            "the GPU driver lacks charged resets, per-jail accounts or isolated caches (features {features:#x}): no minted device"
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
    use atrium_gpu::amd::{GpuCtl, Quota, FEAT_ACCOUNT_PER_JAIL, FEAT_CACHE_ISOLATED, FEAT_RESET_CHARGED};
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
    const _: () = assert!(ISOLATING_FEATURES == FEAT_RESET_CHARGED | FEAT_ACCOUNT_PER_JAIL | FEAT_CACHE_ISOLATED);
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

/// The service whose doors this broker serves (`portcullis_doors::SERVICES`).
pub const DOOR_SERVICE: &str = "aqueduct-gpu";

/// Doors held at once; portcullisd holds no more either.
pub const MAX_DOORS: usize = 1024;

/// The longest frame read from portcullisd on the doors' connection.
const MAX_DOOR_FRAME: usize = 512;

/// How long portcullisd may take over the request and each of the doors it
/// says it is sending at once.
const DOORS_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// One jail's door, served by a thread of its own until `stop` is set.
struct Door {
    uid: u32,
    jail: String,
    stop: Arc<AtomicBool>,
    /// Not sent again by the connection that is replacing the set.
    stale: bool,
}

#[derive(Default)]
struct Served {
    /// Workers by uid, and by jail for those that came through a door.
    by_uid: HashMap<u32, usize>,
    by_jail: HashMap<i32, HashMap<String, Stopper>>,
    doors: HashMap<i32, Door>,
}

/// The broker: what it starts for a client, and what it serves now.
pub struct Broker {
    launch: WorkerLaunch,
    served: Mutex<Served>,
    next: std::sync::atomic::AtomicU64,
}

impl Broker {
    /// A broker that starts workers as `launch` says.
    pub fn new(launch: WorkerLaunch) -> Arc<Broker> {
        Arc::new(Broker { launch, served: Mutex::default(), next: std::sync::atomic::AtomicU64::new(1) })
    }

    fn served(&self) -> std::sync::MutexGuard<'_, Served> {
        self.served.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start a worker for `client`, or drop it with the reason logged.
    pub fn serve(self: &Arc<Self>, client: UnixStream, came: Came) {
        self.serve_from(client, came, None);
    }

    /// [`Broker::serve`] for a client accepted at a door: `door` is that
    /// door's own stop flag, and the client is served only while the door
    /// held for its jail is that very one.
    fn serve_from(self: &Arc<Self>, client: UnixStream, came: Came, door: Option<&Arc<AtomicBool>>) {
        // Every cap and every mint is per uid: a client whose uid cannot
        // be read is dropped.
        let Some(uid) = peer_uid(&client) else {
            log::warn!("broker: REFUSED, the client's uid could not be read");
            return;
        };
        let jid = match &came {
            Came::Door { jid, uid: owner, jail } => {
                // The door's socket is its owner's alone; anyone else
                // there got a descriptor handed to them.
                if uid != *owner {
                    log::error!("broker: REFUSED uid {uid} at the door of {jail} (jail {jid}), which is uid {owner}'s");
                    return;
                }
                Some(*jid)
            }
            Came::Shared => None,
        };
        // Whether the door this client came through is still its jail's.
        let open = |s: &Served| match (&came, door) {
            (Came::Door { jid, .. }, Some(own)) => s.doors.get(jid).is_some_and(|d| Arc::ptr_eq(&d.stop, own)),
            (Came::Door { jid, .. }, None) => s.doors.contains_key(jid),
            (Came::Shared, _) => true,
        };
        {
            let mut s = self.served();
            if !open(&s) {
                log::warn!("broker: uid {uid}: REFUSED, its door closed before it was served");
                return;
            }
            let total: usize = s.by_uid.values().sum();
            let mine = s.by_uid.get(&uid).copied().unwrap_or(0);
            let jails = jid.and_then(|j| s.by_jail.get(&j)).map_or(0, HashMap::len);
            if total >= MAX_WORKERS || mine >= MAX_WORKERS_PER_UID || jails >= MAX_WORKERS_PER_UID {
                log::warn!("broker: uid {uid}: REFUSED, at the worker cap \
                            ({mine} of {MAX_WORKERS_PER_UID} for the uid, {jails} for the jail, {total} of {MAX_WORKERS})");
                return; // drops the client
            }
            *s.by_uid.entry(uid).or_insert(0) += 1;
        }
        // Named by a counter that never repeats, so a slow-to-go jail
        // can't block the next client.
        let instance = format!("gpu{}", self.next.fetch_add(1, Ordering::Relaxed));
        let started = Proc::spawn(&self.launch, &instance, uid, &came, client)
            .and_then(|p| p.stopper().map(|stopper| (p, stopper)));
        let (mut proc_, stopper) = match started {
            Ok(x) => x,
            Err(e) => {
                log::error!("broker: uid {uid}: REFUSED, no worker: {e}");
                self.release(uid, None, &instance);
                return;
            }
        };
        match &came {
            Came::Door { jid, jail, .. } => {
                log::info!("broker: uid {uid} in {jail} (jail {jid}) -> worker {instance} ({})", proc_.describe());
                let mut s = self.served();
                // Its door went while the worker started: it goes too.
                if !open(&s) {
                    stopper.stop();
                }
                s.by_jail.entry(*jid).or_default().insert(instance.clone(), stopper);
            }
            Came::Shared => log::info!("broker: uid {uid} -> worker {instance} ({})", proc_.describe()),
        }
        let me = self.clone();
        let name = instance.clone();
        let spawned = std::thread::Builder::new().name(format!("gpu-worker-{instance}")).spawn(move || {
            proc_.wait();
            me.release(uid, jid, &name);
        });
        if let Err(e) = spawned {
            // The worker's handle went with the closure: it ends by itself.
            log::error!("broker: worker {instance}: no thread to wait for it: {e}");
            self.release(uid, jid, &instance);
        }
    }

    fn release(&self, uid: u32, jid: Option<i32>, instance: &str) {
        let mut s = self.served();
        if let Some(n) = s.by_uid.get_mut(&uid) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.by_uid.remove(&uid);
            }
        }
        if let Some(jid) = jid {
            if let Some(workers) = s.by_jail.get_mut(&jid) {
                workers.remove(instance);
                if workers.is_empty() {
                    s.by_jail.remove(&jid);
                }
            }
        }
    }

    /// Serve `listener` as the door of jail `jid`, whose program runs as
    /// `uid`. Refused for the host, for root, past [`MAX_DOORS`], and for
    /// a jail that has a door unless a new set is replacing it.
    pub fn add_door(self: &Arc<Self>, jid: i32, uid: u32, jail: &str, listener: UnixListener) -> std::result::Result<(), String> {
        if jid <= 0 || uid == 0 {
            return Err(format!("a door for jail {jid}, uid {uid}: never the host's or root's"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut s = self.served();
            match s.doors.get(&jid) {
                Some(old) if !old.stale => return Err(format!("jail {jid} has its door already ({})", old.jail)),
                Some(old) if old.uid != uid => {
                    return Err(format!("jail {jid}'s door was uid {}'s and is sent again as uid {uid}'s", old.uid));
                }
                // The same door, sent again: its new copy replaces the old.
                Some(old) => old.stop.store(true, Ordering::Release),
                None if s.doors.len() >= MAX_DOORS => return Err(format!("{MAX_DOORS} doors are held already")),
                None => {}
            }
            s.doors.insert(jid, Door { uid, jail: jail.to_string(), stop: stop.clone(), stale: false });
        }
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let (me, came) = (self.clone(), Came::Door { jid, uid, jail: jail.to_string() });
        std::thread::Builder::new().name(format!("gpu-door-{jid}")).spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((client, _)) => {
                        // Inherited by an accepted socket on some systems.
                        if let Err(e) = client.set_nonblocking(false) {
                            log::warn!("broker: door of jail {jid}: {e}");
                            continue;
                        }
                        me.serve_from(client, came.clone(), Some(&stop));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        // Woken by a client, or twice a second to see `stop`.
                        let mut fd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                        // SAFETY: one valid pollfd for the count given; the listener outlives the call.
                        unsafe { libc::poll(&mut fd, 1, 500) };
                    }
                    Err(e) => {
                        log::error!("broker: the door of jail {jid} is not a listening socket: {e}");
                        break;
                    }
                }
            }
        }).map_err(|e| e.to_string())?;
        log::info!("broker: door of {jail} (jail {jid}, uid {uid})");
        Ok(())
    }

    /// The jail is going: its door is closed and its workers are ended.
    /// `false` for a jail that has no door here.
    pub fn revoke(&self, jid: i32) -> bool {
        let mut s = self.served();
        let Some(door) = s.doors.remove(&jid) else { return false };
        door.stop.store(true, Ordering::Release);
        let workers = s.by_jail.get(&jid).map_or(0, HashMap::len);
        for stopper in s.by_jail.get(&jid).into_iter().flat_map(HashMap::values) {
            stopper.stop();
        }
        log::info!("broker: {} (jail {jid}) is gone: door closed, {workers} worker(s) ended", door.jail);
        true
    }

    /// A new set of doors begins: every door held is closed by
    /// [`Broker::set_complete`] unless it is sent again before that.
    pub fn begin_set(&self) {
        for door in self.served().doors.values_mut() {
            door.stale = true;
        }
    }

    /// The new set has been sent: doors that were not in it are closed.
    pub fn set_complete(&self) -> usize {
        let gone: Vec<i32> = self.served().doors.iter().filter(|(_, d)| d.stale).map(|(jid, _)| *jid).collect();
        for jid in &gone {
            log::warn!("broker: jail {jid}'s door was not sent again: closing it");
            self.revoke(*jid);
        }
        gone.len()
    }

    /// The doors held now: jail id and uid.
    pub fn doors(&self) -> Vec<(i32, u32)> {
        let mut held: Vec<(i32, u32)> = self.served().doors.iter().map(|(jid, d)| (*jid, d.uid)).collect();
        held.sort_unstable();
        held
    }

    /// Ask portcullisd for the doors and serve them until that connection
    /// ends. The doors held stay served after it; the next connection's
    /// set replaces them.
    fn doors_session(self: &Arc<Self>) -> io::Result<()> {
        use portcullis_ipc::{round_trip, write_request, Request, Response};
        let path = portcullis_ipc::resolve_socket_path()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "portcullisd's socket is not there"))?;
        let mut s = UnixStream::connect(path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
        s.set_read_timeout(Some(DOORS_WAIT))?;
        match round_trip(&mut s, &Request::Hello { version: portcullis_ipc::PROTO_VERSION })? {
            Response::Hello { .. } => {}
            other => return Err(io::Error::other(format!("hello: {other:?}"))),
        }
        write_request(&mut s, &Request::Doors { service: DOOR_SERVICE.into() })?;
        self.doors_frames(s)
    }

    /// Read portcullisd's answer to the doors request on `s`, and then the
    /// doors, until the connection ends.
    fn doors_frames(self: &Arc<Self>, mut s: UnixStream) -> io::Result<()> {
        use portcullis_ipc::{read_response_bounded, recv_fds, Response};
        s.set_read_timeout(Some(DOORS_WAIT))?;
        let count = match read_response_bounded(&mut s, MAX_DOOR_FRAME)? {
            Response::Doors { count } => usize::try_from(count).map_err(io::Error::other)?,
            Response::Error { message } => return Err(io::Error::other(format!("portcullisd refused: {message}"))),
            other => return Err(io::Error::other(format!("unexpected reply: {other:?}"))),
        };
        if count > MAX_DOORS {
            return Err(io::Error::other(format!("{count} doors announced; at most {MAX_DOORS}")));
        }
        self.begin_set();
        let mut left = count;
        loop {
            if left == 0 && s.read_timeout()?.is_some() {
                // The set is whole. From here portcullisd speaks when a jail starts or goes.
                let closed = self.set_complete();
                log::info!("broker: portcullisd sent {count} door(s); {closed} from before closed");
                s.set_read_timeout(None)?;
            }
            match read_response_bounded(&mut s, MAX_DOOR_FRAME)? {
                Response::Door { jid, uid, jail } => {
                    // The descriptor is taken whatever the frame says, so the stream stays in step.
                    let fd = recv_fds(&s, 1)?.pop().ok_or_else(|| io::Error::other("a door came without its socket"))?;
                    if let Err(why) = self.add_door(jid, uid, &jail, UnixListener::from(fd)) {
                        log::error!("broker: REFUSED a door: {why}");
                    }
                    left = left.saturating_sub(1);
                }
                Response::DoorRevoked { jid } if left == 0 => {
                    if !self.revoke(jid) {
                        log::error!("broker: REFUSED a revoke for jail {jid}, which has no door here");
                    }
                }
                other => return Err(io::Error::other(format!("unexpected frame: {other:?}"))),
            }
        }
    }
}

/// Accept on `socket` forever, one worker per connection, and serve the
/// doors portcullisd hands over.
pub fn run(socket: &Path, launch: WorkerLaunch) -> Result<()> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)
        .with_context(|| format!("bind {}", socket.display()))?;
    // An app jail reaches the broker through its own door, never here.
    // With jails for workers this socket is the broker's account's alone;
    // a development broker's is open to the host's users.
    let jailed = matches!(launch, WorkerLaunch::Portcullisd { .. });
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if jailed { 0o600 } else { 0o666 };
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod {}", socket.display()))?;
    }
    log::info!("broker: listening on {}", socket.display());
    // Not what decides anything: a broker that cannot say it still serves.
    if let Err(e) = say_drawing(socket, &launch.drawing()) {
        log::warn!("broker: could not write {DRAWING_FILE} beside the socket: {e}");
    }
    let broker = Broker::new(launch);
    if jailed {
        let broker = broker.clone();
        std::thread::Builder::new().name("gpu-doors".into()).spawn(move || {
            let mut said = String::new();
            loop {
                let why = match broker.doors_session() {
                    Ok(()) => "portcullisd closed the doors' connection".to_string(),
                    Err(e) => e.to_string(),
                };
                // Said once per cause, not once a second.
                if why != said {
                    log::warn!("broker: no word from portcullisd on the doors ({why}); \
                                those held stay served, asking again every second");
                    said = why;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        })?;
    }
    for incoming in listener.incoming() {
        match incoming {
            Ok(client) => broker.serve(client, Came::Shared),
            Err(e) => log::warn!("broker: accept: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_door_gives_a_device_and_never_to_the_host_or_root() {
        let door = |jid| Came::Door { jid, uid: 50014, jail: "app".into() };
        assert_eq!(device_for(true, &door(17), 50014), Ok(Some(17)));
        // The broker's own socket, with the device on: none.
        assert!(device_for(true, &Came::Shared, 50014).is_err(), "the shared socket gave a device");
        assert!(device_for(true, &door(0), 50014).is_err(), "the host got a device");
        assert!(device_for(true, &door(-1), 50014).is_err());
        assert!(device_for(true, &door(17), 0).is_err(), "root got a device");
        // Where workers get no device, nobody does and nobody is refused for it.
        assert_eq!(device_for(false, &Came::Shared, 0), Ok(None));
        assert_eq!(device_for(false, &door(17), 50014), Ok(None));
    }

    /// A broker whose workers are `sleep`: a served client's socket stays
    /// open, a refused one's is closed at once.
    fn sleeper() -> Arc<Broker> {
        Broker::new(WorkerLaunch::Unconfined { exe: "/bin/sleep".into(), args: vec!["30".into()] })
    }

    fn door_at(name: &str) -> (PathBuf, UnixListener) {
        let dir = std::env::temp_dir().join(format!("gpu-door-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("door.sock");
        let listener = UnixListener::bind(&path).unwrap();
        (path, listener)
    }

    /// Whether the broker still holds `client` after a moment: served.
    fn served(client: &UnixStream) -> bool {
        match read_within(client, std::time::Duration::from_millis(1500)) {
            Ok(0) => false,
            // A door that closes with this client still waiting at it.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => false,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => true,
            other => panic!("{other:?}"),
        }
    }

    /// One read of `client` that ends within `wait`. A signal elsewhere in
    /// the test process (another test's worker ending) interrupts a read
    /// that has a timeout; it is taken up again for the time left.
    fn read_within(client: &UnixStream, wait: std::time::Duration) -> io::Result<usize> {
        use std::io::Read;
        let until = std::time::Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now()).max(std::time::Duration::from_millis(1));
            client.set_read_timeout(Some(left)).unwrap();
            match (&*client).read(&mut [0u8; 1]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted && std::time::Instant::now() < until => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(io::ErrorKind::TimedOut.into()),
                other => return other,
            }
        }
    }

    fn my_uid() -> u32 {
        // SAFETY: getuid has no failure mode.
        unsafe { libc::getuid() }
    }

    #[test]
    fn a_client_is_served_through_its_jails_door_until_the_jail_goes() {
        let broker = sleeper();
        // A door is never root's; under root this test has no uid to be.
        if my_uid() == 0 {
            assert!(broker.add_door(5, 0, "app", door_at("root").1).is_err());
            return;
        }
        let (path, listener) = door_at("served");
        broker.add_door(5, my_uid(), "app", listener).unwrap();
        assert_eq!(broker.doors(), [(5, my_uid())]);
        let client = UnixStream::connect(&path).unwrap();
        assert!(served(&client), "a client at its own jail's door was refused");
        assert!(broker.revoke(5));
        // Its worker is ended with the jail, and the door no longer answers.
        assert_eq!(read_within(&client, std::time::Duration::from_secs(10)).unwrap(), 0, "the worker outlived its jail");
        // At once, while the door's thread may not have seen the stop yet,
        // and until the door is shut: nobody is served.
        let asked = std::time::Instant::now();
        loop {
            match UnixStream::connect(&path) {
                Err(_) => break,
                Ok(late) => assert!(!served(&late), "a door answered after its jail went"),
            }
            assert!(asked.elapsed() < std::time::Duration::from_secs(20), "the door stayed open after its jail went");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!broker.revoke(5), "a jail without a door was revoked");
        assert!(broker.doors().is_empty());
    }

    #[test]
    fn a_client_of_a_door_that_went_is_not_served_at_the_next_door_of_that_jail_id() {
        if my_uid() == 0 {
            return;
        }
        let broker = sleeper();
        broker.add_door(7, my_uid(), "first", door_at("first").1).unwrap();
        let first = broker.served().doors[&7].stop.clone();
        assert!(broker.revoke(7));
        // The id comes round again for another jail.
        broker.add_door(7, my_uid(), "second", door_at("second").1).unwrap();
        let second = broker.served().doors[&7].stop.clone();
        let came = Came::Door { jid: 7, uid: my_uid(), jail: "first".into() };
        let ask = |door: &Arc<AtomicBool>| {
            let (client, theirs) = UnixStream::pair().unwrap();
            broker.serve_from(theirs, came.clone(), Some(door));
            served(&client)
        };
        assert!(!ask(&first), "the first door's late client was served as the second jail's");
        assert!(ask(&second), "the door held now was refused");
        assert!(broker.revoke(7));
    }

    /// The launcher's half and the broker's half, joined: what
    /// `portcullis_doors` sends is what the broker serves.
    #[test]
    fn the_launchers_doors_reach_the_broker_and_a_new_connection_replaces_the_set() {
        use portcullis_doors::Doors;
        // This test's kernel: the jails that run, by name.
        static JAILS: Mutex<Vec<(&str, i32)>> = Mutex::new(Vec::new());
        fn running(name: &str) -> Option<i32> {
            JAILS.lock().unwrap().iter().find(|(n, _)| *n == name).map(|(_, jid)| *jid)
        }
        let root = std::env::temp_dir().join(format!("gpu-doors-{}-joined", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Whatever the umask: a doors' root is not group-writable.
        std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let uid = if my_uid() == 0 { 4242 } else { my_uid() };
        let doors: &'static Doors = Box::leak(Box::new(Doors::at(&root, running)));
        // A door is made before its jail; then jaild makes the jail.
        let start = |name: &'static str, jid: i32| {
            doors.open(DOOR_SERVICE, name, uid).unwrap();
            JAILS.lock().unwrap().push((name, jid));
            doors.bound(name, jid);
        };
        let broker = sleeper();
        let until = |want: &[(i32, u32)]| {
            for _ in 0..200 {
                if broker.doors() == want { return; }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            panic!("the broker holds {:?}, not {want:?}", broker.doors());
        };
        let connect = |broker: &Arc<Broker>| {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let serving = std::thread::spawn(move || doors.subscribe(DOOR_SERVICE, theirs));
            let (b, mine) = (broker.clone(), ours.try_clone().unwrap());
            let reading = std::thread::spawn(move || b.doors_frames(mine));
            (ours, serving, reading)
        };
        start("stays", 21);
        start("goes", 22);
        let (first, serving, reading) = connect(&broker);
        until(&[(21, uid), (22, uid)]);
        // A jail that starts later arrives by itself; one that ends is revoked.
        start("later", 23);
        until(&[(21, uid), (22, uid), (23, uid)]);
        if my_uid() != 0 {
            let client = UnixStream::connect(root.join(DOOR_SERVICE).join("later").join("aqueduct-gpu.sock")).unwrap();
            assert!(served(&client), "a client at a door the launcher made was refused");
        }
        doors.close("later");
        until(&[(21, uid), (22, uid)]);
        // The connection drops (the launcher restarts): the doors stay served.
        first.shutdown(std::net::Shutdown::Both).unwrap();
        serving.join().unwrap().unwrap();
        assert!(reading.join().unwrap().is_err());
        assert_eq!(broker.doors(), [(21, uid), (22, uid)]);
        // "goes" ended meanwhile and nobody said so: the next set is without it.
        JAILS.lock().unwrap().retain(|(n, _)| *n != "goes");
        let (_second, _serving, _reading) = connect(&broker);
        until(&[(21, uid)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_client_at_another_uids_door_is_refused() {
        let broker = sleeper();
        let (path, listener) = door_at("other");
        // The door of a jail whose program runs as someone else.
        broker.add_door(6, my_uid() + 1, "theirs", listener).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        assert!(!served(&client), "a client was served at a door that is another uid's");
    }

    #[test]
    fn doors_are_refused_for_the_host_for_root_and_twice_and_a_new_set_replaces_the_old() {
        let broker = sleeper();
        assert!(broker.add_door(0, 1000, "host", door_at("host").1).is_err());
        assert!(broker.add_door(7, 0, "root", door_at("root0").1).is_err());
        broker.add_door(7, 1000, "a", door_at("a").1).unwrap();
        broker.add_door(8, 1000, "b", door_at("b").1).unwrap();
        assert!(broker.add_door(7, 1000, "a", door_at("a2").1).is_err(), "a jail got a second door");
        // A new connection sends its set: 7 again, 8 not.
        broker.begin_set();
        assert!(broker.add_door(7, 1001, "a", door_at("a3").1).is_err(), "a door came back as another uid's");
        broker.add_door(7, 1000, "a", door_at("a4").1).unwrap();
        assert_eq!(broker.set_complete(), 1);
        assert_eq!(broker.doors(), [(7, 1000)]);
        assert_eq!(broker.set_complete(), 0);
    }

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
        for lacking in [0, 1 << 5, 1 << 6, 1 << 7, 0x60, 0xa0, 0xc0, 0x1f, !ISOLATING_FEATURES] {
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
        // A graphics queue another client holds (EUSERS) is not waited out.
        let mut tries = 0;
        let got: io::Result<()> = wait_out_busy(Duration::from_secs(5), Duration::from_millis(1), || {
            tries += 1;
            Err(io::Error::from_raw_os_error(libc::EUSERS))
        });
        assert_eq!((got.unwrap_err().raw_os_error(), tries), (Some(libc::EUSERS), 1));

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
