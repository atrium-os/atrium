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
use std::sync::{Arc, Condvar, Mutex};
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

/// Default socket path for `atrium-gpu-brokerd`'s Focus Lease control endpoint
/// (`docs/spec/gpu-brokerd.md` §5.2).
pub const DEFAULT_GPU_BROKER_MODERAMEN_SOCK: &str =
    "/var/run/atrium/gpu-broker-moderamen/moderamen.sock";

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

/// Outcome of one persistent-socket downstream RPC.
enum RpcError {
    /// Transport / framing failure where the cached connection is unusable and
    /// a reused connection may reconnect and retry once immediately.
    Transport(io::Error),
    /// Structured policy/validation refusal received intact from the peer;
    /// keeps the persistent connection open and must not be retried.
    Policy(io::Error),
}

fn connect_unix(path: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    Ok(stream)
}

/// Run `rpc` on a cached connection in `conn`. If a pre-existing (`reused`)
/// connection fails with a transport error, clear `conn` and reconnect/retry
/// at most once immediately with zero sleeps.
fn call_with_reconnect<C>(
    conn: &mut Option<C>,
    mut connect: impl FnMut() -> io::Result<C>,
    mut rpc: impl FnMut(&mut C) -> Result<(), RpcError>,
) -> io::Result<()> {
    let reused = conn.is_some();
    for attempt in 0..2 {
        let stream = match conn.as_mut() {
            Some(c) => c,
            None => {
                let fresh = connect()?;
                conn.insert(fresh)
            }
        };
        match rpc(stream) {
            Ok(()) => return Ok(()),
            Err(RpcError::Policy(e)) => return Err(e),
            Err(RpcError::Transport(e)) => {
                *conn = None;
                if reused && attempt == 0 {
                    continue;
                }
                return Err(e);
            }
        }
    }
    Err(io::Error::other("unreachable reconnect attempt"))
}

fn framed_call<Req: Serialize, Resp: DeserializeOwned>(
    sock_path: &Path,
    conn: &mut Option<UnixStream>,
    peer_name: &'static str,
    req: &Req,
    classify: impl Fn(Resp) -> Result<(), RpcError>,
) -> io::Result<()> {
    call_with_reconnect(
        conn,
        || connect_unix(sock_path),
        |stream| {
            write_frame(stream, req).map_err(RpcError::Transport)?;
            match read_frame::<Resp, _>(stream).map_err(RpcError::Transport)? {
                Some(resp) => classify(resp),
                None => Err(RpcError::Transport(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("{peer_name} closed connection"),
                ))),
            }
        },
    )
}

fn connect_portcullis(path: &Path) -> io::Result<UnixStream> {
    let mut stream = connect_unix(path)?;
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
    #[serde(default)]
    interactive_realtime: bool,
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
    SetDisplayBlank {
        blank: bool,
    },
    QueryIdleMs,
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
    DisplayBlankOk {
        blank: bool,
    },
    IdleMs {
        idle_ms: u64,
        blanked: bool,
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

    fn send_keep_screen_on(&mut self, lease_id: u64, ttl_ms: u64) -> io::Result<()> {
        let req = FrescodRequest::KeepScreenOn { lease_id, ttl_ms };
        framed_call::<_, FrescodReply>(&self.sock_path, &mut self.conn, "frescod", &req, |rep| {
            match rep {
                FrescodReply::LeaseOk { .. } => Ok(()),
                FrescodReply::Denied { reason } => Err(RpcError::Policy(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("frescod denied: {reason}"),
                ))),
                other => Err(RpcError::Transport(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected frescod reply: {other:?}"),
                ))),
            }
        })
    }

    fn send_gpu_priority(&mut self, lease: &FocusLease) -> io::Result<()> {
        let req = FrescodRequest::SetGpuPriority {
            lease_id: lease.lease_id,
            u0_uid: lease.focused_uid,
            u1_uids: lease.companion_uids.clone(),
            worker_uids: lease.worker_uids.clone(),
            ttl_ms: lease.ttl_ms,
        };
        framed_call::<_, FrescodReply>(&self.sock_path, &mut self.conn, "frescod", &req, |rep| {
            match rep {
                FrescodReply::GpuPriorityOk { .. } => Ok(()),
                FrescodReply::Denied { reason } => Err(RpcError::Policy(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("frescod gpu priority denied: {reason}"),
                ))),
                other => Err(RpcError::Transport(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected frescod gpu priority reply: {other:?}"),
                ))),
            }
        })
    }

    fn send_evict_background_vram(&mut self, target_bytes: u64) {
        let req = FrescodRequest::EvictBackgroundVram {
            max_priority: 0, // GPU_PRIO_LOW only (Tier U2)
            target_bytes,
        };
        let _ = framed_call::<_, FrescodReply>(
            &self.sock_path,
            &mut self.conn,
            "frescod",
            &req,
            |rep| match rep {
                FrescodReply::VramEvicted { .. } | FrescodReply::Denied { .. } | _ => Ok(()),
            },
        );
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

    fn send_req(&mut self, req: &PortcullisReq) -> io::Result<()> {
        call_with_reconnect(
            &mut self.conn,
            || connect_portcullis(&self.sock_path),
            |stream| {
                write_json_line(stream, req).map_err(|e| {
                    if e.kind() == io::ErrorKind::InvalidInput {
                        RpcError::Policy(e)
                    } else {
                        RpcError::Transport(e)
                    }
                })?;
                match read_json_line::<PortcullisResp>(stream).map_err(RpcError::Transport)? {
                    PortcullisResp::Ok => Ok(()),
                    // Keep the persistent socket open on structured policy/validation errors
                    // (e.g. network.qos_no_routed_net on an isolated build jail) so other jails'
                    // active rctl/dummynet leases are not torn down by a spurious EOF.
                    PortcullisResp::Error { message } => {
                        Err(RpcError::Policy(io::Error::new(io::ErrorKind::PermissionDenied, message)))
                    }
                    other => Err(RpcError::Transport(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected portcullis reply: {other:?}"),
                    ))),
                }
            },
        )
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
        framed_call::<_, MemfedReply>(&self.sock_path, &mut self.conn, "memfed", &req, |rep| {
            match rep {
                MemfedReply::Ok { .. } => Ok(()),
                MemfedReply::Denied { reason } => Err(RpcError::Policy(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("memfed denied: {reason}"),
                ))),
                other => Err(RpcError::Transport(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected memfed reply: {other:?}"),
                ))),
            }
        })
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
        let sock_path = &self.sock_path;
        call_with_reconnect(
            &mut self.conn,
            || AqConn::wrap(connect_unix(sock_path)?),
            |conn| {
                conn.send_message(
                    CLASS_NOTIFY,
                    PRAECO_OP_GAME_MODE_LEASE,
                    flag::RESPONSE_EXPECTED,
                    &payload,
                )
                .map_err(RpcError::Transport)?;
                let reply = conn.recv_message().map_err(RpcError::Transport)?;
                if reply.opcode_class == CLASS_NOTIFY
                    && reply.op == PRAECO_OP_GAME_MODE_LEASE
                    && reply.flags & flag::IS_RESPONSE != 0
                {
                    if reply.payload.first() == Some(&PRAECO_STATUS_OK) {
                        Ok(())
                    } else {
                        Err(RpcError::Policy(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "praecod rejected game_mode_lease",
                        )))
                    }
                } else {
                    Err(RpcError::Transport(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected praecod reply envelope",
                    )))
                }
            },
        )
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
        framed_call::<_, ChoragusReply>(
            &self.sock_path,
            &mut self.conn,
            "choragusd",
            &req,
            |rep| match rep {
                ChoragusReply::LeaseOk { .. } => Ok(()),
                ChoragusReply::Denied { reason } => Err(RpcError::Policy(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("choragusd denied: {reason}"),
                ))),
                other => Err(RpcError::Transport(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected choragusd reply: {other:?}"),
                ))),
            },
        )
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

// ── GPU broker (`atrium-gpu-brokerd`, `moderamen.sock`, AGBP v1) ─────────────

const AGBP_MAGIC: [u8; 4] = *b"AGBP";
const AGBP_VERSION: u16 = 1;
const AGBP_HEADER_LEN: usize = 12;
const AGBP_MAX_FRAME: usize = 16 * 1024;
const AGBP_OP_OK: u16 = 0x0001;
const AGBP_OP_ERROR: u16 = 0x0002;
const AGBP_OP_FOCUS_LEASE: u16 = 0x0201;
const AGBP_OP_FOCUS_RELEASE: u16 = 0x0202;

#[derive(Debug, Clone, Serialize)]
struct GpuBrokerJailRef<'a> {
    jail_name: &'a str,
    jail_gen: u64,
}

#[derive(Debug, Clone, Serialize)]
struct GpuBrokerFocusLease<'a> {
    lease_id: u64,
    ttl_ms: u32,
    active_u0: Vec<GpuBrokerJailRef<'a>>,
    companions_u1: Vec<GpuBrokerJailRef<'a>>,
    occluded_u2: Vec<GpuBrokerJailRef<'a>>,
    posture_hint: u8,
    target_period_us: u64,
    evict_background_vram_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
struct GpuBrokerFocusRelease {
    lease_id: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct GpuBrokerErrorReply {
    code: u32,
    #[serde(default)]
    message: String,
}

fn write_agbp_frame<T: Serialize>(stream: &mut UnixStream, op: u16, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    if body.len() > AGBP_MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "AGBP frame exceeds 16 KiB",
        ));
    }
    let mut hdr = [0u8; AGBP_HEADER_LEN];
    hdr[0..4].copy_from_slice(&AGBP_MAGIC);
    hdr[4..6].copy_from_slice(&AGBP_VERSION.to_le_bytes());
    hdr[6..8].copy_from_slice(&op.to_le_bytes());
    hdr[8..12].copy_from_slice(&(body.len() as u32).to_le_bytes());
    stream.write_all(&hdr)?;
    stream.write_all(&body)?;
    stream.flush()
}

fn read_agbp_ack(stream: &mut UnixStream) -> Result<(), RpcError> {
    let mut hdr = [0u8; AGBP_HEADER_LEN];
    stream.read_exact(&mut hdr).map_err(RpcError::Transport)?;
    if hdr[0..4] != AGBP_MAGIC {
        return Err(RpcError::Transport(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad AGBP magic",
        )));
    }
    let ver = u16::from_le_bytes([hdr[4], hdr[5]]);
    let op = u16::from_le_bytes([hdr[6], hdr[7]]);
    let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if ver != AGBP_VERSION || len > AGBP_MAX_FRAME {
        return Err(RpcError::Transport(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected AGBP reply header ver={ver} op=0x{op:04x} len={len}"),
        )));
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body).map_err(RpcError::Transport)?;
    }
    match op {
        AGBP_OP_OK => Ok(()),
        AGBP_OP_ERROR => {
            let err: GpuBrokerErrorReply = serde_json::from_slice(&body).unwrap_or(
                GpuBrokerErrorReply {
                    code: 0,
                    message: String::from_utf8_lossy(&body).into_owned(),
                },
            );
            Err(RpcError::Policy(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("gpu-brokerd denied request (code={}): {}", err.code, err.message),
            )))
        }
        other => Err(RpcError::Transport(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected AGBP reply opcode 0x{other:04x}"),
        ))),
    }
}

/// Persistent `AGBP` v1 client for `atrium-gpu-brokerd`'s `moderamen.sock`
/// (`docs/spec/gpu-brokerd.md` §5.2, §6.1).
///
/// Replaces the retired `/dev/atrium-gpu0sched` path in `frescod`: sends
/// `JailRef`-keyed `OP_FOCUS_LEASE` (`0x0201`) and `OP_FOCUS_RELEASE`
/// (`0x0202`) directly to `gpu-brokerd`. Dropping the connection (`EOF`) or
/// letting `ttl_ms` expire automatically reverts kernel GPU priority/weight
/// overrides and releases the responsiveness lease.
pub struct GpuBrokerClient {
    sock_path: PathBuf,
    conn: Option<UnixStream>,
}

impl GpuBrokerClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            conn: None,
        }
    }

    fn send_focus_lease(&mut self, lease: &FocusLease, evict_bytes: u64) -> io::Result<()> {
        let mut active_u0 = Vec::with_capacity(1 + lease.worker_jails.len());
        active_u0.push(GpuBrokerJailRef {
            jail_name: &lease.game_jail.0,
            jail_gen: lease.game_jail.1,
        });
        for (name, gen) in &lease.worker_jails {
            active_u0.push(GpuBrokerJailRef {
                jail_name: name,
                jail_gen: *gen,
            });
        }
        let companions_u1 = lease
            .companion_jails
            .iter()
            .map(|(name, gen)| GpuBrokerJailRef {
                jail_name: name,
                jail_gen: *gen,
            })
            .collect();
        let occluded_u2 = lease
            .background_jails
            .iter()
            .map(|(name, gen)| GpuBrokerJailRef {
                jail_name: name,
                jail_gen: *gen,
            })
            .collect();
        let posture_hint = match lease.profile {
            crate::proto::LeaseProfile::InteractiveRealtime => 9,
            crate::proto::LeaseProfile::MediaPlayback => 5,
        };
        let req = GpuBrokerFocusLease {
            lease_id: lease.lease_id,
            ttl_ms: lease.ttl_ms.clamp(5_000, 10_000) as u32,
            active_u0,
            companions_u1,
            occluded_u2,
            posture_hint,
            target_period_us: lease.target_period_us,
            evict_background_vram_bytes: evict_bytes,
        };
        call_with_reconnect(
            &mut self.conn,
            || connect_unix(&self.sock_path),
            |stream| {
                write_agbp_frame(stream, AGBP_OP_FOCUS_LEASE, &req).map_err(RpcError::Transport)?;
                read_agbp_ack(stream)
            },
        )
    }
}

impl DownstreamSink for GpuBrokerClient {
    fn apply(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_focus_lease(lease, DEFAULT_VRAM_EVICT_TARGET_BYTES) {
            eprintln!(
                "moderamend: gpu-brokerd apply lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn refresh(&mut self, lease: &FocusLease) {
        if let Err(e) = self.send_focus_lease(lease, 0) {
            eprintln!(
                "moderamend: gpu-brokerd refresh lease {} skipped: {e}",
                lease.lease_id
            );
        }
    }

    fn revoke(&mut self, lease: &FocusLease) {
        if let Some(mut stream) = self.conn.take() {
            let _ = write_agbp_frame(
                &mut stream,
                AGBP_OP_FOCUS_RELEASE,
                &GpuBrokerFocusRelease {
                    lease_id: lease.lease_id,
                },
            );
            let _ = read_agbp_ack(&mut stream);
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

#[derive(Debug, Clone)]
enum DesiredAction {
    Active {
        lease: FocusLease,
        force_apply: bool,
    },
    Inactive,
}

#[derive(Default)]
struct AsyncSlot {
    desired: Option<DesiredAction>,
    shutdown: bool,
}

/// Non-blocking coalescing wrapper around a `DownstreamSink`.
///
/// Decouples `moderamend`'s `moderamend-wm.sock` poll loop from slow downstream
/// daemon RPCs (`portcullisd`/`jaild`, `memfed`, `praecod`, `choragusd`, `frescod`).
/// Latest state wins in a bounded single-slot mailbox; `Drop` drains any pending
/// action and joins the `"moderamen-ds"` worker thread so teardown revokes cleanly.
pub struct AsyncDownstream {
    shared: Arc<(Mutex<AsyncSlot>, Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AsyncDownstream {
    /// Spawn the `"moderamen-ds"` worker driving `inner`.
    pub fn new(inner: Box<dyn DownstreamSink + Send>) -> Self {
        let shared = Arc::new((Mutex::new(AsyncSlot::default()), Condvar::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("moderamen-ds".into())
            .spawn(move || Self::worker_loop(worker_shared, inner))
            .map_err(|e| {
                eprintln!("moderamend: warning: failed to spawn async downstream worker: {e}");
                e
            })
            .ok();
        Self { shared, worker }
    }

    fn worker_loop(
        shared: Arc<(Mutex<AsyncSlot>, Condvar)>,
        mut inner: Box<dyn DownstreamSink + Send>,
    ) {
        let mut applied: Option<FocusLease> = None;
        loop {
            let action = {
                let mut slot = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(act) = slot.desired.take() {
                        break act;
                    }
                    if slot.shutdown {
                        return;
                    }
                    slot = shared.1.wait(slot).unwrap_or_else(|e| e.into_inner());
                }
            };

            match action {
                DesiredAction::Active { lease, force_apply } => {
                    if let Some(prev) = applied.take() {
                        if !force_apply && prev.lease_id == lease.lease_id {
                            inner.refresh(&lease);
                        } else {
                            inner.revoke(&prev);
                            inner.apply(&lease);
                        }
                    } else {
                        inner.apply(&lease);
                    }
                    applied = Some(lease);
                }
                DesiredAction::Inactive => {
                    if let Some(prev) = applied.take() {
                        inner.revoke(&prev);
                    }
                }
            }
        }
    }

    fn set_desired(&self, action: DesiredAction) {
        let mut slot = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.desired = Some(action);
        self.shared.1.notify_one();
    }
}

impl DownstreamSink for AsyncDownstream {
    fn apply(&mut self, lease: &FocusLease) {
        self.set_desired(DesiredAction::Active {
            lease: lease.clone(),
            force_apply: true,
        });
    }

    fn refresh(&mut self, lease: &FocusLease) {
        let mut slot = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let preserve_force = matches!(
            &slot.desired,
            Some(DesiredAction::Active { lease: cur, force_apply: true })
                if cur.lease_id == lease.lease_id
        );
        slot.desired = Some(DesiredAction::Active {
            lease: lease.clone(),
            force_apply: preserve_force,
        });
        self.shared.1.notify_one();
    }

    fn revoke(&mut self, _lease: &FocusLease) {
        self.set_desired(DesiredAction::Inactive);
    }
}

impl Drop for AsyncDownstream {
    fn drop(&mut self) {
        {
            let mut slot = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            slot.shutdown = true;
            self.shared.1.notify_one();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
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
                        interactive_realtime: entry.interactive_realtime,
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
                        interactive_realtime: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{ActivationSource, LeaseProfile};
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct ShortTempDir(PathBuf);

    impl ShortTempDir {
        fn new(prefix: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from(format!("/tmp/md-{prefix}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ShortTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_lease() -> FocusLease {
        FocusLease {
            lease_id: 77,
            owner: "alice".into(),
            persona: None,
            focused_uid: 50_010,
            game_jail: ("app-org-atrium-game".into(), 101),
            worker_jails: vec![],
            worker_uids: vec![],
            companion_uids: vec![50_011],
            companion_jails: vec![("app-org-atrium-voice".into(), 102)],
            background_jails: vec![("app-org-atrium-bg".into(), 104)],
            tier2_allow: vec![],
            background_io_shaping: true,
            background_net_shaping: true,
            surface_id: 1,
            output_id: 1,
            profile: LeaseProfile::InteractiveRealtime,
            target_period_us: 8_333,
            activated_by: ActivationSource::Manual,
            ttl_ms: 8_000,
        }
    }

    fn rebind(sock: &Path) -> UnixListener {
        let _ = fs::remove_file(sock);
        UnixListener::bind(sock).unwrap()
    }

    #[test]
    fn frescod_client_reconnects_once_on_refresh_and_does_not_retry_denied() {
        let dir = ShortTempDir::new("fre");
        let sock = dir.path().join("f.sock");
        let lease = sample_lease();

        // Mock server #1 handles apply(), then drops.
        let l1 = rebind(&sock);
        let h1 = thread::spawn(move || {
            let (mut s, _) = l1.accept().unwrap();
            let r1: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r1, FrescodRequest::KeepScreenOn { lease_id: 77, .. }));
            write_frame(&mut s, &FrescodReply::LeaseOk { lease_id: 77, expires_in_ms: 8_000 }).unwrap();
            let r2: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r2, FrescodRequest::SetGpuPriority { lease_id: 77, .. }));
            write_frame(&mut s, &FrescodReply::GpuPriorityOk { lease_id: 77, expires_in_ms: 8_000, updated_queues: 1 }).unwrap();
            let r3: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r3, FrescodRequest::EvictBackgroundVram { .. }));
            write_frame(&mut s, &FrescodReply::VramEvicted { freed_bytes: 0, evicted_bos: 0, suspended_queues: 0 }).unwrap();
        });

        let mut client = FrescodClient::new(&sock);
        client.apply(&lease);
        assert!(client.conn.is_some());
        h1.join().unwrap();

        // Mock server #2 starts on the same socket path.
        let l2 = rebind(&sock);
        let accepts2 = Arc::new(AtomicUsize::new(0));
        let a2 = Arc::clone(&accepts2);
        let h2 = thread::spawn(move || {
            let (mut s, _) = l2.accept().unwrap();
            a2.fetch_add(1, Ordering::Relaxed);
            let r1: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r1, FrescodRequest::KeepScreenOn { lease_id: 77, .. }));
            write_frame(&mut s, &FrescodReply::LeaseOk { lease_id: 77, expires_in_ms: 8_000 }).unwrap();
            let r2: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r2, FrescodRequest::SetGpuPriority { lease_id: 77, .. }));
            write_frame(&mut s, &FrescodReply::GpuPriorityOk { lease_id: 77, expires_in_ms: 8_000, updated_queues: 1 }).unwrap();

            // Structured Denied must keep socket open and must not reconnect/retry.
            let r3: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r3, FrescodRequest::KeepScreenOn { .. }));
            write_frame(&mut s, &FrescodReply::Denied { reason: "policy".into() }).unwrap();
            let r4: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r4, FrescodRequest::KeepScreenOn { .. }));
            write_frame(&mut s, &FrescodReply::LeaseOk { lease_id: 77, expires_in_ms: 8_000 }).unwrap();
            let r5: FrescodRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r5, FrescodRequest::SetGpuPriority { .. }));
            write_frame(&mut s, &FrescodReply::GpuPriorityOk { lease_id: 77, expires_in_ms: 8_000, updated_queues: 1 }).unwrap();
        });

        // Single refresh call must immediately reconnect and deliver both frames to #2.
        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);

        // Next refresh gets Denied; must not drop conn or trigger a second accept.
        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);

        // Same socket still serves subsequent refresh.
        client.refresh(&lease);
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);
        h2.join().unwrap();
    }

    #[test]
    fn portcullis_client_reconnects_once_on_refresh_and_preserves_policy_errors() {
        let dir = ShortTempDir::new("port");
        let sock = dir.path().join("p.sock");
        let lease = sample_lease();

        let l1 = rebind(&sock);
        let h1 = thread::spawn(move || {
            let (s, _) = l1.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            for expected in ["hello", "govern_game_mode_net_qos", "govern_game_mode_rctl", "govern_game_mode_net_qos"] {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                assert!(line.contains(expected), "expected {expected}, got {line}");
                if expected == "hello" {
                    writeln!(w, r#"{{"kind":"hello","version":1}}"#).unwrap();
                } else {
                    writeln!(w, r#"{{"kind":"ok"}}"#).unwrap();
                }
            }
            // Server #1 crashes immediately after apply() finishes.
        });
        let mut client = PortcullisLeaseClient::new(&sock);
        client.apply(&lease);
        h1.join().unwrap();
        assert!(client.conn.is_some());

        let l2 = rebind(&sock);
        let accepts2 = Arc::new(AtomicUsize::new(0));
        let a2 = Arc::clone(&accepts2);
        let seen2 = Arc::new(Mutex::new(Vec::new()));
        let s2 = Arc::clone(&seen2);
        let h2 = thread::spawn(move || {
            let (s, _) = l2.accept().unwrap();
            a2.fetch_add(1, Ordering::Relaxed);
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            let mut line = String::new();
            let mut net_qos_seen = 0usize;
            while r.read_line(&mut line).unwrap() > 0 {
                if line.contains("\"hello\"") {
                    writeln!(w, r#"{{"kind":"hello","version":1}}"#).unwrap();
                } else {
                    s2.lock().unwrap().push(line.clone());
                    if line.contains("govern_game_mode_net_qos") {
                        net_qos_seen += 1;
                        if net_qos_seen >= 3 {
                            writeln!(w, r#"{{"kind":"error","message":"policy refused"}}"#).unwrap();
                            line.clear();
                            continue;
                        }
                    }
                    writeln!(w, r#"{{"kind":"ok"}}"#).unwrap();
                }
                line.clear();
            }
        });

        // Single refresh reconnects once immediately to server #2.
        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);
        assert_eq!(seen2.lock().unwrap().len(), 3);

        // Structured PortcullisResp::Error keeps connection open and sends remaining ops without reconnect.
        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);
        assert!(seen2.lock().unwrap().len() >= 6);
        drop(client);
        h2.join().unwrap();
    }

    #[test]
    fn memfed_client_reconnects_once_on_refresh_and_does_not_retry_denied() {
        let dir = ShortTempDir::new("mem");
        let sock = dir.path().join("m.sock");
        let lease = sample_lease();

        let l1 = rebind(&sock);
        let h1 = thread::spawn(move || {
            let (mut s, _) = l1.accept().unwrap();
            let req: MemfedRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(req, MemfedRequest::SetTierWeights { lease_id: 77, .. }));
            write_frame(&mut s, &MemfedReply::Ok { lease_id: 77, expires_in_ms: 8_000, active_overrides: 3 }).unwrap();
        });

        let mut client = MemfedClient::new(&sock);
        client.apply(&lease);
        assert!(client.conn.is_some());
        h1.join().unwrap();

        let l2 = rebind(&sock);
        let accepts2 = Arc::new(AtomicUsize::new(0));
        let a2 = Arc::clone(&accepts2);
        let h2 = thread::spawn(move || {
            let (mut s, _) = l2.accept().unwrap();
            a2.fetch_add(1, Ordering::Relaxed);
            let r1: MemfedRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r1, MemfedRequest::SetTierWeights { lease_id: 77, .. }));
            write_frame(&mut s, &MemfedReply::Ok { lease_id: 77, expires_in_ms: 8_000, active_overrides: 3 }).unwrap();

            let r2: MemfedRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r2, MemfedRequest::SetTierWeights { lease_id: 77, .. }));
            write_frame(&mut s, &MemfedReply::Denied { reason: "policy".into() }).unwrap();
        });

        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);

        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);
        h2.join().unwrap();
    }

    #[test]
    fn praecod_client_reconnects_once_on_refresh_and_does_not_retry_rejected() {
        let dir = ShortTempDir::new("prae");
        let sock = dir.path().join("pr.sock");
        let lease = sample_lease();

        let l1 = rebind(&sock);
        let h1 = thread::spawn(move || {
            let (s, _) = l1.accept().unwrap();
            let mut c = AqConn::wrap(s).unwrap();
            let msg = c.recv_message().unwrap();
            assert_eq!(msg.op, PRAECO_OP_GAME_MODE_LEASE);
            let mut rep = Vec::with_capacity(9);
            rep.push(PRAECO_STATUS_OK);
            rep.extend_from_slice(&77u64.to_le_bytes());
            c.send_message(CLASS_NOTIFY, PRAECO_OP_GAME_MODE_LEASE, flag::IS_RESPONSE, &rep).unwrap();
        });

        let mut client = PraecodClient::new(&sock);
        client.apply(&lease);
        assert!(client.conn.is_some());
        h1.join().unwrap();

        let l2 = rebind(&sock);
        let accepts2 = Arc::new(AtomicUsize::new(0));
        let a2 = Arc::clone(&accepts2);
        let h2 = thread::spawn(move || {
            let (s, _) = l2.accept().unwrap();
            a2.fetch_add(1, Ordering::Relaxed);
            let mut c = AqConn::wrap(s).unwrap();
            let m1 = c.recv_message().unwrap();
            assert_eq!(m1.op, PRAECO_OP_GAME_MODE_LEASE);
            let mut ok_rep = Vec::with_capacity(9);
            ok_rep.push(PRAECO_STATUS_OK);
            ok_rep.extend_from_slice(&77u64.to_le_bytes());
            c.send_message(CLASS_NOTIFY, PRAECO_OP_GAME_MODE_LEASE, flag::IS_RESPONSE, &ok_rep).unwrap();

            // Non-OK status keeps Aqueduct connection open and does not reconnect/retry.
            let m2 = c.recv_message().unwrap();
            assert_eq!(m2.op, PRAECO_OP_GAME_MODE_LEASE);
            let mut rej = Vec::with_capacity(9);
            rej.push(1);
            rej.extend_from_slice(&77u64.to_le_bytes());
            c.send_message(CLASS_NOTIFY, PRAECO_OP_GAME_MODE_LEASE, flag::IS_RESPONSE, &rej).unwrap();
        });

        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);

        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);
        h2.join().unwrap();
    }

    #[test]
    fn choragusd_client_reconnects_once_on_refresh_and_does_not_retry_denied() {
        let dir = ShortTempDir::new("cho");
        let sock = dir.path().join("c.sock");
        let lease = sample_lease();

        let l1 = rebind(&sock);
        let h1 = thread::spawn(move || {
            let (mut s, _) = l1.accept().unwrap();
            let r1: ChoragusRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r1, ChoragusRequest::AcquireLease { lease_id: 77, .. }));
            write_frame(&mut s, &ChoragusReply::LeaseOk { lease_id: 77, expires_in_ms: 8_000, affected_streams: 1, target_fill_frames: 256 }).unwrap();
        });

        let mut client = ChoragusdClient::new(&sock);
        client.apply(&lease);
        assert!(client.conn.is_some());
        h1.join().unwrap();

        let l2 = rebind(&sock);
        let accepts2 = Arc::new(AtomicUsize::new(0));
        let a2 = Arc::clone(&accepts2);
        let h2 = thread::spawn(move || {
            let (mut s, _) = l2.accept().unwrap();
            a2.fetch_add(1, Ordering::Relaxed);
            let r1: ChoragusRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r1, ChoragusRequest::RefreshLease { lease_id: 77, .. }));
            write_frame(&mut s, &ChoragusReply::LeaseOk { lease_id: 77, expires_in_ms: 8_000, affected_streams: 1, target_fill_frames: 256 }).unwrap();

            let r2: ChoragusRequest = read_frame(&mut s).unwrap().unwrap();
            assert!(matches!(r2, ChoragusRequest::RefreshLease { lease_id: 77, .. }));
            write_frame(&mut s, &ChoragusReply::Denied { reason: "policy".into() }).unwrap();
        });

        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);

        client.refresh(&lease);
        assert!(client.conn.is_some());
        assert_eq!(accepts2.load(Ordering::Relaxed), 1);
        h2.join().unwrap();
    }

    #[test]
    fn call_with_reconnect_tries_at_most_once_when_both_connections_fail() {
        let dir = ShortTempDir::new("bound");
        let sock = dir.path().join("b.sock");
        let l = rebind(&sock);
        let accepts = Arc::new(AtomicUsize::new(0));
        let a = Arc::clone(&accepts);
        let (tx, rx) = mpsc::channel();
        let h = thread::spawn(move || {
            for _ in 0..2 {
                let (s, _) = l.accept().unwrap();
                a.fetch_add(1, Ordering::Relaxed);
                drop(s);
            }
            let _ = tx.send(());
        });

        let mut conn = Some(connect_unix(&sock).unwrap());
        let res = call_with_reconnect(
            &mut conn,
            || connect_unix(&sock),
            |s| {
                write_frame(s, &MemfedRequest::Ping).map_err(RpcError::Transport)?;
                match read_frame::<MemfedReply, _>(s).map_err(RpcError::Transport)? {
                    Some(_) => Ok(()),
                    None => Err(RpcError::Transport(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "eof",
                    ))),
                }
            },
        );
        assert!(res.is_err());
        assert!(conn.is_none());
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(accepts.load(Ordering::Relaxed), 2, "initial connect + at most 1 retry");
        h.join().unwrap();
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum OpEvent {
        Apply(u64),
        Refresh(u64),
        Revoke(u64),
    }

    struct SlowGateSink {
        log: Arc<Mutex<Vec<OpEvent>>>,
        delay: Duration,
        entered_tx: Option<mpsc::Sender<u64>>,
        gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        done_tx: Option<mpsc::Sender<OpEvent>>,
    }

    impl SlowGateSink {
        fn wait_gate(&self) {
            if let Some(g) = &self.gate {
                let mut open = g.0.lock().unwrap();
                while !*open {
                    open = g.1.wait(open).unwrap();
                }
            }
        }
    }

    impl DownstreamSink for SlowGateSink {
        fn apply(&mut self, lease: &FocusLease) {
            if let Some(tx) = &self.entered_tx {
                let _ = tx.send(lease.lease_id);
            }
            self.wait_gate();
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            let ev = OpEvent::Apply(lease.lease_id);
            self.log.lock().unwrap().push(ev.clone());
            if let Some(tx) = &self.done_tx {
                let _ = tx.send(ev);
            }
        }

        fn refresh(&mut self, lease: &FocusLease) {
            if let Some(tx) = &self.entered_tx {
                let _ = tx.send(lease.lease_id);
            }
            self.wait_gate();
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            let ev = OpEvent::Refresh(lease.lease_id);
            self.log.lock().unwrap().push(ev.clone());
            if let Some(tx) = &self.done_tx {
                let _ = tx.send(ev);
            }
        }

        fn revoke(&mut self, lease: &FocusLease) {
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            let ev = OpEvent::Revoke(lease.lease_id);
            self.log.lock().unwrap().push(ev.clone());
            if let Some(tx) = &self.done_tx {
                let _ = tx.send(ev);
            }
        }
    }

    fn lease_with_id(id: u64) -> FocusLease {
        let mut l = sample_lease();
        l.lease_id = id;
        l
    }

    #[test]
    fn async_downstream_returns_immediately_while_slow_sink_runs() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();
        let sink = SlowGateSink {
            log: Arc::clone(&log),
            delay: Duration::from_millis(120),
            entered_tx: None,
            gate: None,
            done_tx: Some(done_tx),
        };
        let mut ds = AsyncDownstream::new(Box::new(sink));
        let l1 = lease_with_id(1);

        let t0 = std::time::Instant::now();
        ds.apply(&l1);
        assert!(t0.elapsed() < Duration::from_millis(25), "apply must not block poll loop");

        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Apply(1));

        let t1 = std::time::Instant::now();
        ds.revoke(&l1);
        assert!(t1.elapsed() < Duration::from_millis(25), "revoke must not block poll loop");

        drop(ds);
        assert_eq!(*log.lock().unwrap(), vec![OpEvent::Apply(1), OpEvent::Revoke(1)]);
    }

    #[test]
    fn async_downstream_coalesces_rapid_acquire_revoke_without_stale_apply() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let sink = SlowGateSink {
            log: Arc::clone(&log),
            delay: Duration::ZERO,
            entered_tx: Some(entered_tx),
            gate: Some(Arc::clone(&gate)),
            done_tx: None,
        };
        let mut ds = AsyncDownstream::new(Box::new(sink));
        let (l1, l2, l3) = (lease_with_id(1), lease_with_id(2), lease_with_id(3));

        ds.apply(&l1);
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        // Worker is blocked inside apply(1); enqueue apply(2) -> apply(3) -> revoke(3).
        ds.apply(&l2);
        ds.apply(&l3);
        ds.revoke(&l3);

        {
            let mut open = gate.0.lock().unwrap();
            *open = true;
            gate.1.notify_all();
        }
        drop(ds);

        assert_eq!(
            *log.lock().unwrap(),
            vec![OpEvent::Apply(1), OpEvent::Revoke(1)],
            "unstarted coalesced apply(2)/apply(3) must not run after revoke(3)"
        );
    }

    #[test]
    fn async_downstream_supersede_revokes_old_before_applying_new() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();
        let sink = SlowGateSink {
            log: Arc::clone(&log),
            delay: Duration::ZERO,
            entered_tx: None,
            gate: None,
            done_tx: Some(done_tx),
        };
        let mut ds = AsyncDownstream::new(Box::new(sink));
        let (l1, l2) = (lease_with_id(1), lease_with_id(2));

        ds.apply(&l1);
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Apply(1));

        ds.apply(&l2);
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Revoke(1));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Apply(2));

        ds.revoke(&l2);
        drop(ds);

        assert_eq!(
            *log.lock().unwrap(),
            vec![
                OpEvent::Apply(1),
                OpEvent::Revoke(1),
                OpEvent::Apply(2),
                OpEvent::Revoke(2),
            ]
        );
    }

    #[test]
    fn async_downstream_same_lease_id_supersede_revokes_prev_and_refresh_preserves_force() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (done_tx, done_rx) = mpsc::channel();
        let sink = SlowGateSink {
            log: Arc::clone(&log),
            delay: Duration::ZERO,
            entered_tx: Some(entered_tx),
            gate: Some(Arc::clone(&gate)),
            done_tx: Some(done_tx),
        };
        let mut ds = AsyncDownstream::new(Box::new(sink));

        let mut l1 = lease_with_id(1);
        l1.game_jail = ("app-gm-u0".into(), 101);
        let mut l2 = lease_with_id(1);
        l2.game_jail = ("app-gm-u2".into(), 102);

        // 1. Apply L1 (`lease_id == 1`) and let worker complete it cleanly.
        ds.apply(&l1);
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        {
            let mut open = gate.0.lock().unwrap();
            *open = true;
            gate.1.notify_all();
        }
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Apply(1));

        // 2. While worker is blocked inside refresh(L1) with applied == Some(L1) (lease_id == 1),
        // enqueue apply(L2) (colliding lease_id == 1) followed by refresh(L2):
        // refresh(L2) must preserve force_apply=true, and same-lease_id supersede must
        // emit Revoke(1) before Apply(1) rather than Refresh(1) or [Apply(1), Apply(1)].
        {
            let mut open = gate.0.lock().unwrap();
            *open = false;
        }
        ds.refresh(&l1);
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);

        ds.revoke(&l1);
        ds.apply(&l2);
        ds.refresh(&l2);

        {
            let mut open = gate.0.lock().unwrap();
            *open = true;
            gate.1.notify_all();
        }
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Refresh(1));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Revoke(1));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Apply(1));

        // 3. Direct same-lease_id supersede (L2 -> L1, both lease_id = 1): must emit Revoke(1) before Apply(1).
        ds.revoke(&l2);
        ds.apply(&l1);
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Revoke(1));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap(), OpEvent::Apply(1));

        drop(ds);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                OpEvent::Apply(1),
                OpEvent::Refresh(1),
                OpEvent::Revoke(1),
                OpEvent::Apply(1),
                OpEvent::Revoke(1),
                OpEvent::Apply(1),
            ]
        );
    }

    #[test]
    fn gpu_broker_client_speaks_canonical_agbp_v1() {
        let dir = std::env::temp_dir().join(format!("moderamen-gpu-broker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("moderamen.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut hdr = [0u8; AGBP_HEADER_LEN];
            conn.read_exact(&mut hdr).unwrap();
            assert_eq!(&hdr[0..4], &AGBP_MAGIC);
            assert_eq!(u16::from_le_bytes([hdr[4], hdr[5]]), AGBP_VERSION);
            assert_eq!(u16::from_le_bytes([hdr[6], hdr[7]]), AGBP_OP_FOCUS_LEASE);
            let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
            let mut body = vec![0u8; len];
            conn.read_exact(&mut body).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["lease_id"], 77);
            assert_eq!(v["active_u0"][0]["jail_name"], "app-game-77");
            assert_eq!(v["active_u0"][0]["jail_gen"], 5);
            assert_eq!(v["occluded_u2"][0]["jail_name"], "app-bg-1");
            assert_eq!(v["evict_background_vram_bytes"], DEFAULT_VRAM_EVICT_TARGET_BYTES);

            // Reply OP_OK (0x0001), 0-byte payload.
            let mut ok = [0u8; AGBP_HEADER_LEN];
            ok[0..4].copy_from_slice(&AGBP_MAGIC);
            ok[4..6].copy_from_slice(&AGBP_VERSION.to_le_bytes());
            ok[6..8].copy_from_slice(&AGBP_OP_OK.to_le_bytes());
            conn.write_all(&ok).unwrap();

            // Expect OP_FOCUS_RELEASE (0x0202).
            conn.read_exact(&mut hdr).unwrap();
            assert_eq!(u16::from_le_bytes([hdr[6], hdr[7]]), AGBP_OP_FOCUS_RELEASE);
            let rlen = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
            let mut rbody = vec![0u8; rlen];
            conn.read_exact(&mut rbody).unwrap();
            let rv: serde_json::Value = serde_json::from_slice(&rbody).unwrap();
            assert_eq!(rv["lease_id"], 77);
            conn.write_all(&ok).unwrap();
        });

        let mut lease = lease_with_id(77);
        lease.game_jail = ("app-game-77".into(), 5);
        lease.background_jails = vec![("app-bg-1".into(), 9)];
        let mut client = GpuBrokerClient::new(&sock);
        client.apply(&lease);
        client.revoke(&lease);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
