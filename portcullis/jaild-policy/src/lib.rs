//! jaild-policy — typed schema for `/etc/atrium/jaild.policy.toml`.
//!
//! The file is parsed once at jaild startup. The structures here
//! are pure data; validation logic (matching a request against the
//! parsed policy) lives in the jaild crate itself, layered on top.
//!
//! Spec: `docs/spec/jaild-policy.md`. Sample file:
//! `etc/jaild.policy.toml` in the Atrium repo.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Schema version we know how to parse. Bumping is a breaking-change
/// action — old jails fail to start until policy is migrated.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("read {0}: {1}")]
    Read(String, std::io::Error),
    #[error("parse: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("schema_version {found} unsupported (this jaild knows {known})")]
    SchemaVersion { found: u32, known: u32 },
    #[error("missing required section: {0}")]
    MissingSection(&'static str),
    #[error("invalid [build_jails] policy ({rule}): {detail}")]
    InvalidBuildJails { rule: &'static str, detail: String },
    #[error("sysfil profile {0:?}: a profile's name may not start with \"need:\"")]
    SysfilProfileName(String),
    #[error("[class_commit_percent] {0:?}: no sysfil profile has that name")]
    CommitClassUnknown(String),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Policy {
    pub schema_version: u32,
    pub mount_sources:  MountSources,
    pub devfs_rulesets: DevfsRulesets,
    pub exec_paths:     ExecPaths,
    pub env:            EnvAllow,
    pub uid:             UidPolicy,
    pub gid:             GidPolicy,
    pub children_max:   ChildrenMax,
    pub network:        NetworkPolicy,
    pub gpu_drivers:    GpuDrivers,
    /// Named system-service profiles, keyed by service id.
    #[serde(default)]
    pub services:       BTreeMap<String, ServiceProfile>,
    pub apps:           AppsPolicy,
    /// Outer ceiling for the memory-governor broker (Reap / SetRctl). Optional —
    /// absent (or all-false) means jaild brokers neither, the conservative default.
    /// Per-service authorization is the *inner* grant (the portcullisd capability);
    /// both must allow. See `atrium-memory-pressure.md` §9.5.
    #[serde(default)]
    pub resource_control: ResourceControl,
    /// Which jails may lock memory (`allow.mlock`). Absent = none.
    #[serde(default)]
    pub mlock: MlockPolicy,
    /// Which jails may use the Tessera keyring (`allow.tessera_keys`).
    /// Absent = none.
    #[serde(default)]
    pub tessera_keys: TesseraKeysPolicy,
    /// Which jails may open /dev/tessera_backup (`allow.tessera_backup`).
    /// Absent = none.
    #[serde(default)]
    pub tessera_backup: TesseraKeysPolicy,
    /// Which jails may mount arcad's setup socket directory
    /// ([`ARCA_SETUP_DIR`], backup.md §15.8), or a directory above it.
    /// Absent = none.
    #[serde(default)]
    pub arca_setup: TesseraKeysPolicy,
    /// Which jails may run virtual machines (`allow.vmm`). Absent = none.
    #[serde(default)]
    pub vmm: VmmPolicy,
    /// Arca's couriers (arca.md §5). Absent = none.
    #[serde(default)]
    pub couriers: Option<CourierPolicy>,
    /// Network share servers (network-shares.md §4.1). Absent = none.
    #[serde(default)]
    pub share_servers: Option<ShareServerPolicy>,
    /// Trusted sticks' pass-through servers (tessera-encryption.md §7.2a).
    /// Absent = none.
    #[serde(default)]
    pub stick_servers: Option<StickServerPolicy>,
    /// Prelum's per-job and per-printer workers (printing.md §6.1, §6.3).
    /// Absent = none.
    #[serde(default)]
    pub print_workers: Option<PrintWorkerPolicy>,
    /// Crypta's tunnel engines (vpn.md §3). Absent = none.
    #[serde(default)]
    pub crypta_engines: Option<CryptaEnginePolicy>,
    /// Fenestra's per-session network jails (fenestra.md §3.2, §11.3).
    /// Absent = none.
    #[serde(default)]
    pub fenestra_sessions: Option<FenestraSessionPolicy>,
    /// fenestrad's unprivileged side in a jail of its own (fenestra.md
    /// §19b). Absent = it runs unjailed.
    #[serde(default)]
    pub fenestra_daemon: Option<FenestraDaemonPolicy>,
    /// Disposable air-gapped build jails (fabrica.md §4.2.1). Absent = disabled.
    #[serde(default)]
    pub build_jails: Option<BuildJailPolicy>,
    /// Per-jail system call filter profiles (jail-sysfil.md §5). Absent =
    /// no profiles, and a request that names one is refused.
    #[serde(default)]
    pub sysfil: SysfilPolicy,
    /// `[sysfil_class_modes]`: a class's `sysfil.mode` when it is stricter
    /// than `[sysfil] mode`, so a learned profile enforces while the rest
    /// still log. Never looser than the policy-wide mode; an included
    /// profile's mode does not carry over. A top-level table on purpose:
    /// `[sysfil]` refuses unknown keys, so a jaild built before this field
    /// would refuse the whole policy, while it ignores an unknown table and
    /// just keeps every class at the policy-wide mode.
    #[serde(default)]
    pub sysfil_class_modes: BTreeMap<String, i32>,
    /// `[sysfil_class_limits.<class>]`: the ceilings of a class whose
    /// profile carries `need:memory_limit` (see [`SysfilNeed`]). Such a class
    /// with no row here is refused.
    #[serde(default)]
    pub sysfil_class_limits: BTreeMap<String, ClassLimits>,
    /// `[class_commit_percent]`: for a system call class, the share of a
    /// jail's memory limit its commit limit is, in place of the machine's
    /// `[resource_control] commit_percent`. It only says how much: with no
    /// `commit_percent` on the machine no jail gets a commit limit, whatever
    /// is here. Classes differ in how much they reserve beyond what they use
    /// (peregrinus.md §10.14).
    #[serde(default)]
    pub class_commit_percent: BTreeMap<String, u32>,
}

impl Policy {
    /// The commit limit in MiB of a jail of system call class `class` whose
    /// memory limit is `memoryuse_mb`. `None` when the machine sets no
    /// `commit_percent`. A class row in `[class_commit_percent]` can only
    /// lower the share: the smaller of it and the machine's applies, since a
    /// manifest may name some classes without consent and must not gain
    /// commit by doing so. A jail with no class takes the machine's value.
    /// A share out of range is an error, never "no limit".
    pub fn commit_limit_mb(&self, class: Option<&str>, memoryuse_mb: u64) -> Result<Option<u64>, String> {
        let Some(machine) = self.resource_control.commit_percent else { return Ok(None) };
        let by_machine = commit_mb(machine, memoryuse_mb, "[resource_control] commit_percent")?;
        match class.and_then(|c| self.class_commit_percent.get(c).map(|p| (c, *p))) {
            Some((c, p)) => {
                let by_class = commit_mb(p, memoryuse_mb, &format!("[class_commit_percent] {c}"))?;
                Ok(Some(by_class.min(by_machine)))
            }
            None => Ok(Some(by_machine)),
        }
    }
}

/// `percent` of `memoryuse_mb`, refused when the share is out of range or the
/// product, or the limit in bytes (what the kernel stores), would pass u64.
fn commit_mb(percent: u32, memoryuse_mb: u64, what: &str) -> Result<u64, String> {
    if !(COMMIT_PERCENT_MIN..=COMMIT_PERCENT_MAX).contains(&percent) {
        return Err(format!("{what} = {percent} is outside {COMMIT_PERCENT_MIN}..={COMMIT_PERCENT_MAX}"));
    }
    memoryuse_mb.checked_mul(u64::from(percent)).map(|v| v / 100)
        .filter(|mb| mb.checked_mul(1024 * 1024).is_some())
        .ok_or_else(|| format!("memory limit {memoryuse_mb} MiB is too large for a commit limit"))
}

/// The ceilings of a class that may fork. The jail's own memory limit comes
/// from whoever asks for the jail (an app's manifest, in the end), so the
/// policy bounds it: a limit above `memory_max_mb` is refused, not clamped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClassLimits {
    /// The largest `memoryuse` limit, in MiB, a jail of the class may ask for.
    pub memory_max_mb: u64,
    /// The jail's `maxproc`, which jaild sets itself.
    pub maxproc: u32,
}

/// `[sysfil]`: the system call filter profiles jaild may put on a jail
/// (docs/spec/jail-sysfil.md §5). A request names a profile by class
/// (`CreateJailRequest.syscall_profile`); jaild passes the resolved lists to
/// the kernel as `sysfil.*` jail parameters when it creates the jail.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SysfilPolicy {
    /// Refuse an exec'd jail that names no profile.
    #[serde(default)]
    pub required: bool,
    /// The kernel's `sysfil.mode` for every profile: 1 log only, 2 deny,
    /// 3 deny and SIGSYS. 1 on a development box turns every app's
    /// denials into a list of what its profile is missing.
    #[serde(default = "default_sysfil_mode")]
    pub mode: i32,
    #[serde(default)]
    pub profiles: BTreeMap<String, SysfilProfile>,
    /// Per-class modes from the policy's top-level `[sysfil_class_modes]`
    /// (see `Policy::sysfil_class_modes`), copied here by `Policy::load`.
    #[serde(skip)]
    pub class_modes: BTreeMap<String, i32>,
    /// From the policy's top-level `[sysfil_class_limits]`, copied here by
    /// `Policy::load`.
    #[serde(skip)]
    pub class_limits: BTreeMap<String, ClassLimits>,
}

fn default_sysfil_mode() -> i32 { 2 }

impl Default for SysfilPolicy {
    fn default() -> Self {
        SysfilPolicy { required: false, mode: default_sysfil_mode(), profiles: BTreeMap::new(), class_modes: BTreeMap::new(), class_limits: BTreeMap::new() }
    }
}

/// One class. A list left out is unrestricted (unless an included profile
/// restricts it); an empty list allows nothing of that kind.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SysfilProfile {
    /// Profiles whose lists this one adds to, e.g. `["base"]`.
    #[serde(default)]
    pub include:  Vec<String>,
    pub syscalls: Option<Vec<String>>,
    /// ioctl command numbers, as the kernel takes them (`0x4004667f`).
    pub ioctls:   Option<Vec<String>>,
    /// `level:name`, numbers (`0xffff:4097`).
    pub sockopts: Option<Vec<String>>,
    /// Address family names or numbers (`unix`, `inet6`).
    pub families: Option<Vec<String>>,
}

/// What a jail must have to be given a class. A profile asks for one with
/// an `include` entry `need:<name>`. It is an include on purpose: a jaild
/// that does not know the need (or was built before needs existed) finds no
/// profile of that name and refuses the class, where it would silently
/// ignore a new table or key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SysfilNeed {
    /// For classes that may fork: the jail must have a `memoryuse` limit
    /// (its `maxproc` bounds the count, this bounds what the count costs).
    MemoryLimit,
    /// For classes that add the network's calls to a class an app names for
    /// itself: the jail must have been given a network. Whoever asks for the
    /// jail decides that from the app's network grant, so the class cannot
    /// be had by naming it.
    Network,
}

impl SysfilNeed {
    fn parse(include: &str) -> Option<Result<SysfilNeed, String>> {
        let n = include.strip_prefix("need:")?;
        Some(match n {
            "memory_limit" => Ok(SysfilNeed::MemoryLimit),
            "network" => Ok(SysfilNeed::Network),
            _ => Err(format!("sysfil profile need {n:?} is not known to this jaild")),
        })
    }
}

/// A profile with its includes folded in, in the kernel's string form:
/// comma-joined lists, `None` for an unrestricted class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfilParams {
    pub mode:     i32,
    pub syscalls: Option<String>,
    pub ioctls:   Option<String>,
    pub sockopts: Option<String>,
    pub families: Option<String>,
}

impl SysfilParams {
    /// Both filters' allowances: each list the union of the two, and a list
    /// one side leaves unrestricted stays unrestricted. The mode is `self`'s.
    pub fn union(&self, other: &SysfilParams) -> SysfilParams {
        let join = |x: &Option<String>, y: &Option<String>| match (x, y) {
            (None, _) | (_, None) => None,
            (Some(x), Some(y)) => {
                let mut v: Vec<&str> = x.split(',').chain(y.split(',')).filter(|s| !s.is_empty()).collect();
                v.sort();
                v.dedup();
                Some(v.join(","))
            }
        };
        SysfilParams {
            mode: self.mode,
            syscalls: join(&self.syscalls, &other.syscalls),
            ioctls: join(&self.ioctls, &other.ioctls),
            sockopts: join(&self.sockopts, &other.sockopts),
            families: join(&self.families, &other.families),
        }
    }
}

/// Validate a single sysfil token (syscall name, ioctl hex, sockopt, or address family).
pub fn valid_sysfil_token(it: &str) -> bool {
    let it = it.trim_ascii();
    !it.is_empty() && it.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.'))
}

/// Resolve the effective `sysfil.mode` for a profile: never looser than `policy_mode`.
pub fn resolve_sysfil_mode(policy_mode: i32, class_mode: Option<i32>) -> Result<i32, &'static str> {
    if !(1..=3).contains(&policy_mode) {
        return Err("policy sysfil.mode is not 1, 2 or 3");
    }
    if let Some(m) = class_mode {
        if !(1..=3).contains(&m) {
            return Err("class sysfil.mode is not 1, 2 or 3");
        }
        return Ok(m.max(policy_mode));
    }
    Ok(policy_mode)
}

impl SysfilPolicy {
    /// Resolve a profile by name, following `include`s (no cycles, depth 8).
    pub fn resolve(&self, name: &str) -> Result<SysfilParams, String> {
        if !(1..=3).contains(&self.mode) {
            return Err(format!("sysfil.mode {} is not 1, 2 or 3", self.mode));
        }
        let mut acc: [Option<std::collections::BTreeSet<String>>; 4] = Default::default();
        self.fold(name, &mut acc, &mut Vec::new(), &mut Default::default())?;
        let own = self.class_modes.get(name).copied();
        if let Some(m) = own.filter(|m| !(1..=3).contains(m)) {
            return Err(format!("sysfil profile {name:?}: mode {m} is not 1, 2 or 3"));
        }
        let mode = resolve_sysfil_mode(self.mode, own).map_err(str::to_string)?;
        let join = |s: &Option<std::collections::BTreeSet<String>>| {
            s.as_ref().map(|v| v.iter().cloned().collect::<Vec<_>>().join(","))
        };
        Ok(SysfilParams {
            mode,
            syscalls: join(&acc[0]),
            ioctls:   join(&acc[1]),
            sockopts: join(&acc[2]),
            families: join(&acc[3]),
        })
    }

    /// What a jail must have to be given this class (its own needs and its
    /// includes'). An error when the profile does not resolve.
    pub fn needs(&self, name: &str) -> Result<Vec<SysfilNeed>, String> {
        let mut needs = std::collections::BTreeSet::new();
        self.fold(name, &mut Default::default(), &mut Vec::new(), &mut needs)?;
        Ok(needs.into_iter().collect())
    }

    /// The ceilings of class `name` when its profile needs a memory limit,
    /// `None` when it does not. An error when the profile does not resolve,
    /// or needs a limit and `[sysfil_class_limits]` has no usable row for
    /// it: a class that may fork is never given without its ceilings.
    pub fn fork_limits(&self, name: &str) -> Result<Option<ClassLimits>, String> {
        if !self.needs(name)?.contains(&SysfilNeed::MemoryLimit) {
            return Ok(None);
        }
        match self.class_limits.get(name) {
            Some(l) if l.memory_max_mb > 0 && l.maxproc > 0 => Ok(Some(*l)),
            Some(_) => Err(format!("[sysfil_class_limits.{name}]: memory_max_mb and maxproc must be above 0")),
            None => Err(format!("class {name:?} needs a memory limit and [sysfil_class_limits] has no row for it")),
        }
    }

    fn fold(&self, name: &str,
            acc: &mut [Option<std::collections::BTreeSet<String>>; 4],
            path: &mut Vec<String>,
            needs: &mut std::collections::BTreeSet<SysfilNeed>) -> Result<(), String> {
        if path.iter().any(|p| p == name) {
            return Err(format!("sysfil profile include cycle: {} -> {name}", path.join(" -> ")));
        }
        if path.len() >= 8 {
            return Err(format!("sysfil profile includes nest deeper than 8 at {name}"));
        }
        let prof = self.profiles.get(name).filter(|_| !name.starts_with("need:"))
            .ok_or_else(|| format!("no sysfil profile {name:?}"))?;
        path.push(name.to_string());
        for inc in &prof.include {
            match SysfilNeed::parse(inc) {
                Some(need) => { needs.insert(need?); }
                None => self.fold(inc, acc, path, needs)?,
            }
        }
        path.pop();
        let lists = [&prof.syscalls, &prof.ioctls, &prof.sockopts, &prof.families];
        for (i, l) in lists.iter().enumerate() {
            if let Some(items) = l {
                let set = acc[i].get_or_insert_with(Default::default);
                for it in items.iter() {
                    let it = it.trim();
                    // The kernel splits on commas; an entry must be one token.
                    if !valid_sysfil_token(it) {
                        return Err(format!("sysfil profile {name:?}: bad entry {it:?}"));
                    }
                    set.insert(it.to_string());
                }
            }
        }
        Ok(())
    }
}

/// `[couriers]`: Arca's per-endpoint courier jails (arca.md §5, §5.2). One
/// jail per courier, made by arca-courierd: named `<name_prefix><uid>`,
/// rooted at `<exec_paths.instance_root_dir>/<name>`, running exactly
/// `exec_path` as a uid in `uid_first..=uid_last` (gid = uid). Such a jail
/// may take its caller's stdio (the client's socket) and lock memory (the
/// secret it carries), and nothing else beyond an ordinary service.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CourierPolicy {
    pub name_prefix: String,
    pub exec_path:   String,
    pub uid_first:   u32,
    pub uid_last:    u32,
}

/// `[share_servers]`: dispensatord asks for one jail per mounted network
/// share, named `<name_prefix><uid>` at `<instance_root_dir>/<name>`,
/// running exactly one of `exec_paths` as that uid, serving FUSE with no device at
/// exactly `<mount_prefix>/share-<uid>` (network-shares.md §4.1, §6.1).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShareServerPolicy {
    pub name_prefix:  String,
    /// One server per protocol (SFTP, WebDAV, SMB): a share jail runs exactly
    /// one of these.
    pub exec_paths:   Vec<String>,
    pub uid_first:    u32,
    pub uid_last:     u32,
    pub mount_prefix: String,
}

impl ShareServerPolicy {
    /// The one mountpoint a share server's jail may serve.
    pub fn mountpoint(&self, uid: u32) -> String {
        format!("{}/share-{uid}", self.mount_prefix.trim_end_matches('/'))
    }
}

/// `[stick_servers]`: dispensatord asks for one jail per trusted (sealed,
/// kernel-mounted) stick, named `<name_prefix><part>` at
/// `<instance_root_dir>/<name>`, running exactly `exec_path` as the stick
/// owner's uid (a person's, in `uid_first..=uid_last`), with no filesystem
/// of its own: jaild hands it the stick's mount `<media_prefix>/<part>` as
/// a directory descriptor and serves FUSE at `<media_prefix>/.sticks/<part>`,
/// which only dispensatord's grants reach (tessera-encryption.md §7.2a).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StickServerPolicy {
    pub name_prefix:  String,
    pub exec_path:    String,
    pub uid_first:    u32,
    pub uid_last:     u32,
    pub media_prefix: String,
}

impl StickServerPolicy {
    /// The stick's own mount, which the server is handed.
    pub fn root_dir(&self, part: &str) -> String {
        format!("{}/{part}", self.media_prefix.trim_end_matches('/'))
    }
    /// Where the server's FUSE mount goes: out of the way, for grants.
    pub fn mountpoint(&self, part: &str) -> String {
        format!("{}/.sticks/{part}", self.media_prefix.trim_end_matches('/'))
    }
}

/// `[crypta_engines]`: cryptad asks for one jail per live VPN tunnel
/// (vpn.md §3), named `<name_prefix><uid>` at `<instance_root_dir>/<name>`,
/// running exactly `exec_path` as that uid with cryptad's socket as its
/// stdio and the tunnel's tun as one more descriptor; its network a routed
/// vnet passing only UDP to the gateway, tagged so the host's `atrium/vpn`
/// anchor can let exactly those flows past block-when-not-connected.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CryptaEnginePolicy {
    pub name_prefix: String,
    /// The WireGuard engine: UDP to its gateways only.
    pub exec_path:   String,
    pub uid_first:   u32,
    pub uid_last:    u32,
    /// The AnyConnect engine (vpn.md §9): TCP to its one gateway only.
    #[serde(default)]
    pub ac_exec_path: Option<String>,
}

/// `[fenestra_sessions]`: fenestrad asks for one jail per remote viewing
/// session (fenestra.md §3.2, §11.3), named `<name_prefix><uid>` at
/// `<instance_root_dir>/<name>`, running exactly `exec_path` as that uid
/// with fenestrad's link as its stdio and the mint socket as fd 3. Its
/// network is a routed vnet whose only grant is one UDP `listen` port in
/// `port_first..=port_last`, from a local network, and that port over TCP
/// (the UDP-blocked fallback): nothing outbound, no peers, no resolver.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FenestraSessionPolicy {
    pub name_prefix: String,
    pub exec_path:   String,
    pub uid_first:   u32,
    pub uid_last:    u32,
    pub port_first:  u16,
    pub port_last:   u16,
}

/// `[fenestra_daemon]`: fenestrad's root side asks for one jail for its
/// unprivileged side (fenestra.md §19b), named `name` at
/// `<instance_root_dir>/<name>`, running exactly `exec_path` as `uid`, with
/// the root side's socket as its stdio and the mint socket and frescod's
/// link as fds 3 and 4. No network at all (an own empty stack), no device,
/// no child jail, no locked memory; it reaches nothing by path.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FenestraDaemonPolicy {
    pub name:      String,
    pub exec_path: String,
    pub uid:       u32,
}

/// Minimum RAM cap (MiB) a build jail may request.
pub const BUILD_JAIL_MIN_MEMORY_MB: u64 = 64;
/// Hard platform ceiling for build-jail RAM cap (MiB).
pub const BUILD_JAIL_MAX_MEMORY_MB: u64 = 65_536;
/// Hard platform ceiling for build-jail CPU percentage (`100` = 1 core).
pub const BUILD_JAIL_MAX_PCPU: u32 = 1_600;
/// Hard platform ceiling for build-jail `maxproc` cap.
pub const BUILD_JAIL_MAX_PROCS: u32 = 4_096;
/// Hard platform ceiling for per-process `wallclock` hang cap (seconds).
pub const BUILD_JAIL_MAX_WALLCLOCK_SECS: u64 = 7_200;

/// `[build_jails]`: disposable air-gapped build jails (docs/spec/fabrica.md §4.2.1).
///
/// One jail per build, named `<name_prefix><build-id>`, rooted at
/// `<root_dir>/<build-id>/root`, running as `uid:gid` (`_fabrica`) with an
/// empty `vnet = new` stack (`allow.raw_sockets = false`), `devfs_ruleset`
/// (22), `syscall_profile` (`"develop"`), mandatory `rctl` bounds
/// (`memoryuse`, `pcpu`, `maxproc`, per-process `wallclock`), read-only
/// staged source/vendor (`noexec`), signed toolchain layers under
/// `ro_layer_root`, minimal base system libs, and a single writable `nosuid`
/// mount at `<root_dir>/<build-id>/work`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildJailPolicy {
    pub name_prefix:      String,
    pub root_dir:         String,
    pub uid:              u32,
    pub gid:              u32,
    pub devfs_ruleset:    u32,
    pub syscall_profile:  String,
    pub ro_layer_root:    String,
    #[serde(default)]
    pub ro_paths:         Vec<String>,
    #[serde(default)]
    pub exec_prefixes:    Vec<String>,
    #[serde(default)]
    pub allowed_env_keys: Vec<String>,
    pub max_memoryuse_mb: u64,
    pub max_pcpu:         u32,
    pub max_procs:        u32,
    pub wallclock_secs:   u64,
}

/// Mount kind mirror for pure policy-level build-jail validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMountKind {
    RoNullfs,
    RwNullfs,
    Tmpfs,
}

/// Borrowed view of a single mount in a build-jail create request.
#[derive(Debug, Clone, Copy)]
pub struct BuildMount<'a> {
    pub source:    &'a str,
    pub dest:      &'a str,
    pub kind:      BuildMountKind,
    pub noexec:    bool,
    pub has_owner: bool,
}

/// Borrowed view of the exec spec in a build-jail create request.
#[derive(Debug, Clone, Copy)]
pub struct BuildExec<'a> {
    pub path:       &'a str,
    pub argv:       &'a [String],
    pub env:        &'a [(&'a str, &'a str)],
    pub uid:        u32,
    pub gid:        u32,
    pub groups:     &'a [u32],
    pub cwd:        Option<&'a str>,
    pub has_listen: bool,
    pub ready:      bool,
}

/// Borrowed view of a `CreateJailRequest` checked against [`BuildJailPolicy`].
#[derive(Debug, Clone, Copy)]
pub struct BuildJailRequest<'a> {
    pub name:               &'a str,
    pub path:               &'a str,
    pub has_class:          bool,
    pub children_max:       u32,
    pub devfs_ruleset:      u32,
    pub network_isolated:   bool,
    pub allow_mlock:        bool,
    pub allow_tessera_keys: bool,
    pub allow_vmm:          bool,
    pub has_fuse:           bool,
    pub has_devfs_grants:   bool,
    pub has_devices:        bool,
    pub syscall_profile:    Option<&'a str>,
    pub rctl_memoryuse_mb:  Option<u64>,
    pub rctl_pcpu:          Option<u32>,
    pub mounts:             &'a [BuildMount<'a>],
    pub exec:               Option<BuildExec<'a>>,
}

/// Structured fail-closed refusal from [`BuildJailPolicy::validate_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildJailViolation {
    pub rule:   &'static str,
    pub detail: String,
}

/// All four mandatory FreeBSD `rctl(8)` limits resolved for a build jail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildJailRctl {
    pub memoryuse_mb:   u64,
    pub pcpu:           u32,
    pub max_procs:      u32,
    pub wallclock_secs: u64,
}

impl BuildJailRctl {
    /// Render the exact four `rctl(8)` rule strings for jail `name`.
    pub fn rctl_rules(&self, jail_name: &str) -> Result<Vec<String>, String> {
        if !is_safe_build_jail_name(jail_name) {
            return Err(format!("jail name {jail_name:?} contains unsafe characters"));
        }
        Ok(vec![
            format!("jail:{jail_name}:memoryuse:sigkill={}M", self.memoryuse_mb),
            format!("jail:{jail_name}:pcpu:deny={}", self.pcpu),
            format!("jail:{jail_name}:maxproc:deny={}", self.max_procs),
            format!("jail:{jail_name}:wallclock:sigkill={}/process", self.wallclock_secs),
        ])
    }
}

fn build_deny(rule: &'static str, detail: impl Into<String>) -> BuildJailViolation {
    BuildJailViolation { rule, detail: detail.into() }
}

fn is_safe_build_jail_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn has_clean_segments(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes[0] == b'/' || bytes[bytes.len() - 1] == b'/' {
        return false;
    }
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b'/' {
            let seg = &bytes[seg_start..i];
            if seg.is_empty() || seg == b"." || seg == b".." {
                return false;
            }
            seg_start = i + 1;
        }
        i += 1;
    }
    true
}

fn is_clean_abs_path(p: &str) -> bool {
    let b = p.as_bytes();
    if b.len() < 2 || b.len() > 512 || b[0] != b'/' || b[b.len() - 1] == b'/' {
        return false;
    }
    if b.iter().any(|&c| c < 0x20 || c == 0x7f || c.is_ascii_whitespace()) {
        return false;
    }
    has_clean_segments(&b[1..])
}

fn normalize_rel_dest(dest: &str) -> Option<&str> {
    if dest.is_empty() || dest.len() > 512 {
        return None;
    }
    if dest.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace()) {
        return None;
    }
    let rel = dest.strip_prefix('/').unwrap_or(dest);
    if !has_clean_segments(rel.as_bytes()) {
        return None;
    }
    Some(rel)
}

fn is_forbidden_build_ro_path(p: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "/atrium",
        "/etc",
        "/var/db",
        "/var/run",
        "/usr/home",
        "/home",
        "/root",
        "/dev",
        "/tmp",
        "/usr/local/etc",
    ];
    FORBIDDEN.iter().any(|f| p == *f || p.strip_prefix(f).is_some_and(|r| r.starts_with('/')))
}

fn is_forbidden_build_env_key(k: &str) -> bool {
    k.starts_with("ARCA_")
        || k.starts_with("SIGILLUM_")
        || k.starts_with("FRESCOD_")
        || k.starts_with("AWS_")
        || matches!(
            k,
            "SSH_AUTH_SOCK"
                | "LD_PRELOAD"
                | "LD_AUDIT"
                | "DYLD_INSERT_LIBRARIES"
                | "RUSTC_WRAPPER"
                | "CARGO_BUILD_RUSTC_WRAPPER"
                | "RUSTC_WORKSPACE_WRAPPER"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "GITHUB_TOKEN"
        )
}

/// Parse a signed toolchain layer directory name `<name>@<version>` matching
/// `portcullis_toml::layer::parse_ref`.
fn parse_layer_ref(seg: &str) -> Option<(&str, &str)> {
    let b = seg.as_bytes();
    if b.is_empty() || b.len() > 128 || b.iter().any(|&c| c == b'/' || c == 0) {
        return None;
    }
    let at = b.iter().position(|&c| c == b'@')?;
    let name = &seg[..at];
    let ver = &seg[at + 1..];
    let nb = name.as_bytes();
    let vb = ver.as_bytes();
    let name_ok = !nb.is_empty()
        && nb.len() <= 32
        && nb[0].is_ascii_lowercase()
        && nb.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    let has_dotdot = vb.windows(2).any(|w| w == b"..");
    let ver_ok = !vb.is_empty()
        && vb.len() <= 32
        && vb[0].is_ascii_alphanumeric()
        && vb.iter().all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'-' | b'+'))
        && !has_dotdot;
    (name_ok && ver_ok).then_some((name, ver))
}

impl BuildJailPolicy {
    /// Validate that the `[build_jails]` stanza itself obeys all Atrium
    /// invariants before accepting any build jail request.
    pub fn validate_policy(&self, policy: &Policy) -> Result<(), BuildJailViolation> {
        let pfx = &self.name_prefix;
        if pfx.len() < 2
            || pfx.len() > 32
            || !pfx.ends_with('-')
            || !(pfx.starts_with("system-") || pfx.starts_with("atrium-"))
            || !pfx.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(build_deny("build_jail.policy.name_prefix",
                format!("name_prefix {pfx:?} must start with 'system-' or 'atrium-', end with '-', and use [a-z0-9-]")));
        }
        if !is_clean_abs_path(&self.root_dir) {
            return Err(build_deny("build_jail.policy.root_dir",
                format!("root_dir {:?} is not a clean absolute path", self.root_dir)));
        }
        if !is_clean_abs_path(&self.ro_layer_root) {
            return Err(build_deny("build_jail.policy.ro_layer_root",
                format!("ro_layer_root {:?} is not a clean absolute path", self.ro_layer_root)));
        }
        if self.uid == 0 || !policy.uid.allowed_system_uids.contains(&self.uid) {
            return Err(build_deny("build_jail.policy.uid",
                format!("uid {} must be non-zero and in [uid].allowed_system_uids", self.uid)));
        }
        if self.gid == 0 || !policy.gid.allowed_system_gids.contains(&self.gid) {
            return Err(build_deny("build_jail.policy.gid",
                format!("gid {} must be non-zero and in [gid].allowed_system_gids", self.gid)));
        }
        if self.devfs_ruleset == 0
            || !policy.devfs_rulesets.allowed_ids.contains(&self.devfs_ruleset)
            || policy.devfs_rulesets.pin(self.devfs_ruleset).is_some()
        {
            return Err(build_deny("build_jail.policy.devfs_ruleset",
                format!("devfs_ruleset {} must be non-zero, in allowed_ids, and unpinned", self.devfs_ruleset)));
        }
        if self.syscall_profile.is_empty() || policy.sysfil.resolve(&self.syscall_profile).is_err() {
            return Err(build_deny("build_jail.policy.syscall_profile",
                format!("syscall_profile {:?} does not resolve in [sysfil]", self.syscall_profile)));
        }
        for p in &self.ro_paths {
            if !is_clean_abs_path(p) || is_forbidden_build_ro_path(p) {
                return Err(build_deny("build_jail.policy.ro_paths",
                    format!("ro_paths entry {p:?} is invalid or forbidden for air-gapped build jails")));
            }
        }
        if self.exec_prefixes.is_empty() {
            return Err(build_deny("build_jail.policy.exec_prefixes", "exec_prefixes must not be empty"));
        }
        for ep in &self.exec_prefixes {
            let trimmed = ep.strip_suffix('/').unwrap_or("");
            if !ep.ends_with('/') || ep.len() > 256 || !is_clean_abs_path(trimmed) {
                return Err(build_deny("build_jail.policy.exec_prefixes",
                    format!("exec_prefixes entry {ep:?} must be a clean absolute directory prefix ending in '/'")));
            }
        }
        for k in &self.allowed_env_keys {
            if k.is_empty()
                || k.len() > 64
                || !k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                || is_forbidden_build_env_key(k)
            {
                return Err(build_deny("build_jail.policy.allowed_env_keys",
                    format!("allowed_env_keys entry {k:?} is invalid or forbidden")));
            }
        }
        if !(BUILD_JAIL_MIN_MEMORY_MB..=BUILD_JAIL_MAX_MEMORY_MB).contains(&self.max_memoryuse_mb) {
            return Err(build_deny("build_jail.policy.max_memoryuse_mb",
                format!("max_memoryuse_mb {} outside {BUILD_JAIL_MIN_MEMORY_MB}..={BUILD_JAIL_MAX_MEMORY_MB}", self.max_memoryuse_mb)));
        }
        if !(1..=BUILD_JAIL_MAX_PCPU).contains(&self.max_pcpu) {
            return Err(build_deny("build_jail.policy.max_pcpu",
                format!("max_pcpu {} outside 1..={BUILD_JAIL_MAX_PCPU}", self.max_pcpu)));
        }
        if !(1..=BUILD_JAIL_MAX_PROCS).contains(&self.max_procs) {
            return Err(build_deny("build_jail.policy.max_procs",
                format!("max_procs {} outside 1..={BUILD_JAIL_MAX_PROCS}", self.max_procs)));
        }
        if !(1..=BUILD_JAIL_MAX_WALLCLOCK_SECS).contains(&self.wallclock_secs) {
            return Err(build_deny("build_jail.policy.wallclock_secs",
                format!("wallclock_secs {} outside 1..={BUILD_JAIL_MAX_WALLCLOCK_SECS}", self.wallclock_secs)));
        }
        Ok(())
    }

    /// Validate mandatory `rctl` bounds for a build-jail request without allocation.
    pub fn validate_rctl_bounds(
        &self,
        rctl_memoryuse_mb: Option<u64>,
        rctl_pcpu: Option<u32>,
    ) -> Result<BuildJailRctl, &'static str> {
        if rctl_memoryuse_mb.is_none() && rctl_pcpu.is_none() {
            return Err("build_jail.rctl.missing");
        }
        let Some(memoryuse_mb) = rctl_memoryuse_mb else {
            return Err("build_jail.rctl.memoryuse");
        };
        if !(BUILD_JAIL_MIN_MEMORY_MB..=self.max_memoryuse_mb).contains(&memoryuse_mb) {
            return Err("build_jail.rctl.memoryuse");
        }
        let Some(pcpu) = rctl_pcpu else {
            return Err("build_jail.rctl.pcpu");
        };
        if !(1..=self.max_pcpu).contains(&pcpu) {
            return Err("build_jail.rctl.pcpu");
        }
        Ok(BuildJailRctl {
            memoryuse_mb,
            pcpu,
            max_procs: self.max_procs,
            wallclock_secs: self.wallclock_secs,
        })
    }

    /// Validate a build-jail create request fail-closed. Returns the four
    /// mandatory `rctl` bounds when accepted.
    pub fn validate_request(
        &self,
        req: &BuildJailRequest<'_>,
        policy: &Policy,
    ) -> Result<BuildJailRctl, BuildJailViolation> {
        self.validate_policy(policy)?;

        if req.has_class {
            return Err(build_deny("build_jail.class", "build jails must not set a person jail class"));
        }
        if !is_safe_build_jail_name(req.name) {
            return Err(build_deny("build_jail.name",
                format!("jail name {:?} must be 1..=64 [a-z0-9-] chars", req.name)));
        }
        let Some(build_id) = req.name.strip_prefix(&self.name_prefix) else {
            return Err(build_deny("build_jail.name",
                format!("jail name {:?} must start with {:?}", req.name, self.name_prefix)));
        };
        let id_ok = !build_id.is_empty()
            && build_id.as_bytes()[0].is_ascii_alphanumeric()
            && build_id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !id_ok {
            return Err(build_deny("build_jail.name",
                format!("build id {build_id:?} must start with [a-z0-9] and use [a-z0-9-]")));
        }

        let build_base = format!("{}/{build_id}", self.root_dir);
        let expected_root = format!("{build_base}/root");
        if req.path != expected_root {
            return Err(build_deny("build_jail.path",
                format!("build jail root {:?} must be exactly {:?}", req.path, expected_root)));
        }

        if !req.network_isolated {
            return Err(build_deny("build_jail.network",
                "build jails must use NetworkConfig::Isolated (empty vnet=new, zero interfaces, no ip4/ip6)"));
        }
        if req.devfs_ruleset != self.devfs_ruleset {
            return Err(build_deny("build_jail.devfs_ruleset",
                format!("build jail devfs_ruleset {} must be {}", req.devfs_ruleset, self.devfs_ruleset)));
        }
        if req.has_devfs_grants || req.has_fuse || req.has_devices {
            return Err(build_deny("build_jail.devices",
                "build jails may not mount FUSE or receive device grants/classes"));
        }
        if req.children_max != 0 {
            return Err(build_deny("build_jail.children_max",
                format!("build jail children_max {} must be 0", req.children_max)));
        }
        if req.allow_mlock {
            return Err(build_deny("build_jail.mlock", "build jails may not lock memory"));
        }
        if req.allow_tessera_keys {
            return Err(build_deny("build_jail.tessera_keys", "build jails may not access the Tessera keyring"));
        }
        if req.allow_vmm {
            return Err(build_deny("build_jail.vmm", "build jails may not run virtual machines"));
        }
        if req.syscall_profile != Some(self.syscall_profile.as_str()) {
            return Err(build_deny("build_jail.syscall_profile",
                format!("build jail syscall_profile {:?} must be {:?}", req.syscall_profile, self.syscall_profile)));
        }

        // Mandatory rctl limits: both memoryuse and pcpu must be supplied and
        // within policy bounds; maxproc and per-process wallclock are enforced
        // from policy unconditionally.
        if req.rctl_memoryuse_mb.is_none() && req.rctl_pcpu.is_none() {
            return Err(build_deny("build_jail.rctl.missing",
                "build jails require explicit rctl bounds (memoryuse_mb and pcpu)"));
        }
        let Some(memoryuse_mb) = req.rctl_memoryuse_mb else {
            return Err(build_deny("build_jail.rctl.memoryuse",
                "build jails require rctl.memoryuse_mb"));
        };
        if !(BUILD_JAIL_MIN_MEMORY_MB..=self.max_memoryuse_mb).contains(&memoryuse_mb) {
            return Err(build_deny("build_jail.rctl.memoryuse",
                format!("memoryuse_mb {memoryuse_mb} outside {BUILD_JAIL_MIN_MEMORY_MB}..={}", self.max_memoryuse_mb)));
        }
        let Some(pcpu) = req.rctl_pcpu else {
            return Err(build_deny("build_jail.rctl.pcpu", "build jails require rctl.pcpu"));
        };
        if !(1..=self.max_pcpu).contains(&pcpu) {
            return Err(build_deny("build_jail.rctl.pcpu",
                format!("pcpu {pcpu} outside 1..={}", self.max_pcpu)));
        }

        // Strict mount allowlist (never falls through to global [mount_sources]).
        let expected_src = format!("{build_base}/src");
        let expected_vendor = format!("{build_base}/vendor");
        let expected_work = format!("{build_base}/work");
        let mut seen_dests = std::collections::BTreeSet::new();

        for m in req.mounts {
            if m.has_owner {
                return Err(build_deny("build_jail.mount.owner",
                    format!("mount {:?}: owner is only for tmpfs, which build jails forbid", m.dest)));
            }
            if m.kind == BuildMountKind::Tmpfs {
                return Err(build_deny("build_jail.mount.tmpfs",
                    format!("mount {:?}: tmpfs is forbidden in build jails (bypasses rctl memoryuse)", m.dest)));
            }
            if !is_clean_abs_path(m.source) {
                return Err(build_deny("build_jail.mount.source",
                    format!("mount source {:?} is not a clean absolute path", m.source)));
            }
            let Some(dest_rel) = normalize_rel_dest(m.dest) else {
                return Err(build_deny("build_jail.mount.dest",
                    format!("mount dest {:?} is invalid or contains traversal", m.dest)));
            };
            if !seen_dests.insert(dest_rel) {
                return Err(build_deny("build_jail.mount.duplicate_dest",
                    format!("duplicate mount destination {:?}", m.dest)));
            }

            match m.kind {
                BuildMountKind::RwNullfs => {
                    if m.source != expected_work || dest_rel != "build/work" {
                        return Err(build_deny("build_jail.mount.rw_not_allowed",
                            format!("rw mount {:?} -> {:?} refused; only {:?} -> '/build/work' is writable",
                                m.source, m.dest, expected_work)));
                    }
                }
                BuildMountKind::RoNullfs => {
                    if m.source == expected_src && dest_rel == "build/src" {
                        if !m.noexec {
                            return Err(build_deny("build_jail.mount.src_exec",
                                "verified source mount '/build/src' must set noexec = true"));
                        }
                    } else if m.source == expected_vendor && dest_rel == "build/vendor" {
                        if !m.noexec {
                            return Err(build_deny("build_jail.mount.vendor_exec",
                                "verified vendor mount '/build/vendor' must set noexec = true"));
                        }
                    } else if let Some(layer_seg) = m.source
                        .strip_prefix(&self.ro_layer_root)
                        .and_then(|r| r.strip_prefix('/'))
                    {
                        let Some((layer_name, _ver)) = parse_layer_ref(layer_seg) else {
                            return Err(build_deny("build_jail.mount.layer",
                                format!("ro layer mount {:?} must name one '<name>@<version>' layer directly under {:?}",
                                    m.source, self.ro_layer_root)));
                        };
                        let want_dest = format!("atrium/toolchains/{layer_name}");
                        if dest_rel != want_dest {
                            return Err(build_deny("build_jail.mount.layer",
                                format!("toolchain layer {:?} must mount at '/{want_dest}', not {:?}", m.source, m.dest)));
                        }
                    } else if self.ro_paths.iter().any(|p| p == m.source) {
                        let want_dest = m.source.trim_start_matches('/');
                        if dest_rel != want_dest {
                            return Err(build_deny("build_jail.mount.ro_dest",
                                format!("base ro mount {:?} must mount at {:?}, not {:?}", m.source, m.source, m.dest)));
                        }
                    } else {
                        return Err(build_deny("build_jail.mount.ro_not_allowed",
                            format!("ro mount {:?} -> {:?} is not on the build-jail allowlist", m.source, m.dest)));
                    }
                }
                BuildMountKind::Tmpfs => unreachable!("handled above"),
            }
        }

        // Exec validation: required, exact unprivileged _fabrica uid/gid, no
        // supplementary groups, allowlisted toolchain/base exec path & env.
        let Some(exec) = req.exec else {
            return Err(build_deny("build_jail.exec.missing",
                "build jails are disposable one-shot jails and require an exec spec"));
        };
        if exec.uid != self.uid {
            return Err(build_deny("build_jail.exec.uid",
                format!("build jail uid {} must be {} (_fabrica)", exec.uid, self.uid)));
        }
        if exec.gid != self.gid {
            return Err(build_deny("build_jail.exec.gid",
                format!("build jail gid {} must be {} (_fabrica)", exec.gid, self.gid)));
        }
        if !exec.groups.is_empty() {
            return Err(build_deny("build_jail.exec.groups",
                "build jails may not carry supplementary groups"));
        }
        if exec.has_listen || exec.ready {
            return Err(build_deny("build_jail.exec.listen",
                "build jails may not receive listening sockets or readiness pipes"));
        }
        if !is_clean_abs_path(exec.path)
            || !self.exec_prefixes.iter().any(|pfx| exec.path.starts_with(pfx))
        {
            return Err(build_deny("build_jail.exec.path",
                format!("exec path {:?} not in [build_jails].exec_prefixes", exec.path)));
        }
        let Some(argv0) = exec.argv.first() else {
            return Err(build_deny("build_jail.exec.argv", "exec.argv must contain at least argv[0]"));
        };
        if exec.argv.iter().any(|a| a.contains('\0')) {
            return Err(build_deny("build_jail.exec.argv", "exec.argv contains NUL byte"));
        }
        fn base_of(s: &str) -> &str {
            s.rsplit('/').next().unwrap_or(s)
        }
        if base_of(argv0) != base_of(exec.path) {
            return Err(build_deny("build_jail.exec.argv",
                format!("argv[0] basename {:?} != exec.path basename {:?}", base_of(argv0), base_of(exec.path))));
        }
        if let Some(cwd) = exec.cwd {
            let cwd_ok = is_clean_abs_path(cwd)
                && (cwd == "/build/src"
                    || cwd.starts_with("/build/src/")
                    || cwd == "/build/work"
                    || cwd.starts_with("/build/work/"));
            if !cwd_ok {
                return Err(build_deny("build_jail.exec.cwd",
                    format!("build jail cwd {cwd:?} must be under '/build/src' or '/build/work'")));
            }
        }
        for &(k, v) in exec.env {
            if k.contains('\0') || v.contains('\0') {
                return Err(build_deny("build_jail.exec.env",
                    format!("env entry {k:?} contains NUL byte")));
            }
            if !self.allowed_env_keys.iter().any(|a| a == k) {
                return Err(build_deny("build_jail.exec.env",
                    format!("env key {k:?} is not in [build_jails].allowed_env_keys")));
            }
        }

        Ok(BuildJailRctl {
            memoryuse_mb,
            pcpu,
            max_procs: self.max_procs,
            wallclock_secs: self.wallclock_secs,
        })
    }
}

impl Policy {
    /// True if a request touches any build-jail namespace, root, mount tree, or
    /// `_fabrica` UID/GID and therefore MUST be validated strictly under
    /// `[build_jails]` (never falling back to generic service validation).
    pub fn claims_build_jail(
        &self,
        name: &str,
        path: &str,
        exec_uid: Option<u32>,
        exec_gid: Option<u32>,
        mount_sources: &[&str],
    ) -> bool {
        let Some(bj) = self.build_jails.as_ref() else { return false };
        let root = bj.root_dir.trim_end_matches('/');
        let under_root = |p: &str| {
            !root.is_empty() && (p == root || p.strip_prefix(root).is_some_and(|r| r.starts_with('/')))
        };
        name.starts_with(&bj.name_prefix)
            || under_root(path)
            || exec_uid == Some(bj.uid)
            || exec_gid == Some(bj.gid)
            || mount_sources.iter().any(|s| under_root(s))
    }
}

/// `[print_workers]`: prelumd asks for one jail per worker (printing.md
/// §6.1, §6.3), named `<name_prefix><uid>` at `<instance_root_dir>/<name>`,
/// running exactly `render_exec` (no network) or `ipp_exec` (a routed vnet
/// whose grants name only printer addresses and ports) or `browse_exec` (no
/// network; it is handed atrium-net's mDNS sockets over its stdio) as that
/// uid. Each takes its caller's stdio, prelumd's socket (and the job's
/// document); nothing else beyond an ordinary service.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PrintWorkerPolicy {
    pub name_prefix: String,
    pub render_exec: String,
    pub ipp_exec:    String,
    /// Absent: no browse worker (policy files from before printing R3).
    #[serde(default)]
    pub browse_exec: Option<String>,
    pub uid_first:   u32,
    pub uid_last:    u32,
}

/// `[mlock]`: jails whose processes may `mlock(2)`. A jail that holds secrets
/// in memory (Arca) needs it so they never reach swap or the zram
/// compressor; nothing else should have it.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct MlockPolicy {
    #[serde(default)]
    pub allow_jails: Vec<String>,
}

/// arcad's setup socket directory: first-boot restore (backup.md §15.8)
/// reaches arcad only here, from host root, so no other jail may see it.
pub const ARCA_SETUP_DIR: &str = "/var/run/arca-setup";

/// `[tessera_keys]`: jails that may use /dev/tesserakeys, loading volume
/// keys into the kernel (tessera-encryption.md §4.3). arcad only.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct TesseraKeysPolicy {
    #[serde(default)]
    pub allow_jails: Vec<String>,
}

/// `[vmm]`: jails that may create virtual machines through /dev/vmmctl
/// (`allow.vmm`, registered by vmm.ko): the Vaahana runtime that runs Linux
/// apps in micro-VMs. Never `allow.vmm_ppt`: no jail gets PCI passthrough.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct VmmPolicy {
    #[serde(default)]
    pub allow_jails: Vec<String>,
}

/// What the memory-governor broker may do. jaild only ever acts on jails it itself
/// created (the dispatch enforces that independently), so this gates the *kind* of
/// action, not the target set.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct ResourceControl {
    /// Allow `Reap` — signalling a jaild-created jail's processes (the cascade).
    #[serde(default)]
    pub allow_reap: bool,
    /// Allow `SetRctl` — setting a jaild-created jail's `memoryuse` cap.
    #[serde(default)]
    pub allow_rctl: bool,
    /// The commit limit of a jail that is created with a memory limit, as a
    /// percentage of that limit: jaild adds `swapuse:deny` at this share
    /// beside `memoryuse:sigkill`. `memoryuse` is resident memory, refreshed
    /// about once a second and enforceable only by a kill, so a fast program
    /// runs far past it; `swapuse` is charged when memory is asked for, and
    /// the allocation fails. Absent = no commit limit.
    #[serde(default)]
    pub commit_percent: Option<u32>,
}

/// The least and most `[resource_control] commit_percent` may be. Below 100 a
/// program would be refused memory its limit allows; the top is a typo guard.
pub const COMMIT_PERCENT_MIN: u32 = 100;
pub const COMMIT_PERCENT_MAX: u32 = 1000;

impl ResourceControl {
    /// The commit limit in MiB at the machine's own share, for a jail whose
    /// memory limit is `memoryuse_mb`; `None` when the policy sets none.
    /// [`Policy::commit_limit_mb`] is the one jaild uses: it knows the classes.
    pub fn commit_limit_mb(&self, memoryuse_mb: u64) -> Result<Option<u64>, String> {
        match self.commit_percent {
            None => Ok(None),
            Some(p) => commit_mb(p, memoryuse_mb, "[resource_control] commit_percent").map(Some),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct MountSources {
    #[serde(default)]
    pub ro_paths:    Vec<String>,
    #[serde(default)]
    pub rw_paths:    Vec<String>,
    /// Single-segment trailing-`*` globs: `/usr/home/*` matches
    /// `/usr/home/alice` but NOT `/usr/home/alice/foo`. For the
    /// per-user-home and similar single-level cases.
    #[serde(default)]
    pub rw_patterns: Vec<String>,
    /// Prefix-match subtrees: any path starting with one of
    /// these is permitted as an rw mount source. Used for
    /// atrium-volumes' deep-nested allocation paths
    /// (`/var/lib/atrium/storage/jails/<jail>/<vol>` etc.).
    /// Conservative defaults: leave empty until you have an
    /// allocator daemon producing the paths.
    #[serde(default)]
    pub rw_subtrees: Vec<String>,
    /// `rw_patterns` globs whose folder must belong to the jail's own exec
    /// uid (a directory, not a link): one app's data, mounted only into a
    /// jail that runs as that app (curia.md §15, its settings pane).
    #[serde(default)]
    pub rw_owned_patterns: Vec<String>,
    /// Read-only package parents: a folder directly in one of these (never
    /// the folder itself, so one package never sees its neighbours) is
    /// permitted as an ro mount source. Catalog drivers' package folders
    /// (`/usr/local/libexec/atrium/drivers/<id>`, opifex.md §8.2).
    #[serde(default)]
    pub ro_subtrees: Vec<String>,
    /// Read-only sources by the same single-segment globs as
    /// `rw_patterns`: a workspace's `work`, mounted read-only in an editor
    /// plugin's jail (`/home/*/.atrium/workspaces/*/work`, dev-tools.md §3.8).
    #[serde(default)]
    pub ro_patterns: Vec<String>,
    /// ★ Directories of per-jail doors (`portcullis-doors`): a jail may mount,
    /// read-only and when it is created, exactly `<dir>/<its own name>`, the
    /// directory holding the socket made for it alone. Nothing below one of
    /// these is a mount source in any other way, for any other jail or at
    /// run time, whatever the lists above say: the service behind a door
    /// takes whoever connects through it to be that jail.
    #[serde(default)]
    pub own_door_dirs: Vec<String>,
    /// ★ The largest tmpfs any jail may mount, in MiB, and the size given to
    /// one that does not ask. tmpfs is RAM-backed and was mounted with no
    /// options at all, so every tmpfs jaild created could grow until the
    /// machine ran out — reachable by any caller that could name a jail.
    /// 256 MiB is generous for the scratch volumes it is used for and far
    /// below what a runaway would take.
    #[serde(default = "default_max_tmpfs_mb")]
    pub max_tmpfs_mb: u64,
}

fn default_max_tmpfs_mb() -> u64 { 256 }

#[derive(Debug, Deserialize, Serialize)]
pub struct DevfsRulesets {
    /// Named rulesets, for documentation / cross-reference with
    /// `/etc/devfs.rules`. Not used for kernel calls — `jail_set`
    /// takes a number. See `allowed_ids`.
    #[serde(default)]
    pub allowed: Vec<String>,
    /// Numeric ruleset IDs jaild may pass to `jail_set` as
    /// `devfs_ruleset`. The kernel side of `jail_set` takes a
    /// number; the names above are operator-readable only.
    /// Empty list = no devfs_ruleset may be set on jails (inherit
    /// host devfs). 0 is always permitted (= "inherit").
    #[serde(default)]
    pub allowed_ids: Vec<u32>,
    /// Rulesets one service owns. A jail may mount a pinned ruleset only as
    /// exactly that service (jail name, exec path, uid, no child jails), and
    /// jaild writes `<jail>:<uid>` to each of its `leases` sysctls before the
    /// service starts, so the kernel driver behind those nodes accepts opens
    /// from that jail and uid alone (the display lease, ISOLATION.md).
    #[serde(default)]
    pub pinned: Vec<PinnedRuleset>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct PinnedRuleset {
    pub id:        u32,
    pub jail_name: String,
    pub exec_path: String,
    pub uid:       u32,
    /// sysctl OIDs (e.g. `dev.atrium_gpu_amd_display.0.lease`) jaild sets to
    /// `<jail_name>:<uid>` when it creates the jail. A missing OID (driver not
    /// loaded) is logged, not fatal: the device then refuses the jail anyway.
    #[serde(default)]
    pub leases:    Vec<String>,
    /// `jail_name` is a PREFIX: one jail per device (`atrium-sigillum-fido-`
    /// + unit), all running `exec_path` as `uid`.
    #[serde(default)]
    pub name_prefix: bool,
    /// Device nodes a request may name in `devfs_grant`/`devfs_grants`, as
    /// patterns where each `#` stands for 1 to 4 digits (`hidraw#`,
    /// `ugen#.#`, `usb/#.#.0`). Empty: no grants on this ruleset.
    #[serde(default)]
    pub grant_nodes: Vec<String>,
    /// Block devices (relative to `/dev`, `#` patterns as in `grant_nodes`:
    /// `da#p#`, `da#s#`) a request on this ruleset may have jaild open and
    /// serve over FUSE (device-assignment.md §6.4). Empty: no FUSE serving.
    #[serde(default)]
    pub fuse_devices: Vec<String>,
    /// Directory every FUSE mountpoint of this pin lives directly under,
    /// e.g. `/media`. Required with `fuse_devices`.
    #[serde(default)]
    pub fuse_mount_prefix: Option<String>,
    /// `exec_path` is a FOLDER (ending in `/`): the jail runs a program in
    /// a package folder directly under it (`<exec_path><package>/<file>`),
    /// as for the catalog's drivers (opifex.md §8.2), each package its own.
    #[serde(default)]
    pub exec_dir: bool,
    /// With it, `uid` is the first of a range `uid..=uid_last`: one uid per
    /// package, chosen by the package and checked unique at install.
    #[serde(default)]
    pub uid_last: Option<u32>,
}

impl PinnedRuleset {
    /// May a jail on this ruleset run `path`?
    pub fn allows_exec(&self, path: &str) -> bool {
        if !self.exec_dir {
            return is_clean_abs_path(&self.exec_path) && path == self.exec_path;
        }
        let Some(dir) = self.exec_path.strip_suffix('/') else { return false };
        if !is_clean_abs_path(dir) {
            return false;
        }
        let Some(rest) = path.strip_prefix(&self.exec_path) else { return false };
        let rb = rest.as_bytes();
        let Some(slash) = rb.iter().position(|&b| b == b'/') else { return false };
        let pkg = &rb[..slash];
        let file = &rb[slash + 1..];
        !file.contains(&b'/')
            && [pkg, file].iter().all(|c| {
                !c.is_empty()
                    && c.len() <= 128
                    && c[0] != b'.'
                    && c.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
    }

    /// May a jail on this ruleset run as `uid`?
    pub fn allows_uid(&self, uid: u32) -> bool {
        match self.uid_last {
            Some(last) => (self.uid..=last).contains(&uid),
            None => uid == self.uid,
        }
    }

    /// Does this pin allow `name` as a request's jail name?
    pub fn matches_name(&self, name: &str) -> bool {
        if self.jail_name.is_empty() || !is_safe_build_jail_name(name) {
            return false;
        }
        if self.name_prefix {
            name.len() > self.jail_name.len() && name.starts_with(&self.jail_name)
        } else {
            name == self.jail_name
        }
    }

    /// May a request on this ruleset show `node` (`hidraw3`, `usb/0.2.0`)?
    pub fn allows_grant(&self, node: &str) -> bool {
        self.grant_nodes.iter().any(|pat| grant_matches(pat, node))
    }

    /// May a request on this ruleset serve `device` over FUSE at `mnt`? The
    /// mountpoint must be one plain component directly under the prefix.
    pub fn allows_fuse(&self, device: &str, mnt: &str) -> bool {
        let Some(prefix) = self.fuse_mount_prefix.as_deref() else { return false };
        let clean_prefix = prefix.trim_end_matches('/');
        if !is_clean_abs_path(clean_prefix) {
            return false;
        }
        let leaf = mnt.strip_prefix(clean_prefix).and_then(|r| r.strip_prefix('/'));
        let leaf_ok = leaf.is_some_and(|l| !l.is_empty() && l.len() <= 64 && !l.starts_with('.')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)));
        leaf_ok && self.fuse_devices.iter().any(|pat| grant_matches(pat, device))
    }
}

/// `#` in a grant pattern stands for 1 to 4 digits, everything else is
/// literal: `hidraw#`, `u2f/#`, `ugen#.#`, `usb/#.#.0`. A `#` is never
/// followed by a digit in a pattern, so the match is unambiguous.
pub fn grant_matches(pat: &str, node: &str) -> bool {
    if pat.is_empty() || node.is_empty() {
        return false;
    }
    let (mut p, mut n) = (pat.as_bytes(), node.as_bytes());
    while let Some((&c, rest)) = p.split_first() {
        if c == b'#' {
            let d = n.iter().take_while(|b| b.is_ascii_digit()).count();
            if d == 0 || d > 4 {
                return false;
            }
            n = &n[d..];
        } else {
            match n.split_first() {
                Some((&x, r)) if x == c => n = r,
                _ => return false,
            }
        }
        p = rest;
    }
    n.is_empty()
}

impl DevfsRulesets {
    /// The pin on ruleset `id`, if it has one.
    pub fn pin(&self, id: u32) -> Option<&PinnedRuleset> {
        self.pinned.iter().find(|p| p.id == id)
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ExecPaths {
    #[serde(default)]
    pub allowed_prefixes: Vec<String>,
    /// ★ One-shot INSTANCE ROOTS (portcullis.md §6.5.4). A jail whose root is
    /// exactly `<instance_root_dir>/<name>`, with an `app-` name, runs the
    /// entry of an app tree that portcullis signature-verified and mounted
    /// there — so its entry may be any absolute path INSIDE that tree, not
    /// just one under `allowed_prefixes` (which describe where service
    /// binaries live, and a signed bundle's entry is wherever its manifest
    /// says). Also the only kind of jail that may take the caller's stdio.
    /// Absent = rule off.
    #[serde(default)]
    pub instance_root_dir: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EnvAllow {
    #[serde(default)]
    pub allowed_keys:     Vec<String>,
    #[serde(default)]
    pub allowed_prefixes: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct UidPolicy {
    pub min_user_uid:     u32,
    pub max_user_uid:     u32,
    #[serde(default)]
    pub allowed_system_uids: Vec<u32>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GidPolicy {
    #[serde(default)]
    pub allowed_system_gids: Vec<u32>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ChildrenMax {
    pub max: u32,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct NetworkPolicy {
    #[serde(default)]
    pub allow_disable: bool,
    #[serde(default)]
    pub allow_host:    bool,
    #[serde(default)]
    pub allowed_addrs_on_lo0: Vec<String>,
    /// Jail names permitted to use `ip4=inherit` (share the host's network
    /// stack). Empty = none; inherit is powerful (the jail may bind any host
    /// address), so it is an explicit per-jail allowlist, not a global flag.
    #[serde(default)]
    pub allow_inherit_jails: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GpuDrivers {
    /// Map keyed by driver name. Inner key in TOML is `attested.<name>`.
    #[serde(default)]
    pub attested: BTreeMap<String, GpuDriverAttestation>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GpuDriverAttestation {
    pub status:                GpuDriverStatus,
    pub isolation_test_passed: bool,
    #[serde(default)]
    pub isolation_test_date:   String,
    #[serde(default)]
    pub isolation_test_commit: String,
    #[serde(default)]
    pub notes:                 String,
    /// The driver's client ABI revision at test time (`dev.<driver>.0.abi_rev`).
    #[serde(default)]
    pub abi_rev:               Option<u32>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GpuDriverStatus {
    Production,
    Experimental,
    Broken,
}

/// Why the `gpu` capability may not be granted for a driver
/// (docs/spec/gpu-isolation.md, "Capability gate").
#[derive(Debug, PartialEq, Eq)]
pub enum GpuGrantRefusal {
    /// No `[gpu_drivers.attested.<driver>]` stanza.
    NotAttested,
    /// `isolation_test_passed = false`.
    TestNotPassed,
    /// `status` is not `production`.
    NotProduction,
    /// The stanza records no commit, so it can't be bound to a build.
    NoAttestedCommit,
    /// The running driver reports a build from an uncommitted tree.
    DirtyBuild { live: String },
    /// The running driver is not the build that was tested.
    StaleAttestation { attested: String, live: String },
}

/// Allocation-free verdict for [`GpuDrivers::check_attestation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuAttestationVerdict {
    Ok,
    TestNotPassed,
    NotProduction,
    NoAttestedCommit,
    DirtyBuild,
    StaleAttestation,
}

impl GpuDrivers {
    /// Allocation-free attestation check on raw fields.
    pub fn check_attestation_fields(
        status: &GpuDriverStatus,
        isolation_test_passed: bool,
        isolation_test_commit: &str,
        live_build_id: &str,
    ) -> GpuAttestationVerdict {
        if !isolation_test_passed {
            return GpuAttestationVerdict::TestNotPassed;
        }
        if *status != GpuDriverStatus::Production {
            return GpuAttestationVerdict::NotProduction;
        }
        let attested = isolation_test_commit.trim_ascii();
        if attested.is_empty()
            || attested.bytes().all(|b| b == b'0')
            || !attested.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return GpuAttestationVerdict::NoAttestedCommit;
        }
        let live = live_build_id.trim_ascii();
        if live.is_empty() || live == "unknown" || live.as_bytes().ends_with(b"-dirty") {
            return GpuAttestationVerdict::DirtyBuild;
        }
        if !live.bytes().all(|b| b.is_ascii_hexdigit()) {
            return GpuAttestationVerdict::StaleAttestation;
        }
        // Either side may be an abbreviated hash: match on the common prefix,
        // but never on fewer than 7 hex digits.
        let n = attested.len().min(live.len());
        if n < 7 || attested.as_bytes()[..n] != live.as_bytes()[..n] {
            return GpuAttestationVerdict::StaleAttestation;
        }
        GpuAttestationVerdict::Ok
    }

    /// Pure attestation gate on a single `GpuDriverAttestation`.
    pub fn check_attestation(a: &GpuDriverAttestation, live_build_id: &str) -> Result<(), GpuGrantRefusal> {
        match Self::check_attestation_fields(
            &a.status,
            a.isolation_test_passed,
            &a.isolation_test_commit,
            live_build_id,
        ) {
            GpuAttestationVerdict::Ok => Ok(()),
            GpuAttestationVerdict::TestNotPassed => Err(GpuGrantRefusal::TestNotPassed),
            GpuAttestationVerdict::NotProduction => Err(GpuGrantRefusal::NotProduction),
            GpuAttestationVerdict::NoAttestedCommit => Err(GpuGrantRefusal::NoAttestedCommit),
            GpuAttestationVerdict::DirtyBuild => {
                Err(GpuGrantRefusal::DirtyBuild { live: live_build_id.trim().to_string() })
            }
            GpuAttestationVerdict::StaleAttestation => Err(GpuGrantRefusal::StaleAttestation {
                attested: a.isolation_test_commit.trim().to_string(),
                live: live_build_id.trim().to_string(),
            }),
        }
    }

    /// The capability gate. `live_build_id` is what the bound driver reports
    /// (`dev.<driver>.0.build_id`, a `git describe` of the kmod tree). Every
    /// condition must hold; anything unknown refuses, the safe direction.
    pub fn grant_check(&self, driver: &str, live_build_id: &str)
        -> Result<(), GpuGrantRefusal>
    {
        let a = self.attested.get(driver).ok_or(GpuGrantRefusal::NotAttested)?;
        Self::check_attestation(a, live_build_id)
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ServiceProfile {
    pub exec_path:             String,
    pub allowed_devfs_ruleset: String,
    #[serde(default)]
    pub required_mounts_ro:    Vec<String>,
    #[serde(default)]
    pub required_mounts_rw:    Vec<String>,
    #[serde(default)]
    pub allowed_extra_mounts_ro: Vec<String>,
    #[serde(default)]
    pub allowed_extra_mounts_rw: Vec<String>,
    pub network:               NetworkConfig,
    pub uid:                   UidSpec,
    pub children_max:          u32,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkConfig {
    Disable,
    Host,
    #[serde(rename = "lo0-only")]
    Lo0Only,
}

/// `uid` field on a service profile. Either a fixed value, or
/// "user" meaning "filled in per-instance from the request".
#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum UidSpec {
    Symbolic(String),       // "root" | "user" | "_atrium-frescod"
    Numeric(u32),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AppsPolicy {
    pub allowed_exec_root:         String,
    pub default_devfs_ruleset:     String,
    pub max_simultaneous_per_user: u32,
    /// Where services' socket directories are on the host.
    #[serde(default)]
    pub sockets_dir:               String,
    /// The socket directories (by name under `sockets_dir`) an app jail may
    /// be given read-write: one per capability that reaches a service.
    #[serde(default)]
    pub sockets:                   Vec<String>,
    /// Where a classed jail (app, workspace, console) may have its root:
    /// globs whose `*` segment is one plain name, with `{owner}` standing
    /// for the class's owner.
    #[serde(default)]
    pub class_roots:               Vec<String>,
    /// Sources a classed jail may mount read-only, beyond the mount_sources
    /// lists: each a subtree, with `{owner}` standing for the class's owner.
    #[serde(default)]
    pub class_ro_subtrees:         Vec<String>,
    /// And read-write (or read-only).
    #[serde(default)]
    pub class_rw_subtrees:         Vec<String>,
    /// The apps (by id) whose jail may mount the person's own folders
    /// read-write (photos.md P1-M1): the file manager. Any other app jail
    /// mounts nothing under the owner's home read-write but its own app
    /// folders.
    #[serde(default)]
    pub files_writers:             Vec<String>,
    /// Apps that may mount their own `.sheets-recovery-<key>` stores from
    /// the owner's app folders (Sheets).
    #[serde(default)]
    pub recovery_writers:          Vec<String>,
    /// The IDEs (apps with `workspace-exec`, by id) whose jail may mount a
    /// workspace's `work` (`~/.atrium/workspaces/<name>/work`) read-write:
    /// portcullisd mounts the one the person picked (homes.md §5.3).
    #[serde(default)]
    pub workspace_writers:         Vec<String>,
}


impl Policy {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, PolicyError> {
        let path = path.as_ref();
        let bytes = fs::read_to_string(path)
            .map_err(|e| PolicyError::Read(path.display().to_string(), e))?;
        let mut policy: Policy = toml::from_str(&bytes)?;
        policy.sysfil.class_modes = policy.sysfil_class_modes.clone();
        policy.sysfil.class_limits = policy.sysfil_class_limits.clone();
        // An include of that form is a need; a profile so named would let a
        // jaild that does not know the need resolve it as an empty profile.
        if let Some(name) = policy.sysfil.profiles.keys().find(|n| n.starts_with("need:")) {
            return Err(PolicyError::SysfilProfileName(name.clone()));
        }
        // A row for a class nobody can ask for is a typo that would leave
        // the intended class on the machine's value.
        if let Some(name) = policy.class_commit_percent.keys()
            .find(|n| !policy.sysfil.profiles.contains_key(n.as_str()))
        {
            return Err(PolicyError::CommitClassUnknown(name.clone()));
        }
        if policy.schema_version != SCHEMA_VERSION {
            return Err(PolicyError::SchemaVersion {
                found: policy.schema_version,
                known: SCHEMA_VERSION,
            });
        }
        if let Some(bj) = &policy.build_jails {
            bj.validate_policy(&policy).map_err(|v| PolicyError::InvalidBuildJails {
                rule: v.rule,
                detail: v.detail,
            })?;
        }
        Ok(policy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_patterns() {
        for (pat, node) in [("hidraw#", "hidraw0"), ("hidraw#", "hidraw9999"), ("u2f/#", "u2f/3"), ("ugen#.#", "ugen0.2"), ("usb/#.#.0", "usb/12.127.0"), ("kbdmux", "kbdmux")] {
            assert!(grant_matches(pat, node), "{pat} {node}");
        }
        for (pat, node) in [("hidraw#", "hidraw"), ("hidraw#", "hidraw12345"), ("hidraw#", "hidraw3a"), ("ugen#.#", "ugen0."), ("ugen#.#", "ugen0.2.1"),
                            ("ugen#.#", "ugen.2"), ("usb/#.#.0", "usb/0.2.1"), ("usb/#.#.0", "usb/0.2.0/x"), ("usb/#.#.0", "usb/0.2"), ("kbdmux", "kbdmux0")] {
            assert!(!grant_matches(pat, node), "{pat} {node}");
        }
    }

    fn sysfil_sample() -> SysfilPolicy {
        toml::from_str(r#"
            mode = 2
            [profiles.base]
            syscalls = ["read", "write", "_exit"]
            ioctls   = ["0x4004667f"]
            families = ["unix"]
            [profiles.net]
            include  = ["base"]
            families = ["inet6", "inet"]
            [profiles.loop1]
            include  = ["loop2"]
            [profiles.loop2]
            include  = ["loop1"]
            [profiles.bad]
            syscalls = ["read,write"]
        "#).unwrap()
    }

    #[test]
    fn sysfil_resolves_includes_and_leaves_unlisted_classes_open() {
        let p = sysfil_sample().resolve("net").unwrap();
        assert_eq!(p.mode, 2);
        assert_eq!(p.syscalls.as_deref(), Some("_exit,read,write"));
        assert_eq!(p.ioctls.as_deref(), Some("0x4004667f"));
        assert_eq!(p.families.as_deref(), Some("inet,inet6,unix"));
        assert_eq!(p.sockopts, None, "a class no profile names stays unrestricted");
    }

    #[test]
    fn a_need_is_collected_through_includes_and_an_unknown_one_refuses_the_class() {
        let mut s = SysfilPolicy::default();
        s.profiles.insert("a".into(), SysfilProfile { syscalls: Some(vec!["read".into()]), ..Default::default() });
        s.profiles.insert("forks".into(), SysfilProfile {
            include: vec!["a".into(), "need:memory_limit".into()],
            syscalls: Some(vec!["fork".into()]), ..Default::default() });
        s.profiles.insert("outer".into(), SysfilProfile { include: vec!["forks".into()], ..Default::default() });
        s.profiles.insert("later".into(), SysfilProfile { include: vec!["a".into(), "need:noexec_home".into()], ..Default::default() });
        assert_eq!(s.needs("a").unwrap(), vec![]);
        assert_eq!(s.needs("forks").unwrap(), vec![SysfilNeed::MemoryLimit]);
        assert_eq!(s.needs("outer").unwrap(), vec![SysfilNeed::MemoryLimit]);
        assert_eq!(s.resolve("forks").unwrap().syscalls.as_deref(), Some("fork,read"), "a need adds nothing to the lists");
        // A class that needs the limit is refused until the policy gives its ceilings.
        assert_eq!(s.fork_limits("a").unwrap(), None);
        assert!(s.fork_limits("forks").unwrap_err().contains("no row"));
        s.class_limits.insert("forks".into(), ClassLimits { memory_max_mb: 0, maxproc: 8 });
        assert!(s.fork_limits("forks").unwrap_err().contains("above 0"));
        s.class_limits.insert("forks".into(), ClassLimits { memory_max_mb: 512, maxproc: 8 });
        assert_eq!(s.fork_limits("forks").unwrap(), Some(ClassLimits { memory_max_mb: 512, maxproc: 8 }));
        assert!(s.fork_limits("outer").is_err(), "a row is per class, not inherited through an include");
        // A profile cannot stand in for a need, by include or by name.
        s.profiles.insert("need:noexec_home".into(), SysfilProfile::default());
        assert!(s.resolve("need:noexec_home").is_err());
        let dir = std::env::temp_dir().join(format!("jaild-policy-need-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shipped = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../etc/jaild.policy.toml")).unwrap();
        let edited = shipped.replacen("[sysfil.profiles.windows]", "[sysfil.profiles.\"need:memory_limit\"]\n\n[sysfil.profiles.windows]", 1);
        assert_ne!(edited, shipped);
        std::fs::write(dir.join("p.toml"), edited).unwrap();
        assert!(matches!(Policy::load(dir.join("p.toml")), Err(PolicyError::SysfilProfileName(_))));
        std::fs::remove_dir_all(&dir).unwrap();
        // A need this jaild does not know: the class is refused, both ways in.
        assert!(s.resolve("later").is_err());
        assert!(s.needs("later").is_err());
    }

    #[test]
    fn the_shipped_windows_class_is_app_plus_systrap_and_shm_unlink_and_cannot_fork() {
        let p = Policy::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../etc/jaild.policy.toml"))).unwrap();
        let w = p.sysfil.resolve("windows").unwrap();
        let app = p.sysfil.resolve("app").unwrap();
        let calls = |x: &SysfilParams| x.syscalls.clone().unwrap().split(',').map(str::to_string).collect::<std::collections::BTreeSet<_>>();
        let extra: Vec<String> = calls(&w).difference(&calls(&app)).cloned().collect();
        assert_eq!(extra, ["shm_unlink", "systrap"]);
        assert_eq!((w.mode, &w.ioctls, &w.sockopts, &w.families), (2, &app.ioctls, &app.sockopts, &app.families));
        assert_eq!(p.sysfil.needs("windows").unwrap(), vec![]);
        assert_eq!(p.sysfil.fork_limits("windows").unwrap(), None);
    }

    #[test]
    fn the_shipped_windows_spawn_class_adds_only_fork_and_wait_and_has_its_ceilings() {
        let p = Policy::load(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../etc/jaild.policy.toml"))).unwrap();
        let (s, w) = (p.sysfil.resolve("windows-spawn").unwrap(), p.sysfil.resolve("windows").unwrap());
        let calls = |x: &SysfilParams| x.syscalls.clone().unwrap().split(',').map(str::to_string).collect::<std::collections::BTreeSet<_>>();
        let extra: Vec<String> = calls(&s).difference(&calls(&w)).cloned().collect();
        assert_eq!(extra, ["fork", "rfork", "vfork", "wait4", "wait6"]);
        assert_eq!((s.mode, &s.ioctls, &s.sockopts, &s.families), (2, &w.ioctls, &w.sockopts, &w.families));
        assert_eq!(p.sysfil.needs("windows-spawn").unwrap(), vec![SysfilNeed::MemoryLimit]);
        let l = p.sysfil.fork_limits("windows-spawn").unwrap().unwrap();
        assert!(l.memory_max_mb <= 8192 && l.maxproc <= 128, "{l:?}");
    }

    #[test]
    fn sysfil_refuses_cycles_unknown_names_bad_entries_and_modes() {
        let s = sysfil_sample();
        assert!(s.resolve("loop1").unwrap_err().contains("cycle"));
        assert!(s.resolve("nope").unwrap_err().contains("no sysfil profile"));
        // A comma would let one entry smuggle in several.
        assert!(s.resolve("bad").unwrap_err().contains("bad entry"));
        let mut m = s.clone();
        m.mode = 0;
        assert!(m.resolve("base").is_err(), "mode 0 would be no filter at all");
    }

    #[test]
    fn a_profile_may_enforce_before_the_policy_does_but_never_loosen_it() {
        let mut s = sysfil_sample();
        s.mode = 1;
        s.class_modes.insert("net".into(), 2);
        assert_eq!(s.resolve("net").unwrap().mode, 2, "a learned profile enforces");
        assert_eq!(s.resolve("base").unwrap().mode, 1, "the rest still log");
        s.class_modes.insert("base".into(), 3);
        assert_eq!(s.resolve("net").unwrap().mode, 2, "an included profile's mode does not carry over");
        s.mode = 2;
        s.class_modes.insert("net".into(), 1);
        assert_eq!(s.resolve("net").unwrap().mode, 2, "a profile cannot turn enforcing back to logging");
        s.class_modes.insert("net".into(), 0);
        assert!(s.resolve("net").unwrap_err().contains("mode 0"));
    }

    #[test]
    fn shipped_sysfil_profiles_resolve() {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir).parent().unwrap().parent().unwrap()
            .join("etc/jaild.policy.toml");
        let p = Policy::load(&sample).unwrap();
        for class in ["renderer", "app", "networked", "terminal", "fuse-server", "share-server"] {
            let r = p.sysfil.resolve(class).unwrap_or_else(|e| panic!("{class}: {e}"));
            let sys = r.syscalls.unwrap();
            for never in ["ktrace", "ptrace", "setcred", "jail_set", "kqueuex", "procctl",
                          "thr_kill2", "sigqueue", "sendfile", "lio_listio", "mount"] {
                assert!(!sys.split(',').any(|s| s == never), "{class} allows {never}");
            }
            let fam = r.families.unwrap();
            assert!(!fam.split(',').any(|f| f == "route"), "{class} allows route sockets");
        }
        // `develop` (workspaces, dev-tools-plan.md M0): the shell's calls and
        // debugging; `terminal` has no debugging.
        let dev = p.sysfil.resolve("develop").unwrap().syscalls.unwrap();
        for need in ["fork", "wait4", "execve", "ptrace", "ktrace", "procctl"] {
            assert!(dev.split(',').any(|s| s == need), "develop lacks {need}");
        }
        // The GPU executor starts its bundled compiler and nothing more: no
        // tty control, no network families beyond unix.
        let gx = p.sysfil.resolve("gpu-executor").unwrap();
        let gxs = gx.syscalls.unwrap();
        for need in ["rfork", "wait4", "execve", "cap_enter"] {
            assert!(gxs.split(',').any(|s| s == need), "gpu-executor lacks {need}");
        }
        for never in ["ptrace", "ktrace", "procctl", "setsid"] {
            assert!(!gxs.split(',').any(|s| s == never), "gpu-executor allows {never}");
        }
        assert_eq!(gx.families.as_deref(), Some("unix"));
        let renderer = p.sysfil.resolve("renderer").unwrap().syscalls.unwrap();
        assert!(!renderer.split(',').any(|s| s == "rfork"), "renderer may fork");
        let term = p.sysfil.resolve("terminal").unwrap().syscalls.unwrap();
        for need in ["fork", "vfork", "wait4"] {
            assert!(term.split(',').any(|s| s == need), "terminal lacks {need}");
        }
        assert!(!term.split(',').any(|s| s == "ptrace"), "terminal allows ptrace");
        let app = p.sysfil.resolve("app").unwrap();
        assert!(!app.ioctls.unwrap().contains("0x20007461"), "TIOCSCTTY outside terminal");
        assert_eq!(app.families.as_deref(), Some("unix"));
        // A share server reaches its host and /dev/fuse, never a disk.
        let share = p.sysfil.resolve("share-server").unwrap();
        assert_eq!(share.families.as_deref(), Some("inet,inet6,unix"));
        assert!(!share.ioctls.unwrap().contains("0x40086481"), "share server asks disk geometry");
        assert!(!share.sockopts.unwrap().contains("0:4"), "share server sets IP_TTL");
        // A USB driver jail (Bluetooth's vinculum-hci) enforces its learned
        // list: libusb's transfers, never reset, power or driver detach.
        let usb = p.sysfil.resolve("usb-driver").unwrap();
        assert!(usb.mode >= 2, "usb-driver enforces");
        assert!(usb.sockopts.unwrap().split(',').any(|opt| opt == "0xffff:2"), "driver validates its assigned listener");
        let io = usb.ioctls.unwrap();
        for need in ["0x800155c0", "0x400155c2", "0xc01055c5", "0xc018556f", "0x8010557f"] {
            assert!(io.split(',').any(|i| i == need), "usb-driver lacks {need}");
        }
        for never in ["0x80045506", "0x8004557d", "0x80045580", "0x80045591"] {
            assert!(!io.split(',').any(|i| i == never), "usb-driver allows {never}");
        }
        assert_eq!(usb.families.as_deref(), Some("unix"));
    }

    /// Parse the shipped sample at etc/jaild.policy.toml.
    /// Confirms the schema is internally consistent + serde-able
    /// against the canonical sample.
    #[test]
    fn parses_shipped_sample() {
        // Locate the sample relative to this crate's source.
        // CARGO_MANIFEST_DIR = portcullis/jaild-policy/.
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir)
            .parent().unwrap()      // portcullis/
            .parent().unwrap()      // bsd/
            .join("etc/jaild.policy.toml");

        let p = Policy::load(&sample)
            .unwrap_or_else(|e| panic!("load {}: {e}", sample.display()));

        assert_eq!(p.schema_version, SCHEMA_VERSION);

        // Sanity-check a few fields that V7 / D2 directly depend on.
        assert!(!p.mount_sources.ro_paths.is_empty());
        // The GPU client node is reachable only through frescod's pinned
        // ruleset (gpu-security-model.md §2): the unpinned atrium-gpu ruleset
        // is not on the allow-list.
        assert!(!p.devfs_rulesets.allowed.contains(&"atrium-gpu".to_string()));
        assert!(!p.devfs_rulesets.allowed_ids.contains(&21));
        assert!(p.devfs_rulesets.pin(23).is_some());
        // Bluetooth controllers: one vinculum-hci jail per controller, shown
        // only its own ugen node and usb/ endpoint directory.
        let bt = p.devfs_rulesets.pin(25).expect("pin 25 (atrium_bluetooth) missing");
        assert_eq!((bt.uid, bt.exec_path.as_str()), (65025, "/usr/local/bin/atrium-vinculum-hci"));
        assert!(["ugen0.3", "usb/0.3.0"].iter().all(|n| bt.grant_nodes.iter().any(|g| grant_matches(g, n))));
        assert!(["ugen0.3.1", "usb/0.3.1", "da0", "hidraw0"].iter().all(|n| !bt.grant_nodes.iter().any(|g| grant_matches(g, n))));
        assert!(p.exec_paths.allowed_prefixes.iter()
            .any(|s| s.starts_with("/usr/local/bin/atrium-")));

        let frescod = p.services.get("frescod")
            .expect("services.frescod missing");
        assert_eq!(frescod.allowed_devfs_ruleset, "atrium-display");
        assert_eq!(frescod.network, NetworkConfig::Disable);

        let supervisor = p.services.get("atrium-supervisor")
            .expect("services.atrium-supervisor missing");
        // The user supervisor's uid is symbolic ("user"), filled
        // in per-instance.
        match &supervisor.uid {
            UidSpec::Symbolic(s) => assert_eq!(s, "user"),
            UidSpec::Numeric(_)  => panic!("supervisor uid should be symbolic"),
        }

        let virtio = p.gpu_drivers.attested.get("atrium-virtio-gpu")
            .expect("attested atrium-virtio-gpu missing");
        // Legacy D0 path, never attested at a real commit: not grantable.
        assert_eq!(virtio.status, GpuDriverStatus::Experimental);
    }

    /// The resource-control broker ceiling is optional and defaults OFF: an
    /// existing schema-v1 policy file (the shipped sample has no
    /// `[resource_control]` section) still parses, and jaild brokers neither
    /// Reap nor SetRctl until an operator explicitly enables them.
    #[test]
    fn resource_control_defaults_off_and_is_optional() {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir)
            .parent().unwrap().parent().unwrap()
            .join("etc/jaild.policy.toml");
        let p = Policy::load(&sample).unwrap();
        assert!(!p.resource_control.allow_reap, "allow_reap must default off");
        assert!(!p.resource_control.allow_rctl, "allow_rctl must default off");
    }

    /// The commit limit is a share of the memory limit; absent means none,
    /// and a percentage out of range is refused rather than read as none.
    #[test]
    fn commit_limit_from_percent() {
        let rc: ResourceControl = toml::from_str("commit_percent = 150").unwrap();
        assert_eq!(rc.commit_limit_mb(256), Ok(Some(384)));
        assert_eq!(ResourceControl::default().commit_limit_mb(256), Ok(None));
        for bad in [0, 99, 1001] {
            let rc = ResourceControl { commit_percent: Some(bad), ..Default::default() };
            assert!(rc.commit_limit_mb(256).is_err(), "{bad}");
        }
        // At the top percentage: the largest build-jail limit and a 1 TiB limit give
        // exact answers; a product, or a byte count, past u64 is refused.
        let rc = ResourceControl { commit_percent: Some(COMMIT_PERCENT_MAX), ..Default::default() };
        assert_eq!(rc.commit_limit_mb(BUILD_JAIL_MAX_MEMORY_MB), Ok(Some(BUILD_JAIL_MAX_MEMORY_MB * 10)));
        assert_eq!(rc.commit_limit_mb(1 << 20), Ok(Some(10 << 20)));
        assert!(rc.commit_limit_mb(u64::MAX / 2).is_err());
        assert!(rc.commit_limit_mb(u64::MAX / 1000).is_err(), "fits the product, not the bytes");
        let rc = ResourceControl { commit_percent: Some(100), ..Default::default() };
        assert!(rc.commit_limit_mb(u64::MAX).is_err());
        assert_eq!(rc.commit_limit_mb((u64::MAX >> 20) - 1), Ok(Some((u64::MAX >> 20) - 1)));
    }

    /// A class's share stands in for the machine's, only on a machine that
    /// has one; a share out of range is refused wherever it is written.
    #[test]
    fn commit_limit_by_class() {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir)
            .parent().unwrap().parent().unwrap()
            .join("etc/jaild.policy.toml");
        let mut p = Policy::load(&sample).unwrap();
        // The shipped policy names the Windows classes and turns nothing on.
        assert_eq!(p.class_commit_percent.get("windows"), Some(&100));
        assert_eq!(p.class_commit_percent.get("windows-spawn"), Some(&100));
        assert!(p.class_commit_percent.values().all(|v| (COMMIT_PERCENT_MIN..=COMMIT_PERCENT_MAX).contains(v)));
        assert_eq!(p.resource_control.commit_percent, None);
        assert_eq!(p.commit_limit_mb(Some("windows-spawn"), 256), Ok(None), "off on the machine = off");
        p.resource_control.commit_percent = Some(200);
        assert_eq!(p.commit_limit_mb(Some("windows-spawn"), 256), Ok(Some(256)));
        assert_eq!(p.commit_limit_mb(Some("app"), 256), Ok(Some(512)), "a class with no row takes the machine's");
        assert_eq!(p.commit_limit_mb(None, 256), Ok(Some(512)));
        // A class row only lowers: naming a class never buys more commit.
        p.resource_control.commit_percent = Some(150);
        p.class_commit_percent.insert("app".into(), 300);
        assert_eq!(p.commit_limit_mb(Some("app"), 256), Ok(Some(384)));
        p.resource_control.commit_percent = Some(200);
        p.class_commit_percent.insert("app".into(), 99);
        assert!(p.commit_limit_mb(Some("app"), 256).is_err());
        assert_eq!(p.commit_limit_mb(Some("windows"), 256), Ok(Some(256)), "another class's bad row is its own");
        p.resource_control.commit_percent = Some(5000);
        assert!(p.commit_limit_mb(Some("windows"), 256).is_err(), "a bad machine value is refused for every class");
    }

    /// The -networked Windows classes are their class plus the network's
    /// calls, and carry the condition that the jail has a network.
    #[test]
    fn networked_windows_classes() {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir)
            .parent().unwrap().parent().unwrap()
            .join("etc/jaild.policy.toml");
        let p = Policy::load(&sample).unwrap();
        assert_eq!(p.sysfil.needs("windows-networked").unwrap(), vec![SysfilNeed::Network]);
        assert_eq!(p.sysfil.needs("windows-spawn-networked").unwrap(), vec![SysfilNeed::MemoryLimit, SysfilNeed::Network]);
        assert_eq!(p.sysfil.needs("networked").unwrap(), vec![]);
        assert_eq!(p.sysfil.fork_limits("windows-spawn-networked").unwrap(), p.sysfil.fork_limits("windows-spawn").unwrap());
        assert_eq!(p.sysfil.fork_limits("windows-networked").unwrap(), None);
        // The class plus the sockets part of `networked`, nothing else: asking
        // for the network buys no way to make a process and no module queries.
        let wn = p.sysfil.resolve("windows-networked").unwrap();
        assert_eq!(wn.syscalls, p.sysfil.resolve("windows").unwrap().syscalls, "the same system calls as windows");
        // Named as a class of its own, the sockets part allows no system call at all.
        assert_eq!(p.sysfil.resolve("networked-sockets").unwrap().syscalls.as_deref(), Some(""));
        let calls = |f: &SysfilParams| f.syscalls.clone().unwrap_or_default();
        let has = |f: &SysfilParams, c: &str| calls(f).split(',').any(|x| x == c);
        for c in ["pdfork", "setsid", "fork", "rfork", "vfork", "modfind", "kldstat"] {
            assert!(!has(&wn, c), "windows-networked must not have {c}");
        }
        assert!(has(&p.sysfil.resolve("networked").unwrap(), "pdfork"), "networked itself is unchanged");
        let wsn = p.sysfil.resolve("windows-spawn-networked").unwrap();
        assert!(has(&wsn, "fork") && !has(&wsn, "pdfork") && !has(&wsn, "modfind"));
        assert!(wn.families.as_deref().unwrap_or("").split(',').any(|x| x == "inet"));
    }

    /// A row whose name is no sysfil profile refuses the whole policy.
    #[test]
    fn commit_class_row_must_name_a_profile() {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir)
            .parent().unwrap().parent().unwrap()
            .join("etc/jaild.policy.toml");
        let text = std::fs::read_to_string(&sample).unwrap();
        let row = "windows-spawn = 100\n";
        assert_eq!(text.matches(row).count(), 1);
        let dir = std::env::temp_dir().join(format!("jaild-policy-commit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("policy.toml");
        std::fs::write(&bad, text.replace(row, "windows-spawn = 100\nwindow = 100\n")).unwrap();
        let got = Policy::load(&bad);
        std::fs::remove_dir_all(&dir).ok();
        assert!(matches!(got, Err(PolicyError::CommitClassUnknown(ref n)) if n == "window"), "{got:?}");
    }

    /// When present, the flags parse.
    #[test]
    fn resource_control_section_parses() {
        let rc: ResourceControl =
            toml::from_str("allow_reap = true\nallow_rctl = true").unwrap();
        assert!(rc.allow_reap && rc.allow_rctl);
    }

    /// Schema version mismatch must fail.
    #[test]
    fn rejects_wrong_schema_version() {
        let bad = format!(r#"
schema_version = {}

[mount_sources]
[devfs_rulesets]
[exec_paths]
[env]
[uid]
min_user_uid = 1000
max_user_uid = 65000
[gid]
[children_max]
max = 64
[network]
[gpu_drivers]
[apps]
allowed_exec_root = "/x"
default_devfs_ruleset = "x"
max_simultaneous_per_user = 1
"#, SCHEMA_VERSION + 99);
        let dir = std::env::temp_dir();
        let p = dir.join(format!("jaild-policy-test-{}.toml", std::process::id()));
        std::fs::write(&p, bad).unwrap();
        let err = Policy::load(&p).expect_err("should reject wrong version");
        match err {
            PolicyError::SchemaVersion { .. } => {}
            other => panic!("wrong error: {other}"),
        }
        let _ = std::fs::remove_file(&p);
    }

    fn drivers(toml_src: &str) -> GpuDrivers {
        toml::from_str(toml_src).expect("gpu_drivers parses")
    }

    #[test]
    fn gpu_grant_gate_binds_attestation_to_the_live_build() {
        let d = drivers(r#"
            [attested.atrium-gpu-amd]
            status = "production"
            isolation_test_passed = true
            isolation_test_commit = "4c9f6b2c1a2b"
            abi_rev = 2

            [attested.exp]
            status = "experimental"
            isolation_test_passed = true
            isolation_test_commit = "4c9f6b2c1a2b"

            [attested.failed]
            status = "production"
            isolation_test_passed = false
            isolation_test_commit = "4c9f6b2c1a2b"

            [attested.placeholder]
            status = "production"
            isolation_test_passed = true
            isolation_test_commit = "0000000"
        "#);
        assert_eq!(d.grant_check("atrium-gpu-amd", "4c9f6b2c1a2b"), Ok(()));
        assert_eq!(d.grant_check("atrium-gpu-amd", "4c9f6b2c"), Ok(()));
        assert_eq!(d.grant_check("nope", "4c9f6b2c1a2b"), Err(GpuGrantRefusal::NotAttested));
        assert_eq!(d.grant_check("exp", "4c9f6b2c1a2b"), Err(GpuGrantRefusal::NotProduction));
        assert_eq!(d.grant_check("failed", "4c9f6b2c1a2b"), Err(GpuGrantRefusal::TestNotPassed));
        assert_eq!(d.grant_check("placeholder", "0000000"), Err(GpuGrantRefusal::NoAttestedCommit));
        assert!(matches!(d.grant_check("atrium-gpu-amd", "4c9f6b2c1a2b-dirty"),
            Err(GpuGrantRefusal::DirtyBuild { .. })));
        assert!(matches!(d.grant_check("atrium-gpu-amd", "unknown"),
            Err(GpuGrantRefusal::DirtyBuild { .. })));
        assert!(matches!(d.grant_check("atrium-gpu-amd", "deadbeef0000"),
            Err(GpuGrantRefusal::StaleAttestation { .. })));
        assert!(matches!(d.grant_check("atrium-gpu-amd", "4c9f6"),
            Err(GpuGrantRefusal::StaleAttestation { .. })));
    }

    fn load_shipped() -> Policy {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let sample = std::path::Path::new(crate_dir)
            .parent().unwrap()
            .parent().unwrap()
            .join("etc/jaild.policy.toml");
        Policy::load(&sample).unwrap_or_else(|e| panic!("load {}: {e}", sample.display()))
    }

    #[test]
    fn shipped_policy_reserves_fabrica_uid_gid_and_build_jails_stanza() {
        let p = load_shipped();
        assert!(p.uid.allowed_system_uids.contains(&65058), "UID 65058 (_fabrica) must be reserved");
        assert!(p.gid.allowed_system_gids.contains(&65058), "GID 65058 (_fabrica) must be reserved");
        // No duplicate UIDs or GIDs in the reserved system tables.
        let uid_set: std::collections::BTreeSet<u32> = p.uid.allowed_system_uids.iter().copied().collect();
        assert_eq!(uid_set.len(), p.uid.allowed_system_uids.len(), "duplicate system uid");
        let gid_set: std::collections::BTreeSet<u32> = p.gid.allowed_system_gids.iter().copied().collect();
        assert_eq!(gid_set.len(), p.gid.allowed_system_gids.len(), "duplicate system gid");
        // Verify /var/db/atrium/fabrica is NOT exposed via global [mount_sources].
        assert!(!p.mount_sources.rw_paths.iter().any(|s| s.contains("fabrica")));
        assert!(!p.mount_sources.rw_patterns.iter().any(|s| s.contains("fabrica")));
        assert!(!p.mount_sources.rw_subtrees.iter().any(|s| s.contains("fabrica")));

        let bj = p.build_jails.as_ref().expect("[build_jails] stanza missing");
        assert_eq!(bj.name_prefix, "system-fabrica-");
        assert_eq!(bj.root_dir, "/var/db/atrium/fabrica");
        assert_eq!((bj.uid, bj.gid), (65058, 65058));
        assert_eq!(bj.devfs_ruleset, 22);
        assert_eq!(bj.syscall_profile, "develop");
        assert_eq!(bj.ro_layer_root, "/var/lib/atrium/layers");
        bj.validate_policy(&p).expect("shipped [build_jails] policy valid");
    }

    #[test]
    fn valid_fabrica_build_jail_passes_and_emits_all_four_rctl_rules() {
        let p = load_shipped();
        let bj = p.build_jails.as_ref().unwrap();
        let mounts = vec![
            BuildMount { source: "/var/db/atrium/fabrica/edit-r1/src", dest: "/build/src", kind: BuildMountKind::RoNullfs, noexec: true, has_owner: false },
            BuildMount { source: "/var/db/atrium/fabrica/edit-r1/vendor", dest: "/build/vendor", kind: BuildMountKind::RoNullfs, noexec: true, has_owner: false },
            BuildMount { source: "/var/lib/atrium/layers/rust@1.91.0", dest: "/atrium/toolchains/rust", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/var/lib/atrium/layers/c-dev@2026.11", dest: "/atrium/toolchains/c-dev", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/lib", dest: "/lib", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/libexec", dest: "/libexec", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/usr/lib", dest: "/usr/lib", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/usr/bin", dest: "/usr/bin", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/bin", dest: "/bin", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/var/db/atrium/fabrica/edit-r1/work", dest: "/build/work", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false },
        ];
        let argv = vec!["cargo".into(), "build".into(), "--offline".into(), "--locked".into()];
        let env = [
            ("PATH", "/atrium/toolchains/rust/bin:/usr/bin:/bin"),
            ("HOME", "/build/work/home"),
            ("TMPDIR", "/build/work/tmp"),
            ("CARGO_HOME", "/build/work/cargo_home"),
            ("CARGO_TARGET_DIR", "/build/work/target"),
            ("CARGO_INCREMENTAL", "0"),
            ("CARGO_NET_OFFLINE", "true"),
            ("SOURCE_DATE_EPOCH", "1796572800"),
            ("TZ", "UTC"),
            ("LC_ALL", "C"),
            ("RUSTFLAGS", "--remap-path-prefix=/build/src=/src -C debuginfo=0"),
        ];
        let req = BuildJailRequest {
            name: "system-fabrica-edit-r1",
            path: "/var/db/atrium/fabrica/edit-r1/root",
            has_class: false,
            children_max: 0,
            devfs_ruleset: 22,
            network_isolated: true,
            allow_mlock: false,
            allow_tessera_keys: false,
            allow_vmm: false,
            has_fuse: false,
            has_devfs_grants: false,
            has_devices: false,
            syscall_profile: Some("develop"),
            rctl_memoryuse_mb: Some(4096),
            rctl_pcpu: Some(400),
            mounts: &mounts,
            exec: Some(BuildExec {
                path: "/atrium/toolchains/rust/bin/cargo",
                argv: &argv,
                env: &env,
                uid: 65058,
                gid: 65058,
                groups: &[],
                cwd: Some("/build/src"),
                has_listen: false,
                ready: false,
            }),
        };
        let rctl = bj.validate_request(&req, &p).expect("valid build jail must pass");
        assert_eq!(rctl, BuildJailRctl {
            memoryuse_mb: 4096,
            pcpu: 400,
            max_procs: 256,
            wallclock_secs: 1800,
        });
        let rules = rctl.rctl_rules(req.name).expect("rctl rules");
        assert_eq!(rules, vec![
            "jail:system-fabrica-edit-r1:memoryuse:sigkill=4096M",
            "jail:system-fabrica-edit-r1:pcpu:deny=400",
            "jail:system-fabrica-edit-r1:maxproc:deny=256",
            "jail:system-fabrica-edit-r1:wallclock:sigkill=1800/process",
        ]);
    }

    #[test]
    fn fabrica_build_jail_fails_closed_on_network_mounts_uid_rctl_and_escalation() {
        let p = load_shipped();
        let bj = p.build_jails.as_ref().unwrap();
        let base_mounts = vec![
            BuildMount { source: "/var/db/atrium/fabrica/r1/src", dest: "/build/src", kind: BuildMountKind::RoNullfs, noexec: true, has_owner: false },
            BuildMount { source: "/var/lib/atrium/layers/rust@1.91.0", dest: "/atrium/toolchains/rust", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false },
            BuildMount { source: "/var/db/atrium/fabrica/r1/work", dest: "/build/work", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false },
        ];
        let argv = vec!["cargo".into(), "build".into()];
        let env = [("PATH", "/atrium/toolchains/rust/bin:/usr/bin:/bin")];
        fn make_req<'a>(
            mounts: &'a [BuildMount<'a>],
            argv: &'a [String],
            env: &'a [(&'a str, &'a str)],
        ) -> BuildJailRequest<'a> {
            BuildJailRequest {
                name: "system-fabrica-r1",
                path: "/var/db/atrium/fabrica/r1/root",
                has_class: false,
                children_max: 0,
                devfs_ruleset: 22,
                network_isolated: true,
                allow_mlock: false,
                allow_tessera_keys: false,
                allow_vmm: false,
                has_fuse: false,
                has_devfs_grants: false,
                has_devices: false,
                syscall_profile: Some("develop"),
                rctl_memoryuse_mb: Some(4096),
                rctl_pcpu: Some(400),
                mounts,
                exec: Some(BuildExec {
                    path: "/atrium/toolchains/rust/bin/cargo",
                    argv,
                    env,
                    uid: 65058,
                    gid: 65058,
                    groups: &[],
                    cwd: Some("/build/src"),
                    has_listen: false,
                    ready: false,
                }),
            }
        }
        // Sanity: baseline valid.
        bj.validate_request(&make_req(&base_mounts, &argv, &env), &p).unwrap();

        // 1. Network egress (anything other than empty vnet=new Isolated) refused.
        let mut r = make_req(&base_mounts, &argv, &env);
        r.network_isolated = false;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.network");

        // 2. Arca / service sockets, /etc/atrium, /var/db/arca, /usr/home, cross-build mounts refused.
        for (bad_mount, why) in [
            (BuildMount { source: "/atrium/sockets", dest: "/atrium/sockets", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "sockets rw"),
            (BuildMount { source: "/atrium/sockets/arca", dest: "/atrium/sockets/arca", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "arca socket ro"),
            (BuildMount { source: "/atrium/sockets/arca", dest: "/atrium/sockets/arca", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "arca socket rw"),
            (BuildMount { source: "/var/db/arca", dest: "/var/db/arca", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "arca db"),
            (BuildMount { source: "/etc/atrium", dest: "/etc/atrium", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "host /etc/atrium"),
            (BuildMount { source: "/etc/master.passwd", dest: "/etc/master.passwd", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "master.passwd"),
            (BuildMount { source: "/usr/home/alice", dest: "/home/alice", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "user home"),
            (BuildMount { source: "/var/db/atrium/fabrica/other/src", dest: "/build/src", kind: BuildMountKind::RoNullfs, noexec: true, has_owner: false }, "other build src"),
            (BuildMount { source: "/var/db/atrium/fabrica/other/work", dest: "/build/work", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "other build work"),
            (BuildMount { source: "/var/db/atrium/fabrica/r1/src", dest: "/build/src", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "src rw"),
            (BuildMount { source: "/var/db/atrium/fabrica/r1/src", dest: "/build/src", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "src without noexec"),
            (BuildMount { source: "/var/db/atrium/fabrica/r1/vendor", dest: "/build/vendor", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "vendor without noexec"),
            (BuildMount { source: "/var/db/atrium/fabrica/r1/work", dest: "/etc", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "work at wrong dest"),
            (BuildMount { source: "tmpfs", dest: "/tmp", kind: BuildMountKind::Tmpfs, noexec: false, has_owner: false }, "tmpfs bypass"),
            (BuildMount { source: "/var/lib/atrium/layers", dest: "/atrium/toolchains", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "whole layers dir"),
            (BuildMount { source: "/var/lib/atrium/layers/rust@1.91.0", dest: "/atrium/toolchains/other", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "wrong layer dest"),
            (BuildMount { source: "/var/lib/atrium/layers/rust@1.91.0/bin", dest: "/atrium/toolchains/rust", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "nested layer path"),
            (BuildMount { source: "/lib", dest: "/usr/lib", kind: BuildMountKind::RoNullfs, noexec: false, has_owner: false }, "relocated base ro mount"),
            (BuildMount { source: "/var/db/atrium/fabrica/r1/work", dest: "../escape", kind: BuildMountKind::RwNullfs, noexec: false, has_owner: false }, "dest traversal"),
        ] {
            let m = vec![bad_mount];
            let req = make_req(&m, &argv, &env);
            assert!(bj.validate_request(&req, &p).is_err(), "must refuse: {why}");
        }

        // 3. Root UID/GID, wrong UID/GID, supplementary groups refused.
        for (uid, gid, groups, want_rule) in [
            (0, 65058, &[][..], "build_jail.exec.uid"),
            (1001, 65058, &[][..], "build_jail.exec.uid"),
            (65058, 0, &[][..], "build_jail.exec.gid"),
            (65058, 1001, &[][..], "build_jail.exec.gid"),
            (65058, 65058, &[0][..], "build_jail.exec.groups"),
        ] {
            let mut r = make_req(&base_mounts, &argv, &env);
            let e = r.exec.as_mut().unwrap();
            e.uid = uid;
            e.gid = gid;
            e.groups = groups;
            assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, want_rule);
        }

        // 4. Missing or out-of-range rctl limits refused.
        for (mem, cpu, want_rule) in [
            (None, None, "build_jail.rctl.missing"),
            (None, Some(400), "build_jail.rctl.memoryuse"),
            (Some(4096), None, "build_jail.rctl.pcpu"),
            (Some(32), Some(400), "build_jail.rctl.memoryuse"),
            (Some(65537), Some(400), "build_jail.rctl.memoryuse"),
            (Some(4096), Some(0), "build_jail.rctl.pcpu"),
            (Some(4096), Some(1601), "build_jail.rctl.pcpu"),
        ] {
            let mut r = make_req(&base_mounts, &argv, &env);
            r.rctl_memoryuse_mb = mem;
            r.rctl_pcpu = cpu;
            assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, want_rule);
        }

        // 5. Wrong devfs, syscall_profile, root path, children_max, mlock, tessera_keys, devices, class.
        let mut r = make_req(&base_mounts, &argv, &env); r.devfs_ruleset = 0;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.devfs_ruleset");
        let mut r = make_req(&base_mounts, &argv, &env); r.devfs_ruleset = 23;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.devfs_ruleset");
        let mut r = make_req(&base_mounts, &argv, &env); r.syscall_profile = None;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.syscall_profile");
        let mut r = make_req(&base_mounts, &argv, &env); r.syscall_profile = Some("app");
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.syscall_profile");
        let mut r = make_req(&base_mounts, &argv, &env); r.path = "/var/db/atrium/fabrica/r1";
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.path");
        let mut r = make_req(&base_mounts, &argv, &env); r.path = "/var/lib/atrium/jails/system-fabrica-r1";
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.path");
        let mut r = make_req(&base_mounts, &argv, &env); r.children_max = 1;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.children_max");
        let mut r = make_req(&base_mounts, &argv, &env); r.allow_mlock = true;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.mlock");
        let mut r = make_req(&base_mounts, &argv, &env); r.allow_tessera_keys = true;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.tessera_keys");
        let mut r = make_req(&base_mounts, &argv, &env); r.allow_vmm = true;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.vmm");
        let mut r = make_req(&base_mounts, &argv, &env); r.has_fuse = true;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.devices");
        let mut r = make_req(&base_mounts, &argv, &env); r.has_class = true;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.class");

        // 6. Exec path, argv, cwd, and forbidden env keys refused.
        let mut r = make_req(&base_mounts, &argv, &env); r.exec = None;
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.exec.missing");
        let mut r = make_req(&base_mounts, &argv, &env); r.exec.as_mut().unwrap().path = "/build/src/evil";
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.exec.path");
        let mut r = make_req(&base_mounts, &argv, &env); r.exec.as_mut().unwrap().path = "/atrium/toolchains/../bin/sh";
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.exec.path");
        let mut r = make_req(&base_mounts, &argv, &env); r.exec.as_mut().unwrap().cwd = Some("/etc/atrium");
        assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.exec.cwd");
        for bad_key in ["ARCA_TOKEN", "SSH_AUTH_SOCK", "LD_PRELOAD", "RUSTC_WRAPPER", "AWS_SECRET_ACCESS_KEY"] {
            let bad_env = [(bad_key, "x")];
            let mut r = make_req(&base_mounts, &argv, &env);
            r.exec.as_mut().unwrap().env = &bad_env;
            assert_eq!(bj.validate_request(&r, &p).unwrap_err().rule, "build_jail.exec.env", "{bad_key}");
        }

        // 7. claims_build_jail traps non-build-jail names touching _fabrica uid/gid or fabrica paths.
        assert!(p.claims_build_jail("system-fabrica-r1", "/x", None, None, &[]));
        assert!(p.claims_build_jail("atrium-evil", "/var/db/atrium/fabrica/r1/root", None, None, &[]));
        assert!(p.claims_build_jail("atrium-evil", "/var/lib/atrium/jails/x", Some(65058), Some(1001), &[]));
        assert!(p.claims_build_jail("atrium-evil", "/var/lib/atrium/jails/x", Some(1001), Some(65058), &[]));
        assert!(p.claims_build_jail("atrium-evil", "/var/lib/atrium/jails/x", Some(1001), Some(1001), &["/var/db/atrium/fabrica/r1/work"]));
        assert!(!p.claims_build_jail("atrium-frescod", "/var/lib/atrium/jails/atrium-frescod", Some(65010), Some(65010), &["/usr/local/lib"]));
    }

    #[test]
    fn misconfigured_build_jails_policy_fails_closed() {
        let mut p = load_shipped();
        let base = p.build_jails.clone().unwrap();

        let mut bad = base.clone(); bad.uid = 0;
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.uid");

        let mut bad = base.clone(); bad.gid = 0;
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.gid");

        let mut bad = base.clone(); bad.devfs_ruleset = 23; // pinned to frescod
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.devfs_ruleset");

        let mut bad = base.clone(); bad.ro_paths.push("/etc/atrium".into());
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.ro_paths");

        let mut bad = base.clone(); bad.ro_paths.push("/atrium/sockets".into());
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.ro_paths");

        let mut bad = base.clone(); bad.allowed_env_keys.push("ARCA_TOKEN".into());
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.allowed_env_keys");

        let mut bad = base.clone(); bad.max_procs = 0;
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.max_procs");

        let mut bad = base.clone(); bad.wallclock_secs = 0;
        assert_eq!(bad.validate_policy(&p).unwrap_err().rule, "build_jail.policy.wallclock_secs");

        // Removing 65058 from allowed_system_uids also fails policy validation.
        p.uid.allowed_system_uids.retain(|&u| u != 65058);
        assert_eq!(base.validate_policy(&p).unwrap_err().rule, "build_jail.policy.uid");
    }

    #[test]
    fn gpu_grant_check_rejects_non_hex_and_non_utf8_without_panicking() {
        let d = drivers(r#"
            [attested.atrium-gpu-amd]
            status = "production"
            isolation_test_passed = true
            isolation_test_commit = "4c9f6b2c"

            [attested.bad-commit]
            status = "production"
            isolation_test_passed = true
            isolation_test_commit = "4c9f6b2\u00e9"
        "#);
        // Must not panic on multi-byte UTF-8 at byte boundary 7/8, and must refuse.
        assert!(matches!(
            d.grant_check("atrium-gpu-amd", "4c9f6b2\u{00e9}"),
            Err(GpuGrantRefusal::StaleAttestation { .. })
        ));
        assert!(matches!(
            d.grant_check("atrium-gpu-amd", "4c9f6b2c-evil"),
            Err(GpuGrantRefusal::StaleAttestation { .. })
        ));
        assert!(matches!(
            d.grant_check("atrium-gpu-amd", "4c9f6b2c-dirty-2"),
            Err(GpuGrantRefusal::StaleAttestation { .. })
        ));
        assert_eq!(
            d.grant_check("bad-commit", "4c9f6b2c"),
            Err(GpuGrantRefusal::NoAttestedCommit)
        );
    }

    #[test]
    fn pinned_ruleset_rejects_root_prefixes_empty_names_and_empty_grants() {
        let root_fuse = PinnedRuleset {
            id: 31,
            jail_name: "atrium-capsa-".into(),
            exec_path: "/usr/local/bin/atrium-capsa-fuse".into(),
            uid: 65031,
            name_prefix: true,
            fuse_devices: vec!["da#".into()],
            fuse_mount_prefix: Some("/".into()),
            ..Default::default()
        };
        assert!(!root_fuse.allows_fuse("da0", "/etc"));

        let dirty_fuse = PinnedRuleset {
            fuse_mount_prefix: Some("/media/../etc".into()),
            ..root_fuse.clone()
        };
        assert!(!dirty_fuse.allows_fuse("da0", "/media/../etc/passwd"));

        let root_exec = PinnedRuleset {
            id: 33,
            jail_name: "atrium-driver-".into(),
            exec_path: "/".into(),
            exec_dir: true,
            uid: 61000,
            uid_last: Some(61499),
            name_prefix: true,
            ..Default::default()
        };
        assert!(!root_exec.allows_exec("/etc/passwd"));

        let empty_prefix = PinnedRuleset {
            jail_name: String::new(),
            name_prefix: true,
            ..Default::default()
        };
        assert!(!empty_prefix.matches_name("anything"));
        assert!(!root_fuse.matches_name("atrium-capsa-../etc"));
        assert!(!grant_matches("", ""));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn bounded_ascii_str<const N: usize>(bytes: &mut [u8; N]) -> &str {
        let len: usize = kani::any();
        kani::assume(len <= N);
        for b in bytes.iter_mut() {
            kani::assume(*b < 0x80);
        }
        // SAFETY: every byte in `bytes` was constrained to `< 0x80` (ASCII),
        // and `len <= N`, so `&bytes[..len]` is valid UTF-8.
        unsafe { std::str::from_utf8_unchecked(&bytes[..len]) }
    }

    #[kani::proof]
    fn verify_pinned_ruleset_uid_bounds() {
        let pin_uid: u32 = kani::any();
        let uid_last: Option<u32> = kani::any();
        let req_uid: u32 = kani::any();
        let pin = PinnedRuleset {
            uid: pin_uid,
            uid_last,
            ..Default::default()
        };
        let allowed = pin.allows_uid(req_uid);
        match uid_last {
            Some(last) => {
                if last < pin_uid {
                    assert!(!allowed);
                } else {
                    assert_eq!(allowed, req_uid >= pin_uid && req_uid <= last);
                }
            }
            None => assert_eq!(allowed, req_uid == pin_uid),
        }
        if pin_uid > 0 {
            assert!(!pin.allows_uid(0));
        }
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn verify_pinned_ruleset_name_matching_fail_closed() {
        let mut buf: [u8; 16] = kani::any();
        let name = bounded_ascii_str(&mut buf);
        let name_prefix: bool = kani::any();
        let use_empty: bool = kani::any();
        let jail_name = if use_empty { "" } else { "atrium-cap-" };
        let pin = PinnedRuleset {
            jail_name: jail_name.to_string(),
            name_prefix,
            ..Default::default()
        };
        let ok = pin.matches_name(name);
        if use_empty || name.is_empty() {
            assert!(!ok);
        }
        if ok {
            assert!(is_safe_build_jail_name(name));
            if name_prefix {
                assert!(name.len() > jail_name.len());
                assert!(name.starts_with(jail_name));
            } else {
                assert_eq!(name, jail_name);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_pinned_ruleset_exec_exact_fail_closed() {
        let mut buf: [u8; 7] = kani::any();
        let path = bounded_ascii_str(&mut buf);
        let pin = PinnedRuleset {
            exec_path: "/bin/s".to_string(),
            exec_dir: false,
            ..Default::default()
        };
        assert_eq!(pin.allows_exec(path), path == "/bin/s");
        let empty_pin = PinnedRuleset { exec_path: String::new(), exec_dir: false, ..Default::default() };
        assert!(!empty_pin.allows_exec(""));
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_pinned_ruleset_exec_dir_fail_closed() {
        let mut buf: [u8; 8] = kani::any();
        let path = bounded_ascii_str(&mut buf);
        let pin = PinnedRuleset {
            exec_path: "/d/".to_string(),
            exec_dir: true,
            ..Default::default()
        };
        if pin.allows_exec(path) {
            assert!(!path.as_bytes().contains(&0));
            assert!(path.starts_with("/d/"));
            let rest = &path.as_bytes()["/d/".len()..];
            let slash = rest.iter().position(|&b| b == b'/').unwrap();
            let pkg = &rest[..slash];
            let file = &rest[slash + 1..];
            assert!(!pkg.is_empty() && pkg[0] != b'.');
            assert!(!file.is_empty() && file[0] != b'.' && !file.contains(&b'/'));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_pinned_ruleset_fuse_fail_closed() {
        let mut mnt_buf: [u8; 6] = kani::any();
        let mnt = bounded_ascii_str(&mut mnt_buf);
        let pin = PinnedRuleset {
            fuse_devices: vec!["da#".to_string()],
            fuse_mount_prefix: Some("/m".to_string()),
            ..Default::default()
        };
        if pin.allows_fuse("da0", mnt) {
            assert!(mnt.starts_with("/m/"));
            let leaf = &mnt.as_bytes()["/m/".len()..];
            assert!(!leaf.is_empty() && leaf[0] != b'.' && !leaf.contains(&b'/'));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_pinned_ruleset_misconfigured_prefixes_fail_closed() {
        let root_exec = PinnedRuleset { exec_path: "/".into(), exec_dir: true, ..Default::default() };
        assert!(!root_exec.allows_exec("/a/b"));

        let none_fuse = PinnedRuleset { fuse_mount_prefix: None, ..Default::default() };
        assert!(!none_fuse.allows_fuse("da0", "/m/x"));

        let root_fuse = PinnedRuleset { fuse_mount_prefix: Some("/".into()), ..Default::default() };
        assert!(!root_fuse.allows_fuse("da0", "/etc"));

        let dirty_fuse = PinnedRuleset { fuse_mount_prefix: Some("/m/../e".into()), ..Default::default() };
        assert!(!dirty_fuse.allows_fuse("da0", "/m/../e/x"));
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_grant_matches_bounds() {
        let mut n_buf: [u8; 9] = kani::any();
        let node = bounded_ascii_str(&mut n_buf);
        assert!(!grant_matches("", node));
        if grant_matches("u2f/#", node) {
            assert!(node.starts_with("u2f/"));
            let suffix = &node["u2f/".len()..];
            assert!(!suffix.is_empty() && suffix.len() <= 4);
            assert!(suffix.bytes().all(|b| b.is_ascii_digit()));
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn verify_gpu_grant_check_fail_closed() {
        let mut live_buf: [u8; 8] = kani::any();
        let live = bounded_ascii_str(&mut live_buf);
        let passed: bool = kani::any();
        let st_idx: u8 = kani::any();
        kani::assume(st_idx < 3);
        let status = match st_idx {
            0 => GpuDriverStatus::Production,
            1 => GpuDriverStatus::Experimental,
            _ => GpuDriverStatus::Broken,
        };
        let att = if kani::any() { "4c9f6b2c" } else { "00000000" };
        let verdict = GpuDrivers::check_attestation_fields(&status, passed, att, live);
        if verdict == GpuAttestationVerdict::Ok {
            assert!(passed);
            assert_eq!(st_idx, 0);
            assert_eq!(att, "4c9f6b2c");
            let l_t = live.trim_ascii();
            assert!(l_t.len() >= 7);
            assert!(l_t.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(!l_t.as_bytes().ends_with(b"-dirty"));
        }
        // Explicit multi-byte UTF-8 boundary check: must not panic and must fail closed.
        assert_ne!(
            GpuDrivers::check_attestation_fields(&status, passed, att, "4c9f6b2\u{00e9}"),
            GpuAttestationVerdict::Ok
        );
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_clean_abs_path_fail_closed() {
        let mut buf: [u8; 6] = kani::any();
        let s = bounded_ascii_str(&mut buf);

        if is_clean_abs_path(s) {
            let b = s.as_bytes();
            assert!(b.len() >= 2 && b[0] == b'/' && b[b.len() - 1] != b'/');
            assert!(!b.contains(&0));
            assert!(has_clean_segments(&b[1..]));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_normalize_rel_dest_fail_closed() {
        let mut buf: [u8; 6] = kani::any();
        let s = bounded_ascii_str(&mut buf);

        if let Some(rel) = normalize_rel_dest(s) {
            let b = rel.as_bytes();
            assert!(!b.is_empty() && b[0] != b'/' && b[b.len() - 1] != b'/');
            assert!(has_clean_segments(b));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_layer_ref_fail_closed() {
        let mut buf: [u8; 6] = kani::any();
        let s = bounded_ascii_str(&mut buf);

        if let Some((name, ver)) = parse_layer_ref(s) {
            assert!(!name.is_empty() && !ver.is_empty());
            assert!(!s.as_bytes().contains(&b'/') && !s.as_bytes().contains(&0));
        }
    }

    #[kani::proof]
    #[kani::unwind(20)]
    fn verify_forbidden_filters_fail_closed() {
        let path_idx: u8 = kani::any();
        kani::assume(path_idx < 5);
        let p = match path_idx {
            0 => "/etc",
            1 => "/etc/atrium",
            2 => "/atrium/sockets",
            3 => "/var/db/arca",
            _ => "/usr/local/etc/x",
        };
        assert!(is_forbidden_build_ro_path(p));

        let key_idx: u8 = kani::any();
        kani::assume(key_idx < 4);
        let k = match key_idx {
            0 => "ARCA_TOKEN",
            1 => "LD_PRELOAD",
            2 => "RUSTC_WRAPPER",
            _ => "AWS_SECRET_ACCESS_KEY",
        };
        assert!(is_forbidden_build_env_key(k));
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn verify_sysfil_mode_and_token_invariants() {
        let mode: i32 = kani::any();
        let class_mode: Option<i32> = kani::any();
        let mut tok_buf: [u8; 5] = kani::any();
        let tok = bounded_ascii_str(&mut tok_buf);

        let res = resolve_sysfil_mode(mode, class_mode);
        if !(1..=3).contains(&mode) || class_mode.is_some_and(|cm| !(1..=3).contains(&cm)) {
            assert!(res.is_err());
        }
        if let Ok(resolved) = res {
            assert!((1..=3).contains(&resolved));
            assert!(resolved >= mode);
        }
        if valid_sysfil_token(tok) {
            assert!(!tok.trim_ascii().is_empty());
            assert!(!tok.contains(','));
            assert!(!tok.contains('\0'));
        }
    }

    #[kani::proof]
    #[kani::unwind(40)]
    fn verify_build_jail_claims_and_rctl_bounds() {
        let policy = Policy {
            schema_version: SCHEMA_VERSION,
            mount_sources: MountSources {
                ro_paths: vec![],
                rw_paths: vec![],
                rw_patterns: vec![],
                rw_subtrees: vec![],
                rw_owned_patterns: vec![],
                ro_subtrees: vec![],
                ro_patterns: vec![],
                own_door_dirs: vec![],
                max_tmpfs_mb: 256,
            },
            devfs_rulesets: DevfsRulesets {
                allowed: vec![],
                allowed_ids: vec![22],
                pinned: vec![],
            },
            exec_paths: ExecPaths {
                allowed_prefixes: vec![],
                instance_root_dir: None,
            },
            env: EnvAllow {
                allowed_keys: vec![],
                allowed_prefixes: vec![],
            },
            uid: UidPolicy {
                min_user_uid: 1000,
                max_user_uid: 60000,
                allowed_system_uids: vec![65058],
            },
            gid: GidPolicy {
                allowed_system_gids: vec![65058],
            },
            children_max: ChildrenMax { max: 64 },
            network: NetworkPolicy {
                allow_disable: true,
                allow_host: false,
                allowed_addrs_on_lo0: vec![],
                allow_inherit_jails: vec![],
            },
            gpu_drivers: GpuDrivers { attested: BTreeMap::new() },
            services: BTreeMap::new(),
            apps: AppsPolicy {
                allowed_exec_root: "/apps".into(),
                default_devfs_ruleset: "atrium-app".into(),
                max_simultaneous_per_user: 4,
                sockets_dir: String::new(),
                sockets: vec![],
                class_roots: vec![],
                class_ro_subtrees: vec![],
                class_rw_subtrees: vec![],
                files_writers: vec![],
                recovery_writers: vec![],
                workspace_writers: vec![],
            },
            resource_control: ResourceControl::default(),
            mlock: MlockPolicy::default(),
            tessera_keys: TesseraKeysPolicy::default(),
            tessera_backup: TesseraKeysPolicy::default(),
            arca_setup: TesseraKeysPolicy::default(),
            vmm: VmmPolicy::default(),
            couriers: None,
            share_servers: None,
            stick_servers: None,
            print_workers: None,
            crypta_engines: None,
            fenestra_sessions: None,
            fenestra_daemon: None,
            build_jails: Some(BuildJailPolicy {
                name_prefix: "system-fabrica-".into(),
                root_dir: "/var/db/atrium/fabrica".into(),
                uid: 65058,
                gid: 65058,
                devfs_ruleset: 22,
                syscall_profile: "develop".into(),
                ro_layer_root: "/var/lib/atrium/layers".into(),
                ro_paths: vec![],
                exec_prefixes: vec![],
                allowed_env_keys: vec![],
                max_memoryuse_mb: 4096,
                max_pcpu: 400,
                max_procs: 256,
                wallclock_secs: 1800,
            }),
            sysfil: SysfilPolicy::default(),
            sysfil_class_modes: BTreeMap::new(),
            sysfil_class_limits: BTreeMap::new(),
        };

        let bj = policy.build_jails.as_ref().unwrap();
        let uid: Option<u32> = kani::any();
        let gid: Option<u32> = kani::any();
        let name_fab: bool = kani::any();
        let name = if name_fab { "system-fabrica-r1" } else { "atrium-app-1" };
        let path_fab: bool = kani::any();
        let path = if path_fab { "/var/db/atrium/fabrica/r1/root" } else { "/var/lib/atrium/jails/x" };
        let claimed = policy.claims_build_jail(name, path, uid, gid, &[]);
        assert_eq!(claimed, name_fab || path_fab || uid == Some(65058) || gid == Some(65058));

        let rctl_memoryuse_mb: Option<u64> = kani::any();
        let rctl_pcpu: Option<u32> = kani::any();
        let res = bj.validate_rctl_bounds(rctl_memoryuse_mb, rctl_pcpu);
        let expect_ok = rctl_memoryuse_mb.is_some_and(|m| (BUILD_JAIL_MIN_MEMORY_MB..=4096).contains(&m))
            && rctl_pcpu.is_some_and(|c| (1..=400).contains(&c));
        assert_eq!(res.is_ok(), expect_ok);
    }
}
