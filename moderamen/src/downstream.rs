//! Downstream lease fan-out & authoritative identity clients (`docs/spec/game-mode.md` §§2.1–2.3, 5, 8, 9).
//!
//! `moderamend` maintains persistent Unix-domain connections to each downstream
//! actuator (`frescod`, `portcullisd`/`jaild`, `memfed`, `praecod`, `choragusd`)
//! while a `FocusLease` is active, refreshing `5–10 s` TTLs every `~2.5 s` and
//! closing connections cleanly on lease release. If `moderamend` crashes
//! (`SIGKILL`), the kernel closes those fds and delivers immediate `EOF`; if
//! `moderamend` hangs (`SIGSTOP`), every downstream daemon expires its TTL
//! independently within `<= 10 s`.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aqueduct::classes::CLASS_NOTIFY;
use aqueduct::envelope::flag;
use aqueduct::Connection as AqConn;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::identity::{IdentityProvider, JailInstanceInfo, SystemSnapshot};
use crate::proto::{read_frame, write_frame, valid_jail_name, valid_owner, FocusLease, JailRef};

/// Default socket path for `frescod`'s Game Mode control endpoint.
pub const DEFAULT_FRESCOD_GAMEMODE_SOCK: &str =
    "/var/run/atrium/fresco-gamemode/fresco-gamemode.sock";

/// Default socket path for `memfed`'s Game Mode control endpoint.
pub const DEFAULT_MEMFED_SOCK: &str = "/var/run/atrium/memfed/memfed-ctl.sock";

/// Default socket path for `choragusd`'s Game Mode control endpoint.
pub const DEFAULT_CHORAGUS_GAMEMODE_SOCK: &str =
    "/atrium/sockets/audio-gamemode/audio-gamemode.sock";

/// Default Praeco opcode for Game Mode lease hold (`praeco::proto::op::GAME_MODE_LEASE`).
pub const PRAECO_OP_GAME_MODE_LEASE: u16 = 0x20;

/// Default Praeco opcode for Game Mode lease release (`praeco::proto::op::GAME_MODE_RELEASE`).
pub const PRAECO_OP_GAME_MODE_RELEASE: u16 = 0x21;

/// Praeco `status::OK`.
const PRAECO_STATUS_OK: u8 = 0;

/// Maximum newline-delimited JSON response size accepted from `portcullisd` (64 KiB).
pub const MAX_PORTCULLIS_LINE_BYTES: usize = 64 * 1024;

/// Default timeout for downstream control socket connects and replies.
const IO_TIMEOUT: Duration = Duration::from_millis(250);

/// Conservative non-zero Tier U2 storage I/O caps while Game Mode is active
/// (work-conserving progress floor; `jaild` takes `min(manifest, cap)`).
const TIER_U2_READ_BPS: u64 = 25 * 1024 * 1024;
const TIER_U2_WRITE_BPS: u64 = 10 * 1024 * 1024;
const TIER_U2_READ_IOPS: u64 = 200;
const TIER_U2_WRITE_IOPS: u64 = 100;

/// Conservative non-zero Tier U2 soft bulk network cap (10 Mbps) via `dummynet(4)`.
const TIER_U2_BULK_KBPS: u32 = 10_000;

/// Best-effort initial background VRAM eviction target on lease acquisition (256 MiB).
pub const DEFAULT_VRAM_EVICT_TARGET_BYTES: u64 = 256 * 1024 * 1024;

/// `memfed` water-fill weight overrides per tier.
const TIER_U0_MEM_WEIGHT: f64 = 10.0;
const TIER_U0_MEM_FLOOR_MB: u64 = 512;
const TIER_U1_MEM_WEIGHT: f64 = 4.0;
const TIER_U1_MEM_FLOOR_MB: u64 = 128;
const TIER_U2_MEM_WEIGHT: f64 = 0.25;
const TIER_U2_MEM_FLOOR_MB: u64 = 32;

/// Trait implemented by downstream lease sinks (`frescod`, `portcullisd`/`jaild`,
/// `memfed`, `praecod`, `choragusd`, and test mocks).
pub trait DownstreamSink {
    /// Apply a newly acquired or updated `FocusLease`.
    fn apply(&mut self, lease: &FocusLease);

    /// Refresh TTLs on an already-active `FocusLease`.
    fn refresh(&mut self, lease: &FocusLease);

    /// Explicitly revoke/revert overrides for `lease` and tear down live connections.
    fn revoke(&mut self, lease: &FocusLease);
}

// ── Bounded newline-JSON helper for `portcullis-ipc` ─────────────────────────

fn write_json_line<T: Serialize>(stream: &mut UnixStream, msg: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    if bytes.len() >= MAX_PORTCULLIS_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outbound portcullis request exceeds line limit",
        ));
    }
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()
}

fn read_json_line<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "portcullisd closed connection",
                ));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= MAX_PORTCULLIS_LINE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "portcullisd response exceeds line limit",
                    ));
                }
                buf.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    serde_json::from_slice::<T>(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("portcullis json: {e}")))
}

fn connect_portcullis(path: &Path) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(path)?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    write_json_line(&mut stream, &PortcullisReq::Hello { version: 1 })?;
    let resp: PortcullisResp = read_json_line(&mut stream)?;
    match resp {
        PortcullisResp::Hello { .. } => Ok(stream),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected portcullis handshake: {other:?}"),
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum PortcullisReq {
    Hello { version: u32 },
    InstanceSnapshot,
    GovernGameModeRctl {
        jail_name: String,
        jail_gen: u64,
        ttl_ms: u64,
        memoryuse_mb: Option<u64>,
        pcpu: Option<u32>,
        readbps: Option<u64>,
        writebps: Option<u64>,
        readiops: Option<u64>,
        writeiops: Option<u64>,
    },
    GovernClearGameModeRctl {
        jail_name: String,
        jail_gen: u64,
    },
    GovernGameModeNetQos {
        jail_name: String,
        jail_gen: u64,
        tier: NetQosTier,
        bw_kbps: Option<u32>,
        ttl_ms: u64,
    },
    GovernClearGameModeNetQos {
        jail_name: String,
        jail_gen: u64,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NetQosTier {
    Priority,
    BulkCap,
}

#[derive(Debug, Clone, Deserialize)]
struct PortcullisWorkerRef {
    jail_name: String,
    jail_gen: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct PortcullisSnapshotEntry {
    uid: u32,
    owner: String,
    #[allow(dead_code)]
    app_id: String,
    #[serde(default)]
    persona: Option<String>,
    jail_name: String,
    jail_gen: u64,
    #[serde(default)]
    worker_jails: Vec<PortcullisWorkerRef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PortcullisResp {
    Hello {
        #[allow(dead_code)]
        version: u32,
    },
    Ok,
    Error {
        message: String,
    },
    InstanceSnapshot {
        #[serde(default)]
        instances: Vec<PortcullisSnapshotEntry>,
        #[serde(default)]
        build_jails: Vec<PortcullisWorkerRef>,
    },
    #[serde(other)]
    Other,
}

// ── 1. frescod (`KEEP_SCREEN_ON` + GPU priority + VRAM eviction) ────────────

/// Wire requests sent to `frescod` on `fresco-gamemode.sock` (aligned with
/// `frescod/src/game_mode.rs:132-145`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FrescodRequest {
    KeepScreenOn {
        lease_id: u64,
        ttl_ms: u64,
    },
    ReleaseKeepScreenOn {
        lease_id: u64,
    },
    QueryActivity,
    SetGpuPriority {
        lease_id: u64,
        u0_uid: u32,
        u1_uids: Vec<u32>,
        worker_uids: Vec<u32>,
        ttl_ms: u64,
    },
    ClearGpuPriority {
        lease_id: u64,
    },
    EvictBackgroundVram {
        max_priority: u32,
        target_bytes: u64,
    },
}

/// Read-only per-window activity entry in `FrescodReply::Activity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrescodWindowActivity {
    pub uid: u32,
    pub window_id: u32,
    pub f6_active: bool,
    pub slot_fps: u32,
    pub high_cadence: bool,
}

/// Wire replies from `frescod` on `fresco-gamemode.sock` (aligned with
/// `frescod/src/game_mode.rs:160-167`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrescodReply {
    LeaseOk {
        lease_id: u64,
        expires_in_ms: u64,
    },
    Released {
        lease_id: u64,
    },
    Activity {
        entries: Vec<FrescodWindowActivity>,
    },
    GpuPriorityOk {
        lease_id: u64,
        expires_in_ms: u64,
        updated_queues: u32,
    },
    VramEvicted {
        freed_bytes: u64,
        evicted_bos: u32,
        suspended_queues: u32,
    },
    Denied {
        reason: String,
    },
}

/// Persistent client for `frescod`'s Game Mode control socket (`fresco-gamemode.sock`).
///
/// Closing the connection (`EOF`) or letting `ttl_ms` expire immediately reverts
/// idle-blanking inhibition and GPU priority overrides inside `frescod`.
pub struct FrescodClient {
    sock_path: PathBuf,
    conn: Option<UnixStream>,
}

impl FrescodClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
        }
    }

    fn ensure_conn(&mut self) -> io::Result<&mut UnixStream> {
        if self.conn.is_none() {
            let stream = UnixStream::connect(&self.sock_path)?;
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            self.conn = Some(stream);
        }
        self.conn
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "frescod socket closed"))
    }

    fn send_keep_screen_on(&mut self, lease_id: u64, ttl_ms: u64) -> io::Result<()> {
        let req = FrescodRequest::KeepScreenOn { lease_id, ttl_ms };
        let res = (|| -> io::Result<()> {
            let stream = self.ensure_conn()?;
            write_frame(stream, &req)?;
            match read_frame::<FrescodReply, _>(stream)? {
                Some(FrescodReply::LeaseOk { .. }) => Ok(()),
                Some(FrescodReply::Denied { reason }) => {
                    Err(io::Error::other(format!("frescod denied: {reason}")))
                }
                Some(other) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected frescod reply: {other:?}"),
                )),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frescod closed connection",
                )),
            }
        })();
        if res.is_err() {
            self.conn = None;
        }
        res
    }

    fn send_gpu_priority(&mut self, lease: &FocusLease) -> io::Result<()> {
        let req = FrescodRequest::SetGpuPriority {
            lease_id: lease.lease_id,
            u0_uid: lease.focused_uid,
            u1_uids: lease.companion_uids.clone(),
            worker_uids: lease.worker_uids.clone(),
            ttl_ms: lease.ttl_ms,
        };
        let res = (|| -> io::Result<()> {
            let stream = self.ensure_conn()?;
            write_frame(stream, &req)?;
            match read_frame::<FrescodReply, _>(stream)? {
                Some(FrescodReply::GpuPriorityOk { .. }) => Ok(()),
                Some(FrescodReply::Denied { reason }) => {
                    Err(io::Error::other(format!("frescod gpu priority denied: {reason}")))
                }
                Some(other) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected frescod gpu priority reply: {other:?}"),
                )),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frescod closed connection",
                )),
            }
        })();
        if res.is_err() {
            self.conn = None;
        }
        res
    }

    fn send_evict_background_vram(&mut self, target_bytes: u64) {
        let req = FrescodRequest::EvictBackgroundVram {
            max_priority: 0, // GPU_PRIO_LOW only (Tier U2)
            target_bytes,
        };
        let res = (|| -> io::Result<()> {
            let stream = self.ensure_conn()?;
            write_frame(stream, &req)?;
            match read_frame::<FrescodReply, _>(stream)? {
                Some(FrescodReply::VramEvicted { .. }) | Some(FrescodReply::Denied { .. }) => Ok(()),
                Some(_) => Ok(()),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frescod closed connection",
                )),
            }
        })();
        if res.is_err() {
            self.conn = None;
        }
    }

    fn send_release(&mut self, lease_id: u64) {
        if let Some(mut stream) = self.conn.take() {
            let _ = write_frame(&mut stream, &FrescodRequest::ClearGpuPriority { lease_id });
            let _ = read_frame::<FrescodReply, _>(&mut stream);
            let _ = write_frame(&mut stream, &FrescodRequest::ReleaseKeepScreenOn { lease_id });
            let _ = read_frame::<FrescodReply, _>(&mut stream);
        }
    }
}

impl DownstreamSink for FrescodClient {
    fn apply(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_keep_screen_on(lease.lease_id, lease.ttl_ms) {
            eprintln!(
                "moderamend: frescod apply keep_screen_on lease {} skipped: {e}",
                lease.lease_id
            );
            return;
        }
        if let Err(e) = self.send_gpu_priority(lease) {
            eprintln!(
                "moderamend: frescod apply gpu_priority lease {} skipped: {e}",
                lease.lease_id
            );
        } else {
            self.send_evict_background_vram(DEFAULT_VRAM_EVICT_TARGET_BYTES);
        }
    }

    fn refresh(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_keep_screen_on(lease.lease_id, lease.ttl_ms) {
            eprintln!(
                "moderamend: frescod refresh keep_screen_on lease {} skipped: {e}",
                lease.lease_id
            );
            return;
        }
        if let Err(e) = self.send_gpu_priority(lease) {
            eprintln!(
                "moderamend: frescod refresh gpu_priority lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn revoke(&mut self, lease: &FocusLease) {
        self.send_release(lease.lease_id);
    }
}

// ── 2. portcullisd -> jaild (transient `rctl` + `dummynet(4)` overrides) ─────

/// Persistent client for `portcullisd`'s forwarded Game Mode `rctl` and
/// `dummynet(4)` lease endpoints.
///
/// Holding this `UnixStream` open binds the downstream `jaild` stream lifetime
/// directly to `moderamend`'s process lifetime (`EOF` on crash reverts all).
pub struct PortcullisLeaseClient {
    sock_path: PathBuf,
    conn: Option<UnixStream>,
    active_rctl: Vec<JailRef>,
    active_net_qos: Vec<JailRef>,
}

impl PortcullisLeaseClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
            active_rctl: Vec::new(),
            active_net_qos: Vec::new(),
        }
    }

    fn ensure_conn(&mut self) -> io::Result<&mut UnixStream> {
        if self.conn.is_none() {
            self.conn = Some(connect_portcullis(&self.sock_path)?);
        }
        self.conn.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "portcullisd socket closed")
        })
    }

    fn send_req(&mut self, req: &PortcullisReq) -> io::Result<()> {
        let stream = match self.ensure_conn() {
            Ok(s) => s,
            Err(e) => {
                self.conn = None;
                return Err(e);
            }
        };
        if let Err(e) = write_json_line(stream, req) {
            self.conn = None;
            return Err(e);
        }
        match read_json_line::<PortcullisResp>(stream) {
            Ok(PortcullisResp::Ok) => Ok(()),
            // Keep the persistent socket open on structured policy/validation errors
            // (e.g. network.qos_no_routed_net on an isolated build jail) so other jails'
            // active rctl/dummynet leases are not torn down by a spurious EOF.
            Ok(PortcullisResp::Error { message }) => Err(io::Error::other(message)),
            Ok(other) => {
                self.conn = None;
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected portcullis reply: {other:?}"),
                ))
            }
            Err(e) => {
                self.conn = None;
                Err(e)
            }
        }
    }

    fn apply_or_refresh(&mut self, lease: &FocusLease) {
        let net_ttl = lease.ttl_ms.clamp(1_000, 5_000);
        let rctl_ttl = lease.ttl_ms.clamp(5_000, 10_000);
        let mut next_net = Vec::new();
        let mut next_rctl = Vec::new();

        // Tier U0: game jail + its workers get priority dummynet queueing when net shaping enabled.
        if lease.background_net_shaping {
            for j in std::iter::once(&lease.game_jail).chain(lease.worker_jails.iter()) {
                let req = PortcullisReq::GovernGameModeNetQos {
                    jail_name: j.0.clone(),
                    jail_gen: j.1,
                    tier: NetQosTier::Priority,
                    bw_kbps: None,
                    ttl_ms: net_ttl,
                };
                if self.send_req(&req).is_ok() {
                    next_net.push(j.clone());
                }
            }
        }

        // Tier U2: unfocused user jails & batch workers get bounded I/O + soft bulk net cap
        // subject to Curia user toggles (`background_io_shaping`, `background_net_shaping`).
        for j in &lease.background_jails {
            if lease.background_io_shaping {
                let rctl_req = PortcullisReq::GovernGameModeRctl {
                    jail_name: j.0.clone(),
                    jail_gen: j.1,
                    ttl_ms: rctl_ttl,
                    memoryuse_mb: None,
                    pcpu: None,
                    readbps: Some(TIER_U2_READ_BPS),
                    writebps: Some(TIER_U2_WRITE_BPS),
                    readiops: Some(TIER_U2_READ_IOPS),
                    writeiops: Some(TIER_U2_WRITE_IOPS),
                };
                if self.send_req(&rctl_req).is_ok() {
                    next_rctl.push(j.clone());
                }
            }
            if lease.background_net_shaping {
                let qos_req = PortcullisReq::GovernGameModeNetQos {
                    jail_name: j.0.clone(),
                    jail_gen: j.1,
                    tier: NetQosTier::BulkCap,
                    bw_kbps: Some(TIER_U2_BULK_KBPS),
                    ttl_ms: net_ttl,
                };
                if self.send_req(&qos_req).is_ok() {
                    next_net.push(j.clone());
                }
            }
        }

        let prev_rctl = std::mem::take(&mut self.active_rctl);
        for old in prev_rctl {
            if !next_rctl.contains(&old) {
                let _ = self.send_req(&PortcullisReq::GovernClearGameModeRctl {
                    jail_name: old.0,
                    jail_gen: old.1,
                });
            }
        }
        let prev_net = std::mem::take(&mut self.active_net_qos);
        for old in prev_net {
            if !next_net.contains(&old) {
                let _ = self.send_req(&PortcullisReq::GovernClearGameModeNetQos {
                    jail_name: old.0,
                    jail_gen: old.1,
                });
            }
        }

        self.active_rctl = next_rctl;
        self.active_net_qos = next_net;
    }
}

impl DownstreamSink for PortcullisLeaseClient {
    fn apply(&mut self, lease: &FocusLease) {
        self.apply_or_refresh(lease);
    }

    fn refresh(&mut self, lease: &FocusLease) {
        self.apply_or_refresh(lease);
    }

    fn revoke(&mut self, _lease: &FocusLease) {
        let rctls = std::mem::take(&mut self.active_rctl);
        let qoses = std::mem::take(&mut self.active_net_qos);
        if self.conn.is_some() {
            for j in rctls {
                let _ = self.send_req(&PortcullisReq::GovernClearGameModeRctl {
                    jail_name: j.0,
                    jail_gen: j.1,
                });
            }
            for j in qoses {
                let _ = self.send_req(&PortcullisReq::GovernClearGameModeNetQos {
                    jail_name: j.0,
                    jail_gen: j.1,
                });
            }
        }
        // Always close the connection on revoke so portcullisd/jaild see EOF too.
        self.conn = None;
    }
}

// ── 3. memfed (tier weight/floor updates) ────────────────────────────────────

/// Per-jail weight/floor override sent to `memfed-ctl.sock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JailWeightOverride {
    pub jail_name: String,
    pub jail_gen: u64,
    pub weight: f64,
    pub floor_mb: u64,
}

/// Wire requests sent to `memfed-ctl.sock`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MemfedRequest {
    SetTierWeights {
        lease_id: u64,
        ttl_ms: u64,
        overrides: Vec<JailWeightOverride>,
    },
    ClearTierWeights {
        lease_id: u64,
    },
    Ping,
}

/// Wire replies from `memfed-ctl.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemfedReply {
    Ok {
        lease_id: u64,
        expires_in_ms: u64,
        active_overrides: usize,
    },
    Cleared {
        lease_id: u64,
    },
    Pong,
    Denied {
        reason: String,
    },
}

/// Persistent client for `memfed`'s authenticated tier-weight endpoint.
pub struct MemfedClient {
    sock_path: PathBuf,
    conn: Option<UnixStream>,
}

impl MemfedClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
        }
    }

    fn ensure_conn(&mut self) -> io::Result<&mut UnixStream> {
        if self.conn.is_none() {
            let stream = UnixStream::connect(&self.sock_path)?;
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            self.conn = Some(stream);
        }
        self.conn
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "memfed socket closed"))
    }

    fn build_overrides(lease: &FocusLease) -> Vec<JailWeightOverride> {
        let mut overrides = Vec::new();
        overrides.push(JailWeightOverride {
            jail_name: lease.game_jail.0.clone(),
            jail_gen: lease.game_jail.1,
            weight: TIER_U0_MEM_WEIGHT,
            floor_mb: TIER_U0_MEM_FLOOR_MB,
        });
        for w in &lease.worker_jails {
            overrides.push(JailWeightOverride {
                jail_name: w.0.clone(),
                jail_gen: w.1,
                weight: TIER_U0_MEM_WEIGHT,
                floor_mb: TIER_U1_MEM_FLOOR_MB,
            });
        }
        for c in &lease.companion_jails {
            overrides.push(JailWeightOverride {
                jail_name: c.0.clone(),
                jail_gen: c.1,
                weight: TIER_U1_MEM_WEIGHT,
                floor_mb: TIER_U1_MEM_FLOOR_MB,
            });
        }
        for b in &lease.background_jails {
            overrides.push(JailWeightOverride {
                jail_name: b.0.clone(),
                jail_gen: b.1,
                weight: TIER_U2_MEM_WEIGHT,
                floor_mb: TIER_U2_MEM_FLOOR_MB,
            });
        }
        overrides
    }

    fn send_weights(&mut self, lease: &FocusLease) -> io::Result<()> {
        let req = MemfedRequest::SetTierWeights {
            lease_id: lease.lease_id,
            ttl_ms: lease.ttl_ms.clamp(5_000, 10_000),
            overrides: Self::build_overrides(lease),
        };
        let res = (|| -> io::Result<()> {
            let stream = self.ensure_conn()?;
            write_frame(stream, &req)?;
            match read_frame::<MemfedReply, _>(stream)? {
                Some(MemfedReply::Ok { .. }) => Ok(()),
                Some(MemfedReply::Denied { reason }) => {
                    Err(io::Error::other(format!("memfed denied: {reason}")))
                }
                Some(other) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected memfed reply: {other:?}"),
                )),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "memfed closed connection",
                )),
            }
        })();
        if res.is_err() {
            self.conn = None;
        }
        res
    }
}

impl DownstreamSink for MemfedClient {
    fn apply(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_weights(lease) {
            eprintln!("moderamend: memfed apply lease {} skipped: {e}", lease.lease_id);
        }
    }

    fn refresh(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_weights(lease) {
            eprintln!(
                "moderamend: memfed refresh lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn revoke(&mut self, lease: &FocusLease) {
        if let Some(mut stream) = self.conn.take() {
            let _ = write_frame(
                &mut stream,
                &MemfedRequest::ClearTierWeights {
                    lease_id: lease.lease_id,
                },
            );
            let _ = read_frame::<MemfedReply, _>(&mut stream);
        }
    }
}

// ── 4. praecod (`aqueduct` `CLASS_NOTIFY` + `postcard`) ──────────────────────

/// Tier-2 allowlist entry sent in `GAME_MODE_LEASE` (`praecod`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PraecoTier2Entry {
    pub app_id: String,
    pub chime_only: bool,
}

/// `praeco::proto::op::GAME_MODE_LEASE` (`0x20`) postcard payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PraecoGameModeLeaseReq {
    pub lease_id: u64,
    pub owner: String,
    pub ttl_ms: u64,
    pub tier2_allow: Vec<PraecoTier2Entry>,
}

/// `praeco::proto::op::GAME_MODE_RELEASE` (`0x21`) postcard payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PraecoGameModeReleaseReq {
    pub lease_id: u64,
    pub owner: String,
}

/// Persistent client for `praecod`'s per-`owner` `game_mode_leases`.
pub struct PraecodClient {
    sock_path: PathBuf,
    conn: Option<AqConn>,
}

impl PraecodClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
        }
    }

    /// Resolve default `praecod` socket path: env -> jailed `/atrium/sockets/notify/notify.sock` -> `/var/run/atrium/praecod.sock`.
    pub fn default_socket_path() -> PathBuf {
        if let Some(p) = std::env::var_os("MODERAMEN_PRAECO_SOCK").filter(|p| !p.is_empty()) {
            return PathBuf::from(p);
        }
        let jailed = Path::new("/atrium/sockets/notify/notify.sock");
        if jailed.exists() {
            jailed.to_path_buf()
        } else {
            PathBuf::from("/var/run/atrium/praecod.sock")
        }
    }

    fn ensure_conn(&mut self) -> io::Result<&mut AqConn> {
        if self.conn.is_none() {
            let stream = UnixStream::connect(&self.sock_path)?;
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            self.conn = Some(AqConn::wrap(stream)?);
        }
        self.conn
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "praecod socket closed"))
    }

    fn send_lease(&mut self, lease: &FocusLease) -> io::Result<()> {
        let tier2_allow = lease
            .tier2_allow
            .iter()
            .map(|entry| PraecoTier2Entry {
                app_id: entry.app_id.clone(),
                chime_only: entry.chime_only,
            })
            .collect();
        let req = PraecoGameModeLeaseReq {
            lease_id: lease.lease_id,
            owner: lease.owner.clone(),
            ttl_ms: lease.ttl_ms.clamp(5_000, 10_000),
            tier2_allow,
        };
        let payload = postcard::to_stdvec(&req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let res = (|| -> io::Result<()> {
            let conn = self.ensure_conn()?;
            conn.send_message(
                CLASS_NOTIFY,
                PRAECO_OP_GAME_MODE_LEASE,
                flag::RESPONSE_EXPECTED,
                &payload,
            )?;
            let reply = conn.recv_message()?;
            if reply.opcode_class == CLASS_NOTIFY
                && reply.op == PRAECO_OP_GAME_MODE_LEASE
                && reply.flags & flag::IS_RESPONSE != 0
                && reply.payload.first() == Some(&PRAECO_STATUS_OK)
            {
                Ok(())
            } else {
                Err(io::Error::other("praecod rejected game_mode_lease"))
            }
        })();
        if res.is_err() {
            self.conn = None;
        }
        res
    }
}

impl DownstreamSink for PraecodClient {
    fn apply(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_lease(lease) {
            eprintln!("moderamend: praecod apply lease {} skipped: {e}", lease.lease_id);
        }
    }

    fn refresh(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_lease(lease) {
            eprintln!(
                "moderamend: praecod refresh lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn revoke(&mut self, lease: &FocusLease) {
        if let Some(mut conn) = self.conn.take() {
            let req = PraecoGameModeReleaseReq {
                lease_id: lease.lease_id,
                owner: lease.owner.clone(),
            };
            if let Ok(payload) = postcard::to_stdvec(&req) {
                let _ = conn.send_message(
                    CLASS_NOTIFY,
                    PRAECO_OP_GAME_MODE_RELEASE,
                    flag::RESPONSE_EXPECTED,
                    &payload,
                );
                let _ = conn.recv_message();
            }
        }
    }
}

// ── 5. choragusd (`audio-gamemode.sock`) ─────────────────────────────────────

/// Wire requests sent to `choragusd` on `audio-gamemode.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ChoragusRequest {
    QueryCompanions {
        owner: String,
        exclude_uid: Option<u32>,
    },
    AcquireLease {
        lease_id: u64,
        owner: String,
        game_uid: u32,
        ttl_ms: u64,
    },
    RefreshLease {
        lease_id: u64,
        owner: String,
        game_uid: u32,
        ttl_ms: u64,
    },
    ReleaseLease {
        lease_id: u64,
        owner: String,
    },
}

/// Wire replies from `choragusd` on `audio-gamemode.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChoragusReply {
    Companions {
        owner: String,
        #[serde(default)]
        companion_uids: Vec<u32>,
    },
    LeaseOk {
        lease_id: u64,
        expires_in_ms: u64,
        affected_streams: usize,
        target_fill_frames: u64,
    },
    Released {
        lease_id: u64,
    },
    Denied {
        reason: String,
    },
}

/// Persistent client for `choragusd`'s Game Mode client ring-fill & anti-ducking lease.
pub struct ChoragusdClient {
    sock_path: PathBuf,
    conn: Option<UnixStream>,
}

impl ChoragusdClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
        }
    }

    fn ensure_conn(&mut self) -> io::Result<&mut UnixStream> {
        if self.conn.is_none() {
            let stream = UnixStream::connect(&self.sock_path)?;
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            self.conn = Some(stream);
        }
        self.conn
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "choragusd socket closed"))
    }

    fn send_lease(&mut self, lease: &FocusLease, is_refresh: bool) -> io::Result<()> {
        let ttl_ms = lease.ttl_ms.clamp(5_000, 10_000);
        let req = if is_refresh {
            ChoragusRequest::RefreshLease {
                lease_id: lease.lease_id,
                owner: lease.owner.clone(),
                game_uid: lease.focused_uid,
                ttl_ms,
            }
        } else {
            ChoragusRequest::AcquireLease {
                lease_id: lease.lease_id,
                owner: lease.owner.clone(),
                game_uid: lease.focused_uid,
                ttl_ms,
            }
        };
        let res = (|| -> io::Result<()> {
            let stream = self.ensure_conn()?;
            write_frame(stream, &req)?;
            match read_frame::<ChoragusReply, _>(stream)? {
                Some(ChoragusReply::LeaseOk { .. }) => Ok(()),
                Some(ChoragusReply::Denied { reason }) => {
                    Err(io::Error::other(format!("choragusd denied: {reason}")))
                }
                Some(other) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected choragusd reply: {other:?}"),
                )),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "choragusd closed connection",
                )),
            }
        })();
        if res.is_err() {
            self.conn = None;
        }
        res
    }
}

impl DownstreamSink for ChoragusdClient {
    fn apply(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_lease(lease, false) {
            eprintln!(
                "moderamend: choragusd apply lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn refresh(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_lease(lease, true) {
            eprintln!(
                "moderamend: choragusd refresh lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn revoke(&mut self, lease: &FocusLease) {
        if let Some(mut stream) = self.conn.take() {
            let _ = write_frame(
                &mut stream,
                &ChoragusRequest::ReleaseLease {
                    lease_id: lease.lease_id,
                    owner: lease.owner.clone(),
                },
            );
            let _ = read_frame::<ChoragusReply, _>(&mut stream);
        }
    }
}

// ── Composite fan-out ────────────────────────────────────────────────────────

/// Composite downstream fan-out holding any number of subsystem sinks.
#[derive(Default)]
pub struct MultiDownstream {
    sinks: Vec<Box<dyn DownstreamSink + Send>>,
}

impl MultiDownstream {
    pub fn new() -> Self {
        Self { sinks: Vec::new() }
    }

    pub fn push(&mut self, sink: Box<dyn DownstreamSink + Send>) {
        self.sinks.push(sink);
    }
}

impl DownstreamSink for MultiDownstream {
    fn apply(&mut self, lease: &FocusLease) {
        for sink in &mut self.sinks {
            sink.apply(lease);
        }
    }

    fn refresh(&mut self, lease: &FocusLease) {
        for sink in &mut self.sinks {
            sink.refresh(lease);
        }
    }

    fn revoke(&mut self, lease: &FocusLease) {
        for sink in &mut self.sinks {
            sink.revoke(lease);
        }
    }
}

// ── Authoritative IdentityProvider (`portcullisd` + `choragusd`) ──────────────

/// Live `IdentityProvider` querying `portcullisd`'s read-only `InstanceSnapshot`
/// and `choragusd`'s same-`owner` `QueryCompanions` endpoint.
pub struct SocketIdentityProvider {
    pub portcullis_sock: Option<PathBuf>,
    pub choragus_sock: PathBuf,
}

impl SocketIdentityProvider {
    pub fn from_env() -> Self {
        let portcullis_sock = std::env::var_os("MODERAMEN_PORTCULLIS_SOCK")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                [
                    "/atrium/sockets/portcullis/portcullis.sock",
                    "/atrium/sockets/portcullis.sock",
                ]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.exists())
            });
        let choragus_sock = std::env::var_os("MODERAMEN_CHORAGUS_SOCK")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CHORAGUS_GAMEMODE_SOCK));
        Self {
            portcullis_sock,
            choragus_sock,
        }
    }
}

impl IdentityProvider for SocketIdentityProvider {
    fn snapshot(&self) -> io::Result<SystemSnapshot> {
        let Some(path) = &self.portcullis_sock else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "portcullisd socket not configured/present",
            ));
        };
        let mut stream = connect_portcullis(path)?;
        write_json_line(&mut stream, &PortcullisReq::InstanceSnapshot)?;
        let resp: PortcullisResp = read_json_line(&mut stream)?;
        match resp {
            PortcullisResp::InstanceSnapshot {
                instances,
                build_jails,
            } => {
                let mut out = Vec::with_capacity(instances.len() + build_jails.len());
                for entry in instances {
                    if !valid_owner(&entry.owner)
                        || !valid_jail_name(&entry.jail_name)
                        || entry.jail_gen == 0
                    {
                        continue;
                    }
                    let worker_jails = entry
                        .worker_jails
                        .into_iter()
                        .filter(|w| valid_jail_name(&w.jail_name) && w.jail_gen != 0)
                        .map(|w| (w.jail_name, w.jail_gen))
                        .collect();
                    out.push(JailInstanceInfo {
                        uid: entry.uid,
                        owner: entry.owner,
                        app_id: entry.app_id,
                        persona: entry.persona,
                        jail_name: entry.jail_name,
                        jail_gen: entry.jail_gen,
                        worker_jails,
                        tier_s1: false,
                        batch_worker: false,
                    });
                }
                for b in build_jails {
                    if !valid_jail_name(&b.jail_name) || b.jail_gen == 0 {
                        continue;
                    }
                    out.push(JailInstanceInfo {
                        uid: 65058,
                        owner: "_fabrica".into(),
                        app_id: String::new(),
                        persona: None,
                        jail_name: b.jail_name,
                        jail_gen: b.jail_gen,
                        worker_jails: Vec::new(),
                        tier_s1: false,
                        batch_worker: true,
                    });
                }
                Ok(SystemSnapshot { instances: out })
            }
            PortcullisResp::Error { message } => Err(io::Error::other(message)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected portcullis snapshot response: {other:?}"),
            )),
        }
    }

    fn active_audio_uids(&self, owner: &str) -> io::Result<Vec<u32>> {
        let Ok(mut stream) = UnixStream::connect(&self.choragus_sock) else {
            return Ok(Vec::new());
        };
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        if write_frame(
            &mut stream,
            &ChoragusRequest::QueryCompanions {
                owner: owner.to_string(),
                exclude_uid: None,
            },
        )
        .is_err()
        {
            return Ok(Vec::new());
        }
        match read_frame::<ChoragusReply, _>(&mut stream) {
            Ok(Some(ChoragusReply::Companions {
                owner: reply_owner,
                companion_uids,
            })) if reply_owner == owner => Ok(companion_uids),
            _ => Ok(Vec::new()),
        }
    }
}
