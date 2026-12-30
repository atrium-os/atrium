//! Wire protocol between portcullisd and jaild.
//!
//! Length-prefixed JSON. Each message is:
//!
//!   [4-byte little-endian u32 length] [<length> bytes UTF-8 JSON]
//!
//! Chosen for: extensibility (new fields without versioning hell);
//! debuggability (you can `nc -U` the socket and see plaintext);
//! existing-Rust-tooling (`serde_json` is in the allowed dep set).
//! The smallest-TCB carve-out (LANGUAGE-POLICY.md) accepts
//! serde_json.
//!
//! Maximum frame size is bounded — defends against a compromised
//! portcullisd asking jaild to allocate gigabyte buffers.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

use crate::JaildError;

/// Maximum size of a single inbound message in bytes. Generous
/// enough for a fully-elaborated jail spec with mounts, env,
/// argv (V1), but small enough that a runaway / malicious sender
/// can't OOM jaild. 64 KiB is comfortably larger than any spec
/// we'd reasonably build.
pub const MAX_FRAME_BYTES: u32 = 64 * 1024;

/// How many descriptors a one-shot's caller may pass past its stdio, for the
/// program at 3, 4, ... (ExecSpec::stdio).
pub const MAX_EXTRA_FDS: usize = 8;

/// All requests jaild accepts. New variants are additive — older
/// jaild fails with `Response::Error` on unknown variants.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    /// Create a new persistent jail. Caller (portcullisd) is
    /// responsible for any later `jail_remove` request when the
    /// service inside it exits. V0 doesn't yet do exec; that's
    /// V1.
    CreateJail(CreateJailRequest),

    /// Remove a previously-created jail. Idempotent — a jid /
    /// name that's already gone returns success. Pass either
    /// `jid` (preferred when known) OR `name` (used by the
    /// supervisor for exec'd jails whose jid is unknown to it),
    /// not both. Cleans up any associated lo0 alias from
    /// jaild's network-state table.
    RemoveJail {
        #[serde(default)]
        jid: Option<i32>,
        #[serde(default)]
        name: Option<String>,
    },

    /// Attach a runtime mount to a jail that already exists.
    /// Source must be on the policy's mount-source allow-list.
    /// Dest is interpreted relative to the jail's chroot root —
    /// jaild prepends the jail's `path` from state. The kernel
    /// applies the mount in the host namespace; the jail sees it
    /// inside as the dest path because the lookup goes through
    /// the same vnode tree (FreeBSD has no per-jail mount ns).
    /// Recorded in per-jail `runtime_mounts` in state.json so
    /// DetachMount and crash-recovery can clean up.
    /// See `docs/spec/storage.md` §6.2.
    AttachMount(AttachMountRequest),

    /// Detach a runtime mount previously attached via AttachMount.
    /// Idempotent: a dest that isn't currently mounted returns
    /// success. `force = true` adds MNT_FORCE.
    DetachMount(DetachMountRequest),

    /// Signal a jaild-created jail's processes — the memory-governor reclaim
    /// cascade (Trim=SIGINFO, Exit=SIGTERM, Kill=SIGKILL). jaild refuses any
    /// jail it did not itself create (protects the TCB and non-jaild jails),
    /// and the signal set is bounded by `ReapSignal`. Gated by
    /// `policy.resource_control.allow_reap`. See `atrium-memory-pressure.md` §9.5.
    Reap(ReapRequest),

    /// Set a jaild-created jail's RCTL `memoryuse` cap (sigkill action) — the
    /// memory-federation budgeter. Same jaild-created-only protection. Gated by
    /// `policy.resource_control.allow_rctl`.
    SetRctl(SetRctlRequest),

    /// Exec a process inside an EXISTING jaild-created jail, on a pty —
    /// `jexec(2)` reimagined for Stoa's jail-target sessions (stoa.md §4.5).
    /// jaild allocates the pty, `jail_attach`es the running jid (NO
    /// `jail_set` — this never creates a jail), `login_tty`s the slave,
    /// drops to `exec.uid/gid`, and execs. Same jaild-created-only
    /// protection as Reap/SetRctl (the target name must be in jaild's
    /// state) — so an exec can never attach into the TCB or a non-jaild
    /// jail. On success returns `JailExecStarted` plus TWO fds over
    /// SCM_RIGHTS: `[procdesc, pty_master]`.
    ExecInJail(ExecInJailRequest),

    /// ★ A point-to-point network for a jail jaild does NOT create — the
    /// jail(8) app-launch lane (network.md §0, step 3). jaild stays the one
    /// allocator: it picks the /30, creates the epair and configures the host
    /// end; the caller hands `epair_b` to jail(8) as `vnet.interface` and
    /// configures the app end (the `mac`, the address, the route) from the
    /// host before the app runs. Refused unless pf isolation is loaded.
    AllocateNet {
        jail_name: String,
        mac: String,
        #[serde(default)]
        grants: Option<NetGrants>,
        /// The routing table (FIB) the host end goes in; see
        /// [`NetworkConfig::Routed`]'s `fib`.
        #[serde(default)]
        fib: Option<u32>,
    },

    /// Release what [`Request::AllocateNet`] made for `jail_name`: destroy
    /// the epair, free the /30. Idempotent.
    ReleaseNet { jail_name: String },

    /// Replace the `listen` part of a running jail's grants (the network
    /// changed, the person allowed or took back a port, or it was quit).
    /// Refused for a jail with no grants, and for a host port another jail
    /// holds. An empty list removes every listen rule and forwarder.
    SetListen { jail_name: String, listen: Vec<NetListen> },

    /// How many connections reach a running jail's `listen` ports now
    /// (the forwarder's, and pf's established states from a network).
    /// Answer: [`Response::ListenStats`].
    ListenStats { jail_name: String },

    /// Where to reach a running jail's `this-computer` listen `port`
    /// (background-apps.md §4.4): its own jail address, only while a
    /// this-computer rule for that port is loaded. Answer:
    /// [`Response::ListenTarget`].
    ListenTarget { jail_name: String, port: u16 },

    /// Health check. Returns `Response::Ok` if jaild is alive.
    Ping,

    /// Where a jaild-created jail is: [`Response::JailInfo`], answered from
    /// jaild's state and the kernel. A name jaild did not create is
    /// `PolicyDenied`, as for [`Request::ExecInJail`]. ★ For a running jail
    /// each answer forks rctl(8) twice (its memory use and cap): fine at
    /// portcullisd's one a second per instance, not for a polling loop.
    JailInfo { name: String },

    /// A TCP socket listening on `127.0.0.1:port` inside a jaild-created
    /// jail's own network stack (0: any port), handed back as one descriptor
    /// with `Response::Ok`. For a workspace's egress proxy: the socket is
    /// bound in the jail, served from the host.
    ListenInJail { name: String, port: u16 },

    /// Read-only snapshot of all jaild-managed jails with their immutable
    /// generation counter `(jail_name, jail_gen)` (game-mode.md §2.2).
    JailSnapshot,

    /// Apply or refresh a transient Game Mode RCTL override keyed by
    /// `(jail_name, jail_gen)` with a bounded heartbeat TTL (5–10 s).
    /// Applies `min(manifest_ceiling, gamemode_cap)` and restores stored
    /// manifest ceilings on clear, TTL expiry, connection EOF, or startup.
    SetGameModeRctl(GameModeRctlRequest),

    /// Explicitly revert a transient Game Mode RCTL override for `(jail_name, jail_gen)`
    /// and restore stored manifest ceilings.
    ClearGameModeRctl { jail_name: String, jail_gen: u64 },

    /// Attach or refresh FreeBSD `dummynet(4)` (`fq_codel`) inside an
    /// existing `atrium/<jail>` pf anchor for `(jail_name, jail_gen)` (5 s TTL + EOF).
    SetGameModeNetQos(GameModeNetQosRequest),

    /// Revert `dummynet(4)` shaping on `atrium/<jail>` and restore baseline anchor rules.
    ClearGameModeNetQos { jail_name: String, jail_gen: u64 },
}

/// What kind of jail a [`CreateJailRequest`] is, when it is one portcullisd
/// makes for a person (app-jails-via-jaild.md §3). jaild records it and
/// holds the request, and every later [`ExecInJailRequest`] into the jail,
/// to the class's rules.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum JailClass {
    /// An app's jail: its exec uid must be bound to `app_id` and `owner` in
    /// the launch registry, and its groups are the owner's files groups.
    App {
        owner: String,
        app_id: String,
        /// Started under the debugger: the jail may debug its own processes.
        #[serde(default)]
        debug: bool,
    },
    /// A workspace: `allow.unprivileged_proc_debug` for this jail only, no
    /// children; processes run as the owner's accounts or the jail's root.
    Develop { owner: String },
    /// A console beside an app, or an empty console: no children; processes
    /// run as the owner's accounts or the jail's root.
    Terminal { owner: String },
}

impl JailClass {
    pub fn owner(&self) -> &str {
        match self {
            JailClass::App { owner, .. } | JailClass::Develop { owner } | JailClass::Terminal { owner } => owner,
        }
    }
}

/// A device set an app capability shows in the app's own devfs mount
/// (app-jails-via-jaild.md §3 item 3). Typed, so no rule text crosses the
/// socket; jaild owns the node patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClass {
    /// `graphics`: the Fresco cdev.
    Fresco,
    /// `usb_hid`: input event devices.
    Input,
    /// `camera`: video capture devices.
    Camera,
}

impl DeviceClass {
    /// The devfs path pattern this class unhides.
    pub fn pattern(self) -> &'static str {
        match self {
            DeviceClass::Fresco => "fresco0",
            DeviceClass::Input => "input/event*",
            DeviceClass::Camera => "video*",
        }
    }
}

/// Most supplementary groups an exec may carry past its gid.
pub const MAX_EXEC_GROUPS: usize = 16;

/// Who an [`ExecInJailRequest`] runs as, when not the jail's recorded uid.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ExecIdentity {
    pub uid: u32,
    pub gid: u32,
    /// Supplementary groups past `gid`, at most [`MAX_EXEC_GROUPS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<u32>,
}

/// Request body for [`Request::ExecInJail`].
///
/// The uid is NOT caller-supplied: jaild runs the process as the jail's
/// own recorded app-uid (non-root) by default, or as root iff `want_root`
/// — which portcullisd only sets after the `jail_exec_root` capability
/// check. This keeps "non-root by default, root is a gated escalation"
/// enforced at the kernel boundary, not just in the broker.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecInJailRequest {
    /// Name of the EXISTING jaild-created jail to attach into.
    pub name: String,
    /// Binary to exec inside the jail (e.g. `/bin/sh`).
    pub path: String,
    /// argv for the exec'd process.
    pub argv: Vec<String>,
    /// Environment for the exec'd process.
    #[serde(default)]
    pub env: Vec<EnvPair>,
    /// Run as root inside the jail instead of the jail's app-uid.
    #[serde(default)]
    pub want_root: bool,
    /// Initial pty window size.
    pub cols: u16,
    pub rows: u16,
    /// Run as this account instead (a classed jail only, checked against
    /// its class; not with `want_root`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ExecIdentity>,
    /// Directory to start in, inside the jail, entered after the drop.
    /// Absolute; `/` when it cannot be entered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The process's umask (at most 0o777). Unset: 0o022.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub umask: Option<u32>,
    /// The caller's stdin, stdout and stderr ride the request (three
    /// descriptors) instead of a pty; the response carries the procdesc
    /// alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdio: bool,
}

/// Runtime-mount attachment. See `docs/spec/storage.md` §6.2.
///
/// Note: the `MountKind` field is named `mount_kind` rather than
/// `kind` to avoid colliding with the Request enum's
/// `#[serde(tag = "kind")]` discriminator (which is flattened
/// over this struct's fields by serde for tuple-variant enums).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AttachMountRequest {
    pub jail_name:  String,
    pub source:     String,
    /// Path inside the jail's chroot. e.g. `/var/projects`.
    pub dest:       String,
    pub mount_kind: MountKind,
    /// tmpfs only; see `MountSpec::size_mb`.
    #[serde(default)]
    pub size_mb:    Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DetachMountRequest {
    pub jail_name: String,
    /// In-jail dest, same value used at AttachMount time. jaild
    /// re-prepends the jail's chroot path internally.
    pub dest:      String,
    #[serde(default)]
    pub force:     bool,
}

/// The bounded signal set the Reap broker accepts — no raw signal numbers, so a
/// governor can never ask jaild to deliver an arbitrary signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum ReapSignal {
    /// SIGINFO — "shed caches but keep running" (the onTrimMemory analog).
    Trim,
    /// SIGTERM — "exit gracefully" (onDestroy).
    Exit,
    /// SIGKILL — force.
    Kill,
}

impl ReapSignal {
    /// The libc signal number this maps to.
    pub fn signum(self) -> i32 {
        match self {
            ReapSignal::Trim => libc::SIGINFO,
            ReapSignal::Exit => libc::SIGTERM,
            ReapSignal::Kill => libc::SIGKILL,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReapRequest {
    pub jail_name: String,
    pub signal:    ReapSignal,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SetRctlRequest {
    pub jail_name:    String,
    /// `memoryuse` cap in MiB; the enforced action is sigkill. ★ Clamped to
    /// the jail's static ceiling (`RctlLimits::memoryuse_mb` at create), so
    /// the federation can tighten a capped jail but never loosen it.
    pub memoryuse_mb: u64,
    /// `pcpu` cap, percent of one CPU, action `deny` (throttle). `None`
    /// leaves the jail's CPU rule as it is.
    #[serde(default)]
    pub pcpu: Option<u32>,
    /// Storage read bytes/sec cap (`readbps:throttle`).
    #[serde(default)]
    pub readbps: Option<u64>,
    /// Storage write bytes/sec cap (`writebps:throttle`).
    #[serde(default)]
    pub writebps: Option<u64>,
    /// Storage read IOPS cap (`readiops:throttle`).
    #[serde(default)]
    pub readiops: Option<u64>,
    /// Storage write IOPS cap (`writeiops:throttle`).
    #[serde(default)]
    pub writeiops: Option<u64>,
}

/// Transient Game Mode RCTL override (game-mode.md §8.2), keyed by immutable
/// `(jail_name, jail_gen)` with a bounded `5–10 s` TTL + socket EOF lifetime.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GameModeRctlRequest {
    pub jail_name: String,
    pub jail_gen: u64,
    /// Lease TTL in milliseconds (clamped to `1_000..=10_000`, default `8_000`).
    #[serde(default)]
    pub ttl_ms: u64,
    #[serde(default)]
    pub memoryuse_mb: Option<u64>,
    #[serde(default)]
    pub pcpu: Option<u32>,
    #[serde(default)]
    pub readbps: Option<u64>,
    #[serde(default)]
    pub writebps: Option<u64>,
    #[serde(default)]
    pub readiops: Option<u64>,
    #[serde(default)]
    pub writeiops: Option<u64>,
}

/// Per-jail `dummynet(4)` shaping tier attached inside `atrium/<jail>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetQosTier {
    /// Tier U0 low-latency priority `fq_codel` queue (unthrottled).
    Priority,
    /// Tier U2 soft-capped bulk `fq_codel` pipe (`bw_kbps`).
    BulkCap,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GameModeNetQosRequest {
    pub jail_name: String,
    pub jail_gen: u64,
    pub tier: NetQosTier,
    #[serde(default)]
    pub bw_kbps: Option<u32>,
    /// Lease TTL in milliseconds (clamped to `1_000..=5_000`, default `5_000`).
    #[serde(default)]
    pub ttl_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct JailSnapshotEntry {
    pub jail_name: String,
    #[serde(default)]
    pub jid: i32,
    pub jail_gen: u64,
    pub uid: u32,
    #[serde(default)]
    pub class: Option<JailClass>,
    #[serde(default)]
    pub is_build: bool,
}

/// Resource limits a jail is CREATED with, applied by jaild before the jail
/// exists (rctl accepts a rule for a jail name ahead of the jail), so the
/// entry is capped from its first instruction. Removed with the jail.
///
/// ★ CPU is `pcpu` with action `deny`, not `cputime`: `deny` on pcpu
/// THROTTLES — the jail is descheduled when it exceeds its share and resumes
/// — which is the same freeze-not-kill posture memfed takes for memory, and
/// it bounds what a spinning page costs everyone else while it runs. A total
/// `cputime` budget can only be enforced by a signal; the per-process form
/// of that (RLIMIT_CPU) is set by a worker itself where it wants one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct RctlLimits {
    /// `memoryuse` in MiB, action sigkill; also the jail's ceiling for later
    /// SetRctl requests.
    #[serde(default)]
    pub memoryuse_mb: Option<u64>,
    /// `pcpu` in percent of one CPU (200 = two cores), action deny.
    #[serde(default)]
    pub pcpu: Option<u32>,
    /// `readbps` in bytes/sec, action throttle.
    #[serde(default)]
    pub readbps: Option<u64>,
    /// `writebps` in bytes/sec, action throttle.
    #[serde(default)]
    pub writebps: Option<u64>,
    /// `readiops` in ops/sec, action throttle.
    #[serde(default)]
    pub readiops: Option<u64>,
    /// `writeiops` in ops/sec, action throttle.
    #[serde(default)]
    pub writeiops: Option<u64>,
}

impl RctlLimits {
    pub fn is_empty(&self) -> bool {
        self.memoryuse_mb.is_none()
            && self.pcpu.is_none()
            && self.readbps.is_none()
            && self.writebps.is_none()
            && self.readiops.is_none()
            && self.writeiops.is_none()
    }
}

/// Create-jail spec.
///
/// V0 fields (`name`, `path`, `children_max`) are unchanged. V1a
/// adds `mounts` and `exec`. If `exec` is `None` the jail is
/// created persistently (no process inside) — useful for hand
/// testing and for the V0 path. If `exec` is `Some`, jaild
/// `pdfork`s, the child applies `mounts`, attaches the new jail,
/// drops privileges, and `execve`s the binary; the parent returns
/// the procdesc fd via `SCM_RIGHTS` alongside the JSON response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CreateJailRequest {
    /// Jail name. Validated against the policy's name rules
    /// (charset + prefix allowlist).
    pub name: String,

    /// Filesystem path that becomes the jail root. Must be a
    /// directory in the policy's `mount_sources.ro_paths` ∪
    /// `rw_paths` ∪ matching `rw_patterns` (or `/` for tests).
    pub path: String,

    /// `children.max` for hierarchical jail creation. 0 = leaf
    /// jail. Bounded by `policy.children_max.max`.
    #[serde(default)]
    pub children_max: u32,

    /// nullfs / tmpfs mounts to apply *inside* the jail before
    /// jail_attach. Each source must be in the policy's mount
    /// allow-list (matching ro vs rw).
    #[serde(default)]
    pub mounts: Vec<MountSpec>,

    /// Numeric devfs ruleset ID. 0 (the default) means "inherit
    /// the host's devfs", which is permissive — production jails
    /// should always set a non-zero ruleset constraining
    /// `/dev/*` visibility per their capability profile. Validated
    /// against `policy.devfs_rulesets.allowed_ids` (0 always OK).
    #[serde(default)]
    pub devfs_ruleset: u32,

    /// Network configuration. Default `Disable` = no
    /// `socket(AF_INET, ...)` allowed in the jail. See
    /// `docs/spec/network.md` for the full taxonomy.
    #[serde(default)]
    pub network: NetworkConfig,

    /// If set, the broker forks (pdfork), applies mounts,
    /// jail_attaches, drops to (gid, uid), and execs the binary.
    /// The parent returns the procdesc fd via SCM_RIGHTS.
    /// If unset, the jail is created persistently and the caller
    /// is responsible for an eventual `RemoveJail`.
    #[serde(default)]
    pub exec: Option<ExecSpec>,

    /// rctl limits applied before the jail exists, and removed with it.
    /// Requires `policy.resource_control.allow_rctl` and a kernel booted
    /// with `kern.racct.enable=1`; jaild refuses rather than create the
    /// jail uncapped when either is missing.
    #[serde(default)]
    pub rctl: Option<RctlLimits>,

    /// ★★★ The HOST IDENTITY the jail reports (portcullis.md §9.1c): synthetic,
    /// per app, never the real machine's. Without these a jail reports an
    /// empty hostname, hostid 0 and a zero UUID — identical everywhere, which
    /// breaks host-keyed software (licence managers) and is no identity at
    /// all. `hostname` defaults to the jail name; hostid/hostuuid are set only
    /// when given (the caller derives them — jaild does no crypto).
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub hostid:   Option<u32>,
    #[serde(default)]
    pub hostuuid: Option<String>,

    /// `allow.mlock` for the jail: its processes may lock memory. Only for
    /// jails named in `policy.mlock.allow_jails` (Arca, arca.md §6.3).
    #[serde(default)]
    pub allow_mlock: bool,

    /// `allow.tessera_keys` for the jail: it may use the Tessera keyring
    /// (/dev/tesserakeys). Only for jails named in
    /// `policy.tessera_keys.allow_jails` (arcad, tessera-encryption.md §4.3).
    #[serde(default)]
    pub allow_tessera_keys: bool,

    /// `allow.tessera_backup` for the jail: it may open
    /// /dev/tessera_backup (copy, list, retire and restore backup
    /// versions). Only for jails named in `policy.tessera_backup.allow_jails`
    /// (horreumd, backup.md §13.11).
    #[serde(default)]
    pub allow_tessera_backup: bool,

    /// `allow.vmm` for the jail: its processes may create virtual machines
    /// through /dev/vmmctl. Only for jails named in `policy.vmm.allow_jails`
    /// (the Vaahana runtime). jaild loads vmm.ko for the first such jail.
    #[serde(default)]
    pub allow_vmm: bool,

    /// The jail's system call filter class (jail-sysfil.md §5): a profile
    /// name from the policy's `[sysfil.profiles]`. The kernel gets the
    /// resolved lists as `sysfil.*` parameters at jail creation, and they
    /// can never be widened afterwards. `None` = no filter, refused when
    /// `policy.sysfil.required` is set.
    #[serde(default)]
    pub syscall_profile: Option<String>,

    /// ONE device node to show in this jail's devfs, e.g. `hidraw3`: a
    /// per-device driver's own device (sigillum.md §4). Only with a pinned
    /// ruleset whose `grant_nodes` allow the name; jaild applies `unhide`,
    /// owner = the pin's uid and mode 0600 to this mount alone, after
    /// mounting devfs and before anything runs.
    #[serde(default)]
    pub devfs_grant: Option<String>,

    /// More nodes of the same device, granted the same way, for a device
    /// that is several nodes: a USB device is `ugenB.A` (a symlink) and
    /// `usb/B.A.0` (device-assignment.md §6.3). Each must be allowed by the
    /// pin's `grant_nodes`, and needs `devfs_grant` set; at most 7.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devfs_grants: Vec<String>,

    /// Serve a FUSE filesystem from this jail (device-assignment.md §6.4).
    /// jaild opens the partition and `/dev/fuse` itself, mounts fusefs on
    /// `mountpoint` on the host with the fuse fd, and hands the jailed exec
    /// the two descriptors as fd 3 (the partition) and fd 4 (`/dev/fuse`).
    /// The jail never sees either node and needs no `allow.mount`. Only on a
    /// pinned ruleset whose `fuse_devices` allow `device` and under its
    /// `fuse_mount_prefix`; the mount goes when the jail is removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuse: Option<FuseServe>,

    /// The kind of person-owned jail this is (app, workspace, console).
    /// `None`: a service, component or one-shot, held to the rules those
    /// already have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<JailClass>,

    /// Device sets shown in this jail's devfs mount (an `app` class jail
    /// with a devfs ruleset only; each at most once).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceClass>,
}

/// See [`CreateJailRequest::fuse`].
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FuseServe {
    /// The block device relative to `/dev`: `da0p1`, `da1s1`. Empty: no
    /// device, a network share server's mount (`[share_servers]` only).
    pub device:     String,
    /// Absolute host path the filesystem appears on: `/media/usb-da0p1`.
    pub mountpoint: String,
    /// Open the device read-only and mount with `ro`.
    #[serde(default)]
    pub read_only:  bool,
    /// The caller sends one descriptor with the request, a socket, which
    /// the server gets as fd 5: how dispensatord hands it grant mounts
    /// (device-assignment.md §4.8).
    #[serde(default)]
    pub control:    bool,
    /// Instead of a device: a directory on the host, a trusted stick's
    /// Tessera mount (`/media/<part>`), which jaild opens and hands over as
    /// fd 3, so the server reaches that tree and nothing else
    /// (`[stick_servers]` only, tessera-encryption.md §7.2a). Empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub root_dir:   String,
    /// The caller sends `device` already open, as the request's first
    /// descriptor (before `control`'s): jaild checks it is that device,
    /// opened as `read_only` says, and doesn't open it itself, so a disk
    /// GEOM is still tasting never holds jaild's request loop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disk:       bool,
}

/// One mount applied inside a jail. `source` is a path on the host
/// fs that must appear in the policy file; `dest` is a path inside
/// the jail's chroot (relative to `path` from the parent struct).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MountSpec {
    pub source: String,
    pub dest:   String,
    pub kind:   MountKind,
    /// tmpfs only: the filesystem's size in MiB. `None` gets the policy's
    /// ceiling (`mount_sources.max_tmpfs_mb`) — never "unbounded". Ignored for
    /// nullfs, which has no size of its own.
    #[serde(default)]
    pub size_mb: Option<u64>,
    /// tmpfs only: the root directory's mode and owner. `None` is root:wheel
    /// 0755 (tmpfs's default), which a non-root service cannot write. jaild
    /// takes only the jail's own exec uid/gid (or root) and no setuid,
    /// setgid or sticky-less world-writable mode. Ignored for nullfs.
    #[serde(default)]
    pub owner: Option<TmpfsOwner>,
    /// nullfs only: nothing on the mount may be executed (`MNT_NOEXEC`), for
    /// an app's data folders. An app jail's nullfs mounts are always
    /// `nosuid` as well.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub noexec: bool,
}

/// A tmpfs mount's root: `mode` (permission bits only), `uid`, `gid`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub struct TmpfsOwner {
    pub mode: u32,
    pub uid:  u32,
    pub gid:  u32,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MountKind {
    /// Read-only nullfs over `source`. `source` must be in
    /// `policy.mount_sources.ro_paths`.
    RoNullfs,
    /// Read-write nullfs over `source`. `source` must be in
    /// `policy.mount_sources.rw_paths` or match an
    /// `rw_patterns` glob.
    RwNullfs,
    /// tmpfs mount; `source` is ignored (use any string). Always SIZED:
    /// tmpfs is RAM, and an unsized one is a way for any jail to take all of
    /// it — see `MountSpec::size_mb`.
    Tmpfs,
}

/// What to exec inside the new jail. Validated end-to-end:
/// `path` against `exec_paths.allowed_prefixes`, `argv[0]`'s
/// basename against `path`'s basename, env keys against
/// `env.allowed_keys` ∪ `env.allowed_prefixes`, uid against
/// `uid.min_user_uid..max_user_uid` ∪ `allowed_system_uids`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecSpec {
    pub path: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub env:  Vec<EnvPair>,
    pub uid:  u32,
    pub gid:  u32,
    /// ★ The process's stdin/stdout/stderr are the CALLER's: exactly three
    /// descriptors ride on this request's frame (SCM_RIGHTS, in that order)
    /// and the child dup2s them onto 0/1/2 instead of jaild's per-jail log.
    /// How a one-shot worker speaks its protocol to the broker that asked for
    /// it (portcullis.md §6.5.4). Only an instance root may set it — see
    /// `jaild_policy::ExecPaths::instance_root_dir`.
    #[serde(default)]
    pub stdio: bool,
    /// ★ Listening sockets the supervisor bound for this service before
    /// starting it (fast-boot.md §5): exactly this many descriptors ride the
    /// request, in this order, and the service gets them at fd 3, 4, … A
    /// client that connects before the service is up waits in the listen
    /// backlog instead of failing, and the supervisor keeps its copies, so a
    /// restarted service gets the same sockets. Each entry is the socket's
    /// bound host path; jaild checks that each descriptor is a listening
    /// AF_UNIX stream socket bound there, under the source of one of this
    /// request's rw_nullfs mounts (server::check_listen); the service finds them through ATRIUM_LISTEN_FDS and
    /// ATRIUM_LISTEN_PATHS (in-jail paths). Not with `stdio`
    /// or FUSE serving. At most [`MAX_LISTEN_FDS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen: Vec<String>,
    /// ★ Readiness (fast-boot.md §6.1): one more descriptor rides the
    /// request after the listening sockets, the write end of a pipe. The
    /// service gets it at the next fd and its number in ATRIUM_READY_FD, and
    /// writes "READY\n" there once it serves; the supervisor holds the read
    /// end and starts the services that are `after` it. jaild checks it is a
    /// pipe open for writing. Services only, never with `stdio` or FUSE.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ready: bool,
    /// Supplementary groups past `gid` (at most [`MAX_EXEC_GROUPS`]): for
    /// an `app` class jail, the owner's files groups. Empty: exactly `{gid}`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<u32>,
    /// The directory the entry starts in, inside the jail, entered after the
    /// privilege drop; `None` is the jail's root. Absolute, no `..`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// The highest routing table a jail's epair may be put in: atrium-net's
/// route domains are FIBs 1..=8.
pub const MAX_FIB: u32 = 8;

/// The resolver a jail in a route domain is given (its `resolv.conf`): any
/// address off the jail would do, as atrium-net redirects every DNS packet
/// of the domain's apps to the domain's tunnel (vpn.md §5.5). This one is a
/// host-end address, so with no redirect (the tunnel down, or no DNS for it)
/// the base ruleset's block of the host's own addresses drops it: no name
/// resolves, and none leaks.
pub const DOMAIN_RESOLVER: &str = "100.64.0.1";

/// The most listening sockets one service may be handed (choragusd has 8).
pub const MAX_LISTEN_FDS: usize = 12;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EnvPair {
    pub key:   String,
    pub value: String,
}

/// Per-jail network configuration. See `docs/spec/network.md` for
/// the architectural model; jaild policy gating in
/// `jaild_policy::NetworkPolicy`.
///
/// V0 (this commit) implements `Disable` and `Lo0Alias`. `Vnet`
/// and `HostAlias` are reserved for future commits and rejected
/// at the validator until then.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum NetworkConfig {
    /// No network access. `ip4=disable` on the jail; processes
    /// inside cannot `socket(AF_INET, ...)`. Default.
    ///
    /// ★ But the jail still shares the host's network STACK, so it can list
    /// the host's interfaces — and read their real MACs (portcullis.md §9.1c).
    /// Right for Atrium's own services; apps get [`NetworkConfig::Isolated`].
    Disable,
    /// No network, AND no view of the host's: `vnet=new` with nothing moved
    /// in, so the jail's stack holds only its own `lo0` (down). No host
    /// interface, address or MAC is visible (portcullis.md §9.1c). What every
    /// app without a network capability gets. (vnet and `ip4=disable` cannot
    /// be combined — the kernel refuses IP restrictions on a vnet jail.)
    Isolated,
    /// ★ An own stack WITH network (network.md §0): vnet=new plus one end of a
    /// point-to-point epair on a /30 that jaild allocates, carrying `mac` — the
    /// app's derived, locally-administered address, never the real NIC's. The
    /// host end joins interface group `atrium`, where pf blocks app->host and
    /// app->app; jaild refuses this unless those rules are loaded.
    Routed {
        mac: String,
        /// Finer grants (network.md §0.1). `None` = outbound anywhere — what
        /// `network = "full"` means — still never the host or another app.
        #[serde(default)]
        grants: Option<NetGrants>,
        /// ★ The routing table the host end of the epair is put in (vpn.md
        /// §5.3, persona scope): packets the app sends are routed by that
        /// table, which atrium-net fills with a tunnel's routes (or nothing:
        /// the kill switch). `None`: the host's own table, 0. The number is
        /// atrium-net's (its `route-domain` answer), 1..=[`MAX_FIB`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fib: Option<u32>,
    },
    /// An own stack with ONLY a working loopback (the `loopback` capability):
    /// vnet=new, its own `lo0` up on 127.0.0.1/::1, nothing else — no
    /// interface to the host or anything beyond it. Configured before the app
    /// runs (the same create-persistent → configure → attach sequence as
    /// `Routed`); no /30, no pf needed, since there is no path out.
    Loopback,
    /// A specific 127.x.x.x address aliased on the host's lo0.
    /// `addr` is in CIDR form (e.g. "127.10.0.5/32"). Must
    /// match (CIDR-contained-in) one of
    /// `policy.network.allowed_addrs_on_lo0`.
    Lo0Alias { addr: String },
    /// Inherit the host's IPv4 addresses (`ip4=JAIL_SYS_INHERIT`): the
    /// jail shares the host's network stack and may bind any host address.
    /// For network-facing system daemons (stoad) that must be reachable
    /// on/off-host; filesystem + process isolation still apply. Powerful —
    /// gated by `policy.network.allow_inherit_jails` (an allowlist of jail
    /// names), NOT handed out generally. See docs/spec/network.md.
    Inherit,
    /// Reserved for V1.
    Vnet     { bridge: String, addr: String, gateway: Option<String> },
    /// Reserved for V1.
    HostAlias { interface: String, addr: String },
}

impl Default for NetworkConfig {
    fn default() -> Self {
        NetworkConfig::Disable
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// A network allocated by [`Request::AllocateNet`].
    NetAllocated { epair_b: String, app_addr: String, host_addr: String },

    /// Answer to [`Request::ListenStats`].
    ListenStats { connections: u32 },

    /// Answer to [`Request::ListenTarget`]: `ip:port` in the jail.
    ListenTarget { addr: String },

    /// Generic "your request succeeded with no payload" (Ping,
    /// RemoveJail).
    Ok,

    /// CreateJail succeeded; jail is alive in the kernel.
    JailCreated(CreateJailResponse),

    /// ExecInJail succeeded; the process is running inside the jail on a
    /// pty. Two fds ride SCM_RIGHTS alongside this body, in order:
    /// `[procdesc, pty_master]` (only `[procdesc]` with `stdio`). `uid` is
    /// what it actually runs as inside the jail.
    JailExecStarted { pid: i32, uid: u32 },

    /// [`Request::JailInfo`]: `jid` is `None` when the jail is recorded but
    /// not running. `memory` is its resident memory in bytes (rctl
    /// `memoryuse`) and `memory_cap` the smallest `memoryuse` cap on it,
    /// both `None` where racct can't say (not running, no RACCT).
    JailInfo {
        jid: Option<i32>, path: String, persist: bool,
        #[serde(default)]
        memory: Option<u64>,
        #[serde(default)]
        memory_cap: Option<u64>,
    },

    /// Request was structurally valid but rejected by jaild's
    /// policy (mount source not allowed, name pattern bad, …).
    /// Caller can surface this to the user; it's not retryable.
    /// `rule` is owned so the response round-trips through serde
    /// (deserialization can't borrow). Server-side this comes
    /// from `JaildError::PolicyViolation { rule: &'static str }`
    /// — the conversion to owned happens at the dispatch boundary.
    PolicyDenied { rule: String, detail: String },

    /// Request was valid + allowed but the underlying syscall
    /// failed. Typically transient (ENOMEM, EAGAIN) or a kernel
    /// configuration issue.
    SyscallFailed { name: String, errno: i32, msg: String },

    /// Answer to [`Request::JailSnapshot`].
    JailSnapshot { jails: Vec<JailSnapshotEntry> },

    /// Catch-all for anything that doesn't fit the above. Used
    /// for malformed JSON, oversize frames, etc. Caller should
    /// treat this as fatal.
    Error { detail: String },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CreateJailResponse {
    pub jid: i32,
    /// PID of the exec'd child, or 0 if no `exec` was supplied
    /// (V0 path: persistent jail, no process inside).
    #[serde(default)]
    pub pid: i32,
    /// True if a procdesc fd was sent alongside this response via
    /// SCM_RIGHTS. The fd is at the front of the receiver's cmsg
    /// buffer; the JSON body merely flags its presence.
    #[serde(default)]
    pub procdesc_attached: bool,
    /// Monotonic jail generation assigned by `jaild` for `(jail_name, jail_gen)`
    /// identity (prevents JID recycling TOCTOU).
    #[serde(default)]
    pub jail_gen: u64,
}

// -----------------------------------------------------------------
// Length-prefixed framing.
// -----------------------------------------------------------------

/// Read one length-prefixed frame from `r`. Returns `Ok(None)` on
/// clean EOF before any byte is read (peer closed); any other
/// short read is an error.
pub fn read_frame<R: Read>(mut r: R) -> Result<Option<Vec<u8>>, JaildError> {
    let mut len_buf = [0u8; 4];
    match r.read(&mut len_buf)? {
        0 => return Ok(None),
        n if n < 4 => {
            // Got 1-3 bytes then EOF — protocol violation, but
            // treat as peer-closed for resilience.
            r.read_exact(&mut len_buf[n..])?;
        }
        _ => {}
    }
    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FRAME_BYTES {
        return Err(JaildError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame too large: {len} > {MAX_FRAME_BYTES}"),
        )));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// Write `body` framed with its u32-LE length to `w`. Single
/// `write_all`s for both header and body — caller is responsible
/// for flushing if needed.
pub fn write_frame<W: Write>(mut w: W, body: &[u8]) -> Result<(), JaildError> {
    if body.len() as u64 > MAX_FRAME_BYTES as u64 {
        return Err(JaildError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("outbound frame too large: {} > {MAX_FRAME_BYTES}", body.len()),
        )));
    }
    let len = (body.len() as u32).to_le_bytes();
    w.write_all(&len)?;
    w.write_all(body)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The rctl additions are optional on the wire (§6.5.2e).
    #[test]
    fn rctl_fields_are_optional_on_the_wire() {
        // An older client sends neither; both must still parse.
        let set: SetRctlRequest = serde_json::from_str(r#"{"jail_name":"a","memoryuse_mb":5}"#).unwrap();
        assert_eq!((set.memoryuse_mb, set.pcpu), (5, None));
        let l: RctlLimits = serde_json::from_str(r#"{"pcpu":200}"#).unwrap();
        assert_eq!(l, RctlLimits { memoryuse_mb: None, pcpu: Some(200), ..Default::default() });
        assert!(RctlLimits::default().is_empty() && !l.is_empty());
        let io_set: SetRctlRequest = serde_json::from_str(
            r#"{"jail_name":"a","memoryuse_mb":512,"pcpu":50,"readbps":1048576,"writebps":524288,"readiops":100,"writeiops":50}"#
        ).unwrap();
        assert_eq!((io_set.readbps, io_set.writebps, io_set.readiops, io_set.writeiops), (Some(1048576), Some(524288), Some(100), Some(50)));
    }

    /// Lock the wire format of the governor-broker verbs (the portcullisd client
    /// depends on it): the bounded ReapSignal round-trips and tags are stable.
    #[test]
    fn reap_and_setrctl_serde() {
        let r = Request::Reap(ReapRequest {
            jail_name: "app-org-atrium-web".into(),
            signal: ReapSignal::Exit,
        });
        let back: Request = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
        match back {
            Request::Reap(rr) => {
                assert_eq!(rr.jail_name, "app-org-atrium-web");
                assert_eq!(rr.signal, ReapSignal::Exit);
                assert_eq!(rr.signal.signum(), libc::SIGTERM);
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let s = Request::SetRctl(SetRctlRequest {
            pcpu: None,
            jail_name: "app-org-atrium-web".into(),
            memoryuse_mb: 2048,
            readbps: None,
            writebps: None,
            readiops: None,
            writeiops: None,
        });
        let back: Request = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        match back {
            Request::SetRctl(sr) => {
                assert_eq!(sr.jail_name, "app-org-atrium-web");
                assert_eq!(sr.memoryuse_mb, 2048);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn frame_round_trip() {
        let req = Request::Ping;
        let body = serde_json::to_vec(&req).unwrap();

        let mut buf = Vec::new();
        write_frame(&mut buf, &body).unwrap();

        let mut r = Cursor::new(&buf);
        let got = read_frame(&mut r).unwrap().expect("frame");
        let req2: Request = serde_json::from_slice(&got).unwrap();
        assert!(matches!(req2, Request::Ping));
    }

    #[test]
    fn frame_oversize_rejected() {
        let too_big = (MAX_FRAME_BYTES + 1).to_le_bytes();
        let mut r = Cursor::new(too_big.to_vec());
        let err = read_frame(&mut r).unwrap_err();
        match err {
            JaildError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData),
            other => panic!("wrong err: {other:?}"),
        }
    }

    #[test]
    fn empty_eof_returns_none() {
        let mut r = Cursor::new(Vec::new());
        assert!(read_frame(&mut r).unwrap().is_none());
    }

    #[test]
    fn create_jail_request_serde() {
        let req = Request::CreateJail(CreateJailRequest {
            class: None,
            devices: vec![],
            rctl: None,
            name: "atrium-test".into(),
            path: "/usr/local/share/atrium".into(),
            children_max:  0,
            mounts:        vec![],
            devfs_ruleset: 0,
            network:       NetworkConfig::Disable,
            exec:          None,
            hostname: None,
            hostid: None,
            hostuuid: None,
            allow_mlock: false,
            allow_tessera_keys: false,
            allow_tessera_backup: false,
            allow_vmm: false,
            syscall_profile: None,
            devfs_grant: None,
            devfs_grants: vec![],
            fuse: None,
        });
        let bytes = serde_json::to_vec(&req).unwrap();
        let back: Request = serde_json::from_slice(&bytes).unwrap();
        match back {
            Request::CreateJail(r) => {
                assert_eq!(r.name, "atrium-test");
                assert_eq!(r.path, "/usr/local/share/atrium");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }
}

/// ★ Structured per-app network grants (network.md §0.1). jaild renders the
/// app's pf anchor FROM these — it never loads rule text a caller wrote — and
/// validates every field, so a caller can narrow an app's reach but cannot
/// write a rule that reaches the host or another app without that app's
/// consent (a peer grant only ever names a consent TABLE).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct NetGrants {
    /// This app's consent key — 16 lowercase hex, from its app id — naming the
    /// tables its `inbound` ports publish its address in.
    pub app_key: String,
    #[serde(default)]
    pub outbound_any: bool,
    #[serde(default)]
    pub outbound: Vec<NetDest>,
    #[serde(default)]
    pub peers: Vec<NetPeer>,
    #[serde(default)]
    pub inbound: Vec<u16>,
    /// No pass to the host's resolvers, which a restricted `outbound`
    /// otherwise gets: for a worker handed addresses already resolved
    /// (a print worker), where DNS would only be a way out.
    #[serde(default)]
    pub no_resolver: bool,
    /// A pf tag on the outbound passes, so a later rule can tell these
    /// flows apart after NAT: Crypta's engines only (`CRYPTA_OUTER`,
    /// vpn.md §5.4), which alone may reach a VPN gateway outside its
    /// tunnel. Uppercase letters and `_`, at most 31.
    #[serde(default)]
    pub tag: Option<String>,
    /// Ports it serves to people (background-apps.md §4.3), as the person
    /// allowed them: from a network they allowed it on, or from their own
    /// processes on this computer. Replaced whole by [`Request::SetListen`].
    #[serde(default)]
    pub listen: Vec<NetListen>,
}

/// One port an app serves, and from where.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NetListen {
    pub port: u16,
    #[serde(default)]
    pub udp:  bool,
    pub from: ListenFrom,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ListenFrom {
    /// Devices on the network `iface` is on: an `rdr` from `subnet` to the
    /// app, and a rate-limited pass for that flow.
    Lan { iface: String, subnet: String },
    /// The person's own processes on this computer: a forwarder on
    /// 127.0.0.1 that lets through `owner_uid` and the uids of `owner`'s
    /// apps (the launch registry), nobody else. TCP only.
    ThisComputer { owner_uid: u32, owner: String },
}

/// An outbound destination, already resolved: an IPv4 CIDR (`a.b.c.d/n`).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NetDest {
    pub cidr: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub udp: bool,
}

/// Another app this one may dial: that app's consent key and the port.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NetPeer {
    pub app_key: String,
    pub port: u16,
}
