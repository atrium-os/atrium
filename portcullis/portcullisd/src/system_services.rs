//! System-service manifest loader.
//!
//! Each file under `/etc/atrium/services.d/<name>.toml` describes
//! one system service that portcullisd should ask jaild to launch
//! at boot. These are the "atrium daemons" — frescod,
//! atrium-devevents, vestibulum, etc. — not user apps.
//!
//! Schema is intentionally a thin layer over `jaild::protocol::
//! CreateJailRequest`. portcullisd's job is mostly to pre-validate
//! shape, expand templates (`@<seat>` instances in V2), and submit
//! the requests in a sensible order.
//!
//! V1 schema (this commit):
//!
//! ```toml
//! # /etc/atrium/services.d/atrium-frescod.toml
//! enabled = true
//! name    = "atrium-frescod"
//! path    = "/var/lib/atrium/jails/atrium-frescod"   # a real per-jail root;
//!                          # jaild refuses "/" (no fs/device isolation)
//! children_max = 0
//! devfs_ruleset = 4        # non-zero mounts a per-jail /dev with that ruleset;
//!                          # 0 = no /dev at all
//!
//! [[mounts]]
//! source = "/usr/local/lib"
//! dest   = "usr/local/lib"
//! kind   = "ro_nullfs"
//!
//! [exec]
//! path = "/usr/local/bin/atrium-frescod"
//! argv = ["atrium-frescod", "--seat", "seat0"]
//! uid  = 1001
//! gid  = 1001
//!
//! [[exec.env]]
//! key = "PATH"
//! value = "/bin:/usr/bin"
//! ```
//!
//! Loader returns the list sorted by filename — boot order is
//! lexicographic for V1 (operator names with a numeric prefix:
//! `00-atrium-devevents.toml`, `10-atrium-frescod.toml`,
//! `20-vestibulum-seat0.toml`, …). True dependency-graph ordering
//! lands in V2 if a real cycle ever shows up.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use portcullis_peer::account_uid;

use jaild::protocol::{
    CreateJailRequest, EnvPair, ExecSpec, MountKind, MountSpec, NetworkConfig, TmpfsOwner,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServiceManifest {
    /// Operator switch — disabled services are loaded but skipped
    /// at launch time. Default true.
    #[serde(default = "default_true")]
    pub enabled: bool,

    pub name: String,
    pub path: String,

    /// A session component's app id (`org.atrium.forum-bar`): what the
    /// launch registry records for it, so services that grant by app id
    /// (choragusd's audio-control, frescod's bar layer) know it. `None`: the
    /// jail name stands in.
    #[serde(default)]
    pub app_id: Option<String>,

    #[serde(default)]
    pub children_max: u32,

    #[serde(default)]
    pub devfs_ruleset: u32,

    #[serde(default)]
    pub mounts: Vec<ManifestMount>,

    /// Per-jail volume declarations. portcullisd asks
    /// atrium-volumes to provision each one before launching
    /// the jail; the returned host paths become rw_nullfs
    /// mounts. See `docs/spec/storage.md` and
    /// `docs/spec/atrium-volumes.md`.
    #[serde(default)]
    pub volumes: Vec<ManifestVolume>,

    /// Network configuration. Default is `disable` (jail has no
    /// network). See `docs/spec/network.md`.
    #[serde(default)]
    pub network: ManifestNetwork,
    /// `allow.mlock` for the jail (jaild allowlists it per jail name in
    /// `policy.mlock.allow_jails`). Arca sets it: its secrets live in locked
    /// memory and it refuses to serve without it.
    #[serde(default)]
    pub allow_mlock: bool,
    /// `allow.tessera_keys` for the jail (jaild allowlists it per jail name
    /// in `policy.tessera_keys.allow_jails`). arcad sets it to load Tessera
    /// volume keys into the kernel.
    #[serde(default)]
    pub allow_tessera_keys: bool,
    /// `allow.tessera_backup` for the jail (jaild allowlists it per jail
    /// name in `policy.tessera_backup.allow_jails`). horreumd sets it to
    /// open /dev/tessera_backup (backup.md §13.11).
    #[serde(default)]
    pub allow_tessera_backup: bool,

    pub exec: Option<ManifestExec>,
    /// Listening sockets the supervisor binds BEFORE starting anything and
    /// hands to the service at fd 3, 4, … (fast-boot.md §5): a client that
    /// connects early waits in the backlog instead of failing, and a
    /// restarted service gets the same sockets back.
    #[serde(default)]
    pub sockets: Vec<ManifestSocket>,

    /// Services (by manifest `name`) that must be ready before this one is
    /// launched (fast-boot.md §6.2). Names that are not enabled manifests
    /// are ignored with a warning; a cycle refuses the whole set.
    #[serde(default)]
    pub after: Vec<String>,

    /// Boot class (fast-boot.md §6.3): `login`, `system` (default) or `idle`.
    #[serde(default)]
    pub class: crate::boot_graph::BootClass,

    /// `[ready] notify = true`: the service reports readiness itself by
    /// writing "READY\n" to $ATRIUM_READY_FD (fast-boot.md §6.1). Without it,
    /// a service is ready once launched (its sockets are already bound).
    #[serde(default)]
    pub ready: Option<ManifestReady>,

    #[serde(default)]
    pub supervision: Supervision,

    /// Per-jail capabilities. Things the operator authorizes the
    /// jail to ask portcullisd for at runtime — most notably,
    /// AttachMount / DetachMount of additional volumes onto the
    /// running jail. Jaild's policy file is the *outer* allow-list
    /// (cluster-wide ceiling); this `[capabilities]` block is the
    /// *inner* per-service grant. Both must allow for an operation
    /// to land. Default: nothing granted.
    #[serde(default)]
    pub capabilities: Capabilities,
}

/// Operator-facing capability grants for the manifest's jail.
/// Add new capabilities here additively.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Capabilities {
    /// If true, portcullisd forwards AttachMount/DetachMount
    /// requests for this jail to jaild. The mount source must
    /// also be allow-listed in `attach_mount_sources` (prefix
    /// match). False (default) → portcullisd refuses with a
    /// `cap.attach_mount.denied` policy error before ever
    /// reaching jaild.
    #[serde(default)]
    pub attach_mount: bool,

    /// Source-path allow-list for AttachMount on this jail. An
    /// entry "/mnt/usb/" allows source "/mnt/usb/photos" but not
    /// "/mnt/usb-other/...". Trailing slash recommended for
    /// directory matching. Empty list with `attach_mount = true`
    /// authorizes the capability but no sources — useful for
    /// allowing detach-only.
    #[serde(default)]
    pub attach_mount_sources: Vec<String>,

    /// If true, portcullisd forwards this jailed service's Reap /
    /// SetRctl requests to jaild — the inner grant for a memory
    /// governor (atrium-memoryd / atrium-memfed). The jaild policy
    /// file's `[resource_control]` is the *outer* ceiling; both must
    /// allow (mirrors `attach_mount`). Default false → portcullisd
    /// refuses with `cap.memory_govern.denied` before reaching jaild.
    /// Grant this ONLY to the blessed governor services — it lets the
    /// holder ask jaild to signal/cap any jaild-created jail, so it is
    /// cross-jail authority (kept off every user app).
    /// See `atrium-memory-pressure.md` §9.5.
    ///
    /// Consumed by `main.rs::handle_govern`, which maps a GovernReap/
    /// GovernSetRctl caller's peer uid -> this manifest -> a jaild Reap/SetRctl.
    #[serde(default)]
    pub memory_govern: bool,

    /// If true, portcullisd serves this jailed service's session-launcher
    /// verbs — LaunchSessionComponent (registry-bounded jail creation) and
    /// VerifyCredential (shadow/PAM check). The inner grant for the jailed,
    /// non-root session launcher (_ostiarius); granted ONLY to it. The
    /// session-component registry is the *outer* bound on what it can launch.
    /// See `docs/spec/ostiarius-privsep.md`. Consumed by
    /// `main.rs::handle_session`.
    #[serde(default)]
    pub session_launch: bool,

    /// If true, portcullisd serves this jailed service's `ExecInJail` verb —
    /// exec a shell inside an EXISTING jaild-created jail on a pty (Stoa's
    /// jail-target sessions; stoa.md §4.5). Granted to the jailed, non-root
    /// session broker (`_stoad`). The shell runs as the jail's own app-uid
    /// (non-root); `jail_exec_root` is required additionally to run as root
    /// inside the jail. Consumed by `main.rs`.
    #[serde(default)]
    pub jail_exec: bool,

    /// If true, this service may request `want_root` on `ExecInJail` — a
    /// root shell inside the target jail. A strictly higher grant than
    /// `jail_exec`; default-deny. Without it, `want_root` requests are
    /// refused even from a `jail_exec` holder.
    #[serde(default)]
    pub jail_exec_root: bool,

    /// If true, portcullisd hands this service (Stoa's `_stoad`) the
    /// directory a person's sessions are kept in, in that persona's key
    /// group (`SessionStateDir`, stoa.md §5.4a). Default-deny.
    #[serde(default)]
    pub session_state: bool,

    /// If true, the service (`atrium-liveupd`) is authorized to request
    /// `ReloadService` on the supervisor admin control socket. Default-deny.
    #[serde(default)]
    pub service_reload: bool,

    /// If true, the service (`atrium-moderamend`) may query the read-only
    /// `InstanceSnapshot` endpoint. Default-deny.
    #[serde(default)]
    pub instance_snapshot: bool,

    /// If true, the service (`atrium-moderamend`) may hold transient Game Mode
    /// RCTL and `dummynet` leases forwarded to `jaild`. Default-deny.
    #[serde(default)]
    pub lease_control: bool,

    /// Optional top-level dotdir name (e.g. `".gpu-cache"`) that portcullisd may
    /// create inside a persona's open encrypted key group for this service via
    /// `Request::PersonaServiceDir`. Default-deny (`None`).
    #[serde(default)]
    pub persona_state_dir: Option<String>,

    /// When true alongside `persona_state_dir`, leaf directories are created
    /// `02770` owned by `(exec.uid, exec.gid)` so worker jails carrying the
    /// service's supplementary gid can access their own handed-off `dirfd`.
    #[serde(default)]
    pub persona_state_group_rw: bool,
}

fn default_true() -> bool { true }

/// Restart policy for exec'd services (persistent-jail entries
/// without exec are launched once and not supervised).
///
/// Two orthogonal limits prevent runaway behaviour:
///
/// - **`max_restarts_per_minute`** is a *soft rate limit*.
///   Hitting it pauses restarts on the service for
///   `cooldown_after_burst_secs`, then retries resume. NOT a
///   give-up threshold; just CPU thrashing protection.
/// - **`failure_budget_secs`** is a *give-up threshold* that
///   scales naturally with how badly the service is failing.
///   See "Budget model" below.
///
/// ## Budget model
///
/// Each failed exit consumes failure-budget proportional to how
/// short its lifetime was vs `min_lifetime_for_success_secs`. A
/// successful run (alive ≥ `min_lifetime_for_success_secs`)
/// refills the budget to full.
///
/// ```text
/// on exit, with lifetime = now - launched_at:
///   if lifetime >= min_lifetime_for_success_secs:
///     budget_remaining = failure_budget_secs       // refill
///   else:
///     deficit = min_lifetime_for_success_secs - lifetime
///     budget_remaining -= deficit
///     if budget_remaining <= 0:
///       PERMANENTLY FAILED — give up
/// ```
///
/// Effect: faster fails consume more budget per attempt, so they
/// run out sooner. Slower fails consume less, so they get more
/// retries. With defaults `min = 5 s`, `budget = 25 s`:
///
/// | lifetime per attempt | retries before give-up |
/// |----------------------|------------------------|
/// | 0.1 s                | ~5                     |
/// | 1 s                  | ~6                     |
/// | 3 s                  | ~12                    |
/// | 4 s                  | 25                     |
/// | ≥ 5 s                | unlimited (refills)    |
///
/// Setting `failure_budget_secs = 0` disables the give-up
/// entirely — equivalent to systemd `StartLimitBurst=0`. Use
/// only for services where infinite restart is genuinely
/// desired.
///
/// systemd's equivalent is `StartLimitBurst` +
/// `StartLimitInterval` + an internal "start-limit-hit" failure;
/// our model differs in that the cost-per-failure scales with
/// lifetime instead of being a constant count over a window —
/// catches "survives 4 s every time" patterns that a simple
/// count-based limit would let run forever.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Supervision {
    #[serde(default = "default_restart")]
    pub restart: RestartPolicy,
    /// Cooldown between an exit and the next restart attempt.
    /// Defaults to 1 second; 0 means "immediately."
    #[serde(default = "default_restart_after_secs")]
    pub restart_after_secs: u64,
    /// Soft rate cap. If a service restarts more often than this
    /// in a 60-second window, the supervisor pauses restarts on
    /// it for `cooldown_after_burst_secs`. NOT a give-up
    /// threshold; just thrashing protection.
    #[serde(default = "default_max_restarts_per_minute")]
    pub max_restarts_per_minute: u32,
    #[serde(default = "default_cooldown_after_burst_secs")]
    pub cooldown_after_burst_secs: u64,

    /// Total "unhealthy-lifetime deficit" the supervisor will
    /// tolerate before giving up. Per-failure deficit =
    /// `min_lifetime_for_success_secs - actual_lifetime` (only
    /// for fast-failures; healthy exits are free + refill).
    /// Setting to 0 disables give-up. Default 25.
    #[serde(default = "default_failure_budget_secs")]
    pub failure_budget_secs: u64,
    /// A service that survives at least this many seconds after
    /// launch is considered to have started successfully; the
    /// failure budget refills to full. Default 5 s.
    #[serde(default = "default_min_lifetime_for_success_secs")]
    pub min_lifetime_for_success_secs: u64,
    /// Optional supervisor watchdog probe interval in seconds (0 = disabled).
    /// When non-zero and `watchdog_socket` is set, the supervisor sends a
    /// bounded `AGBP` ping frame on `watchdog_socket` at this cadence and
    /// `SIGKILL`s the service after `watchdog_misses` consecutive failures.
    #[serde(default)]
    pub watchdog_interval_secs: u64,
    /// Consecutive missed watchdog probes before `SIGKILL` (default 3).
    #[serde(default = "default_watchdog_misses")]
    pub watchdog_misses: u32,
    /// Host path to the service's status/ping Unix socket for watchdog probes.
    #[serde(default)]
    pub watchdog_socket: Option<String>,
}

impl Default for Supervision {
    fn default() -> Self {
        Self {
            restart: default_restart(),
            restart_after_secs: default_restart_after_secs(),
            max_restarts_per_minute: default_max_restarts_per_minute(),
            cooldown_after_burst_secs: default_cooldown_after_burst_secs(),
            failure_budget_secs: default_failure_budget_secs(),
            min_lifetime_for_success_secs: default_min_lifetime_for_success_secs(),
            watchdog_interval_secs: 0,
            watchdog_misses: default_watchdog_misses(),
            watchdog_socket: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    /// Restart unconditionally on any exit.
    Always,
    /// Restart only on non-zero exit / signal-induced exit.
    OnFailure,
    /// Never restart. The service runs once.
    Never,
}

fn default_restart() -> RestartPolicy { RestartPolicy::OnFailure }
fn default_restart_after_secs() -> u64 { 1 }
fn default_max_restarts_per_minute() -> u32 { 5 }
fn default_cooldown_after_burst_secs() -> u64 { 30 }
fn default_failure_budget_secs() -> u64 { 25 }
fn default_min_lifetime_for_success_secs() -> u64 { 5 }
fn default_watchdog_misses() -> u32 { 3 }

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestMount {
    pub source: String,
    pub dest:   String,
    pub kind:   MountKindStr,
}

/// Local enum so the manifest TOML can use snake_case strings
/// directly. Maps 1:1 to `jaild::protocol::MountKind` for the
/// outbound request.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MountKindStr {
    RoNullfs,
    RwNullfs,
    Tmpfs,
}

impl From<MountKindStr> for MountKind {
    fn from(k: MountKindStr) -> Self {
        match k {
            MountKindStr::RoNullfs => MountKind::RoNullfs,
            MountKindStr::RwNullfs => MountKind::RwNullfs,
            MountKindStr::Tmpfs    => MountKind::Tmpfs,
        }
    }
}

/// Per-jail volume declaration. Maps to atrium-volumes'
/// `VolumeSpec` for provisioning, and to a `MountSpec` (or
/// tmpfs entry) for the eventual `CreateJailRequest`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestVolume {
    pub name: String,
    pub kind: ManifestVolumeKind,
    /// Operator-configured backend name; `None` = use the
    /// default-marked backend.
    #[serde(default)]
    pub backend: Option<String>,
    /// Path inside the jail's chroot where the volume mounts.
    pub mount_at: String,
    /// Mode in octal (e.g. 0o700 → 448 if Rust integer literal,
    /// or "0700" string). serde-toml gives us i64; accept either.
    pub mode: u32,
    pub owner_uid: u32,
    pub owner_gid: u32,
    /// Optional size hint in bytes. Backends that support it
    /// honour as a quota; others ignore.
    #[serde(default)]
    pub size_max: Option<u64>,

    /// Dedup domain policy for this volume's root (`global` or `deferred`).
    /// Tessera-only; see `tessera-fs.md` §20.2. Omitted = inherit whatever
    /// domain the backend's tree is in.
    #[serde(default)]
    pub dedup_policy: Option<atrium_volumes::protocol::DedupPolicy>,

    /// First-run initialization. If present, portcullisd runs this
    /// as a one-shot jail (sharing the manifest's mounts + path,
    /// no network) before launching the real service. A sentinel
    /// file `<host_path>/.atrium-init-done` is written on success;
    /// on subsequent boots the init is skipped. Used for things
    /// like `mysql_install_db` that need to run exactly once per
    /// fresh persistent volume. Spec: `docs/spec/portcullis.md`
    /// §3.4 + `docs/spec/storage.md` §8.2.
    #[serde(default)]
    pub init: Option<ManifestExec>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ManifestVolumeKind {
    Persistent,
    Tmpfs,
}

impl From<ManifestVolumeKind> for atrium_volumes::protocol::VolumeKind {
    fn from(k: ManifestVolumeKind) -> Self {
        match k {
            ManifestVolumeKind::Persistent => atrium_volumes::protocol::VolumeKind::Persistent,
            ManifestVolumeKind::Tmpfs      => atrium_volumes::protocol::VolumeKind::Tmpfs,
        }
    }
}

impl ManifestVolume {
    /// Translate to the atrium-volumes wire-protocol type.
    pub fn to_volume_spec(&self) -> atrium_volumes::protocol::VolumeSpec {
        atrium_volumes::protocol::VolumeSpec {
            name:      self.name.clone(),
            kind:      self.kind.into(),
            backend:   self.backend.clone(),
            mount_at:  self.mount_at.clone(),
            mode:      self.mode,
            owner_uid: self.owner_uid,
            owner_gid: self.owner_gid,
            size_max:  self.size_max,
            dedup_policy: self.dedup_policy,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ManifestNetwork {
    #[default]
    Disable,
    Lo0Alias { addr: String },
    /// Share the host's network stack (`ip4=inherit`) — for network-facing
    /// daemons like stoad. jaild gates this on its per-jail allowlist.
    Inherit,
}

impl From<&ManifestNetwork> for NetworkConfig {
    fn from(n: &ManifestNetwork) -> Self {
        match n {
            ManifestNetwork::Disable           => NetworkConfig::Disable,
            ManifestNetwork::Lo0Alias { addr } => NetworkConfig::Lo0Alias {
                addr: addr.clone(),
            },
            ManifestNetwork::Inherit           => NetworkConfig::Inherit,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestExec {
    pub path: String,
    pub argv: Vec<String>,
    pub uid:  u32,
    pub gid:  u32,
    #[serde(default)]
    pub env:  Vec<ManifestEnv>,
    /// session.d only: the option that tells the component whom it is shown
    /// to (`--lock` for Vestibulum), when its launcher names a person.
    #[serde(default)]
    pub person_option: Option<String>,
}

/// `[ready]`: how a service reports that it serves.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestReady {
    #[serde(default)]
    pub notify: bool,
    /// How long to wait for "READY" before counting it as failed for the
    /// services that are `after` it (it is not killed for that).
    #[serde(default = "default_ready_timeout")]
    pub timeout_secs: u64,
}

fn default_ready_timeout() -> u64 { 30 }

/// One `[[sockets]]` entry: a listening Unix socket at a host path under
/// one of the service's rw_nullfs mount sources, owned and moded as given.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ManifestSocket {
    pub path:  String,
    #[serde(default)]
    pub owner: u32,
    #[serde(default)]
    pub group: u32,
    /// Octal, as a string: "0660".
    #[serde(default = "default_socket_mode")]
    pub mode:  String,
}

fn default_socket_mode() -> String { "0600".into() }

impl ManifestSocket {
    pub fn mode_bits(&self) -> Option<u32> {
        u32::from_str_radix(self.mode.trim_start_matches("0o"), 8).ok().filter(|m| *m <= 0o777)
    }
}

/// Account references in root-owned service manifests are resolved on the host,
/// before jaild receives the ordinary key/value environment for the jailed exec.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ManifestEnv {
    Literal { key: String, value: String },
    Account { key: String, account: String, #[serde(default)] optional: bool },
}

fn resolve_env(entries: &[ManifestEnv], lookup: impl Fn(&str) -> io::Result<Option<u32>>)
    -> io::Result<Vec<EnvPair>>
{
    let mut keys = std::collections::BTreeSet::new();
    let mut owners = BTreeMap::new();
    let mut env = Vec::new();
    for entry in entries {
        let key = match entry { ManifestEnv::Literal { key, .. } | ManifestEnv::Account { key, .. } => key };
        if !keys.insert(key) {
            return Err(io::Error::other(format!("duplicate exec environment key {key}")));
        }
        let value = match entry {
            ManifestEnv::Literal { value, .. } => value.clone(),
            ManifestEnv::Account { account, optional, .. } => {
                if account.is_empty() || account.len() > 32
                    || !account.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
                    || !account.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') {
                    return Err(io::Error::other(format!("{key}: invalid host account name {account:?}")));
                }
                let Some(uid) = lookup(account).map_err(|e| io::Error::other(format!("{key}: account {account}: {e}")))? else {
                    if *optional { continue; }
                    return Err(io::Error::other(format!("{key}: required host account {account} not found")));
                };
                if (uid == 0) != (account == "root") || uid == u32::MAX {
                    return Err(io::Error::other(format!("{key}: invalid uid {uid} for {account}")));
                }
                if owners.insert(uid, account).is_some_and(|old| old != account) {
                    return Err(io::Error::other(format!("{key}: different host account names share uid {uid}")));
                }
                uid.to_string()
            }
        };
        env.push(EnvPair { key: key.clone(), value });
    }
    Ok(env)
}

impl ManifestExec {
    pub fn to_exec_spec(&self) -> io::Result<ExecSpec> {
        Ok(ExecSpec {
            cwd: None, groups: vec![], path: self.path.clone(), argv: self.argv.clone(),
            uid: self.uid, gid: self.gid, env: resolve_env(&self.env, account_uid)?,
            stdio: false, listen: vec![], ready: false,
        })
    }
}

impl ServiceManifest {
    pub fn load(path: &Path) -> io::Result<Self> {
        let s = fs::read_to_string(path)?;
        let m: ServiceManifest = toml::from_str(&s)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData,
                format!("parse {}: {e}", path.display())))?;
        Ok(m)
    }

    /// Preserve the prepared mounts, listeners and per-instance environment.
    /// Only trusted account references change when a service is restarted.
    pub(crate) fn relaunch_request(&self, saved: &CreateJailRequest) -> io::Result<CreateJailRequest> {
        self.relaunch_with(saved, account_uid)
    }

    fn relaunch_with(&self, saved: &CreateJailRequest, lookup: impl Fn(&str) -> io::Result<Option<u32>>)
        -> io::Result<CreateJailRequest>
    {
        let mut request = saved.clone();
        if let Some(source) = &self.exec {
            let keys: std::collections::BTreeSet<_> = source.env.iter().filter_map(|e| match e {
                ManifestEnv::Account { key, .. } => Some(key.as_str()),
                _ => None,
            }).collect();
            if !keys.is_empty() {
                let exec = request.exec.as_mut().ok_or_else(|| io::Error::other("missing prepared exec"))?;
                let fresh = resolve_env(&source.env, lookup)?;
                exec.env.retain(|p| !keys.contains(p.key.as_str()));
                exec.env.extend(fresh.into_iter().filter(|p| keys.contains(p.key.as_str())));
            }
        }
        Ok(request)
    }

    /// Translate to the wire-protocol type.
    pub fn to_create_request(&self) -> io::Result<CreateJailRequest> {
        let mut exec = self.exec.as_ref().map(ManifestExec::to_exec_spec).transpose()?;
        if let Some(e) = &mut exec {
            e.listen = self.sockets.iter().map(|k| k.path.clone()).collect();
            e.ready = self.ready.as_ref().is_some_and(|r| r.notify);
        }
        Ok(CreateJailRequest {
            class: None,
            devices: vec![],
            rctl: None,
            name:          self.name.clone(),
            path:          self.path.clone(),
            children_max:  self.children_max,
            devfs_ruleset: self.devfs_ruleset,
            network:       (&self.network).into(),
            mounts: self.mounts.iter().map(|m| MountSpec { noexec: false,
                source: m.source.clone(),
                dest:   m.dest.clone(),
                kind:   m.kind.into(),
                size_mb: None,
                owner: None,
            }).collect(),
            exec,
            hostname: None,
            hostid: None,
            hostuuid: None,
            allow_mlock: self.allow_mlock,
            allow_tessera_keys: self.allow_tessera_keys,
            allow_tessera_backup: self.allow_tessera_backup,
            allow_vmm: false,
            syscall_profile: None,
            devfs_grant: None,
            devfs_grants: vec![],
            fuse: None,
        })
    }
}

/// Result of capability check. `Allowed` means the operation can
/// proceed to jaild. The string-bearing variants explain why a
/// request was denied — caller should surface it verbatim to the
/// operator.
#[derive(Debug)]
pub enum CapabilityCheck {
    Allowed,
    Denied { rule: &'static str, detail: String },
}

/// Capability gate for an AttachMount request against `manifest`.
/// Verifies the manifest grants `attach_mount = true` AND the
/// requested source is allow-listed (prefix match on the
/// manifest's `attach_mount_sources`). Returns `Allowed` only if
/// both conditions hold.
pub fn check_attach_mount(manifest: &ServiceManifest, source: &str) -> CapabilityCheck {
    if !manifest.capabilities.attach_mount {
        return CapabilityCheck::Denied {
            rule:   "cap.attach_mount.denied",
            detail: format!(
                "manifest for {:?} doesn't grant attach_mount capability",
                manifest.name),
        };
    }
    let ok = manifest.capabilities.attach_mount_sources.iter()
        .any(|prefix| source.starts_with(prefix));
    if !ok {
        return CapabilityCheck::Denied {
            rule:   "cap.attach_mount.source_not_allowed",
            detail: format!(
                "source {:?} not on attach_mount_sources allow-list (have: {:?})",
                source, manifest.capabilities.attach_mount_sources),
        };
    }
    CapabilityCheck::Allowed
}

/// Capability gate for a DetachMount request. Symmetric with
/// `check_attach_mount` minus the source allow-list — by V0
/// design, anyone allowed to attach is allowed to detach. (We
/// could split this in V1 if a real use case appears.)
pub fn check_detach_mount(manifest: &ServiceManifest) -> CapabilityCheck {
    if !manifest.capabilities.attach_mount {
        return CapabilityCheck::Denied {
            rule:   "cap.attach_mount.denied",
            detail: format!(
                "manifest for {:?} doesn't grant attach_mount capability \
                 (governs both attach and detach)",
                manifest.name),
        };
    }
    CapabilityCheck::Allowed
}

/// Read every `.toml` file under `dir`, parse, sort by filename
/// for stable boot order. Files that fail to parse are reported
/// in the returned error list (loader doesn't half-boot — the
/// caller decides whether to abort).
pub fn load_dir(dir: &Path) -> io::Result<LoadOutcome> {
    let mut by_filename: BTreeMap<String, ServiceManifest> = BTreeMap::new();
    let mut errors: Vec<(PathBuf, io::Error)> = Vec::new();

    let entries = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(LoadOutcome { manifests: Vec::new(), errors });
        }
        Err(e) => return Err(e),
    };

    for entry in entries {
        let entry = match entry { Ok(e) => e, Err(e) => { errors.push((dir.into(), e)); continue; } };
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let fname = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None    => continue,
        };
        match ServiceManifest::load(&path) {
            Ok(m)  => { by_filename.insert(fname, m); }
            Err(e) => errors.push((path, e)),
        }
    }

    Ok(LoadOutcome {
        manifests: by_filename.into_values().collect(),
        errors,
    })
}

pub struct LoadOutcome {
    pub manifests: Vec<ServiceManifest>,
    pub errors:    Vec<(PathBuf, io::Error)>,
}

/// Derive per-capability mounts for a system service manifest (e.g.
/// `attach_mount = true` -> ro_nullfs mount of the portcullisd capability
/// socket directory). Shared by bootstrap and live reload.
pub fn capability_mounts(m: &ServiceManifest) -> Vec<MountSpec> {
    let mut out = Vec::new();
    if m.capabilities.attach_mount {
        out.push(MountSpec {
            noexec: false,
            source: "/var/run/atrium/caps/portcullisd/".into(),
            dest: "/atrium/sockets/portcullisd/".into(),
            kind: MountKind::RoNullfs,
            size_mb: None,
            owner: None,
        });
    }
    out
}

/// Resolve a manifest's `[[volumes]]` into `MountSpec`s (and `(name, host_path)`
/// pairs for persistent volumes). Shared by bootstrap and live reload.
pub fn resolve_volumes(
    m: &ServiceManifest,
    volumes: &mut Option<crate::volumes_client::Client>,
) -> Result<(Vec<MountSpec>, Vec<(String, String)>), String> {
    use atrium_volumes::protocol::{ProvisionRequest, Request as VReq, Response as VResp};

    let mut mounts: Vec<MountSpec> = Vec::with_capacity(m.volumes.len());
    let mut host_paths: Vec<(String, String)> = Vec::new();
    for v in &m.volumes {
        match v.kind {
            ManifestVolumeKind::Tmpfs => {
                mounts.push(MountSpec {
                    noexec: false,
                    source: format!("tmpfs::{}/{}", m.name, v.name),
                    dest: v.mount_at.clone(),
                    kind: MountKind::Tmpfs,
                    size_mb: None,
                    owner: Some(TmpfsOwner {
                        mode: v.mode,
                        uid: v.owner_uid,
                        gid: v.owner_gid,
                    }),
                });
            }
            ManifestVolumeKind::Persistent => {
                let client = volumes.as_mut().ok_or_else(|| {
                    format!(
                        "volume {:?}: kind = \"persistent\" but volume allocator is unavailable",
                        v.name
                    )
                })?;
                let req = VReq::Provision(ProvisionRequest {
                    jail_name: m.name.clone(),
                    volume: v.to_volume_spec(),
                });
                let host_path = match client.send(&req) {
                    Ok(VResp::Provisioned { host_path })
                    | Ok(VResp::AlreadyProvisioned { host_path }) => host_path,
                    Ok(VResp::PolicyDenied { rule, detail }) => {
                        return Err(format!(
                            "volume {:?}: policy denied: {rule}: {detail}",
                            v.name
                        ));
                    }
                    Ok(VResp::BackendUnavailable { name, configured }) => {
                        return Err(format!(
                            "volume {:?}: backend {name:?} not configured (have: {configured:?})",
                            v.name
                        ));
                    }
                    Ok(other) => {
                        return Err(format!(
                            "volume {:?}: unexpected response: {other:?}",
                            v.name
                        ));
                    }
                    Err(e) => return Err(format!("volume {:?}: rpc: {e}", v.name)),
                };
                mounts.push(MountSpec {
                    noexec: false,
                    source: host_path.clone(),
                    dest: v.mount_at.clone(),
                    kind: MountKind::RwNullfs,
                    size_mb: None,
                    owner: None,
                });
                host_paths.push((v.name.clone(), host_path));
            }
        }
    }
    Ok((mounts, host_paths))
}

/// Load the single enabled manifest named `name` from `dir`, failing closed if
/// missing, disabled, duplicated, or if parse errors prevent confident lookup.
pub fn load_enabled_manifest(dir: &Path, name: &str) -> io::Result<ServiceManifest> {
    let outcome = load_dir(dir)?;
    let mut matches: Vec<ServiceManifest> = outcome
        .manifests
        .into_iter()
        .filter(|m| m.enabled && m.name == name)
        .collect();
    if matches.is_empty() {
        if let Some((bad_path, bad_err)) = outcome.errors.first() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "service {name:?} not found and manifest {} failed to parse: {bad_err}",
                    bad_path.display()
                ),
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no enabled manifest named {name:?} in {}", dir.display()),
        ));
    }
    if matches.len() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("multiple enabled manifests named {name:?} in {}", dir.display()),
        ));
    }
    matches
        .pop()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "manifest vanished"))
}

/// Return any non-root UIDs explicitly granted `capabilities.service_reload`
/// for `atrium-liveupd` in `dir`.
pub fn authorized_reload_uids(dir: &Path) -> Vec<u32> {
    let Ok(outcome) = load_dir(dir) else {
        return Vec::new();
    };
    let mut uids = Vec::new();
    for m in outcome.manifests {
        if m.enabled && m.name == "atrium-liveupd" && m.capabilities.service_reload {
            if let Some(exec) = m.exec {
                if exec.uid != 0 && !uids.contains(&exec.uid) {
                    uids.push(exec.uid);
                }
            }
        }
    }
    uids
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(p: &Path, s: &str) {
        fs::write(p, s).unwrap();
    }

    #[test]
    fn parse_minimal() {
        let s = r#"
            name = "atrium-foo"
            path = "/"
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.name, "atrium-foo");
        assert!(m.enabled);
        assert!(m.exec.is_none());
        assert_eq!(m.mounts.len(), 0);
    }

    #[test]
    fn parse_full() {
        let s = r#"
            name = "atrium-frescod"
            path = "/"
            children_max = 0
            devfs_ruleset = 6

            [[mounts]]
            source = "/usr/local/lib"
            dest   = "usr/local/lib"
            kind   = "ro_nullfs"

            [exec]
            path = "/usr/local/bin/atrium-frescod"
            argv = ["atrium-frescod"]
            uid  = 1001
            gid  = 1001

            [[exec.env]]
            key = "PATH"
            value = "/bin:/usr/bin"
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.devfs_ruleset, 6);
        assert_eq!(m.mounts.len(), 1);
        assert!(matches!(m.mounts[0].kind, MountKindStr::RoNullfs));
        let e = m.exec.as_ref().unwrap();
        assert_eq!(e.uid, 1001);
        assert_eq!(e.env.len(), 1);
    }

    #[test]
    fn account_environment_is_one_purpose_specific_uid_per_declared_key() {
        let parse = |s: &str| toml::from_str::<ManifestEnv>(s).unwrap();
        let source = parse("key='PEER_SOURCE'\nvalue='launcher'");
        let limen = parse("key='SLOT_UID'\naccount='_limen'");
        let sig = parse("key='SHEET_UID'\naccount='_sigillum-ui'\noptional=true");
        let entries = [source, limen.clone(), sig.clone()];
        let env = resolve_env(&entries, |name| Ok((name == "_limen").then_some(65022))).unwrap();
        assert_eq!(env.iter().map(|p| (&*p.key, &*p.value)).collect::<Vec<_>>(),
                   [("PEER_SOURCE", "launcher"), ("SLOT_UID", "65022")]);
        assert!(resolve_env(&entries, |_| Ok(None)).unwrap_err().to_string().contains("required host account _limen"));
        assert!(resolve_env(&[sig.clone()], |_| Err(io::Error::other("offline"))).is_err());
        assert!(resolve_env(&[limen.clone(), sig], |_| Ok(Some(65022))).is_err());
        assert!(resolve_env(&[limen.clone(), limen.clone()], |_| Ok(Some(65022))).is_err());
        assert!(resolve_env(&[limen], |_| Ok(Some(0))).is_err());
        let root = parse("key='BROKER_UID'\naccount='root'");
        assert_eq!(resolve_env(&[root], account_uid).unwrap()[0].value, "0");
        for bad in ["key='K'\naccount='_limen'\nvalue='65022'", "key='K'\naccount='_limen'\noptinal=true",
                    "key='K'\nvalue='65022'\noptional=true"] {
            assert!(toml::from_str::<ManifestEnv>(bad).is_err(), "{bad}");
        }
        for bad in ["", "0", "-root", "_one,root", "../_limen"] {
            let bad = parse(&format!("key='K'\naccount={bad:?}"));
            assert!(resolve_env(&[bad], |_| panic!("invalid names never reach NSS")).is_err());
        }
    }

    #[test]
    fn shipped_fresco_role_keys_translate_and_pass_the_shipped_jaild_policy() {
        let mut m: ServiceManifest = toml::from_str(include_str!("../../../frescod/etc/services.d/40-atrium-frescod.toml")).unwrap();
        let policy = toml::from_str(include_str!("../../../etc/jaild.policy.toml")).unwrap();
        let exec = m.exec.as_mut().unwrap();
        let roles = ["PORTCULLIS", "LIMEN", "FORUM", "TABULA", "SHARE", "PRAECO", "ARCA_UI", "SIGILLUM_UI", "FENESTRA"];
        let accounts = ["root", "_limen", "_forum", "_tabula", "_share", "_praeco", "_arca-ui", "_sigillum-ui", "_fenestra"];
        for (role, name) in roles.iter().zip(accounts) {
            assert!(exec.env.iter().any(|e| matches!(e, ManifestEnv::Account { key, account, .. }
                if key == &format!("FRESCOD_PEER_{role}_UID") && account == name)), "{role}");
        }
        let env = resolve_env(&exec.env, |name| Ok(accounts.iter().position(|n| *n == name).map(|i| i as u32))).unwrap();
        exec.env.clear();
        let mut req = m.to_create_request().unwrap();
        req.exec.as_mut().unwrap().env = env;
        jaild::validator::validate_create(&req, &policy).unwrap();
        for legacy in ["FRESCOD_SLOT_UIDS", "FRESCOD_SHEET_UIDS", "FRESCOD_ACTIVATION_UIDS", "FRESCOD_FORUM_UID"] {
            assert!(!policy.env.allowed_keys.iter().any(|k| k == legacy));
        }
    }

    #[test]
    fn relaunch_resolves_changed_roles_and_preserves_prepared_overrides() {
        let m: ServiceManifest = toml::from_str("name='svc'\npath='/svc'\n[exec]\npath='/bin/svc'\nargv=['svc']\nuid=1\ngid=1\n[[exec.env]]\nkey='REQUIRED_UID'\naccount='root'\n[[exec.env]]\nkey='OPTIONAL_UID'\naccount='_atrium_fixture_unknown'\noptional=true\n[[exec.env]]\nkey='SETTING'\nvalue='default'").unwrap();
        let mut saved = m.to_create_request().unwrap();
        let exec = saved.exec.as_mut().unwrap();
        exec.listen.push("/per-session/listen".into());
        exec.env.iter_mut().find(|k| k.key == "SETTING").unwrap().value = "per-session".into();
        let with = m.relaunch_with(&saved, |n| Ok(Some(if n == "root" { 0 } else { 1234 }))).unwrap();
        let changed = m.relaunch_with(&with, |n| Ok(Some(if n == "root" { 0 } else { 4567 }))).unwrap();
        let e = changed.exec.as_ref().unwrap();
        assert!(e.env.iter().any(|p| p.key == "OPTIONAL_UID" && p.value == "4567"));
        assert!(e.env.iter().any(|p| p.key == "SETTING" && p.value == "per-session"));
        assert_eq!(e.listen, ["/per-session/listen"]);
        let gone = m.relaunch_with(&changed, |n| Ok((n == "root").then_some(0))).unwrap();
        assert!(!gone.exec.unwrap().env.iter().any(|p| p.key == "OPTIONAL_UID"));
        assert!(m.relaunch_with(&changed, |_| Ok(None)).unwrap_err().to_string().contains("required host account root"));
    }

    #[test]
    fn to_create_request_round_trip() {
        let m = ServiceManifest {
            app_id: None,
            enabled: true,
            name: "atrium-x".into(),
            path: "/".into(),
            children_max: 0,
            devfs_ruleset: 0,
            mounts: vec![ManifestMount {
                source: "/usr/local/lib".into(),
                dest:   "usr/local/lib".into(),
                kind:   MountKindStr::RoNullfs,
            }],
            volumes: vec![],
            network: ManifestNetwork::Disable,
            allow_mlock: false,
            allow_tessera_keys: false,
            allow_tessera_backup: false,
            exec: None,
            sockets: vec![],
            after: vec![],
            class: Default::default(),
            ready: None,
            supervision: Supervision::default(),
            capabilities: Capabilities::default(),
        };
        let req = m.to_create_request().unwrap();
        assert_eq!(req.name, "atrium-x");
        assert_eq!(req.mounts.len(), 1);
        assert!(matches!(req.mounts[0].kind, MountKind::RoNullfs));
    }

    #[test]
    fn load_dir_sorted_by_name() {
        let dir = tempdir().unwrap();
        write(&dir.path().join("20-bbb.toml"),
              "name = \"atrium-bbb\"\npath = \"/\"\n");
        write(&dir.path().join("10-aaa.toml"),
              "name = \"atrium-aaa\"\npath = \"/\"\n");
        write(&dir.path().join("not-a-toml.txt"), "junk");
        let out = load_dir(dir.path()).unwrap();
        assert_eq!(out.manifests.len(), 2);
        assert_eq!(out.manifests[0].name, "atrium-aaa");
        assert_eq!(out.manifests[1].name, "atrium-bbb");
        assert!(out.errors.is_empty());
    }

    #[test]
    fn load_dir_reports_parse_errors_without_aborting() {
        let dir = tempdir().unwrap();
        write(&dir.path().join("00-good.toml"),
              "name = \"atrium-good\"\npath = \"/\"\n");
        write(&dir.path().join("01-bad.toml"),
              "this is not toml = = = =");
        let out = load_dir(dir.path()).unwrap();
        assert_eq!(out.manifests.len(), 1);
        assert_eq!(out.errors.len(), 1);
    }

    #[test]
    fn supervision_defaults() {
        let s = r#"name = "atrium-x"
                   path = "/""#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.supervision.restart, RestartPolicy::OnFailure);
        assert_eq!(m.supervision.restart_after_secs, 1);
        assert_eq!(m.supervision.max_restarts_per_minute, 5);
    }

    #[test]
    fn supervision_parse() {
        let s = r#"
            name = "atrium-x"
            path = "/"
            [supervision]
            restart = "always"
            restart_after_secs = 5
            max_restarts_per_minute = 10
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.supervision.restart, RestartPolicy::Always);
        assert_eq!(m.supervision.restart_after_secs, 5);
    }

    #[test]
    fn parse_with_volumes() {
        let s = r#"
            name = "mysqld"
            path = "/"

            [[volumes]]
            name = "data"
            kind = "persistent"
            backend = "fast-db"
            mount_at = "/var/db/mysql"
            mode = 448            # 0o700 = 448 decimal
            owner_uid = 88
            owner_gid = 88
            size_max = 107374182400

            [[volumes]]
            name = "scratch"
            kind = "tmpfs"
            mount_at = "/tmp"
            mode = 1023           # 0o1777 = 1023 decimal
            owner_uid = 0
            owner_gid = 0
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.volumes.len(), 2);
        assert_eq!(m.volumes[0].name, "data");
        assert!(matches!(m.volumes[0].kind, ManifestVolumeKind::Persistent));
        assert_eq!(m.volumes[0].backend.as_deref(), Some("fast-db"));
        assert!(matches!(m.volumes[1].kind, ManifestVolumeKind::Tmpfs));
    }

    #[test]
    fn volume_to_volume_spec() {
        let v = ManifestVolume {
            name: "data".into(),
            kind: ManifestVolumeKind::Persistent,
            backend: Some("fast-db".into()),
            mount_at: "/var/db/mysql".into(),
            mode: 0o700,
            owner_uid: 88,
            owner_gid: 88,
            size_max: Some(100 * 1024 * 1024 * 1024),
            dedup_policy: Some(atrium_volumes::protocol::DedupPolicy::Deferred),
            init: None,
        };
        let spec = v.to_volume_spec();
        assert_eq!(spec.name, "data");
        assert_eq!(spec.backend.as_deref(), Some("fast-db"));
        assert_eq!(spec.size_max, Some(100 * 1024 * 1024 * 1024));
        assert_eq!(spec.dedup_policy,
            Some(atrium_volumes::protocol::DedupPolicy::Deferred));
    }

    #[test]
    fn supervision_give_up_fields_default() {
        let s = r#"name = "x"
                   path = "/""#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.supervision.failure_budget_secs, 25);
        assert_eq!(m.supervision.min_lifetime_for_success_secs, 5);
    }

    #[test]
    fn supervision_give_up_fields_parse() {
        let s = r#"
            name = "x"
            path = "/"
            [supervision]
            failure_budget_secs = 10
            min_lifetime_for_success_secs = 2
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert_eq!(m.supervision.failure_budget_secs, 10);
        assert_eq!(m.supervision.min_lifetime_for_success_secs, 2);
    }

    #[test]
    fn parse_volume_with_init() {
        let s = r#"
            name = "mysqld"
            path = "/"

            [[volumes]]
            name = "data"
            kind = "persistent"
            mount_at = "/var/db/mysql"
            mode = 448
            owner_uid = 88
            owner_gid = 88

            [volumes.init]
            path = "/usr/local/bin/mysql_install_db"
            argv = ["mysql_install_db", "--basedir=/usr/local"]
            uid  = 88
            gid  = 88

            [[volumes.init.env]]
            key   = "PATH"
            value = "/bin:/usr/bin"
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        let v = &m.volumes[0];
        let init = v.init.as_ref().expect("init present");
        assert_eq!(init.path, "/usr/local/bin/mysql_install_db");
        assert_eq!(init.argv.len(), 2);
        assert_eq!(init.uid, 88);
        assert_eq!(init.env.len(), 1);
    }

    #[test]
    fn parse_capabilities_default_empty() {
        let s = r#"name = "atrium-x"
                   path = "/""#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert!(!m.capabilities.attach_mount);
        assert!(m.capabilities.attach_mount_sources.is_empty());
    }

    #[test]
    fn parse_capabilities_attach_mount() {
        let s = r#"
            name = "atrium-photoeditor"
            path = "/"
            [capabilities]
            attach_mount = true
            attach_mount_sources = ["/mnt/usb/", "/var/projects/"]
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert!(m.capabilities.attach_mount);
        assert_eq!(m.capabilities.attach_mount_sources.len(), 2);
    }

    #[test]
    fn capability_check_attach_denied_without_grant() {
        let s = r#"name = "atrium-x"
                   path = "/""#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        match check_attach_mount(&m, "/mnt/usb/photos") {
            CapabilityCheck::Denied { rule, .. } =>
                assert_eq!(rule, "cap.attach_mount.denied"),
            _ => panic!("expected Denied"),
        }
    }

    #[test]
    fn capability_check_attach_denied_for_off_list_source() {
        let s = r#"
            name = "atrium-x"
            path = "/"
            [capabilities]
            attach_mount = true
            attach_mount_sources = ["/mnt/usb/"]
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        match check_attach_mount(&m, "/etc/passwd") {
            CapabilityCheck::Denied { rule, .. } =>
                assert_eq!(rule, "cap.attach_mount.source_not_allowed"),
            _ => panic!("expected Denied"),
        }
    }

    #[test]
    fn capability_check_attach_allowed_with_prefix_match() {
        let s = r#"
            name = "atrium-x"
            path = "/"
            [capabilities]
            attach_mount = true
            attach_mount_sources = ["/mnt/usb/"]
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert!(matches!(check_attach_mount(&m, "/mnt/usb/photos"),
            CapabilityCheck::Allowed));
    }

    #[test]
    fn capability_check_detach_follows_attach_grant() {
        let s = r#"
            name = "atrium-x"
            path = "/"
            [capabilities]
            attach_mount = true
        "#;
        let m: ServiceManifest = toml::from_str(s).unwrap();
        assert!(matches!(check_detach_mount(&m), CapabilityCheck::Allowed));

        let s2 = r#"name = "atrium-y"
                    path = "/""#;
        let m2: ServiceManifest = toml::from_str(s2).unwrap();
        assert!(matches!(check_detach_mount(&m2), CapabilityCheck::Denied { .. }));
    }

    #[test]
    fn shipped_socket_manifests_parse_and_reach_the_request() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lyrad = ServiceManifest::load(&root.join("lyra/etc/services.d/35-atrium-lyrad.toml")).unwrap();
        assert_eq!(lyrad.sockets.len(), 1);
        assert_eq!(lyrad.sockets[0].mode_bits(), Some(0o660));
        assert_eq!(lyrad.to_create_request().unwrap().exec.unwrap().listen,
                   vec!["/atrium/sockets/lyrad/lyrad.sock".to_string()]);
        let chor = ServiceManifest::load(&root.join("choragus/etc/services.d/36-atrium-choragusd.toml")).unwrap();
        assert_eq!(chor.sockets.len(), 8);
        assert!(chor.sockets.iter().all(|k| k.owner == 65017 && k.group == 65017 && k.mode_bits() == Some(0o666)));
        assert!(chor.sockets.iter().any(|k| k.path == "/atrium/sockets/audio-gamemode/audio-gamemode.sock"),
            "choragusd manifest missing audio-gamemode.sock");
        assert!(chor.exec.as_ref().unwrap().argv.windows(2).any(|w| w == ["--moderamen-uid", "65059"]),
            "choragusd argv missing --moderamen-uid 65059");
        // A manifest without [[sockets]] hands nothing over.
        let plain: ServiceManifest = toml::from_str("name = \"atrium-x\"\npath = \"/\"\n[exec]\npath = \"/x\"\nargv = [\"x\"]\nuid = 1\ngid = 1\n").unwrap();
        assert!(plain.to_create_request().unwrap().exec.unwrap().listen.is_empty());
    }

    #[test]
    fn shipped_gamemode_manifests_pass_the_shipped_policy() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let policy: jaild_policy::Policy =
            toml::from_str(&fs::read_to_string(root.join("etc/jaild.policy.toml")).unwrap()).unwrap();

        let chor = ServiceManifest::load(&root.join("choragus/etc/services.d/36-atrium-choragusd.toml")).unwrap();
        jaild::validator::validate_create(&chor.to_create_request().unwrap(), &policy).unwrap();

        let mut frescod = ServiceManifest::load(&root.join("frescod/etc/services.d/40-atrium-frescod.toml")).unwrap();
        let frescod_exec = frescod.exec.as_mut().unwrap();
        const ACCOUNTS: &[&str] = &[
            "root", "_limen", "_forum", "_tabula", "_share", "_praeco",
            "_arca-ui", "_sigillum-ui", "_fenestra", "_moderamen",
        ];
        let frescod_env = resolve_env(&frescod_exec.env, |name| {
            Ok(ACCOUNTS.iter().position(|n| *n == name).map(|i| i as u32))
        }).unwrap();
        frescod_exec.env.clear();
        let mut frescod_req = frescod.to_create_request().unwrap();
        frescod_req.exec.as_mut().unwrap().env = frescod_env;
        jaild::validator::validate_create(&frescod_req, &policy).unwrap();
        for src in ["/var/run/atrium/fresco-gamemode", "/var/run/atrium/fresco-stats"] {
            assert!(
                frescod_req.mounts.iter().any(|mnt| mnt.source == src
                    && matches!(mnt.kind, jaild::protocol::MountKind::RwNullfs)),
                "atrium-frescod must rw-mount {src}"
            );
        }
        assert!(
            frescod.sockets.iter().any(|s| s.path == "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock"
                && s.owner == 65010
                && s.group == 65010
                && s.mode_bits() == Some(0o666)),
            "atrium-frescod missing fresco-gamemode.sock pre-bind"
        );

        let session_out = load_dir(&root.join("portcullis/ostiarius/etc/session.d")).unwrap();
        assert!(session_out.errors.is_empty(), "session.d errors: {:?}", session_out.errors);
        let wm = session_out.manifests.iter().find(|m| m.app_id.as_deref() == Some("org.atrium.forum-wm"))
            .expect("org.atrium.forum-wm manifest");
        let wm_req = wm.to_create_request().unwrap();
        jaild::validator::validate_create(&wm_req, &policy).unwrap();
        for src in ["/var/run/atrium/moderamen-wm", "/var/run/atrium/fresco-stats", "/var/db/atrium"] {
            assert!(
                wm_req.mounts.iter().any(|mnt| mnt.source == src
                    && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
                "org.atrium.forum-wm must ro-mount {src}"
            );
        }
        for other in session_out.manifests.iter().filter(|m| m.app_id.as_deref() != Some("org.atrium.forum-wm")) {
            assert!(
                !other.mounts.iter().any(|mnt| mnt.source.contains("moderamen-wm")),
                "{:?} ({}) must never mount /var/run/atrium/moderamen-wm",
                other.app_id,
                other.name
            );
        }

        let bar = session_out.manifests.iter().find(|m| m.app_id.as_deref() == Some("org.atrium.forum-bar"))
            .expect("org.atrium.forum-bar manifest");
        let bar_req = bar.to_create_request().unwrap();
        jaild::validator::validate_create(&bar_req, &policy).unwrap();
        assert!(
            bar_req.mounts.iter().any(|mnt| mnt.source == "/var/run/atrium/moderamen-status"
                && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
            "org.atrium.forum-bar must ro-mount /var/run/atrium/moderamen-status"
        );
    }

    #[test]
    fn shipped_power_manifests_pass_the_shipped_policy() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let policy: jaild_policy::Policy =
            toml::from_str(&fs::read_to_string(root.join("etc/jaild.policy.toml")).unwrap()).unwrap();
        let devfs = fs::read_to_string(root.join("etc/atrium.devfs.rules")).unwrap();
        assert!(devfs.contains("[atrium_ostiarius=35]"));
        assert!(devfs.contains("backlight*"));

        let pin35 = policy.devfs_rulesets.pin(35).expect("ruleset 35 pinned in jaild.policy.toml");
        assert_eq!((pin35.jail_name.as_str(), pin35.uid), ("atrium-ostiarius", 50093));

        let ostiarius = ServiceManifest::load(&root.join("portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml")).unwrap();
        let ost_req = ostiarius.to_create_request().unwrap();
        jaild::validator::validate_create(&ost_req, &policy).unwrap();
        assert_eq!(ost_req.devfs_ruleset, 35);

        let mod_out = load_dir(&root.join("moderamen/etc/services.d")).unwrap();
        let mod_m = mod_out.manifests.iter().find(|m| m.name == "atrium-moderamend").unwrap();
        let mod_req = mod_m.to_create_request().unwrap();
        jaild::validator::validate_create(&mod_req, &policy).unwrap();
        assert!(mod_req.mounts.iter().any(|mnt| mnt.source == "/var/run/atrium/moderamen-power"
            && matches!(mnt.kind, jaild::protocol::MountKind::RwNullfs)));
        assert!(mod_req.mounts.iter().any(|mnt| mnt.source == "/atrium/sockets/ostiarius"
            && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)));
        assert!(mod_m.sockets.iter().any(|s| s.path == "/var/run/atrium/moderamen-power/moderamend-power.sock"
            && s.owner == 65059 && s.group == 65059 && s.mode_bits() == Some(0o666)));

        let session_out = load_dir(&root.join("portcullis/ostiarius/etc/session.d")).unwrap();
        for id in ["org.atrium.forum-bar", "org.atrium.forum-wm", "org.atrium.vestibulum"] {
            let sm = session_out.manifests.iter().find(|m| m.app_id.as_deref() == Some(id)).unwrap();
            let req = sm.to_create_request().unwrap();
            jaild::validator::validate_create(&req, &policy).unwrap();
            assert!(
                req.mounts.iter().any(|mnt| mnt.source == "/var/run/atrium/moderamen-power"
                    && matches!(mnt.kind, jaild::protocol::MountKind::RoNullfs)),
                "{id} must ro-mount /var/run/atrium/moderamen-power"
            );
        }
    }

    #[test]
    fn load_dir_missing_is_ok() {
        let dir = tempdir().unwrap();
        let nonexistent = dir.path().join("not-here");
        let out = load_dir(&nonexistent).unwrap();
        assert!(out.manifests.is_empty());
    }
}
