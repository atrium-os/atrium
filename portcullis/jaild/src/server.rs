//! Request-handling loop. Single-threaded, multiplexed over kqueue;
//! one request → one response.
//!
//! No async runtime (smallest-TCB carve-out) and no per-connection
//! threads: requests are cheap and `PersistentState` is `&mut`, so one
//! thread serves every connection, one request per connection per round.
//!
//! ★ It used to handle each connection TO COMPLETION before accepting the
//! next. atrium-portcullisd-bootstrap holds one jaild connection for its whole
//! supervisor lifetime (every restart pdforks over it), so every other client
//! — portcullisd-daemon forwarding an aqueduct AttachMount — sat in the listen
//! backlog until the bootstrap exited. At boot the attach smoke timed out
//! ("timeout waiting for reply") and jaild accepted the daemon's connection
//! 54 s later, the instant the bootstrap logged "all services retired".

use std::collections::HashMap;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use sockmux::{LengthPrefixed, Mux};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use jaild_policy::{Policy, SysfilParams};
use log::{error, info, warn};

use crate::ffi::{self, JailCreateSpec};
use crate::protocol::{
    self, AttachMountRequest, CreateJailRequest, CreateJailResponse,
    DetachMountRequest, ExecSpec, GameModeNetQosRequest, GameModeRctlRequest, JailClass,
    JailSnapshotEntry, MountKind, NetQosTier, NetworkConfig, RctlLimits, ReapRequest, Request,
    Response, SetRctlRequest,
};
use crate::state::PersistentState;
use crate::validator;
use crate::JaildError;

/// Run the serve loop. Blocks until an unrecoverable error occurs.
///
/// Every connection stays registered with one kqueue. Bytes are buffered
/// per connection without blocking, so a client that sends half a frame —
/// or holds its connection idle for an hour — costs nobody else anything.
/// Each round dispatches at most ONE complete request per connection, so
/// a client pipelining requests cannot starve the rest.
///
/// `dry_run`: if true, the validator runs but `jail_set` is not
/// invoked — useful for testing the protocol path without
/// privileges.
///
/// `state_path`: path to the persistent state file. Atomically
/// replaced on every successful persistent create/remove. Loaded
/// once at startup; in-memory copy is the source of truth from
/// then on (the file is just a crash-recovery snapshot).
pub fn serve(
    listener:   &UnixListener,
    policy:     &Policy,
    dry_run:    bool,
    state_path: &Path,
) -> Result<(), JaildError> {
    let mut state = PersistentState::load(state_path)?;
    info!("jaild: ready (dry_run={dry_run}); state has {} known jail(s), \
           {} runtime mount(s)",
        state.jails.len(), state.runtime_mounts.len());

    /* Startup crash recovery: drop vanished routed networks and vanished jail
     * records FIRST, then unmount any orphan runtime/build mounts (in reverse
     * mount order) whose owning jail is no longer live. */
    if !dry_run {
        let before = state.routed_nets.len();
        let gone: Vec<crate::state::RoutedNet> = state.routed_nets.iter()
            .filter(|n| ffi::jail_id_by_name(&n.jail_name).is_none())
            .cloned().collect();
        for n in &gone {
            crate::routed::release_grants(&n.jail_name, n.slot, &n.tables);
            let _ = crate::routed::destroy(&n.epair_a);
            info!("jaild: reconcile released /30 slot {} of vanished jail {}", n.slot, n.jail_name);
        }
        state.routed_nets.retain(|n| !gone.iter().any(|g| g.jail_name == n.jail_name));
        if state.routed_nets.len() != before {
            if let Err(e) = state.save(state_path) { warn!("jaild: state save after net reconcile: {e}"); }
        }

        /* ★ And the JAIL records of jails that no longer exist. For persistent
         * jails (jid > 0) match by name AND jid; for exec'd jails (sentinel
         * jid 0) check whether a jail by that name is still running. */
        let before = state.jails.len();
        state.jails.retain(|j| {
            let live = if j.jid > 0 {
                ffi::jail_id_by_name(&j.name).is_some_and(|jid| jid == j.jid)
            } else {
                ffi::jail_id_by_name(&j.name).is_some()
            };
            if !live {
                info!("jaild: reconcile dropped record of vanished jail {} (jid {})", j.name, j.jid);
                let _ = ffi::remove_jail_rctl(&j.name);
                if policy.build_jails.as_ref().is_some_and(|b| j.name.starts_with(&b.name_prefix))
                    && !j.path.is_empty() && j.path != "/"
                {
                    let devdir = format!("{}/dev", j.path.trim_end_matches('/'));
                    let _ = unmount_with_retry(&devdir, "orphan devfs");
                }
            }
            live
        });
        if state.jails.len() != before {
            if let Err(e) = state.save(state_path) { warn!("jaild: state save after jail reconcile: {e}"); }
        }

        /* Reconcile runtime_mounts: any mount whose owning jail is no longer
         * in state.jails is an orphan from a pre-crash session — unmount it
         * in reverse order and drop the record once unmounted.
         * Spec: docs/spec/storage.md §6.2. */
        let known_jails: std::collections::HashSet<String> =
            state.jails.iter().map(|j| j.name.clone()).collect();
        let orphans: Vec<crate::state::RuntimeMount> = state.runtime_mounts.iter()
            .filter(|m| !known_jails.contains(&m.jail_name))
            .cloned()
            .collect();
        let mut unmounted = std::collections::HashSet::new();
        for m in orphans.iter().rev() {
            info!("jaild: reconcile orphan runtime mount jail={} dest={} (host {})",
                m.jail_name, m.dest, m.host_dest);
            if unmount_with_retry(&m.host_dest, "orphan").is_ok() {
                unmounted.insert((m.jail_name.clone(), m.host_dest.clone()));
            }
        }
        if !unmounted.is_empty() {
            let before = state.runtime_mounts.len();
            state.runtime_mounts.retain(|m| !unmounted.contains(&(m.jail_name.clone(), m.host_dest.clone())));
            let dropped = before - state.runtime_mounts.len();
            if let Err(e) = state.save(state_path) {
                warn!("jaild: state save after reconcile: {e}");
            }
            info!("jaild: reconcile dropped {dropped} orphan runtime mount(s)");
        }

        /* Clear any leftover Game Mode transient dummynet/pf/rctl state from
         * an unexpected jaild restart and restore stored manifest ceilings. */
        if !dry_run {
            for net in &state.routed_nets {
                if let Err(e) = crate::routed::load_anchor(&net.jail_name, &net.epair_a, net.slot, net.grants.as_ref()) {
                    warn!("jaild: startup reload anchor {}: {e}", net.jail_name);
                }
            }
            crate::routed::flush_gamemode_dummynet();
            let clear_all = RctlLimits {
                memoryuse_mb: Some(1),
                pcpu: Some(1),
                readbps: Some(1),
                writebps: Some(1),
                readiops: Some(1),
                writeiops: Some(1),
            };
            for j in &state.jails {
                if let Err(e) = ffi::restore_jail_rctl_limits(&j.name, &j.rctl_ceilings, &clear_all) {
                    warn!("jaild: startup rctl ceiling restore {}: {e}", j.name);
                }
            }
        }
    }

    let mut mux: Mux<LengthPrefixed> = Mux::new(listener.try_clone()?)?;
    let mut admit = |stream: UnixStream| -> Option<LengthPrefixed> {
        let peer_uid = peer_uid(&stream).unwrap_or(u32::MAX);
        info!("jaild: accepted conn (peer uid={peer_uid})");

        /* Caller-must-be-root check. portcullisd will be root
         * (it's started by jaild itself in the boot sequence). A non-
         * root caller is suspicious; refuse. */
        if peer_uid != 0 {
            warn!("non-root peer uid={peer_uid}; refusing");
            if let Ok(body) = serde_json::to_vec(&Response::Error {
                detail: "non-root peer".into(),
            }) {
                let _ = ffi::send_frame_with_optional_fd(stream.as_raw_fd(), &body, None);
            }
            return None;
        }
        /* Up to 3 + MAX_EXTRA_FDS descriptors per request for a one-shot's
         * stdio (ExecSpec::stdio) and what it passes on at 3, 4, ..., or up
         * to MAX_LISTEN_FDS for a service's listening sockets
         * (ExecSpec::listen; never combined with stdio). Every other request
         * must carry none — dispatch refuses them. */
        Some(LengthPrefixed::new(stream, protocol::MAX_FRAME_BYTES)
            .with_fds(protocol::MAX_LISTEN_FDS.max(3 + protocol::MAX_EXTRA_FDS)))
    };

    let mut leases = RuntimeLeases::default();
    loop {
        /* One request per connection per round; wake periodically while
         * transient Game Mode leases are armed so TTLs expire fail-closed. */
        let timeout = leases.poll_interval();
        for fd in mux.next_round_timeout(timeout, &mut admit)? {
            let Some(conn) = mux.session_mut(fd) else { continue };
            let served = match conn.take_frame_with_fds() {
                Ok(Some((body, fds))) => serve_request(conn.stream(), fd, &body, fds, policy,
                    dry_run, &mut state, state_path, &mut leases),
                Ok(None) => Ok(()),
                Err(e) => Err(JaildError::Io(e)),
            };
            if let Err(e) = served {
                warn!("connection closed with error: {e}");
                mux.close(fd);
            }
        }
        leases.sweep(&mux, &state, dry_run);
    }
}

/// Decode one request, dispatch it, and send the reply.
fn serve_request(
    stream:     &UnixStream,
    conn_fd:    RawFd,
    body:       &[u8],
    fds:        Vec<OwnedFd>,
    policy:     &Policy,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
    leases:     &mut RuntimeLeases,
) -> Result<(), JaildError> {
    let req: Request = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            let resp = Response::Error {
                detail: format!("malformed request: {e}"),
            };
            return send_response(stream.as_raw_fd(), &resp, &[]);
        }
    };

    /* dispatch returns any fds to pass via SCM_RIGHTS:
     * CreateJail-with-exec → [procdesc]; ExecInJail →
     * [procdesc, pty_master]; everything else → []. */
    let (resp, fds_to_attach) = dispatch(req, conn_fd, fds, policy, dry_run, state, state_path, leases);
    let sent = send_response(stream.as_raw_fd(), &resp, &fds_to_attach);

    /* Our copies are no longer needed once sent — the kernel keeps
     * the procdesc / pty alive while the receiver holds its copy. */
    for fd in fds_to_attach {
        let _ = ffi::close_fd(fd);
    }
    sent
}

fn dispatch(
    req:        Request,
    conn_fd:    RawFd,
    fds:        Vec<OwnedFd>,
    policy:     &Policy,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
    leases:     &mut RuntimeLeases,
) -> (Response, Vec<i32>) {
    /* ★ Descriptors are accepted for exactly one request shape — a CreateJail
     * whose exec asks for the caller's stdio — and then exactly three. Any
     * other request carrying them is refused rather than having them quietly
     * closed: a caller that sent a pipe is waiting on it. */
    let wants_stdio = matches!(&req,
        Request::CreateJail(r) if r.exec.as_ref().is_some_and(|e| e.stdio));
    /* ExecInJail with the caller's stdio takes exactly the three. */
    if matches!(&req, Request::ExecInJail(r) if r.stdio) {
        let n = fds.len();
        let Ok(std) = <[OwnedFd; 3]>::try_from(fds) else {
            return (Response::PolicyDenied {
                rule:   "exec_in_jail.stdio.fd_count".into(),
                detail: format!("exec stdio needs exactly 3 descriptors; got {n}"),
            }, Vec::new());
        };
        let Request::ExecInJail(r) = &req else { unreachable!("matched above") };
        return exec_in_jail_response(handle_exec_in_jail(r, Some(std), policy, dry_run, state));
    }
    /* ★ And a FUSE server's control socket (FuseServe::control, device-
     * assignment.md §4.8): exactly one descriptor, and it must be a socket,
     * which the server gets after its FUSE descriptors: fd 5 behind a
     * device and /dev/fuse, fd 4 behind /dev/fuse alone (a share server).
     * Nothing else rides along. */
    let fuse_control = !wants_stdio && matches!(&req,
        Request::CreateJail(r) if r.fuse.as_ref().is_some_and(|f| f.control));
    /* ★ And a service's listening sockets (ExecSpec::listen, fast-boot.md
     * §5): exactly as many as it names. Never with stdio or FUSE serving. */
    let listen_n = match &req {
        Request::CreateJail(r) => r.exec.as_ref().map_or(0, |e| e.listen.len()),
        _ => 0,
    };
    /* ★ And its readiness pipe (ExecSpec::ready, fast-boot.md §6.1), one
     * descriptor after the sockets; both ride in `listen` from here on. */
    let ready_n = match &req {
        Request::CreateJail(r) => r.exec.as_ref().map_or(0, |e| e.ready as usize),
        _ => 0,
    };
    if ready_n > 0 && (wants_stdio || matches!(&req, Request::CreateJail(r) if r.fuse.is_some())) {
        return (Response::PolicyDenied {
            rule:   "exec.ready.combined".into(),
            detail: "exec.ready cannot be combined with exec.stdio or fuse".into(),
        }, Vec::new());
    }
    if listen_n > 0 && (wants_stdio || matches!(&req, Request::CreateJail(r) if r.fuse.is_some())) {
        return (Response::PolicyDenied {
            rule:   "exec.listen.combined".into(),
            detail: "exec.listen cannot be combined with exec.stdio or fuse".into(),
        }, Vec::new());
    }
    let mut fds = fds;
    let listen: Vec<OwnedFd> = if listen_n + ready_n > 0 {
        if listen_n > protocol::MAX_LISTEN_FDS || fds.len() != listen_n + ready_n {
            return (Response::PolicyDenied {
                rule:   "exec.listen.fd_count".into(),
                detail: format!("exec.listen names {listen_n} socket(s) (at most {}) and exec.ready \
                                 {ready_n} pipe; the request carries {} descriptor(s)",
                                protocol::MAX_LISTEN_FDS, fds.len()),
            }, Vec::new());
        }
        std::mem::take(&mut fds)
    } else {
        Vec::new()
    };
    /* ★ And the device itself, already open (FuseServe::disk): the first
     * descriptor, before the control socket. fuse_prepare checks it. */
    let fuse_disk = !wants_stdio && matches!(&req,
        Request::CreateJail(r) if r.fuse.as_ref().is_some_and(|f| f.disk));
    let disk: Option<OwnedFd> = if fuse_disk {
        if fds.is_empty() {
            return (Response::PolicyDenied {
                rule:   "fuse.disk.fd_count".into(),
                detail: "fuse.disk needs the open device as the request's first descriptor".into(),
            }, Vec::new());
        }
        Some(fds.remove(0))
    } else {
        None
    };
    let control: Option<OwnedFd> = if fuse_control {
        match <[OwnedFd; 1]>::try_from(std::mem::take(&mut fds)) {
            Ok([fd]) if ffi::is_socket(&fd) => Some(fd),
            Ok(_) => return (Response::PolicyDenied {
                rule:   "fuse.control.not_socket".into(),
                detail: "fuse.control's descriptor must be a socket".into(),
            }, Vec::new()),
            Err(v) => return (Response::PolicyDenied {
                rule:   "fuse.control.fd_count".into(),
                detail: format!("fuse.control needs exactly 1 descriptor on the request; got {}", v.len()),
            }, Vec::new()),
        }
    } else {
        None
    };
    let stdio: Option<CallerFds> = if wants_stdio {
        /* ★ Past the three, a one-shot's caller may pass a few more (a
         * worker's codec or CDM sockets), placed at 3, 4, ... in the jail.
         * Not with a FUSE server, whose own descriptors sit there, and never
         * for an air-gapped build jail. */
        let has_fuse = matches!(&req, Request::CreateJail(r) if r.fuse.is_some());
        let is_build_claim = matches!(&req, Request::CreateJail(r) if validator::claims_build_jail(r, policy));
        if fds.len() < 3 || fds.len() > 3 + protocol::MAX_EXTRA_FDS || ((has_fuse || is_build_claim) && fds.len() > 3) {
            return (Response::PolicyDenied {
                rule:   "exec.stdio.fd_count".into(),
                detail: format!("exec.stdio needs 3 descriptors (stdin, stdout, stderr), and up to {} \
                                 more without fuse or build_jails, on the request; got {}", protocol::MAX_EXTRA_FDS, fds.len()),
            }, Vec::new());
        }
        let extra = fds.split_off(3);
        let std = <[OwnedFd; 3]>::try_from(fds).unwrap_or_else(|_| unreachable!("three checked above"));
        Some(CallerFds { std, extra })
    } else if fuse_control || (fuse_disk && fds.is_empty()) {
        None
    } else if !fds.is_empty() {
        return (Response::PolicyDenied {
            rule:   "fds.unexpected".into(),
            detail: format!("{} descriptor(s) sent with a request that takes none", fds.len()),
        }, Vec::new());
    } else {
        None
    };
    match req {
        Request::Ping => (Response::Ok, Vec::new()),

        Request::CreateJail(spec) => {
            match handle_create(&spec, stdio, FuseFds { control, disk }, listen, policy, dry_run, state, state_path) {
                Ok(CreateOutcome { resp, procdesc_fd, filtered }) => {
                    if !dry_run {
                        state.set_class(&spec.name, spec.class.clone(), spec.exec.is_none(), filtered);
                        if let Err(e) = state.save(state_path) { warn!("jaild: state save after class: {e}"); }
                    }
                    (Response::JailCreated(resp), procdesc_fd.into_iter().collect())
                }
                Err(JaildError::PolicyViolation { rule, detail }) => {
                    (Response::PolicyDenied { rule: rule.into(), detail }, Vec::new())
                }
                Err(JaildError::Syscall { name, errno, msg }) => {
                    (Response::SyscallFailed { name: name.into(), errno, msg }, Vec::new())
                }
                Err(other) => (Response::Error { detail: format!("{other}") }, Vec::new()),
            }
        }

        Request::ExecInJail(req) => exec_in_jail_response(handle_exec_in_jail(&req, None, policy, dry_run, state)),

        Request::JailInfo { name } => handle_jail_info(&name, state),

        Request::ListenInJail { name, port } => {
            exec_in_jail_response(handle_listen_in_jail(&name, port, dry_run, state))
        }

        Request::RemoveJail { jid, name } => {
            let removed_name = name.clone().or_else(|| {
                jid.and_then(|j| state.jails.iter().find(|r| r.jid == j).map(|r| r.name.clone()))
            });
            let (resp, fd) = handle_remove(jid, name, dry_run, state, state_path);
            if let Some(jname) = removed_name {
                leases.drop_jail(&jname, dry_run);
            }
            (resp, fd.into_iter().collect())
        }

        Request::AttachMount(req) => {
            (handle_attach_mount(req, policy, dry_run, state, state_path), Vec::new())
        }

        Request::DetachMount(req) => {
            (handle_detach_mount(req, policy, dry_run, state, state_path), Vec::new())
        }

        Request::Reap(req) => (handle_reap(req, policy, dry_run, state), Vec::new()),

        Request::SetRctl(req) => (handle_set_rctl(req, policy, dry_run, state, leases), Vec::new()),

        Request::AllocateNet { jail_name, mac, grants, fib } =>
            (handle_allocate_net(&jail_name, &mac, grants.as_ref(), fib, dry_run, state, state_path), Vec::new()),

        Request::ReleaseNet { jail_name } => {
            leases.net_qos.remove(&jail_name);
            if !dry_run && leases.net_qos.is_empty() {
                crate::routed::flush_gamemode_dummynet();
            }
            release_routed(&jail_name, state, state_path);
            (Response::Ok, Vec::new())
        }

        Request::SetListen { jail_name, listen } =>
            (handle_set_listen(&jail_name, listen, dry_run, state, state_path, leases), Vec::new()),

        Request::ListenTarget { jail_name, port } => (listen_target(state, &jail_name, port), Vec::new()),

        Request::ListenStats { jail_name } => {
            let r = match state.routed_nets.iter().find(|n| n.jail_name == jail_name) {
                None => Response::PolicyDenied { rule: "network.listen".into(), detail: format!("{jail_name} holds no network") },
                Some(n) => {
                    let lan: Vec<u16> = n.grants.iter().flat_map(|g| &g.listen)
                        .filter(|l| matches!(l.from, crate::protocol::ListenFrom::Lan { .. })).map(|l| l.port).collect();
                    let c = crate::listen::live(&jail_name) + crate::routed::lan_connections(n.slot, &lan);
                    Response::ListenStats { connections: u32::try_from(c).unwrap_or(u32::MAX) }
                }
            };
            (r, Vec::new())
        }

        Request::JailSnapshot => (handle_jail_snapshot(state, dry_run), Vec::new()),

        Request::SetGameModeRctl(req) => (
            handle_set_gamemode_rctl(req, conn_fd, policy, dry_run, state, leases),
            Vec::new(),
        ),

        Request::ClearGameModeRctl { jail_name, jail_gen } => (
            handle_clear_gamemode_rctl(&jail_name, jail_gen, dry_run, state, leases),
            Vec::new(),
        ),

        Request::SetGameModeNetQos(req) => (
            handle_set_gamemode_net_qos(req, conn_fd, dry_run, state, leases),
            Vec::new(),
        ),

        Request::ClearGameModeNetQos { jail_name, jail_gen } => (
            handle_clear_gamemode_net_qos(&jail_name, jail_gen, dry_run, state, leases),
            Vec::new(),
        ),
    }
}

/// Signal a jaild-created jail's processes — the memory governor's reclaim
/// cascade. Two independent gates: (1) the jail must be in jaild's own state, so
/// jaild can never signal the TCB or a jail it didn't create; (2)
/// `policy.resource_control.allow_reap` (the outer ceiling; the inner grant is
/// the governor's portcullisd capability). The signal set is already bounded by
/// `ReapSignal`. State is not mutated.
fn handle_reap(
    req:     ReapRequest,
    policy:  &Policy,
    dry_run: bool,
    state:   &PersistentState,
) -> Response {
    if !policy.resource_control.allow_reap {
        return Response::PolicyDenied {
            rule:   "reap.disabled".into(),
            detail: "policy.resource_control.allow_reap = false".into(),
        };
    }
    let jail = match state.jails.iter().find(|j| j.name == req.jail_name) {
        Some(j) => j.clone(),
        None => return Response::PolicyDenied {
            rule:   "reap.unknown_jail".into(),
            detail: format!("no jail named {:?} in jaild state — refusing to \
                             signal a jail jaild did not create", req.jail_name),
        },
    };
    /* Resolve the LIVE jid by name. Exec'd (persist=0) jails — every
     * governor-managed app jail — are recorded with sentinel jid 0
     * (the real jid is assigned in the pdfork-child, never returned to
     * the parent), so reaping by `jail.jid` would hit jail_attach(0).
     * The state lookup above is the authorization gate ("jaild created
     * this name"); this is the actual attach target. None = the jail
     * isn't running, so there is nothing to signal. */
    let live_jid = match ffi::jail_id_by_name(&jail.name) {
        Some(j) => j,
        None => return Response::SyscallFailed {
            name:  "jail_id_by_name".into(),
            errno: 0,
            msg:   format!("jail {:?} is not currently running", jail.name),
        },
    };
    if dry_run {
        info!("[dry-run] reap jail {} (jid {}) signal {:?}",
            jail.name, live_jid, req.signal);
        return Response::Ok;
    }
    match ffi::reap_jail(live_jid, req.signal.signum()) {
        Ok(()) => {
            info!("reaped jail {} (jid {}) with {:?}", jail.name, live_jid, req.signal);
            Response::Ok
        }
        Err(e) => Response::SyscallFailed {
            name:  "reap_jail".into(),
            errno: e.raw_os_error().unwrap_or(0),
            msg:   format!("{e}"),
        },
    }
}

/// The bounds and gates on create-time rctl limits. Pure apart from the
/// racct probe, so the refusals are unit-testable.
pub(crate) fn check_rctl_limits(l: &crate::protocol::RctlLimits, policy: &Policy) -> Result<(), JaildError> {
    if let Some(mb) = l.memoryuse_mb {
        if !(16..=1 << 20).contains(&mb) {
            return Err(JaildError::PolicyViolation { rule: "rctl.memoryuse.range",
                detail: format!("memoryuse {mb} MiB is outside 16 MiB..1 TiB") });
        }
    }
    if let Some(p) = l.pcpu {
        if !(1..=6400).contains(&p) {
            return Err(JaildError::PolicyViolation { rule: "rctl.pcpu.range",
                detail: format!("pcpu {p}% is outside 1..6400") });
        }
    }
    if !policy.resource_control.allow_rctl {
        return Err(JaildError::PolicyViolation { rule: "rctl.disabled",
            detail: "a limit was requested and policy.resource_control.allow_rctl = false".into() });
    }
    if !ffi::racct_enabled() {
        return Err(JaildError::PolicyViolation { rule: "rctl.racct_disabled",
            detail: "a limit was requested and kern.racct.enable is 0; RACCT is a loader \
                     tunable, so this machine cannot enforce one until it reboots with \
                     kern.racct.enable=1".into() });
    }
    Ok(())
}

/// Set a jaild-created jail's RCTL `memoryuse` cap — the memory federation
/// budgeter. Same two gates as Reap (`allow_rctl`). State is not mutated.
fn handle_set_rctl(
    req:     SetRctlRequest,
    policy:  &Policy,
    dry_run: bool,
    state:   &PersistentState,
    leases:  &RuntimeLeases,
) -> Response {
    if !policy.resource_control.allow_rctl {
        return Response::PolicyDenied {
            rule:   "rctl.disabled".into(),
            detail: "policy.resource_control.allow_rctl = false".into(),
        };
    }
    let jail = match state.jails.iter().find(|j| j.name == req.jail_name) {
        Some(j) => j.clone(),
        None => return Response::PolicyDenied {
            rule:   "rctl.unknown_jail".into(),
            detail: format!("no jail named {:?} in jaild state", req.jail_name),
        },
    };
    if jail.is_build
        || policy.build_jails.as_ref().is_some_and(|b| jail.name.starts_with(&b.name_prefix))
    {
        return Response::PolicyDenied {
            rule:   "rctl.build_jail".into(),
            detail: format!("jail {:?} is a disposable build jail; runtime SetRctl is forbidden", req.jail_name),
        };
    }
    let active_gm = leases
        .active_rctl(&jail.name, jail.jail_gen, Instant::now())
        .map(|o| &o.limits);
    let mut ceilings = jail.rctl_ceilings.clone();
    if ceilings.memoryuse_mb.is_none() {
        ceilings.memoryuse_mb = jail.memory_ceiling_mb;
    }
    let effective = effective_set_rctl(&ceilings, &req, active_gm);
    let mb = effective.memoryuse_mb.unwrap_or(req.memoryuse_mb);
    if dry_run {
        info!(
            "[dry-run] set rctl jail {} memoryuse={}M pcpu={:?} readbps={:?} writebps={:?}",
            jail.name, mb, effective.pcpu, effective.readbps, effective.writebps
        );
        return Response::Ok;
    }
    match ffi::set_jail_rctl_limits(&jail.name, &effective) {
        Ok(()) => {
            info!("set rctl jail {} memoryuse={}M (sigkill){}{}", jail.name, mb,
                  if mb < req.memoryuse_mb { " [clamped to its creation/lease ceiling]" } else { "" },
                  effective.pcpu.map(|p| format!(" pcpu={p}% (deny)")).unwrap_or_default());
            Response::Ok
        }
        Err(e) => Response::SyscallFailed {
            name:  "set_jail_rctl".into(),
            errno: e.raw_os_error().unwrap_or(0),
            msg:   format!("{e}"),
        },
    }
}

/// Apply a runtime nullfs/tmpfs mount to a live jail's chroot
/// path. Source goes through the same allow-list as create-time
/// mounts. Dest is in-jail; we resolve to host-side as
/// `<jail.path>/<dest>`. The mount lands in the host's mount
/// table; the jailed processes see it because vnode lookup goes
/// through the same tree.
fn handle_attach_mount(
    req:        AttachMountRequest,
    policy:     &Policy,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
) -> Response {
    /* Find the jail in state. Without it we don't know the
     * chroot path and can't compute the host-side mount target. */
    let jail = match state.jails.iter().find(|j| j.name == req.jail_name) {
        Some(j) => j.clone(),
        None => {
            return Response::PolicyDenied {
                rule:   "attach.unknown_jail".into(),
                detail: format!("no jail named {:?} in jaild state", req.jail_name),
            };
        }
    };
    if jail.path.is_empty() {
        return Response::PolicyDenied {
            rule:   "attach.no_jail_path".into(),
            detail: format!("jail {:?} has no recorded path (V1 state file?); \
                             recreate the jail to enable AttachMount", req.jail_name),
        };
    }
    if policy.build_jails.as_ref().is_some_and(|b| jail.name.starts_with(&b.name_prefix)) {
        return Response::PolicyDenied {
            rule:   "attach.build_jail".into(),
            detail: format!("jail {:?} is a disposable build jail; runtime mounts are forbidden", req.jail_name),
        };
    }

    /* Validate source against the same mount allow-list used at
     * create time. Reuses validator::validate_mount via a one-mount
     * MountSpec. */
    let mount = protocol::MountSpec { noexec: false,
        source:  req.source.clone(),
        dest:    req.dest.clone(),
        kind:    req.mount_kind,
        size_mb: req.size_mb,
        owner: None,
    };
    if let Err(e) = validator::validate_mount_for_runtime(policy, &mount) {
        return match e {
            JaildError::PolicyViolation { rule, detail } =>
                Response::PolicyDenied { rule: rule.into(), detail },
            other => Response::Error { detail: format!("{other}") },
        };
    }

    /* Resolve in-jail dest → host-side path. dest is expected to
     * start with '/'; strip exactly one leading '/' to make join
     * append rather than absolute-replace. */
    let rel_dest = req.dest.trim_start_matches('/');
    let host_dest = std::path::Path::new(&jail.path).join(rel_dest);
    let host_dest_str = host_dest.to_string_lossy().into_owned();

    /* Refuse double-attach on the same dest. */
    if state.runtime_mounts.iter().any(|m|
        m.jail_name == req.jail_name && m.dest == req.dest)
    {
        return Response::PolicyDenied {
            rule:   "attach.already_attached".into(),
            detail: format!("{:?} already has a runtime mount at {:?}",
                req.jail_name, req.dest),
        };
    }

    if dry_run {
        info!("jaild: dry-run AttachMount jail={} {:?} {} -> {} (host {})",
            req.jail_name, req.mount_kind, req.source, req.dest, host_dest_str);
        return Response::Ok;
    }

    /* Under /atrium, the folders on the way are root's only while /atrium
     * is the root-owned tmpfs portcullisd gives every app jail: an app's
     * own /atrium (an older launch) can hold its links and folders. */
    if rel_dest == "atrium" || rel_dest.starts_with("atrium/") {
        use std::os::unix::fs::MetadataExt;
        let a = std::path::Path::new(&jail.path).join("atrium");
        let root_dev = std::fs::symlink_metadata(&jail.path).map(|m| m.dev()).ok();
        match std::fs::symlink_metadata(&a) {
            // A mount point (another device than the root) can't be renamed,
            // so a root-owned folder of the bundle's can't stand in for it.
            Ok(md) if md.is_dir() && md.uid() == 0 && md.mode() & 0o022 == 0 && Some(md.dev()) != root_dev => {}
            other => return Response::PolicyDenied { rule: "attach.atrium_not_root".into(),
                detail: format!("{}: not a root-owned folder others can't write ({other:?})", a.display()) },
        }
    }

    /* mkdir -p the host-side dest, never through a link out of the jail's
     * root, and refuse a dest that resolves outside it: the jail is running
     * and its processes can plant links (dirs_under). A link swapped in
     * between this check and nmount is still followed; jaild has no
     * descriptor-relative mount to close that. */
    if let Err(e) = dirs_under(std::path::Path::new(&jail.path), &host_dest) {
        return Response::PolicyDenied { rule: "attach.dest".into(), detail: format!("{host_dest_str}: {e}") };
    }
    match (std::fs::canonicalize(&jail.path), std::fs::canonicalize(&host_dest)) {
        (Ok(r), Ok(d)) if d.starts_with(&r) => {}
        (r, d) => return Response::PolicyDenied { rule: "attach.dest".into(),
            detail: format!("{host_dest_str} does not resolve inside the jail root ({r:?}, {d:?})") },
    }

    let mount_res = match req.mount_kind {
        MountKind::RoNullfs => ffi::nullfs_mount(&req.source, &host_dest_str, true, ffi::MountFlags::default()),
        MountKind::RwNullfs => ffi::nullfs_mount(&req.source, &host_dest_str, false, ffi::MountFlags::default()),
        MountKind::Tmpfs    => ffi::tmpfs_mount(
            &host_dest_str, req.size_mb.unwrap_or(policy.mount_sources.max_tmpfs_mb), None, ffi::MountFlags::default()),
    };
    if let Err(e) = mount_res {
        return Response::SyscallFailed {
            name:  "nmount".into(),
            errno: e.raw_os_error().unwrap_or(-1),
            msg:   format!("AttachMount {:?} {} -> {host_dest_str}: {e}",
                req.mount_kind, req.source),
        };
    }

    let kind_str = match req.mount_kind {
        MountKind::RoNullfs => "ro_nullfs",
        MountKind::RwNullfs => "rw_nullfs",
        MountKind::Tmpfs    => "tmpfs",
    };
    state.add_runtime_mount(&req.jail_name, &req.source, &req.dest,
        kind_str, &host_dest_str);

    /* Transactional: if state.save fails, we have a kernel-side
     * mount with no on-disk record, which would leak forever
     * (DetachMount only knows about state-tracked mounts).
     * Roll back the mount and tell the caller the operation
     * failed. The detach reconciliation we built for jaild
     * crashes wouldn't help here because the jail still exists. */
    if let Err(e) = state.save(state_path) {
        error!("jaild: state save after AttachMount failed ({e}); \
                rolling back the mount");
        state.runtime_mounts.retain(|m|
            !(m.jail_name == req.jail_name && m.dest == req.dest));
        if let Err(e) = ffi::unmount_at(&host_dest_str, 0) {
            warn!("jaild: rollback unmount {host_dest_str}: {e}");
        }
        return Response::SyscallFailed {
            name:  "state_save".into(),
            errno: -1,
            msg:   format!("persist runtime mount: {e}; rolled back"),
        };
    }
    info!("jaild: AttachMount jail={} {} {} -> {host_dest_str}",
        req.jail_name, kind_str, req.source);
    Response::Ok
}

/// Undo an AttachMount. Idempotent: a dest that isn't in state
/// (or whose unmount returns EINVAL = not-mounted) folds to Ok.
fn handle_detach_mount(
    req:        DetachMountRequest,
    policy:     &Policy,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
) -> Response {
    if policy.build_jails.as_ref().is_some_and(|b| req.jail_name.starts_with(&b.name_prefix)) {
        return Response::PolicyDenied {
            rule:   "detach.build_jail".into(),
            detail: format!("jail {:?} is a disposable build jail; runtime DetachMount is forbidden", req.jail_name),
        };
    }
    let host_dest = match state.remove_runtime_mount(&req.jail_name, &req.dest) {
        Some(p) => p,
        None    => {
            info!("jaild: DetachMount no record (idempotent ok) jail={} dest={}",
                req.jail_name, req.dest);
            return Response::Ok;
        }
    };

    if dry_run {
        info!("jaild: dry-run DetachMount jail={} dest={} host={}",
            req.jail_name, req.dest, host_dest);
        // Re-add for symmetry — dry run shouldn't mutate.
        state.runtime_mounts.push(crate::state::RuntimeMount {
            jail_name:        req.jail_name.clone(),
            source:           String::new(),
            dest:              req.dest.clone(),
            kind:              String::new(),
            host_dest:         host_dest.clone(),
            attached_at_unix:  0,
        });
        return Response::Ok;
    }

    let flags = if req.force { libc::MNT_FORCE } else { 0 };
    if host_dest.contains('\0') {
        return Response::Error { detail: "NUL in host_dest".into() };
    }
    /* By the file system's id, not the path: a lookup would ask a wedged
     * FUSE server for its root and hold jaild (ffi::unmount_at). */
    if let Err(e) = ffi::unmount_at(&host_dest, flags) {
        // EINVAL = "not a mount" → fold to Ok (already gone).
        if e.raw_os_error() != Some(libc::EINVAL) {
            warn!("jaild: DetachMount unmount {host_dest}: {e}");
            return Response::SyscallFailed {
                name:  "unmount".into(),
                errno: e.raw_os_error().unwrap_or(-1),
                msg:   format!("{e}"),
            };
        }
    }
    if let Err(e) = state.save(state_path) {
        warn!("jaild: state save after DetachMount: {e}");
    }
    info!("jaild: DetachMount jail={} dest={} (host {})",
        req.jail_name, req.dest, host_dest);
    Response::Ok
}

/// Internal carrier so handle_create can return both the JSON
/// response body AND a procdesc fd to attach via SCM_RIGHTS.
struct CreateOutcome {
    resp:        CreateJailResponse,
    procdesc_fd: Option<i32>,
    /// The jail got a system call filter: none of its processes dump.
    filtered:    bool,
}

/// Handle a RemoveJail request. Cleans up any associated lo0
/// alias regardless of whether the kernel jail still exists.
/// Idempotent: missing jid/name/jail/alias all fold to Ok.
/// A persistent record whose jail the kernel no longer has (removed behind
/// jaild's back, or gone with a crash): release what it held (rctl rules,
/// its network, mounts) and drop it, so the name can be made again. Its jid
/// is cleared first, so nothing is removed by a number the kernel may have
/// given another jail since; the kernel is asked by name only.
fn forget_vanished(name: &str, state: &mut PersistentState, state_path: &Path) -> Result<(), JaildError> {
    let mut left = state.jails.iter().filter(|r| r.name == name).count();
    while left > 0 && state.has_name(name) {
        for r in state.jails.iter_mut().filter(|r| r.name == name) {
            r.jid = 0;
        }
        warn!("jaild: {name}: the kernel has no such jail; dropping the record it outlived");
        match handle_remove(None, Some(name.to_string()), false, state, state_path).0 {
            Response::Ok => {}
            other => {
                return Err(JaildError::PolicyViolation {
                    rule:   "name.duplicate",
                    detail: format!("{name:?}'s jail is gone but its record could not be released: {other:?}"),
                });
            }
        }
        left -= 1;
    }
    Ok(())
}

fn handle_remove(
    jid:        Option<i32>,
    name:       Option<String>,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
) -> (Response, Option<i32>) {
    /* Look up the state record (if any) so we can clean up
     * its lo0 alias. We accept either jid OR name. */
    let record_idx = match (jid, &name) {
        (Some(j), _) => state.jails.iter().position(|r| r.jid == j),
        (None, Some(n)) => state.jails.iter().position(|r| &r.name == n),
        (None, None) => {
            return (Response::Error {
                detail: "RemoveJail requires jid OR name".into(),
            }, None);
        }
    };

    if dry_run {
        info!("jaild: dry-run RemoveJail jid={jid:?} name={name:?}");
        if let Some(i) = record_idx { state.jails.remove(i); }
        return (Response::Ok, None);
    }

    /* ★ rctl rules go with the jail, ALWAYS — by the record's name or the
     * requested one, whether or not jaild set them (memfed's SetRctl rules
     * live here too). They are keyed by name, so one left behind would cap
     * the next jail to reuse it, and before this nothing removed them. */
    let rule_name = record_idx.map(|i| state.jails[i].name.clone()).or_else(|| name.clone());
    if let Some(n) = rule_name.as_deref() {
        if let Err(e) = ffi::remove_jail_rctl(n) { warn!("jaild: RemoveJail rctl rules for {n}: {e}"); }
    }

    /* Capture alias + path info before we drop the record. */
    let alias_addr = record_idx.and_then(|i| state.jails[i].lo0_alias.clone());
    let fuse_mount = record_idx.and_then(|i| state.jails[i].fuse_mount.clone());
    let jail_path = record_idx.map(|i| state.jails[i].path.clone());

    /* Resolve the jid for the actual jail_remove syscall. Exec'd jails are
     * recorded with sentinel jid 0 in state, so if one is still running
     * (e.g. a timed-out build jail being torn down) look up its live jid by
     * name so jail_remove kills it atomically; if it already exited,
     * jail_id_by_name returns None and RemoveJail stays idempotent. */
    let kernel_jid = match (jid, record_idx) {
        (Some(j), _) => Some(j),
        (None, Some(i)) => Some(state.jails[i].jid)
            .filter(|&j| j > 0)
            .or_else(|| ffi::jail_id_by_name(&state.jails[i].name)),
        _ => None,
    };

    if let Some(j) = kernel_jid {
        if let Err(e) = ffi::remove_jail(j) {
            return (Response::SyscallFailed {
                name:  "jail_remove".into(),
                errno: e.raw_os_error().unwrap_or(-1),
                msg:   format!("{e}"),
            }, None);
        }
    }

    /* Unmount the per-jail devfs mounted at create (handle_create) for real-root
     * jails — the jail is gone, but the host mount at <root>/dev would otherwise
     * leak. Best-effort; EINVAL (= not mounted) is the idempotent no-op. */
    if let Some(p) = jail_path.as_deref() {
        if p != "/" && !p.is_empty() {
            let devdir = format!("{}/dev", p.trim_end_matches('/'));
            let _ = unmount_with_retry(&devdir, "RemoveJail devfs");
        }
    }
    info!("jaild: RemoveJail {} (jid {}): removed", name.as_deref().or(rule_name.as_deref()).unwrap_or("?"),
          kernel_jid.map_or("none".to_string(), |j| j.to_string()));

    /* A FUSE mount jaild made for the jail: forced, since its server is gone
     * (or going) and a reader may still hold a file open on it. */
    if let Some(m) = fuse_mount.as_deref() {
        ffi::unmount_force_quiet(m);
        let _ = std::fs::remove_dir(m);
    }

    /* ★ A Routed jail's network: destroy its epair and free the /30. The jail
     * is gone (or going), so its end has returned to the host's vnet, and
     * destroying the host end takes both. */
    if let Some(name) = name.clone().or_else(|| record_idx.map(|i| state.jails[i].name.clone())) {
        release_routed(&name, state, state_path);
    }

    /* Drop the lo0 alias if any. */
    if let Some(addr) = alias_addr {
        if let Err(e) = ffi::ifconfig_lo0_alias_del(&addr) {
            warn!("jaild: ifconfig -alias {addr}: {e}");
            /* Don't fail the response — the jail is gone, alias
             * cleanup is best-effort. Log and move on. */
        }
    }

    /* Drop the state entry. */
    let jail_name_for_runtime_cleanup = if let Some(i) = record_idx {
        let n = state.jails[i].name.clone();
        state.jails.remove(i);
        Some(n)
    } else {
        name.clone()
    };

    /* Drop any runtime or build-jail mounts that targeted this jail, in
     * reverse mount order with brief EBUSY retries while the last processes
     * drain. Any mount that still failed to unmount stays recorded so startup
     * orphan reconciliation retries it cleanly. */
    let mut dropped_mounts = 0usize;
    if let Some(jname) = &jail_name_for_runtime_cleanup {
        let to_drop: Vec<crate::state::RuntimeMount> = state.runtime_mounts.iter()
            .filter(|m| &m.jail_name == jname)
            .cloned()
            .collect();
        let mut unmounted = std::collections::HashSet::new();
        for m in to_drop.iter().rev() {
            if unmount_with_retry(&m.host_dest, "RemoveJail runtime-mount").is_ok() {
                unmounted.insert(m.host_dest.clone());
            }
        }
        if !unmounted.is_empty() {
            let before = state.runtime_mounts.len();
            state.runtime_mounts.retain(|m| !(&m.jail_name == jname && unmounted.contains(&m.host_dest)));
            dropped_mounts = before - state.runtime_mounts.len();
            info!("jaild: RemoveJail dropped {dropped_mounts} runtime mount(s) for {jname}");
        }
    }

    if record_idx.is_some() || dropped_mounts > 0 || !state.runtime_mounts.is_empty() {
        if let Err(e) = state.save(state_path) {
            warn!("jaild: state save after remove: {e}");
        }
    }

    (Response::Ok, None)
}

/// Unmount `path`, retrying briefly on `EBUSY` while a just-removed jail's
/// last processes exit. `EINVAL` (not mounted) folds to `Ok(())`.
fn unmount_with_retry(path: &str, label: &str) -> Result<(), std::io::Error> {
    let mut tries = 0;
    loop {
        match ffi::unmount_at(path, 0) {
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && tries < 10 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => return Ok(()),
            Err(e) => {
                warn!("jaild: {label} unmount {path} (after {tries} tries): {e}");
                return Err(e);
            }
            Ok(()) => return Ok(()),
        }
    }
}

/// What a one-shot's caller passed: its stdio, and up to
/// [`protocol::MAX_EXTRA_FDS`] more for the program at 3, 4, ...
struct CallerFds {
    std:   [OwnedFd; 3],
    extra: Vec<OwnedFd>,
}

/// One line per island Start stage for scripts/navigator-i5-start-trace.sh
/// (navigator-islands.md §I5): CLOCK_MONOTONIC is one clock for every
/// process and jail on the machine, so the stages line up across daemons.
fn start_trace(who: &str, stage: &str, tag: &str) {
    eprintln!("start-trace {who} {stage} mono_us={} pid={} {tag}", ffi::monotonic_us(), std::process::id());
}

/// The descriptors a FUSE server's caller sent: its control socket and
/// the open device (FuseServe::control, FuseServe::disk).
#[derive(Default)]
struct FuseFds {
    control: Option<OwnedFd>,
    disk:    Option<OwnedFd>,
}

fn handle_create(
    req:        &CreateJailRequest,
    stdio:      Option<CallerFds>,
    fuse_fds:   FuseFds,
    listen:     Vec<OwnedFd>,
    policy:     &Policy,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
) -> Result<CreateOutcome, JaildError> {
    let engine = req.name.contains("navigator-engine");
    if engine { start_trace("jaild", "create-begin", &req.name) }
    validator::validate_create(req, policy)?;
    validator::validate_class_identity(req, &crate::identity::HostIdentity)?;
    if let Some(exec) = &req.exec {
        let n = exec.listen.len().min(listen.len());
        check_listen(req, &exec.listen, &listen[..n])?;
        if exec.ready {
            match listen.get(n).map(|fd| ffi::is_write_pipe(fd)) {
                Some(Ok(true)) => {}
                _ => return Err(JaildError::PolicyViolation {
                    rule:   "exec.ready",
                    detail: "exec.ready's descriptor must be a pipe open for writing".into(),
                }),
            }
        }
    }
    // The filter the kernel will hold for the jail's whole life
    // (jail-sysfil.md §5.3), resolved once here from the policy.
    let sysfil = validator::resolve_sysfil(req, policy)?;
    let sysfil = validator::sysfil_on_this_kernel(req, policy, sysfil, ffi::sysfil_supported())?;
    let sysfil = sysfil.as_ref();

    /* Persistent-jail name uniqueness: refuse to step on an
     * existing record. (The kernel would reject the duplicate
     * name anyway, but its error is less helpful than ours.)
     * Exec'd jails skip this — they share a name across many
     * launches, none of which we track. */
    if req.exec.is_none() && state.has_name(&req.name) && !dry_run && ffi::jail_id_by_name(&req.name).is_none() {
        // A jail that was removed lingers as dying while its mounts and
        // sockets drain: it still holds the name's mounts, so wait for it
        // to be gone, briefly (jaild serves one request at a time, so a long
        // wait would stall everyone), else refuse and let the caller retry.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while ffi::jail_id_by_name_or_dying(&req.name).is_some() {
            if std::time::Instant::now() >= deadline {
                return Err(JaildError::PolicyViolation {
                    rule:   "name.duplicate",
                    detail: format!("{:?}'s old jail is still going away; try again", req.name),
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        forget_vanished(&req.name, state, state_path)?;
    }
    if req.exec.is_none() && state.has_name(&req.name) {
        return Err(JaildError::PolicyViolation {
            rule:   "name.duplicate",
            detail: format!(
                "persistent jail named {:?} already exists in jaild state",
                req.name),
        });
    }

    /* ★ rctl limits are checked BEFORE dry-run and applied before anything
     * exists: rctl accepts a rule for a jail NAME ahead of the jail, so the
     * entry is capped from its first instruction. A limit jaild cannot apply
     * is a refusal — creating the jail uncapped would hand the caller a
     * worker it believes is bounded and is not. */
    let build_rctl = if validator::claims_build_jail(req, policy) {
        Some(validator::validate_build_jail(req, policy)?)
    } else {
        None
    };
    let is_build = build_rctl.is_some();
    if is_build && (state.has_name(&req.name) || ffi::jail_id_by_name(&req.name).is_some()) {
        return Err(JaildError::PolicyViolation {
            rule:   "build_jail.duplicate",
            detail: format!("build jail {:?} is already active; remove it before reusing this name", req.name),
        });
    }
    let limits = req.rctl.clone().filter(|l| !l.is_empty());
    let perm_ceilings = build_rctl
        .as_ref()
        .map(|br| RctlLimits {
            memoryuse_mb: Some(br.memoryuse_mb),
            pcpu: Some(br.pcpu),
            ..Default::default()
        })
        .or_else(|| limits.clone());
    if let Some(l) = &limits {
        check_rctl_limits(l, policy)?;
    }

    if dry_run {
        info!(
            "jaild: dry-run CreateJail name={} path={} mounts={} exec={}",
            req.name, req.path, req.mounts.len(),
            req.exec.is_some());
        return Ok(CreateOutcome {
            resp: CreateJailResponse {
                jid: 99, pid: 0, procdesc_attached: false, jail_gen: 1,
            },
            procdesc_fd: None,
            filtered: false,
        });
    }

    /* A class that may fork: the validator held its memory limit to the
     * policy's ceiling, and the process count is the policy's alone. */
    let fork_maxproc = match &req.syscall_profile {
        Some(name) => validator::fork_ceilings(req, policy, name)?.map(|l| l.maxproc),
        None => None,
    };
    if let Some(l) = &limits {
        let mut rules = match &build_rctl {
            Some(br) => br.rctl_rules(&req.name).map_err(|detail| JaildError::PolicyViolation {
                rule: "rctl.name", detail })?,
            None => ffi::rctl_rules(&req.name, l).map_err(|e| JaildError::PolicyViolation {
                rule: "rctl.name", detail: e.to_string() })?,
        };
        if let Some(n) = fork_maxproc {
            rules.push(format!("jail:{}:maxproc:deny={n}", req.name));
        }
        /* The commit limit, for a jail with a memory limit (not a build
         * jail: a compiler's limits are Fabrica's own). */
        if let (None, Some(mb)) = (&build_rctl, l.memoryuse_mb) {
            let commit = policy.commit_limit_mb(req.syscall_profile.as_deref(), mb)
                .map_err(|detail| JaildError::PolicyViolation { rule: "resource_control.commit_percent", detail })?;
            if let Some(c) = commit {
                rules.push(ffi::commit_rule(&req.name, c).map_err(|e| JaildError::PolicyViolation {
                    rule: "rctl.name", detail: e.to_string() })?);
            }
        }
        /* A run that died may have left rules under this name: they would
         * otherwise stack with ours or outlive them. */
        let _ = ffi::remove_jail_rctl(&req.name);
        if let Err(e) = ffi::add_rctl_rules(&rules) {
            let _ = ffi::remove_jail_rctl(&req.name);
            return Err(JaildError::Syscall { name: "rctl", errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}") });
        }
        info!("jaild: rctl for {}: {}", req.name, rules.join(", "));
    }

    /* Apply lo0 alias on the host BEFORE jail_set, so the
     * address exists at the moment the kernel binds it to the
     * jail. Cleanup on RemoveJail (handle_remove). */
    let lo0_alias = match &req.network {
        NetworkConfig::Lo0Alias { addr } => {
            ffi::ifconfig_lo0_alias_add(addr).map_err(|e| {
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                JaildError::Syscall {
                    name:  "ifconfig",
                    errno: e.raw_os_error().unwrap_or(-1),
                    msg:   format!("{e}"),
                }
            })?;
            Some(addr.clone())
        }
        _ => None,
    };
    let ip4_addr_no_cidr = lo0_alias.as_ref().map(|a| ffi::strip_cidr_suffix(a));
    /* ip4=inherit (validated against the allowlist already): share the host
     * stack. Mutually exclusive with lo0_alias above. */
    let ip4_inherit = matches!(req.network, NetworkConfig::Inherit);

    /* Per-jail DEVICE isolation (§9.1 KNOWN GAP). Mount a fresh devfs at the
     * jail's own <root>/dev with the ruleset, so the jail sees only the granted
     * nodes instead of the full host /dev. FreeBSD shares the mount namespace,
     * so the parent mounting <root>/dev is visible to the jail (rooted at
     * <root>); do it before jail creation/exec so /dev is ready. ONLY for jails
     * with a REAL root — with path="/" the jail's /dev IS the host's, and
     * mounting devfs there would clobber it, so those stay on the host devfs
     * (the documented bring-up exposure) until the per-jail-root migration. */
    /* The root itself. Mount destinations get created under it by the exec
     * child, which creates the root as a side effect — but a jail with no
     * mounts (a persistent jail with no exec) has nothing to do that, and
     * jail_set on a missing path is ENOENT. path="/" is refused by the
     * validator, so every root here is a real per-jail directory. */
    if let Err(e) = std::fs::create_dir_all(&req.path) {
        if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
        if let Some(addr) = &lo0_alias {
            let _ = ffi::ifconfig_lo0_alias_del(addr);
        }
        return Err(JaildError::Syscall {
            name:  "mkdir",
            errno: e.raw_os_error().unwrap_or(-1),
            msg:   format!("mkdir -p {}: {e}", req.path),
        });
    }

    if req.devfs_ruleset != 0 {
        /* ★★★ FAIL CLOSED on a ruleset the kernel does not have. The policy
         * allow-list says which ids MAY be used; it cannot say whether the
         * operator ever loaded them, and a devfs mounted with an unloaded id
         * hides nothing — the jail gets the host's whole /dev, raw disks and
         * kmem included (measured; see ffi::devfs_ruleset_has_rules). Refusing
         * here turns "forgot to install atrium.devfs.rules" from a silent
         * isolation failure into a jail that does not start and says why. */
        match ffi::devfs_ruleset_has_rules(req.devfs_ruleset) {
            Ok(true) => {}
            Ok(false) => {
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                return Err(JaildError::PolicyViolation {
                    rule:   "devfs_ruleset.not_loaded",
                    detail: format!(
                        "devfs ruleset {} has no rules loaded in the kernel; a devfs \
                         mounted with it would expose the host's entire /dev. Install \
                         etc/atrium.devfs.rules and `service devfs restart`",
                        req.devfs_ruleset),
                });
            }
            Err(e) => {
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                return Err(JaildError::Syscall {
                    name:  "devfs rule show",
                    errno: e.raw_os_error().unwrap_or(-1),
                    msg:   format!("cannot verify devfs ruleset {}: {e}", req.devfs_ruleset),
                });
            }
        }
        let devdir = format!("{}/dev", req.path.trim_end_matches('/'));
        let _ = std::fs::create_dir_all(&devdir);
        if let Err(e) = ffi::devfs_mount(&devdir, req.devfs_ruleset) {
            if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
            if let Some(addr) = &lo0_alias {
                let _ = ffi::ifconfig_lo0_alias_del(addr);
            }
            return Err(JaildError::Syscall {
                name:  "devfs_mount",
                errno: e.raw_os_error().unwrap_or(-1),
                msg:   format!("{e}"),
            });
        }
        info!("jaild: mounted per-jail devfs at {devdir} ruleset {}",
            req.devfs_ruleset);

        /* The device a per-device driver jail owns, one node or a few
         * (validated against the pin's grant_nodes): shown in THIS mount
         * only, owned by the
         * pin's uid, 0600, before anything runs. The ruleset itself shows
         * no such node, so a grant that fails leaves the jail without its
         * device, never with someone else's. */
        let pin = policy.devfs_rulesets.pin(req.devfs_ruleset);
        // The jail's own uid, which the validator held to the pin's uid (or
        // its range, for the catalog's drivers).
        let owner = req.exec.as_ref().map(|e| e.uid).filter(|u| pin.is_some_and(|p| p.allows_uid(*u)));
        for (node, uid) in req.devfs_grant.iter().chain(&req.devfs_grants).filter_map(|n| Some((n, owner?))) {
            if let Err(e) = ffi::devfs_grant(&devdir, node, uid) {
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                ffi::unmount_quiet(&devdir);
                return Err(JaildError::Syscall {
                    name:  "devfs rule apply",
                    errno: e.raw_os_error().unwrap_or(-1),
                    msg:   format!("grant {node} in {devdir}: {e}"),
                });
            }
            info!("jaild: granted {node} to uid {uid} in {devdir}");
        }

        /* An app's device classes (camera, input, ...): shown in this mount
         * by a fixed pattern per class, never by text from the request. */
        for d in &req.devices {
            if let Err(e) = ffi::devfs_unhide(&devdir, *d) {
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                ffi::unmount_quiet(&devdir);
                return Err(JaildError::Syscall {
                    name:  "devfs rule apply",
                    errno: e.raw_os_error().unwrap_or(-1),
                    msg:   format!("show {} in {devdir}: {e}", d.pattern()),
                });
            }
        }

        /* A pinned ruleset's device leases (the display lease): name this jail
         * and uid as the only opener BEFORE the service runs, so it never sees
         * EPERM at startup and nothing else can open the device meanwhile. The
         * validator has already checked the request is exactly that service.
         * Not fatal: if the driver is not loaded there is nothing to lease, and
         * a lease we failed to write leaves the device refusing this jail. */
        if let Some(pin) = policy.devfs_rulesets.pin(req.devfs_ruleset) {
            let holder = format!("{}:{}", pin.jail_name, pin.uid);
            for oid in &pin.leases {
                match ffi::sysctl_set_string(oid, &holder) {
                    Ok(()) => info!("jaild: lease {oid} = {holder}"),
                    Err(e) => warn!("jaild: lease {oid} = {holder}: {e} (device will refuse the jail)"),
                }
            }
        }
    }

    /* Build-jail nullfs mounts are applied synchronously in the parent before
     * pdfork (rolling back on error) and recorded in state.runtime_mounts so
     * RemoveJail and crash orphan-reconcile always unmount every mount in
     * reverse order before the caller removes the jail root. */
    let mut build_mounted: Vec<String> = Vec::new();
    if is_build {
        let mounts = resolve_mounts(req, policy.mount_sources.max_tmpfs_mb, true);
        for (i, m) in mounts.iter().enumerate() {
            if let Err(e) = mount_one(m, &req.path) {
                for done in mounts[..i].iter().rev() {
                    ffi::unmount_quiet(&done.dest);
                }
                if req.devfs_ruleset != 0 {
                    ffi::unmount_quiet(&format!("{}/dev", req.path.trim_end_matches('/')));
                }
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                return Err(JaildError::Syscall {
                    name:  "nmount",
                    errno: e.raw_os_error().unwrap_or(-1),
                    msg:   format!("mount {:?} {} -> {}: {e}", m.kind, m.source, m.dest),
                });
            }
        }
        for (m, spec) in mounts.iter().zip(&req.mounts) {
            let kind_str = match m.kind {
                MountKind::RoNullfs => "ro_nullfs",
                MountKind::RwNullfs => "rw_nullfs",
                MountKind::Tmpfs    => "tmpfs",
            };
            state.add_runtime_mount(&req.name, &m.source, &spec.dest, kind_str, &m.dest);
            build_mounted.push(m.dest.clone());
        }
        if !build_mounted.is_empty() {
            if let Err(e) = state.save(state_path) {
                state.runtime_mounts.retain(|m| m.jail_name != req.name);
                for host_dest in build_mounted.iter().rev() {
                    ffi::unmount_quiet(host_dest);
                }
                if req.devfs_ruleset != 0 {
                    ffi::unmount_quiet(&format!("{}/dev", req.path.trim_end_matches('/')));
                }
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                return Err(JaildError::Syscall {
                    name:  "state_save",
                    errno: -1,
                    msg:   format!("persist build-jail mounts: {e}; rolled back"),
                });
            }
        }
    }

    /* A persistent classed jail (a workspace, a console) gets its mounts
     * here, from jaild itself; an exec'd jail's child makes them. What is
     * mounted under the root is unmounted by whoever tears the root down. */
    if req.exec.is_none() {
        if req.class.is_none() && !req.mounts.is_empty() {
            warn!("jaild: {}: {} mount(s) on an unclassed jail with no exec are not made", req.name, req.mounts.len());
        }
        let mounts = if req.class.is_some() { resolve_mounts(req, policy.mount_sources.max_tmpfs_mb, is_build) } else { Vec::new() };
        for (i, m) in mounts.iter().enumerate() {
            if let Err(e) = mount_one(m, &req.path) {
                for done in mounts[..i].iter().rev() {
                    ffi::unmount_quiet(&done.dest);
                }
                if req.devfs_ruleset != 0 {
                    ffi::unmount_quiet(&format!("{}/dev", req.path.trim_end_matches('/')));
                }
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_alias {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
                return Err(JaildError::Syscall {
                    name:  "nmount",
                    errno: e.raw_os_error().unwrap_or(-1),
                    msg:   format!("mount {:?} {} -> {}: {e}", m.kind, m.source, m.dest),
                });
            }
        }
    }

    /* ★★ A networked jail's own stack (network.md §0) is built BEFORE anything
     * runs in it: the jail is created persistent, its interface moved in and
     * configured, and only then does a child attach and exec. The plain exec
     * path creates and attaches in one step in the child, which would start
     * the app before its network existed. */
    let pre_created = match &req.network {
        NetworkConfig::Routed { mac, grants, fib } =>
            Some(create_routed(req, mac, grants.as_ref(), *fib, state, state_path, sysfil)?),
        NetworkConfig::Loopback => Some(create_loopback(req, sysfil)?),
        _ => None,
    };

    if let Some(exec) = &req.exec {
        if engine { start_trace("jaild", "exec-begin", &req.name) }
        let lo0_for_err = lo0_alias.clone();
        let r = handle_create_with_exec(
            req, exec, stdio, fuse_fds, listen, lo0_alias, ip4_addr_no_cidr, ip4_inherit, state, state_path,
            policy.mount_sources.max_tmpfs_mb, pre_created, sysfil, is_build,
        );
        match &r {
            Ok(_) => {
                state.set_build(&req.name, is_build);
                if let Some(ceil) = &perm_ceilings {
                    state.set_rctl_ceilings(&req.name, ceil.clone());
                }
                if is_build || perm_ceilings.is_some() {
                    if let Err(e) = state.save(state_path) {
                        warn!("jaild: state save after rctl ceiling: {e}");
                    }
                }
            }
            Err(_) => {
                if !build_mounted.is_empty() {
                    for host_dest in build_mounted.iter().rev() {
                        ffi::unmount_quiet(host_dest);
                    }
                    state.runtime_mounts.retain(|m| m.jail_name != req.name);
                    if let Err(e) = state.save(state_path) { warn!("jaild: state save after build rollback: {e}"); }
                }
                if req.devfs_ruleset != 0 {
                    ffi::unmount_quiet(&format!("{}/dev", req.path.trim_end_matches('/')));
                }
                if limits.is_some() { let _ = ffi::remove_jail_rctl(&req.name); }
                if let Some(addr) = &lo0_for_err {
                    let _ = ffi::ifconfig_lo0_alias_del(addr);
                }
            }
        }
        return r;
    }
    if let Some(jid) = pre_created {
        let jail_gen = state.add(&req.name, jid, None, &req.path);
        state.set_build(&req.name, is_build);
        if let Some(ceil) = &perm_ceilings {
            state.set_rctl_ceilings(&req.name, ceil.clone());
        }
        if let Err(e) = state.save(state_path) { warn!("jaild: state save after routed create: {e}"); }
        return Ok(CreateOutcome {
            resp: CreateJailResponse { jid, pid: 0, procdesc_attached: false, jail_gen },
            procdesc_fd: None,
            filtered: sysfil.is_some(),
        });
    }

    let spec = JailCreateSpec {
        name:           &req.name,
        path:           &req.path,
        persist:        1,
        children_max:   req.children_max as i32,
        devfs_ruleset:  req.devfs_ruleset,
        ip4_addr:       ip4_addr_no_cidr.as_deref(),
        ip4_inherit,
        isolated:       isolated_needs_vnet(&req.network),
        hostname:       req.hostname.as_deref().unwrap_or(&req.name),
        hostid:         req.hostid,
        hostuuid:       req.hostuuid.as_deref(),
        allow_mlock:    req.allow_mlock,
        allow_tessera_keys: req.allow_tessera_keys,
        allow_tessera_backup: req.allow_tessera_backup,
        allow_vmm: req.allow_vmm,
        classed: req.class.is_some(),
        allow_proc_debug: may_debug(req),
        sysfil,
    };
    let created = ffi::create_persistent_jail(&spec).map_err(|e| {
        /* Roll back the lo0 alias if jail_set failed. */
        if let Some(addr) = &lo0_alias {
            let _ = ffi::ifconfig_lo0_alias_del(addr);
        }
        JaildError::Syscall {
            name:  "jail_set",
            errno: e.raw_os_error().unwrap_or(-1),
            msg:   format!("{e}"),
        }
    })?;
    info!("jaild: jail_set OK name={} jid={} lo0_alias={:?}",
        req.name, created.jid, lo0_alias);

    let jail_gen = state.add(&req.name, created.jid, lo0_alias, &req.path);
    state.set_build(&req.name, is_build);
    if let Some(ceil) = &perm_ceilings {
        state.set_rctl_ceilings(&req.name, ceil.clone());
    }
    if let Err(e) = state.save(state_path) {
        /* The kernel has the jail; we just couldn't persist a
         * record. Log loudly but return success to the caller —
         * they have the jid. State will be re-synced manually if
         * this turns into a recovery problem. */
        warn!("jaild: state save after create: {e}");
    }

    Ok(CreateOutcome {
        resp: CreateJailResponse {
            jid: created.jid, pid: 0, procdesc_attached: false, jail_gen,
        },
        procdesc_fd: None,
        filtered: sysfil.is_some(),
    })
}

/// Allocate a /30 and create the epair with its host end configured — the one
/// allocator for both lanes (network.md §0). Refuses unless pf isolation is
/// loaded. Returns (slot, a, b); the caller records it.
fn allocate_host_end(fib: Option<u32>) -> impl Fn(&PersistentState) -> Result<(u32, String, String), JaildError> {
    move |state: &PersistentState| {
        crate::routed::isolation_loaded().map_err(|why| JaildError::PolicyViolation {
            rule:   "network.routed.isolation_not_loaded",
            detail: format!("{why} — a networked jail would reach the host and other jails"),
        })?;
        let slot = state.free_slot().ok_or(JaildError::PolicyViolation {
            rule:   "network.routed.no_slot",
            detail: "every /30 in 100.64.0.0/16 is allocated".into(),
        })?;
        let (a, b) = crate::routed::create_host_end(slot, fib).map_err(|e| JaildError::Syscall {
            name: "epair", errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}"),
        })?;
        Ok((slot, a, b))
    }
}

/// `AllocateNet` for a jail jaild does not create (the jail(8) lane).
fn handle_allocate_net(
    jail_name:  &str,
    mac:        &str,
    grants:     Option<&crate::protocol::NetGrants>,
    fib:        Option<u32>,
    dry_run:    bool,
    state:      &mut PersistentState,
    state_path: &Path,
) -> Response {
    /* The name is only a key here (jaild never touches this jail), but it
     * reaches ifconfig/route arguments on the caller's side: keep it plain. */
    let name_ok = !jail_name.is_empty() && jail_name.len() <= 64
        && jail_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !name_ok {
        return Response::PolicyDenied { rule: "network.routed.name".into(),
            detail: format!("jail name {jail_name:?} is not [A-Za-z0-9_-]{{1,64}}") };
    }
    if !crate::routed::valid_mac(mac) {
        return Response::PolicyDenied { rule: "network.routed.mac".into(),
            detail: format!("mac {mac:?} is not a lowercase locally-administered unicast address") };
    }
    if let Some(g) = grants {
        if let Err(detail) = crate::routed::validate_grants(g) {
            return Response::PolicyDenied { rule: "network.routed.grants".into(), detail };
        }
    }
    if let Some(f) = fib {
        if let Err(detail) = crate::routed::valid_fib(f) {
            return Response::PolicyDenied { rule: "network.routed.fib".into(), detail };
        }
    }
    if let Some(g) = grants {
        if let Err(detail) = listen_ok(state, jail_name, &g.listen) {
            return Response::PolicyDenied { rule: "network.listen".into(), detail };
        }
    }
    if state.routed_nets.iter().any(|n| n.jail_name == jail_name) {
        return Response::PolicyDenied { rule: "network.routed.duplicate".into(),
            detail: format!("{jail_name} already holds a network; ReleaseNet it first") };
    }
    if dry_run {
        return Response::NetAllocated { epair_b: "epair99b".into(),
            app_addr: "100.64.0.2".into(), host_addr: "100.64.0.1".into() };
    }
    let (slot, a, b) = match allocate_host_end(fib)(state) {
        Ok(x) => x,
        Err(JaildError::PolicyViolation { rule, detail }) =>
            return Response::PolicyDenied { rule: rule.into(), detail },
        Err(JaildError::Syscall { name, errno, msg }) =>
            return Response::SyscallFailed { name: name.into(), errno, msg },
        Err(e) => return Response::Error { detail: e.to_string() },
    };
    let tables = match crate::routed::apply_grants(jail_name, &a, slot, grants)
        .and_then(|mut t| { if let Some(f) = fib { t.push(crate::routed::join_domain(slot, f)?) } Ok(t) }) {
        Ok(t) => t,
        Err(e) => {
            crate::routed::release_grants(jail_name, slot, &[]);
            let _ = crate::routed::destroy(&a);
            return Response::SyscallFailed { name: "pfctl".into(),
                errno: e.raw_os_error().unwrap_or(-1), msg: e.to_string() };
        }
    };
    state.routed_nets.push(crate::state::RoutedNet {
        jail_name: jail_name.into(), slot, epair_a: a.clone(), tables, grants: grants.cloned(),
    });
    if let Err(e) = state.save(state_path) { warn!("jaild: state save after AllocateNet: {e}"); }
    let (host_addr, app_addr) = crate::routed::slot_addrs(slot);
    info!("jaild: AllocateNet {jail_name}: slot {slot} {a}/{b} {app_addr}/30 via {host_addr}");
    Response::NetAllocated { epair_b: b, app_addr, host_addr }
}

/// `listen` is well formed, pf can redirect for it, and no other jail
/// holds one of its host ports (one owner per port, background-apps.md §4.3).
fn listen_ok(state: &PersistentState, jail: &str, listen: &[crate::protocol::NetListen]) -> Result<(), String> {
    if listen.is_empty() {
        return Ok(());
    }
    crate::routed::validate_listen(listen)?;
    if listen.iter().any(|l| matches!(l.from, crate::protocol::ListenFrom::Lan { .. })) {
        crate::routed::listen_loaded()?;
    }
    for l in listen {
        let holder = state.routed_nets.iter().filter(|n| n.jail_name != jail).find(|n| {
            n.grants.as_ref().is_some_and(|g| g.listen.iter().any(|x| x.port == l.port && x.udp == l.udp))
        });
        if let Some(h) = holder {
            return Err(format!("port {} is in use by {}", l.port, h.jail_name));
        }
    }
    Ok(())
}

/// Replace a running jail's listen rules (and forwarders). The anchor is
/// swapped in one pfctl transaction; flows to the app are cut when a rule
/// goes, so a connection never outlives the grant or the network.
fn handle_set_listen(jail: &str, listen: Vec<crate::protocol::NetListen>, dry_run: bool,
                     state: &mut PersistentState, state_path: &Path, leases: &RuntimeLeases) -> Response {
    let Some(i) = state.routed_nets.iter().position(|n| n.jail_name == jail) else {
        return Response::PolicyDenied { rule: "network.listen".into(), detail: format!("{jail} holds no network") };
    };
    let Some(mut g) = state.routed_nets[i].grants.clone() else {
        return Response::PolicyDenied { rule: "network.listen".into(),
            detail: format!("{jail} has outbound-anywhere grants; listen needs a [capabilities.network] table") };
    };
    if let Err(detail) = listen_ok(state, jail, &listen) {
        return Response::PolicyDenied { rule: "network.listen".into(), detail };
    }
    if dry_run {
        return Response::Ok;
    }
    let shrank = g.listen.iter().any(|l| !listen.contains(l));
    g.listen = listen;
    let n = &state.routed_nets[i];
    let (slot, ea) = (n.slot, n.epair_a.clone());
    let qos = leases.active_dummynet_spec(jail, Instant::now());
    if let Err(e) = crate::routed::load_anchor_with_qos(jail, &ea, slot, Some(&g), qos) {
        // Fail closed: what we can't render, we don't leave half-loaded.
        crate::listen::stop(jail);
        crate::routed::kill_inbound_states(slot);
        return Response::SyscallFailed { name: "pfctl".into(), errno: e.raw_os_error().unwrap_or(-1), msg: e.to_string() };
    }
    if shrank {
        crate::routed::kill_inbound_states(slot);
    }
    let (_, app) = crate::routed::slot_addrs(slot);
    crate::listen::start(jail, &app, &g.listen);
    info!("jaild: SetListen {jail}: {} port(s)", g.listen.len());
    state.routed_nets[i].grants = Some(g);
    if let Err(e) = state.save(state_path) { warn!("jaild: state save after SetListen: {e}"); }
    Response::Ok
}

/// Where `jail`'s this-computer `port` is, while its rule is loaded.
fn listen_target(state: &PersistentState, jail: &str, port: u16) -> Response {
    let deny = |detail: String| Response::PolicyDenied { rule: "network.listen".into(), detail };
    let Some(n) = state.routed_nets.iter().find(|n| n.jail_name == jail) else {
        return deny(format!("{jail} holds no network"));
    };
    let on = n.grants.iter().flat_map(|g| &g.listen)
        .any(|l| l.port == port && !l.udp && matches!(l.from, crate::protocol::ListenFrom::ThisComputer { .. }));
    if !on {
        return deny(format!("{jail} has no this-computer rule for port {port}"));
    }
    let (_, app) = crate::routed::slot_addrs(n.slot);
    Response::ListenTarget { addr: format!("{app}:{port}") }
}

/// Destroy a jail's epair and free its /30, if it holds one. Idempotent.
fn release_routed(jail_name: &str, state: &mut PersistentState, state_path: &Path) {
    if let Some(i) = state.routed_nets.iter().position(|n| n.jail_name == jail_name) {
        let n = state.routed_nets.remove(i);
        crate::routed::release_grants(jail_name, n.slot, &n.tables);
        if let Err(e) = crate::routed::destroy(&n.epair_a) {
            warn!("jaild: release {jail_name}: destroy {}: {e}", n.epair_a);
        }
        info!("jaild: released /30 slot {} of {jail_name} ({})", n.slot, n.epair_a);
        if let Err(e) = state.save(state_path) { warn!("jaild: state save after release: {e}"); }
    }
}

/// The (persistent, for now) jail for `Loopback`: an own vnet whose lo0 is
/// brought up before anything runs. Returns the jid.
fn create_loopback(req: &CreateJailRequest, sysfil: Option<&SysfilParams>) -> Result<i32, JaildError> {
    let sys = |name: &'static str, e: std::io::Error| JaildError::Syscall {
        name, errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}"),
    };
    let jid = ffi::create_persistent_jail(&isolated_spec(req, sysfil)).map_err(|e| sys("jail_set", e))?.jid;
    if let Err(e) = crate::routed::configure_loopback(&req.name) {
        let _ = ffi::remove_jail(jid);
        return Err(sys("ifconfig", e));
    }
    info!("jaild: loopback-only stack for {} jid={jid}", req.name);
    Ok(jid)
}

/// `Isolated` is an empty vnet only on a kernel that would otherwise show a
/// jail without IP the host's interfaces and MACs (portcullis.md §9.1c). On
/// a netblind kernel it is `ip4=disable ip6=disable` on the host's stack,
/// which hides the same things without a vnet to create and destroy.
fn isolated_needs_vnet(n: &NetworkConfig) -> bool {
    matches!(n, NetworkConfig::Isolated) && !ffi::netblind_supported()
}

/// A workspace jail, or an app started under the debugger, may debug its own
/// processes (`allow.unprivileged_proc_debug`); no other jail gets it.
fn may_debug(req: &CreateJailRequest) -> bool {
    class_may_debug(req.class.as_ref())
}

fn class_may_debug(class: Option<&JailClass>) -> bool {
    matches!(class, Some(JailClass::Develop { .. }) | Some(JailClass::App { debug: true, .. }))
}

/// Whether a process jaild starts in a jail may write a core dump. Only a
/// debug launch, which already exposes its memory (mail.md §6.4a A4), or a
/// dev build of the jail's own owner (an app id `dev.<owner>.…`, which only
/// the machine's dev publisher signs: the owner's own workspace build, which
/// they may Run under the debugger anyway, dev-tools.md §7.2), and never a
/// filtered jail: three of the advisories the filter is measured against are
/// in the ELF core writer, reached by crashing rather than by a call
/// (jail-sysfil.md §2). A core of an installed app would carry its decrypted
/// data out of its sealed overlay.
fn cores_allowed(class: Option<&JailClass>, filtered: bool) -> bool {
    !filtered && (class_may_debug(class) || class_is_own_dev_build(class))
}

/// An App jail of a dev build of its owner's: `dev.<owner>.<rest>`.
fn class_is_own_dev_build(class: Option<&JailClass>) -> bool {
    let Some(JailClass::App { owner, app_id, .. }) = class else { return false };
    !owner.is_empty()
        && app_id.strip_prefix("dev.").and_then(|r| r.strip_prefix(owner.as_str())).and_then(|r| r.strip_prefix('.'))
            .is_some_and(|rest| !rest.is_empty())
}

/// RLIMIT_CORE = 0, hard, in a jaild child before it joins the jail, or
/// the child exits 105: the app cannot raise it back.
fn child_no_cores() {
    if let Err(e) = ffi::disable_core_dumps() {
        eprintln!("jaild-child: setrlimit(RLIMIT_CORE): {e}");
        ffi::child_exit(105);
    }
}

/// The persistent vnet=new jail both pre-networked modes start from.
fn isolated_spec<'a>(req: &'a CreateJailRequest, sysfil: Option<&'a SysfilParams>) -> JailCreateSpec<'a> {
    JailCreateSpec {
        name:          &req.name,
        path:          &req.path,
        persist:       1,   // until a process is in it; cleared after the exec
        children_max:  req.children_max as i32,
        devfs_ruleset: req.devfs_ruleset,
        ip4_addr:      None,
        ip4_inherit:   false,
        isolated:      true, // vnet=new
        hostname:      req.hostname.as_deref().unwrap_or(&req.name),
        hostid:        req.hostid,
        hostuuid:      req.hostuuid.as_deref(),
        allow_mlock:   req.allow_mlock,
        allow_tessera_keys: req.allow_tessera_keys,
        allow_tessera_backup: req.allow_tessera_backup,
        allow_vmm: req.allow_vmm,
        classed: req.class.is_some(),
        allow_proc_debug: may_debug(req),
        sysfil,
    }
}

/// Build a Routed jail's network and the (persistent, for now) jail around it.
/// Returns the jid. Every failure unwinds what was made before it.
fn create_routed(
    req:        &CreateJailRequest,
    mac:        &str,
    grants:     Option<&crate::protocol::NetGrants>,
    fib:        Option<u32>,
    state:      &mut PersistentState,
    state_path: &Path,
    sysfil:     Option<&SysfilParams>,
) -> Result<i32, JaildError> {
    use crate::routed;
    if let Some(f) = fib {
        routed::valid_fib(f).map_err(|detail| JaildError::PolicyViolation { rule: "network.routed.fib", detail })?;
    }
    if let Some(g) = grants {
        listen_ok(state, &req.name, &g.listen).map_err(|detail| JaildError::PolicyViolation { rule: "network.listen", detail })?;
    }
    let sys = |name: &'static str, e: std::io::Error| JaildError::Syscall {
        name, errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}"),
    };
    let (slot, a, b) = allocate_host_end(fib)(state)?;
    let jid = match ffi::create_persistent_jail(&isolated_spec(req, sysfil)) {
        Ok(c) => c.jid,
        Err(e) => { let _ = routed::destroy(&a); return Err(sys("jail_set", e)); }
    };
    if let Err(e) = routed::configure_app_end(&req.name, &b, mac, slot) {
        let _ = ffi::remove_jail(jid);
        let _ = routed::destroy(&a);
        return Err(sys("ifconfig", e));
    }
    /* The app's pf anchor and consent tables — before anything runs in it. */
    /* In a route domain, its address joins the domain's pf table, whose
     * DNS atrium-net redirects to the domain's tunnel. */
    let tables = match routed::apply_grants(&req.name, &a, slot, grants)
        .and_then(|mut t| { if let Some(f) = fib { t.push(routed::join_domain(slot, f)?) } Ok(t) }) {
        Ok(t) => t,
        Err(e) => {
            routed::release_grants(&req.name, slot, &[]);
            let _ = ffi::remove_jail(jid);
            let _ = routed::destroy(&a);
            return Err(sys("pfctl", e));
        }
    };
    state.routed_nets.push(crate::state::RoutedNet {
        jail_name: req.name.clone(), slot, epair_a: a.clone(), tables, grants: grants.cloned(),
    });
    if let Err(e) = state.save(state_path) { warn!("jaild: state save after routed net: {e}"); }
    let (host, app) = routed::slot_addrs(slot);
    info!("jaild: routed net for {} jid={jid}: {b} {app}/30 via {host} (host end {a})", req.name);
    Ok(jid)
}


/// Open a disk for its FUSE server. A disk GEOM has just made is still
/// being tasted (its partition and label classes hold it open), and a
/// writer's open, which GEOM makes exclusive, gets EPERM until they let
/// go: try again for up to 3 s. Opening it to probe would not do, since a
/// writer's close makes GEOM taste it again.
fn open_disk(path: &str, write: bool) -> std::io::Result<std::fs::File> {
    let mut tries = 0;
    loop {
        match std::fs::OpenOptions::new().read(true).write(write).open(path) {
            Err(e) if write && matches!(e.raw_os_error(), Some(libc::EPERM | libc::EBUSY)) && tries < 30 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            r => {
                if tries > 0 {
                    eprintln!("atrium-jaild: {path}: busy for about {tries}00 ms before it opened ({})", if r.is_ok() { "ok" } else { "gave up" });
                }
                return r;
            }
        }
    }
}
/// The device a caller sent (FuseServe::disk), if it is `/dev/<device>`
/// itself (a character device with the same rdev) opened read-only or
/// read-write as `read_only` says; refused otherwise.
fn sent_disk(d: OwnedFd, device: &str, read_only: bool) -> Result<std::fs::File, JaildError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let deny = |detail: String| JaildError::PolicyViolation { rule: "fuse.disk.not_the_device", detail };
    let f = std::fs::File::from(d);
    let got = f.metadata().map_err(|e| deny(format!("fstat: {e}")))?;
    let want = std::fs::metadata(format!("/dev/{device}")).map_err(|e| deny(format!("/dev/{device}: {e}")))?;
    if !got.file_type().is_char_device() || !want.file_type().is_char_device() || got.rdev() != want.rdev() {
        return Err(deny(format!("the descriptor sent isn't /dev/{device}")));
    }
    let want_mode = if read_only { libc::O_RDONLY } else { libc::O_RDWR };
    match ffi::access_mode(f.as_raw_fd()) {
        Ok(m) if m == want_mode => Ok(f),
        Ok(m) => Err(deny(format!("/dev/{device} was sent opened with access mode {m}, not {want_mode}"))),
        Err(e) => Err(deny(format!("F_GETFL: {e}"))),
    }
}

/// Open the partition and `/dev/fuse` for a FUSE-serving jail and mount
/// fusefs on its mountpoint, before anything runs (device-assignment.md
/// §6.4). The validator has checked device and mountpoint against the pin.
/// Returns the two descriptors for the child's fd 3 and fd 4. A share
/// server's mount has no device (the validator allows that only for
/// `[share_servers]`): then the child gets `/dev/fuse` alone, as fd 3. A
/// trusted stick's server gets the stick's mount, a directory, in the
/// partition's place.
fn fuse_prepare(f: &crate::protocol::FuseServe, disk: Option<OwnedFd>) -> Result<(Option<OwnedFd>, OwnedFd), JaildError> {
    let sys = |name: &'static str, e: std::io::Error| JaildError::Syscall {
        name, errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}"),
    };
    if let Err(e) = ffi::kld_ensure("fusefs") {
        warn!("jaild: kldload fusefs: {e} (the mount will say whether it matters)");
    }
    let dev = if !f.root_dir.is_empty() {
        // A trusted stick's server ([stick_servers]): the stick's own mount,
        // as a directory descriptor, and only if it is one.
        Some(stick_root(&f.root_dir)?)
    } else if f.device.is_empty() {
        None
    } else if let Some(d) = disk {
        let d = sent_disk(d, &f.device, f.read_only)?;
        warn!("jaild: /dev/{}: the caller's descriptor (fuse.disk)", f.device);
        Some(d)
    } else {
        warn!("jaild: /dev/{}: opened here (no fuse.disk)", f.device);
        Some(open_disk(&format!("/dev/{}", f.device), !f.read_only).map_err(|e| sys("open device", e))?)
    };
    let fusefd = std::fs::OpenOptions::new().read(true).write(true).open("/dev/fuse")
        .map_err(|e| sys("open /dev/fuse", e))?;
    match std::fs::create_dir(&f.mountpoint) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // A mount left by a server that died without a RemoveJail.
            ffi::unmount_force_quiet(&f.mountpoint);
        }
        Err(e) => return Err(sys("mkdir mountpoint", e)),
    }
    use std::os::unix::io::AsRawFd;
    let fsname = if !f.root_dir.is_empty() {
        format!("capsa-stick:{}", f.root_dir.rsplit('/').next().unwrap_or(""))
    } else if f.device.is_empty() {
        "capsa-share".to_string()
    } else {
        format!("capsa:{}", f.device)
    };
    ffi::fusefs_mount(&f.mountpoint, fusefd.as_raw_fd(), f.read_only, &fsname)
        .map_err(|e| sys("nmount fusefs", e))?;
    info!("jaild: fusefs on {} for {}{}", f.mountpoint, fsname, if f.read_only { " (ro)" } else { "" });
    Ok((dev.map(OwnedFd::from), OwnedFd::from(fusefd)))
}

/// Open `dir` for a trusted stick's server: it must be the root of a
/// Tessera mount (the kernel's, of a sealed stick), and nothing on the way
/// may be a link. The server reaches what this descriptor reaches.
fn stick_root(dir: &str) -> Result<std::fs::File, JaildError> {
    use std::os::unix::fs::OpenOptionsExt;
    let refuse = |detail: String| JaildError::PolicyViolation { rule: "fuse.root_dir", detail };
    let d = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|e| refuse(format!("{dir}: {e}")))?;
    match ffi::fs_of_fd(&d) {
        Some((fstype, on)) if fstype == "tessera" && on == dir => Ok(d),
        Some((fstype, on)) => Err(refuse(format!("{dir} is not a Tessera mount's root ({fstype} on {on})"))),
        None => Err(refuse(format!("{dir}: fstatfs failed"))),
    }
}

/// ExecSpec::listen (fast-boot.md §5.2): every descriptor must be a
/// listening AF_UNIX stream socket bound at exactly the path named for it,
/// and that path must lie under the source of one of the request's rw_nullfs
/// mounts, i.e. in a socket directory the service's jail already sees. So a
/// caller can hand a service only its own sockets, never an arbitrary one.
fn check_listen(req: &CreateJailRequest, paths: &[String], fds: &[OwnedFd]) -> Result<(), JaildError> {
    let refuse = |detail: String| JaildError::PolicyViolation { rule: "exec.listen", detail };
    if paths.len() != fds.len() {
        return Err(refuse(format!("{} path(s) for {} descriptor(s)", paths.len(), fds.len())));
    }
    for (p, fd) in paths.iter().zip(fds) {
        if !validator::listen_path_allowed(req, p) {
            return Err(refuse(format!("{p}: not under one of this jail's rw_nullfs mount sources")));
        }
        match ffi::listening_unix_path(fd) {
            Ok(Some(bound)) if bound == *p => {}
            Ok(Some(bound)) => return Err(refuse(format!("{p}: the descriptor is bound at {bound}"))),
            Ok(None) => return Err(refuse(format!("{p}: not a listening AF_UNIX stream socket"))),
            Err(e) => return Err(refuse(format!("{p}: {e}"))),
        }
    }
    Ok(())
}

/// One mount of a create request, its destination resolved under the root.
struct ResolvedMount {
    source:  String,
    dest:    String,
    kind:    MountKind,
    size_mb: u64,
    owner:   Option<crate::protocol::TmpfsOwner>,
    flags:   ffi::MountFlags,
}

/// The request's mounts with every destination under the jail root (a
/// leading '/' is the jail's, never the host's: a host path here was an
/// escape), and tmpfs sizes resolved from the policy the request was
/// validated against, so the child never decides a ceiling on its own.
fn resolve_mounts(req: &CreateJailRequest, tmpfs_ceiling: u64, is_build: bool) -> Vec<ResolvedMount> {
    let nosuid = matches!(req.class, Some(JailClass::App { .. })) || is_build;
    req.mounts.iter().map(|m| ResolvedMount {
        source:  m.source.clone(),
        dest:    PathBuf::from(&req.path).join(m.dest.trim_start_matches('/')).to_string_lossy().into_owned(),
        kind:    m.kind,
        size_mb: m.size_mb.unwrap_or(tmpfs_ceiling),
        owner:   m.owner,
        flags:   ffi::MountFlags { nosuid, noexec: m.noexec },
    }).collect()
}

/// Make sure a mount's destination exists before it is resolved. A nullfs
/// mount of a single file (a registry file) needs a regular file there: the
/// jail root provides it, and jaild never creates one. Every other mount gets
/// a directory, made under `root` by [`dirs_under`].
fn prepare_dest(m: &ResolvedMount, root: &str) -> std::io::Result<()> {
    let file_source = m.kind != MountKind::Tmpfs
        && std::fs::metadata(&m.source)?.is_file();
    if !file_source {
        return dirs_under(std::path::Path::new(root), std::path::Path::new(&m.dest));
    }
    if std::fs::metadata(&m.dest)?.is_file() {
        Ok(())
    } else {
        Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
            format!("{} is a file, so {} must be an existing regular file in the jail root", m.source, m.dest)))
    }
}

/// `mkdir -p dest`, one part at a time, never leaving `root`: a part that
/// is a link must resolve inside the root before anything is made through
/// it. A jail's writable root can hold a link left by an earlier run, and
/// `create_dir_all` would follow it and make host directories as root.
fn dirs_under(root: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    let outside = |p: &std::path::Path| std::io::Error::new(std::io::ErrorKind::PermissionDenied,
        format!("{} is outside the jail root {}", p.display(), root.display()));
    let rel = dest.strip_prefix(root).map_err(|_| outside(dest))?;
    let real_root = std::fs::canonicalize(root)?;
    let mut p = root.to_path_buf();
    for c in rel.components() {
        let std::path::Component::Normal(c) = c else { return Err(outside(dest)) };
        p.push(c);
        match std::fs::symlink_metadata(&p) {
            Ok(md) if md.file_type().is_symlink() => {
                let to = std::fs::canonicalize(&p)?;
                if !to.starts_with(&real_root) { return Err(outside(&to)) }
                if !to.is_dir() {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} is not a directory", p.display())));
                }
            }
            Ok(md) if md.is_dir() => {}
            Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} is not a directory", p.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(&p)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Make the destination and mount it. The destination must still lie under
/// the root once symlinks are resolved: a jail's writable root can hold a
/// link left by an earlier run, and nmount follows it.
fn mount_one(m: &ResolvedMount, root: &str) -> std::io::Result<()> {
    prepare_dest(m, root)?;
    let real_root = std::fs::canonicalize(root)?;
    let real_dest = std::fs::canonicalize(&m.dest)?;
    if !real_dest.starts_with(&real_root) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,
            format!("{} resolves to {}, outside the jail root", m.dest, real_dest.display())));
    }
    match m.kind {
        MountKind::RoNullfs => ffi::nullfs_mount(&m.source, &m.dest, true, m.flags),
        MountKind::RwNullfs => ffi::nullfs_mount(&m.source, &m.dest, false, m.flags),
        MountKind::Tmpfs    => ffi::tmpfs_mount(&m.dest, m.size_mb, m.owner, m.flags),
    }
}

fn handle_create_with_exec(
    req:         &CreateJailRequest,
    exec:        &ExecSpec,
    stdio:       Option<CallerFds>,
    fuse_fds:    FuseFds,
    listen:      Vec<OwnedFd>,
    lo0_alias:   Option<String>,
    ip4_addr:    Option<String>,
    ip4_inherit: bool,
    state:       &mut PersistentState,
    state_path:  &Path,
    tmpfs_ceiling: u64,
    pre_created: Option<i32>,
    sysfil:      Option<&SysfilParams>,
    is_build:    bool,
) -> Result<CreateOutcome, JaildError> {
    /* Build-jail mounts are applied synchronously in the parent before pdfork
     * (with rollback and state.runtime_mounts tracking), so the child skips them. */
    let resolved_mounts = if is_build {
        Vec::new()
    } else {
        resolve_mounts(req, tmpfs_ceiling, false)
    };

    /* ★ FUSE serving (device-assignment.md §6.4): jaild, not the jail, opens
     * the partition and /dev/fuse and mounts fusefs on the host. The jailed
     * server only ever holds the two descriptors (fd 3 and fd 4): no device
     * node in its devfs, no allow.mount, and the mountpoint is the pin's. */
    let FuseFds { control, disk } = fuse_fds;
    let fuse = match &req.fuse {
        Some(f) => Some(fuse_prepare(f, disk)?),
        None => None,
    };
    /* ★ A trusted stick's server is handed a DIRECTORY (fuse.root_dir). The
     * kernel refuses jail_attach to a process holding a directory descriptor
     * (chroot_refuse_vdir_fds: EPERM), so the child gets a socket at fd 3
     * instead and receives the directory on it once it is attached. */
    let dir_pass = match &req.fuse {
        Some(f) if !f.root_dir.is_empty() => Some(std::os::unix::net::UnixStream::pair().map_err(|e| {
            ffi::unmount_force_quiet(&f.mountpoint);
            JaildError::Syscall { name: "socketpair", errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}") }
        })?),
        _ => None,
    };
    /* ★ Same FreeBSD kernel rule (`chroot_refuse_vdir_fds`: EPERM) for any
     * directory descriptor passed in `stdio.extra` (e.g. a persistent shader
     * cache dirfd on fd 4): hold a socketpair per directory slot, close the
     * child's inherited copy before `jail_create_and_attach`, and hand the
     * directory over once the child is inside the jail. */
    let mut extra_dir_passes: Vec<(usize, std::os::unix::net::UnixStream, std::os::unix::net::UnixStream)> =
        Vec::new();
    if let Some(CallerFds { extra, .. }) = &stdio {
        for (idx, f) in extra.iter().enumerate() {
            if ffi::is_dir(f) {
                let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(|e| {
                    if let Some(f) = &req.fuse { ffi::unmount_force_quiet(&f.mountpoint); }
                    JaildError::Syscall {
                        name: "socketpair",
                        errno: e.raw_os_error().unwrap_or(-1),
                        msg: format!("{e}"),
                    }
                })?;
                extra_dir_passes.push((idx, ours, theirs));
            }
        }
    }

    let pdf = match ffi::pdfork() {
        Ok(p) => p,
        Err(e) => {
            if let Some(f) = &req.fuse { ffi::unmount_force_quiet(&f.mountpoint); }
            return Err(JaildError::Syscall {
                name:  "pdfork",
                errno: e.raw_os_error().unwrap_or(-1),
                msg:   format!("{e}"),
            });
        }
    };

    if pdf.pid == 0 {
        /* ====== child ====== */
        /* Give the child VALID stdio before ANYTHING writes to it.
         * jaild is daemonized (fd 1/2 closed); a service inheriting
         * closed stdout/stderr panics on its first write — a Rust
         * println!/eprintln! aborts with exit 101 on EBADF. Route
         * stdout+stderr to a per-service log (/dev/null fallback);
         * this also rescues the child's own diagnostics below. */
        ffi::redirect_child_stdio(&child_log_path(&req.name, stdio.is_some()));
        /* ★ A one-shot's stdio is its CALLER's (ExecSpec::stdio): replaces the
         * log redirect above — which stays first, so a failure here still has
         * somewhere to be reported. Before jail_attach, while the child is
         * still root in the host, like every other fd setup. */
        if let Some(CallerFds { std: fds, extra }) = &stdio {
            use std::os::unix::io::AsRawFd;
            if let Err(e) = ffi::install_child_stdio(
                [fds[0].as_raw_fd(), fds[1].as_raw_fd(), fds[2].as_raw_fd()])
            {
                eprintln!("jaild-child[{}]: install caller stdio: {e}", req.name);
                ffi::child_exit(105);
            }
            // The caller's extras at 3, 4, ... (copied high first, so none
            // is clobbered on the way). Directory descriptors are replaced
            // with their post-attach socketpair ends and closed before
            // jail_create_and_attach so FreeBSD's chroot_refuse_vdir_fds does
            // not reject the attach with EPERM.
            let mut raw: Vec<i32> = Vec::with_capacity(extra.len());
            for (idx, f) in extra.iter().enumerate() {
                if let Some((_, ours, theirs)) = extra_dir_passes.iter().find(|(i, _, _)| *i == idx) {
                    raw.push(theirs.as_raw_fd());
                    // SAFETY: child's inherited copies of the directory and the
                    // parent's socket end; the parent keeps its own.
                    #[allow(unsafe_code)]
                    unsafe {
                        libc::close(f.as_raw_fd());
                        libc::close(ours.as_raw_fd());
                    }
                } else {
                    raw.push(f.as_raw_fd());
                }
            }
            if let Err(e) = ffi::install_child_fds(&raw) {
                eprintln!("jaild-child[{}]: install caller descriptors: {e}", req.name);
                ffi::child_exit(105);
            }
        }

        /* A service's listening sockets (ExecSpec::listen) at fd 3, 4, …,
         * then its readiness pipe (ExecSpec::ready) if it has one,
         * before jail_attach like every other fd setup. Never together with
         * FUSE's descriptors (dispatch refuses that), so the slots are free. */
        if !listen.is_empty() {
            use std::os::unix::io::AsRawFd;
            let raw: Vec<i32> = listen.iter().map(|f| f.as_raw_fd()).collect();
            if let Err(e) = ffi::install_child_fds(&raw) {
                eprintln!("jaild-child[{}]: install listening sockets: {e}", req.name);
                ffi::child_exit(105);
            }
        }

        if let Some((dev, fusefd)) = &fuse {
            use std::os::unix::io::AsRawFd;
            let mut fds: Vec<i32> = match &dir_pass {
                // The directory comes after jail_attach (above): close it
                // here, and hold fd 3 with the socket it will come on.
                Some((_, theirs)) => {
                    for d in dev.iter() {
                        // SAFETY: the child's copy; the parent keeps its own.
                        #[allow(unsafe_code)]
                        unsafe { libc::close(d.as_raw_fd()) };
                    }
                    vec![theirs.as_raw_fd()]
                }
                None => dev.iter().map(|d| d.as_raw_fd()).collect(),
            };
            fds.push(fusefd.as_raw_fd());
            if let Some(c) = &control {
                fds.push(c.as_raw_fd());
            }
            if let Err(e) = ffi::install_child_fds(&fds) {
                eprintln!("jaild-child[{}]: install fuse fds: {e}", req.name);
                ffi::child_exit(105);
            }
        }

        for m in &resolved_mounts {
            if let Err(e) = mount_one(m, &req.path) {
                eprintln!("jaild-child: mount {:?} {} -> {}: {e}", m.kind, m.source, m.dest);
                ffi::child_exit(101);
            }
        }

        let spec = JailCreateSpec {
            name:           &req.name,
            path:           &req.path,
            persist:        0,    // ATTACH path: jail dies with the process
            children_max:   req.children_max as i32,
            devfs_ruleset:  req.devfs_ruleset,
            ip4_addr:       ip4_addr.as_deref(),
            ip4_inherit,
            isolated:       is_build || isolated_needs_vnet(&req.network),
            hostname:       req.hostname.as_deref().unwrap_or(&req.name),
            hostid:         req.hostid,
            hostuuid:       req.hostuuid.as_deref(),
            allow_mlock:    req.allow_mlock,
            allow_tessera_keys: req.allow_tessera_keys,
            allow_tessera_backup: req.allow_tessera_backup,
            allow_vmm: req.allow_vmm,
            classed: req.class.is_some() || is_build,
            allow_proc_debug: may_debug(req),
            sysfil,
        };
        if !cores_allowed(req.class.as_ref(), sysfil.is_some()) {
            child_no_cores();
        }
        let attached = match pre_created {
            // A Routed jail already exists, network and all: just join it.
            Some(jid) => ffi::jail_attach(jid),
            None => ffi::jail_create_and_attach(&spec).map(|_| ()),
        };
        if let Err(e) = attached {
            eprintln!("jaild-child: attach: {e}");
            ffi::child_exit(102);
        }
        if dir_pass.is_some() {
            // Inside the jail now: the stick's directory, at fd 3.
            let got = ffi::recv_one_fd(3).and_then(|d| {
                // SAFETY: dup2 onto fd 3 (the socket, no longer needed); it
                // clears FD_CLOEXEC there.
                #[allow(unsafe_code)]
                let r = unsafe { libc::dup2(d, 3) };
                // SAFETY: `d` is a freshly received fd no longer needed after `dup2` onto fd 3.
                #[allow(unsafe_code)]
                unsafe { libc::close(d) };
                if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            });
            if let Err(e) = got {
                eprintln!("jaild-child: the stick's directory: {e}");
                ffi::child_exit(105);
            }
        }
        for (idx, _, _) in &extra_dir_passes {
            let slot = 3 + *idx as i32;
            let got = ffi::recv_one_fd(slot).and_then(|d| {
                // SAFETY: dup2 onto `slot` (the socketpair end, no longer
                // needed); dup2 atomically replaces it and clears FD_CLOEXEC.
                #[allow(unsafe_code)]
                let r = unsafe { libc::dup2(d, slot) };
                if d != slot {
                    // SAFETY: `d` is a freshly received fd no longer needed after `dup2`.
                    #[allow(unsafe_code)]
                    unsafe { libc::close(d) };
                }
                if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            });
            if let Err(e) = got {
                eprintln!("jaild-child: extra directory fd {slot}: {e}");
                ffi::child_exit(105);
            }
        }
        if let Err(e) = ffi::drop_privileges_groups(exec.uid, exec.gid, &exec.groups) {
            eprintln!("jaild-child: drop_privileges({}, {}): {e}",
                exec.uid, exec.gid);
            ffi::child_exit(103);
        }
        /* After the drop: a directory the entry's identity cannot enter is
         * not entered. */
        if let Some(dir) = &exec.cwd {
            if let Err(e) = ffi::child_chdir(dir) {
                eprintln!("jaild-child: chdir {dir}: {e}");
                ffi::child_exit(106);
            }
        }
        let mut env_pairs: Vec<(String, String)> = exec.env.iter()
            .filter(|p| !p.key.starts_with("ATRIUM_LISTEN_") && p.key != "ATRIUM_READY_FD")
            .map(|p| (p.key.clone(), p.value.clone()))
            .collect();
        /* Set by jaild, never by the caller: how many sockets sit at fd 3…
         * and, in order, the path each is bound at as seen inside the jail
         * (atrium-listen's listener() reads them). */
        if !exec.listen.is_empty() {
            env_pairs.push(("ATRIUM_LISTEN_FDS".into(), exec.listen.len().to_string()));
            env_pairs.push(("ATRIUM_LISTEN_PATHS".into(), exec.listen.iter()
                .map(|p| validator::listen_path_in_jail(req, p).unwrap_or_default())
                .collect::<Vec<_>>().join(":")));
        }
        if exec.ready {
            env_pairs.push(("ATRIUM_READY_FD".into(), (3 + exec.listen.len()).to_string()));
        }
        match ffi::execve(&exec.path, &exec.argv, &env_pairs) {
            Ok(_) => unreachable!("execve returned Ok on success"),
            Err(e) => {
                eprintln!("jaild-child: execve {}: {e}", exec.path);
                ffi::child_exit(104);
            }
        }
    }

    /* ====== parent ====== */
    /* Deliver any directory descriptors in `stdio.extra` over their post-attach
     * socketpairs before dropping `stdio` (matches `dir_pass` below). */
    if let Some(CallerFds { extra, .. }) = &stdio {
        use std::os::unix::io::AsRawFd;
        for (idx, ours, _) in &extra_dir_passes {
            if let Err(e) = ffi::send_one_fd(ours.as_raw_fd(), extra[*idx].as_raw_fd()) {
                warn!("jaild: {}: handing over extra directory fd {}: {e}", req.name, 3 + *idx);
            }
        }
    }
    drop(extra_dir_passes);
    /* The child holds the caller's stdio now; jaild's copies must go, or the
     * broker's end would never see EOF when the worker exits. */
    drop(stdio);
    /* A trusted stick's directory goes to the child once it is attached
     * (above). If the child is already gone, the send fails and so does it. */
    if let (Some((ours, _)), Some((Some(dir), _))) = (&dir_pass, &fuse) {
        use std::os::unix::io::AsRawFd;
        if let Err(e) = ffi::send_one_fd(ours.as_raw_fd(), dir.as_raw_fd()) {
            warn!("jaild: {}: handing over the stick's directory: {e}", req.name);
        }
    }
    drop(dir_pass);
    /* Likewise the partition and /dev/fuse: the server holds them now. */
    drop(fuse);
    drop(control);
    /* The service holds its listening sockets now; the supervisor that sent
     * them keeps its own copies for restarts. */
    drop(listen);
    /* ★ A pre-created (Routed) jail was made persistent so it could be
     * networked before anything ran in it. Clear that now, so it dies with its
     * processes exactly like a create-and-attach jail. If the child has
     * already exited, clearing persist on an empty jail removes it at once. */
    if let Some(jid) = pre_created {
        if let Err(e) = ffi::set_persist(jid, false) {
            warn!("jaild: clear persist on jid {jid}: {e} — jail will outlive its process");
        }
    }
    if req.name.contains("navigator-engine") { start_trace("jaild", "pdfork-done", &format!("{} child={}", req.name, pdf.pid)) }
    info!("jaild: pdfork ok pid={} pdfd={} lo0_alias={:?}",
        pdf.pid, pdf.procdesc_fd, lo0_alias);

    /* Track every exec'd jail in state — needed for AttachMount
     * (looks up the jail's chroot path) and for lo0-alias
     * cleanup at RemoveJail. Exec'd jails use jid sentinel 0;
     * handle_remove special-cases this. */
    let jail_gen = state.add_exec(&req.name, pre_created.unwrap_or(0), lo0_alias, &req.path, exec.uid, exec.gid);
    if let (Some(f), Some(r)) = (&req.fuse, state.jails.last_mut()) {
        r.fuse_mount = Some(f.mountpoint.clone());
    }
    if let Err(e) = state.save(state_path) {
        warn!("jaild: state save after exec'd-jail create: {e}");
    }

    /* jid not knowable from the parent without enumerating the
     * kernel jail list; sentinel 0. The procdesc fd is the
     * authoritative lifecycle handle. */
    Ok(CreateOutcome {
        resp: CreateJailResponse {
            jid: 0,
            pid: pdf.pid,
            procdesc_attached: true,
            jail_gen,
        },
        procdesc_fd: Some(pdf.procdesc_fd),
        filtered: sysfil.is_some(),
    })
}

fn exec_in_jail_response(r: Result<(Response, Vec<i32>), JaildError>) -> (Response, Vec<i32>) {
    match r {
        Ok(ok) => ok,
        Err(JaildError::PolicyViolation { rule, detail }) => {
            (Response::PolicyDenied { rule: rule.into(), detail }, Vec::new())
        }
        Err(JaildError::Syscall { name, errno, msg }) => {
            (Response::SyscallFailed { name: name.into(), errno, msg }, Vec::new())
        }
        Err(other) => (Response::Error { detail: format!("{other}") }, Vec::new()),
    }
}

/// A jail jaild made, by name: its live jid (`None` when nothing runs in an
/// exec'd jail any more), root and whether it persists. Jails jaild did not
/// make are refused, as for every other request that names one.
fn handle_jail_info(name: &str, state: &PersistentState) -> (Response, Vec<i32>) {
    let Some(r) = state.jails.iter().rev().find(|j| j.name == name) else {
        return (Response::PolicyDenied {
            rule:   "jail_info.unknown_jail".into(),
            detail: format!("no jail named {name:?} in jaild state"),
        }, Vec::new());
    };
    let jid = ffi::jail_id_by_name(name);
    let (memory, memory_cap) = if jid.is_some() { (ffi::jail_memory_use(name), ffi::jail_memory_cap(name)) } else { (None, None) };
    (Response::JailInfo { jid, path: r.path.clone(), persist: r.persistent, memory, memory_cap }, Vec::new())
}

/// A TCP socket listening on 127.0.0.1:`port` (0: any) in the network stack
/// of a workspace, or of an app started under the debugger: a child
/// attaches to the jail, binds, listens and hands the socket back. The
/// socket is the caller's; nothing runs in the jail afterwards.
fn handle_listen_in_jail(
    name:    &str,
    port:    u16,
    dry_run: bool,
    state:   &PersistentState,
) -> Result<(Response, Vec<i32>), JaildError> {
    let Some(jail) = state.jails.iter().rev().find(|j| j.name == name) else {
        return Err(JaildError::PolicyViolation {
            rule:   "listen_in_jail.unknown_jail",
            detail: format!("no jail named {name:?} in jaild state"),
        });
    };
    if !class_may_debug(jail.class.as_ref()) {
        return Err(JaildError::PolicyViolation {
            rule:   "listen_in_jail.class",
            detail: "a listening socket only in a workspace, or an app under the debugger".into(),
        });
    }
    let Some(jid) = ffi::jail_id_by_name(name) else {
        return Err(JaildError::Syscall { name: "jail_id_by_name", errno: 0, msg: format!("jail {name:?} is not running") });
    };
    if dry_run {
        return Ok((Response::Ok, Vec::new()));
    }
    let sys = |name: &'static str| move |e: std::io::Error| JaildError::Syscall {
        name, errno: e.raw_os_error().unwrap_or(-1), msg: format!("{e}"),
    };
    /* A workspace with no network has its own lo0, down: the listener needs
     * it up. Nothing leaves the jail by it. */
    if let Err(e) = crate::routed::configure_loopback(name) {
        warn!("jaild: lo0 in {name}: {e}");
    }
    let (ours, theirs) = UnixStream::pair().map_err(sys("socketpair"))?;
    let pdf = ffi::pdfork().map_err(sys("pdfork"))?;
    if pdf.pid == 0 {
        /* ====== child ====== */
        drop(ours);
        if let Err(e) = ffi::jail_attach(jid) {
            eprintln!("jaild-child: jail_attach({jid}): {e}");
            ffi::child_exit(102);
        }
        match ffi::listen_loopback(port) {
            Ok(fd) => {
                if let Err(e) = atrium_fdpass::send_fd(theirs.as_raw_fd(), fd.as_raw_fd()) {
                    eprintln!("jaild-child: send listener: {e}");
                    ffi::child_exit(104);
                }
                ffi::child_exit(0);
            }
            Err(e) => {
                eprintln!("jaild-child: listen 127.0.0.1:{port} in {name}: {e}");
                ffi::child_exit(103);
            }
        }
    }
    /* ====== parent ====== */
    drop(theirs);
    // pdfork's descriptor is ours alone; dropping it reaps the child.
    let procdesc = ffi::owned_fd(pdf.procdesc_fd);
    ours.set_read_timeout(Some(std::time::Duration::from_secs(5))).map_err(sys("setsockopt"))?;
    let got = atrium_fdpass::recv_fd(ours.as_raw_fd()).map_err(sys("recv listener"))?;
    drop(procdesc);
    info!("jaild: listening socket on 127.0.0.1:{port} in {name}");
    Ok((Response::Ok, vec![ffi::into_raw(got)]))
}

/// Exec a process inside an EXISTING jaild-created jail on a pty (the
/// `ExecInJail` primitive; stoa.md §4.5). jaild allocates the pty in the
/// parent (keeping the master), then pdforks a child that `login_tty`s the
/// slave, `jail_attach`es the running jid (NO jail_set — never creates a
/// jail), drops privileges, and execs. On success returns
/// `[procdesc, pty_master]` for the caller to drive + reap.
fn handle_exec_in_jail(
    req:     &protocol::ExecInJailRequest,
    stdio:   Option<[OwnedFd; 3]>,
    policy:  &Policy,
    dry_run: bool,
    state:   &PersistentState,
) -> Result<(Response, Vec<i32>), JaildError> {
    /* jaild-created-only gate (same protection as Reap/SetRctl): the
     * target name MUST be in jaild's own state, so an exec can never
     * attach into the TCB or a jail jaild did not create. */
    let Some(jail) = state.jails.iter().rev().find(|j| j.name == req.name).cloned() else {
        return Ok((
            Response::PolicyDenied {
                rule: "exec.unknown_jail".into(),
                detail: format!(
                    "no jail named {:?} in jaild state — refusing to attach \
                     into a jail jaild did not create",
                    req.name
                ),
            },
            Vec::new(),
        ));
    };
    if policy.build_jails.as_ref().is_some_and(|b| jail.name.starts_with(&b.name_prefix)) {
        return Ok((
            Response::PolicyDenied {
                rule:   "exec_in_jail.build_jail".into(),
                detail: format!("jail {:?} is a disposable build jail; ExecInJail is forbidden", req.name),
            },
            Vec::new(),
        ));
    }
    if req.stdio != stdio.is_some() {
        return Err(JaildError::PolicyViolation {
            rule:   "exec_in_jail.stdio",
            detail: "stdio needs its three descriptors, and they need stdio".into(),
        });
    }
    /* A classed jail's rules on who may run in it; checked before anything
     * else so a refused identity never reaches a lookup of the live jail. */
    validator::validate_exec_in_jail(jail.class.as_ref(), req, &crate::identity::HostIdentity)?;

    /* Resolve the LIVE jid (exec'd jails carry sentinel 0 in state). */
    let jid = match ffi::jail_id_by_name(&jail.name) {
        Some(j) => j,
        None => {
            return Ok((
                Response::SyscallFailed {
                    name: "jail_id_by_name".into(),
                    errno: 0,
                    msg: format!("jail {:?} is not currently running", jail.name),
                },
                Vec::new(),
            ))
        }
    };

    /* Who runs: the identity the validator accepted, else the jail's root
     * when asked for, else the jail's own recorded uid. */
    let (uid, gid, groups) = match (&req.identity, req.want_root) {
        (Some(id), _) => (id.uid, id.gid, id.groups.clone()),
        (None, true) => (0, 0, Vec::new()),
        (None, false) => (jail.uid, jail.gid, Vec::new()),
    };
    let cwd = req.cwd.clone().unwrap_or_else(|| "/".into());
    let umask = req.umask.unwrap_or(0o022);

    if dry_run {
        info!(
            "[dry-run] exec-in-jail {} (jid {}) path={} uid={} (want_root={})",
            jail.name, jid, req.path, uid, req.want_root
        );
        return Ok((Response::JailExecStarted { pid: 0, uid }, Vec::new()));
    }

    /* A pty unless the caller brought its own stdio: allocated in the
     * PARENT, which keeps `master` to hand back; the child makes `slave`
     * its controlling tty. */
    let pty = if stdio.is_none() {
        Some(ffi::openpty_pair(req.cols, req.rows).map_err(|e| JaildError::Syscall {
            name: "openpty",
            errno: e.raw_os_error().unwrap_or(-1),
            msg: format!("{e}"),
        })?)
    } else {
        None
    };

    let pdf = ffi::pdfork().map_err(|e| {
        if let Some((m, s)) = pty {
            let _ = ffi::close_fd(m);
            let _ = ffi::close_fd(s);
        }
        JaildError::Syscall {
            name: "pdfork",
            errno: e.raw_os_error().unwrap_or(-1),
            msg: format!("{e}"),
        }
    })?;

    if pdf.pid == 0 {
        /* ====== child ====== */
        /* Valid stdio BEFORE jail_attach, so the child's own diagnostics
         * land somewhere: the pty's slave, or the caller's three. */
        let set = match (&pty, &stdio) {
            (Some((m, s)), _) => {
                let _ = ffi::close_fd(*m);
                ffi::login_tty(*s)
            }
            (None, Some(std)) => ffi::install_child_stdio(std.each_ref().map(|f| f.as_raw_fd())).map(|()| ffi::setsid()),
            (None, None) => unreachable!("one of the two, checked above"),
        };
        if let Err(e) = set {
            eprintln!("jaild-child: stdio: {e}");
            ffi::child_exit(101);
        }
        if !cores_allowed(jail.class.as_ref(), jail.filtered) {
            child_no_cores();
        }
        if let Err(e) = ffi::jail_attach(jid) {
            eprintln!("jaild-child: jail_attach({jid}): {e}");
            ffi::child_exit(102);
        }
        if let Err(e) = ffi::drop_privileges_groups(uid, gid, &groups) {
            eprintln!("jaild-child: drop_privileges({uid}, {gid}): {e}");
            ffi::child_exit(103);
        }
        /* After the drop: a folder the identity cannot enter is not entered. */
        if let Err(e) = ffi::child_cwd_umask(&cwd, umask) {
            eprintln!("jaild-child: chdir {cwd}: {e}");
            ffi::child_exit(105);
        }
        let env_pairs: Vec<(String, String)> =
            req.env.iter().map(|p| (p.key.clone(), p.value.clone())).collect();
        match ffi::execve(&req.path, &req.argv, &env_pairs) {
            Ok(_) => unreachable!("execve returned Ok on success"),
            Err(e) => {
                eprintln!("jaild-child: execve {}: {e}", req.path);
                ffi::child_exit(104);
            }
        }
    }

    /* ====== parent ====== */
    drop(stdio); // the child has its copies
    let mut out = vec![pdf.procdesc_fd];
    if let Some((master, slave)) = pty {
        let _ = ffi::close_fd(slave); // the child owns it now
        out.push(master);
    }
    info!("jaild: exec-in-jail {} (jid {}) pid={} uid={uid} pdfd={} stdio={}",
        jail.name, jid, pdf.pid, pdf.procdesc_fd, req.stdio);
    Ok((Response::JailExecStarted { pid: pdf.pid, uid }, out))
}

fn send_response(
    socket_fd: i32,
    resp:      &Response,
    fds:       &[i32],
) -> Result<(), JaildError> {
    let body = serde_json::to_vec(resp)?;
    ffi::send_frame_with_fds(socket_fd, &body, fds)?;
    Ok(())
}

fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    use std::os::unix::io::AsRawFd;
    crate::ffi::getpeereid(stream.as_raw_fd())
}

/// Bind a listener at `socket_path`, removing any stale socket
/// first. Returns the listener; caller is responsible for keeping
/// it alive for the duration of `serve`.
pub fn bind(socket_path: &Path) -> Result<UnixListener, JaildError> {
    if socket_path.exists() {
        std::fs::remove_file(socket_path)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    /* mode 0600 — only root can connect. Future: chown to a
     * dedicated _jaild user once we have per-user system uids
     * allocated. */
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(socket_path, perms)?;
    Ok(listener)
}

#[cfg(test)]
mod mount_dest_tests {
    use super::*;

    fn mount(source: &std::path::Path, dest: &std::path::Path, kind: MountKind) -> ResolvedMount {
        ResolvedMount {
            source: source.display().to_string(),
            dest: dest.display().to_string(),
            kind,
            size_mb: 0,
            owner: None,
            flags: ffi::MountFlags::default(),
        }
    }

    /// A registry file mounted onto the empty file the jail root provides
    /// (arcad's app-registry): create_dir_all on it failed with EEXIST.
    #[test]
    fn a_file_mounts_onto_the_existing_file_without_a_directory() {
        let t = tempfile::tempdir().unwrap();
        let (source, dest) = (t.path().join("app-registry"), t.path().join("root-registry"));
        std::fs::write(&source, b"x").unwrap();
        std::fs::write(&dest, b"").unwrap();
        prepare_dest(&mount(&source, &dest, MountKind::RoNullfs), &t.path().to_string_lossy()).unwrap();
        assert!(std::fs::metadata(&dest).unwrap().is_file());
    }

    /// The refusals beside it: jaild does not invent the file, and a file
    /// does not mount onto a directory.
    #[test]
    fn a_file_source_needs_a_regular_file_destination() {
        let t = tempfile::tempdir().unwrap();
        let source = t.path().join("registry");
        std::fs::write(&source, b"x").unwrap();
        let missing = t.path().join("missing");
        assert!(prepare_dest(&mount(&source, &missing, MountKind::RoNullfs), &t.path().to_string_lossy()).is_err());
        assert!(!missing.exists());
        let dir = t.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        assert!(prepare_dest(&mount(&source, &dir, MountKind::RwNullfs), &t.path().to_string_lossy()).is_err());
    }

    #[test]
    fn directory_and_tmpfs_mounts_still_get_their_directory() {
        let t = tempfile::tempdir().unwrap();
        let dest = t.path().join("a/b");
        prepare_dest(&mount(t.path(), &dest, MountKind::RoNullfs), &t.path().to_string_lossy()).unwrap();
        assert!(dest.is_dir());
        let tmp = t.path().join("tmp/x");
        prepare_dest(&mount(std::path::Path::new(""), &tmp, MountKind::Tmpfs), &t.path().to_string_lossy()).unwrap();
        assert!(tmp.is_dir());
    }

    /// A link in the root left by an earlier run: nothing is made through it
    /// outside the root, and a link that stays inside is followed.
    #[test]
    fn directories_are_never_made_through_a_link_out_of_the_root() {
        let t = tempfile::tempdir().unwrap();
        let (root, host) = (t.path().join("root"), t.path().join("host"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        std::os::unix::fs::symlink(&host, root.join("var")).unwrap();
        let r = root.to_string_lossy();
        let e = prepare_dest(&mount(t.path(), &root.join("var/made"), MountKind::RoNullfs), &r).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert!(!host.join("made").exists(), "made a host directory through the link");
        std::fs::create_dir_all(root.join("usr/share")).unwrap();
        std::os::unix::fs::symlink("usr/share", root.join("share")).unwrap();
        prepare_dest(&mount(t.path(), &root.join("share/x"), MountKind::RoNullfs), &r).unwrap();
        assert!(root.join("usr/share/x").is_dir());
        assert!(prepare_dest(&mount(t.path(), &t.path().join("elsewhere"), MountKind::RoNullfs), &r).is_err());
    }
}

#[cfg(test)]
mod rctl_tests {
    use super::*;
    use crate::protocol::RctlLimits;

    fn policy(allow: bool) -> Policy {
        let mut p: Policy = toml::from_str(&std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap()
                .join("etc/jaild.policy.toml")).unwrap()).unwrap();
        p.resource_control.allow_rctl = allow;
        p
    }

    fn rule(r: Result<(), JaildError>) -> &'static str {
        match r { Err(JaildError::PolicyViolation { rule, .. }) => rule, other => panic!("{other:?}") }
    }

    #[test]
    fn out_of_range_limits_are_refused_before_anything_else() {
        let p = policy(true);
        assert_eq!(rule(check_rctl_limits(&RctlLimits { memoryuse_mb: Some(1), ..Default::default() }, &p)), "rctl.memoryuse.range");
        assert_eq!(rule(check_rctl_limits(&RctlLimits { pcpu: Some(0), ..Default::default() }, &p)), "rctl.pcpu.range");
        assert_eq!(rule(check_rctl_limits(&RctlLimits { pcpu: Some(6401), ..Default::default() }, &p)), "rctl.pcpu.range");
    }

    #[test]
    fn a_limit_jaild_may_not_apply_is_a_refusal_not_an_uncapped_jail() {
        let l = RctlLimits { memoryuse_mb: Some(512), pcpu: Some(100), ..Default::default() };
        assert_eq!(rule(check_rctl_limits(&l, &policy(false))), "rctl.disabled");
        // With the policy allowing it, a host whose kernel has no RACCT
        // (this test host, unless it is a FreeBSD booted with it) refuses
        // naming the loader tunable.
        if !ffi::racct_enabled() {
            assert_eq!(rule(check_rctl_limits(&l, &policy(true))), "rctl.racct_disabled");
        }
    }
}

/// Where a jailed child's stdout/stderr go before it runs.
///
/// ★ ONE LOG PER APP for one-shot instances, not one per instance. A one-shot
/// gets its CALLER's stdio installed straight after this redirect, so its
/// log only ever receives the few lines a failure before that writes (each
/// tagged with the instance name), and opening it O_CREAT per instance left
/// one near-empty file per run: 339 in /var/log/atrium after one FreeBSD
/// session (portcullis.md §6.5.2e′ snags), with nothing to rotate them.
/// Instance names are `app-<id>--<tag>` (`portcullis_jail::jaild_instance_name`);
/// the app's log is named by everything before the last `--`. A service,
/// or a name of any other shape, keeps its own `<name>.log`.
pub fn child_log_path(name: &str, oneshot: bool) -> String {
    let stem = match (oneshot, name.rsplit_once("--")) {
        (true, Some((app, tag))) if name.starts_with("app-") && app.len() > "app-".len() && !tag.is_empty() => app,
        _ => name,
    };
    format!("/var/log/atrium/{stem}.log")
}

#[cfg(test)]
mod child_log_tests {
    use super::child_log_path;

    /// ★ §6.5.2e′ snag: one file per one-shot instance (339 after a session).
    /// Every instance of an app now shares the app's log.
    #[test]
    fn one_shot_instances_share_their_apps_log() {
        let a = child_log_path("app-org-atrium-navigator-converter--conv-1a2b", true);
        let b = child_log_path("app-org-atrium-navigator-converter--conv-ffff", true);
        assert_eq!(a, "/var/log/atrium/app-org-atrium-navigator-converter.log");
        assert_eq!(a, b);
        assert_ne!(a, child_log_path("app-org-atrium-navigator-worker--doc-7", true), "apps stay apart");
        // The instance id `portcullis_jail::jaild_instance_name` gives a
        // single-instance run.
        assert_eq!(child_log_path("app-org-x--0", true), "/var/log/atrium/app-org-x.log");
    }

    /// The allowed case beside it: a service keeps its own log, and a name
    /// that is not an instance name is never shortened (an empty stem or a
    /// bare `app-` would merge unrelated jails into one file).
    #[test]
    fn services_and_other_names_keep_their_own_log() {
        assert_eq!(child_log_path("frescod", false), "/var/log/atrium/frescod.log");
        assert_eq!(child_log_path("app-org-x--0", false), "/var/log/atrium/app-org-x--0.log",
            "not a one-shot: unchanged");
        assert_eq!(child_log_path("svc--x", true), "/var/log/atrium/svc--x.log");
        assert_eq!(child_log_path("app---x", true), "/var/log/atrium/app---x.log");
        assert_eq!(child_log_path("app-org-x--", true), "/var/log/atrium/app-org-x--.log");
    }
}

#[cfg(test)]
mod core_tests {
    use super::{cores_allowed, JailClass};

    #[test]
    fn only_an_unfiltered_debug_launch_or_own_dev_build_may_dump() {
        let app = |debug| JailClass::App { owner: "ada".into(), app_id: "org.atrium.mail".into(), debug };
        let develop = JailClass::Develop { owner: "ada".into() };
        let terminal = JailClass::Terminal { owner: "ada".into() };
        assert!(!cores_allowed(None, false), "an unclassed (service, worker) jail");
        assert!(!cores_allowed(Some(&app(false)), false), "an app");
        assert!(!cores_allowed(Some(&terminal), false), "a console");
        assert!(cores_allowed(Some(&app(true)), false), "an app under the debugger");
        assert!(cores_allowed(Some(&develop), false), "a workspace");
        assert!(!cores_allowed(Some(&app(true)), true), "a filtered jail never");
        assert!(!cores_allowed(Some(&develop), true));
        let dev = |owner: &str, id: &str| JailClass::App { owner: owner.into(), app_id: id.into(), debug: false };
        assert!(cores_allowed(Some(&dev("ada", "dev.ada.scratch.org.example.crash")), false), "the owner's dev build");
        assert!(!cores_allowed(Some(&dev("ada", "dev.ada.scratch.org.example.crash")), true), "filtered, never");
        assert!(!cores_allowed(Some(&dev("bob", "dev.ada.scratch.org.example.crash")), false), "someone else's dev build");
        assert!(!cores_allowed(Some(&dev("ada", "dev.adam.scratch.x")), false), "an owner whose name only starts the same");
        assert!(!cores_allowed(Some(&dev("ada", "dev.ada.")), false));
        assert!(!cores_allowed(Some(&dev("", "dev..x")), false));
    }
}

#[cfg(test)]
mod listen_target_tests {
    use super::listen_target;
    use crate::protocol::{ListenFrom, NetGrants, NetListen, Response};
    use crate::state::{PersistentState, RoutedNet};

    #[test]
    fn only_a_loaded_this_computer_tcp_port_is_named() {
        let g = |listen: Vec<NetListen>| NetGrants { app_key: "0123456789abcdef".into(), listen, ..NetGrants::default() };
        let mine = NetListen { port: 8080, udp: false, from: ListenFrom::ThisComputer { owner_uid: 1001, owner: "ada".into() } };
        let lan = NetListen { port: 9000, udp: false, from: ListenFrom::Lan { iface: "vtnet0".into(), subnet: "192.168.1.0/24".into() } };
        let mut st = PersistentState::default();
        st.routed_nets.push(RoutedNet { jail_name: "a".into(), slot: 3, epair_a: "epair3a".into(), tables: vec![], grants: Some(g(vec![mine, lan])) });
        st.routed_nets.push(RoutedNet { jail_name: "b".into(), slot: 4, epair_a: "epair4a".into(), tables: vec![], grants: None });
        assert!(matches!(listen_target(&st, "a", 8080), Response::ListenTarget { addr } if addr == "100.64.0.14:8080"));
        for (j, p) in [("a", 9000), ("a", 8081), ("b", 8080), ("c", 8080)] {
            assert!(matches!(listen_target(&st, j, p), Response::PolicyDenied { .. }), "{j}:{p} must be refused");
        }
    }
}

#[derive(Debug, Clone)]
struct RctlOverride {
    jail_gen: u64,
    conn_fd: RawFd,
    expires_at: Instant,
    limits: RctlLimits,
}

#[derive(Debug, Clone)]
struct NetQosLease {
    jail_gen: u64,
    conn_fd: RawFd,
    expires_at: Instant,
    tier: NetQosTier,
}

impl NetQosLease {
    fn spec(&self) -> crate::routed::DummynetSpec {
        match self.tier {
            NetQosTier::Priority => crate::routed::DummynetSpec::Queue(crate::routed::GAMEMODE_QUEUE_PRIO),
            NetQosTier::BulkCap => crate::routed::DummynetSpec::Pipe(crate::routed::GAMEMODE_PIPE_BULK),
        }
    }
}

#[derive(Debug, Default)]
struct RuntimeLeases {
    rctl: HashMap<String, RctlOverride>,
    net_qos: HashMap<String, NetQosLease>,
}

impl RuntimeLeases {
    fn poll_interval(&self) -> Option<Duration> {
        (!self.rctl.is_empty() || !self.net_qos.is_empty()).then_some(Duration::from_millis(500))
    }

    fn active_rctl(&self, jail_name: &str, jail_gen: u64, now: Instant) -> Option<&RctlOverride> {
        self.rctl
            .get(jail_name)
            .filter(|o| o.jail_gen == jail_gen && o.expires_at > now)
    }

    fn active_dummynet_spec(&self, jail_name: &str, now: Instant) -> Option<crate::routed::DummynetSpec> {
        self.net_qos
            .get(jail_name)
            .filter(|q| q.expires_at > now)
            .map(NetQosLease::spec)
    }

    fn drop_jail(&mut self, jail_name: &str, dry_run: bool) {
        self.rctl.remove(jail_name);
        let removed_qos = self.net_qos.remove(jail_name).is_some();
        if !dry_run && removed_qos && self.net_qos.is_empty() {
            crate::routed::flush_gamemode_dummynet();
        }
    }

    fn sweep(&mut self, mux: &Mux<LengthPrefixed>, state: &PersistentState, dry_run: bool) {
        let now = Instant::now();
        let dead_rctl: Vec<(String, RctlOverride)> = self
            .rctl
            .iter()
            .filter(|(_, o)| !mux.contains_fd(o.conn_fd) || o.expires_at <= now)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (jail_name, ov) in dead_rctl {
            self.rctl.remove(&jail_name);
            restore_rctl_after_override(&jail_name, ov.jail_gen, &ov.limits, state, dry_run);
        }

        let dead_qos: Vec<String> = self
            .net_qos
            .iter()
            .filter(|(_, q)| !mux.contains_fd(q.conn_fd) || q.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        if !dead_qos.is_empty() {
            for jail_name in dead_qos {
                self.net_qos.remove(&jail_name);
                reload_baseline_anchor(&jail_name, state, dry_run);
            }
            if !dry_run && self.net_qos.is_empty() {
                crate::routed::flush_gamemode_dummynet();
            }
        }
    }
}

fn min_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn min_opt_u32(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Apply `min(manifest_ceiling, gamemode_cap)` across every requested limit so
/// a transient Game Mode lease never loosens a static manifest/build ceiling.
fn clamp_gamemode_limits(ceilings: &RctlLimits, req: &GameModeRctlRequest) -> RctlLimits {
    RctlLimits {
        memoryuse_mb: req.memoryuse_mb.map(|v| ceilings.memoryuse_mb.map_or(v, |c| v.min(c))),
        pcpu: req.pcpu.map(|v| ceilings.pcpu.map_or(v, |c| v.min(c))),
        readbps: req.readbps.map(|v| ceilings.readbps.map_or(v, |c| v.min(c))),
        writebps: req.writebps.map(|v| ceilings.writebps.map_or(v, |c| v.min(c))),
        readiops: req.readiops.map(|v| ceilings.readiops.map_or(v, |c| v.min(c))),
        writeiops: req.writeiops.map(|v| ceilings.writeiops.map_or(v, |c| v.min(c))),
    }
}

/// Compute effective `memfed` RCTL limits clamped against both permanent
/// manifest ceilings and any active transient Game Mode override.
fn effective_set_rctl(
    ceilings: &RctlLimits,
    req: &SetRctlRequest,
    active_gm: Option<&RctlLimits>,
) -> RctlLimits {
    let clamp_u64 = |req_v: Option<u64>, ceil_v: Option<u64>, gm_v: Option<u64>| -> Option<u64> {
        let bound = min_opt_u64(ceil_v, gm_v);
        req_v.map(|v| bound.map_or(v, |b| v.min(b)))
    };
    let clamp_u32 = |req_v: Option<u32>, ceil_v: Option<u32>, gm_v: Option<u32>| -> Option<u32> {
        let bound = min_opt_u32(ceil_v, gm_v);
        req_v.map(|v| bound.map_or(v, |b| v.min(b)))
    };
    let gm_mem = active_gm.and_then(|g| g.memoryuse_mb);
    let gm_pcpu = active_gm.and_then(|g| g.pcpu);
    let gm_rbps = active_gm.and_then(|g| g.readbps);
    let gm_wbps = active_gm.and_then(|g| g.writebps);
    let gm_riops = active_gm.and_then(|g| g.readiops);
    let gm_wiops = active_gm.and_then(|g| g.writeiops);

    RctlLimits {
        memoryuse_mb: clamp_u64(Some(req.memoryuse_mb), ceilings.memoryuse_mb, gm_mem),
        pcpu: clamp_u32(req.pcpu, ceilings.pcpu, gm_pcpu),
        readbps: clamp_u64(req.readbps, ceilings.readbps, gm_rbps),
        writebps: clamp_u64(req.writebps, ceilings.writebps, gm_wbps),
        readiops: clamp_u64(req.readiops, ceilings.readiops, gm_riops),
        writeiops: clamp_u64(req.writeiops, ceilings.writeiops, gm_wiops),
    }
}

fn diff_cleared_fields(prev: &RctlLimits, next: &RctlLimits) -> RctlLimits {
    RctlLimits {
        memoryuse_mb: prev.memoryuse_mb.filter(|_| next.memoryuse_mb.is_none()),
        pcpu: prev.pcpu.filter(|_| next.pcpu.is_none()),
        readbps: prev.readbps.filter(|_| next.readbps.is_none()),
        writebps: prev.writebps.filter(|_| next.writebps.is_none()),
        readiops: prev.readiops.filter(|_| next.readiops.is_none()),
        writeiops: prev.writeiops.filter(|_| next.writeiops.is_none()),
    }
}

fn clamp_gamemode_rctl_ttl(ttl_ms: u64) -> Duration {
    let ms = if ttl_ms == 0 { 8_000 } else { ttl_ms.clamp(5_000, 10_000) };
    Duration::from_millis(ms)
}

fn clamp_gamemode_net_qos_ttl(ttl_ms: u64) -> Duration {
    let ms = if ttl_ms == 0 { 5_000 } else { ttl_ms.clamp(1_000, 5_000) };
    Duration::from_millis(ms)
}

fn restore_rctl_after_override(
    jail_name: &str,
    jail_gen: u64,
    prev_limits: &RctlLimits,
    state: &PersistentState,
    dry_run: bool,
) {
    if dry_run {
        info!("[dry-run] restore rctl ceilings for {jail_name} (gen {jail_gen})");
        return;
    }
    let Some(jail) = state.jails.iter().rev().find(|j| j.name == jail_name && j.jail_gen == jail_gen) else {
        return;
    };
    let mut ceilings = jail.rctl_ceilings.clone();
    if ceilings.memoryuse_mb.is_none() {
        ceilings.memoryuse_mb = jail.memory_ceiling_mb;
    }
    if let Err(e) = ffi::restore_jail_rctl_limits(&jail.name, &ceilings, prev_limits) {
        warn!("jaild: restore rctl ceilings for {} (gen {jail_gen}): {e}", jail.name);
    }
}

fn reload_baseline_anchor(jail_name: &str, state: &PersistentState, dry_run: bool) {
    if dry_run {
        info!("[dry-run] reload baseline pf anchor for {jail_name}");
        return;
    }
    if let Some(net) = state.routed_nets.iter().find(|n| n.jail_name == jail_name) {
        if let Err(e) = crate::routed::load_anchor(&net.jail_name, &net.epair_a, net.slot, net.grants.as_ref()) {
            warn!("jaild: reload baseline pf anchor {}: {e}", net.jail_name);
        }
    }
}

fn handle_jail_snapshot(state: &PersistentState, dry_run: bool) -> Response {
    let jails = state
        .jails
        .iter()
        .map(|j| {
            // Exec'd (persist=0) jails are recorded with sentinel jid 0 because
            // jail_set(2) runs in the pdfork child; resolve the live kernel jid
            // by name so ServiceSnapshot / InstanceSnapshot consumers see live
            // jids (> 0) and fail closed (0) for exited jails.
            let live_jid = if !dry_run && j.jid <= 0 {
                ffi::jail_id_by_name(&j.name).unwrap_or(0)
            } else {
                j.jid
            };
            JailSnapshotEntry {
                jail_name: j.name.clone(),
                jid: live_jid,
                jail_gen: j.jail_gen,
                uid: j.uid,
                class: j.class.clone(),
                is_build: j.is_build,
            }
        })
        .collect();
    Response::JailSnapshot { jails }
}

fn handle_set_gamemode_rctl(
    req: GameModeRctlRequest,
    conn_fd: RawFd,
    policy: &Policy,
    dry_run: bool,
    state: &PersistentState,
    leases: &mut RuntimeLeases,
) -> Response {
    if !policy.resource_control.allow_rctl {
        return Response::PolicyDenied {
            rule: "rctl.disabled".into(),
            detail: "policy.resource_control.allow_rctl = false".into(),
        };
    }
    let Some(jail) = state.jails.iter().rev().find(|j| j.name == req.jail_name) else {
        return Response::PolicyDenied {
            rule: "rctl.unknown_jail".into(),
            detail: format!("no jail named {:?} in jaild state", req.jail_name),
        };
    };
    if jail.jail_gen != req.jail_gen {
        return Response::PolicyDenied {
            rule: "rctl.stale_generation".into(),
            detail: format!(
                "jail {:?} generation mismatch: got {}, live {}",
                req.jail_name, req.jail_gen, jail.jail_gen
            ),
        };
    }
    let mut ceilings = jail.rctl_ceilings.clone();
    if ceilings.memoryuse_mb.is_none() {
        ceilings.memoryuse_mb = jail.memory_ceiling_mb;
    }
    let effective = clamp_gamemode_limits(&ceilings, &req);
    let ttl = clamp_gamemode_rctl_ttl(req.ttl_ms);

    if !dry_run {
        if let Some(prev) = leases.rctl.get(&jail.name) {
            let cleared = diff_cleared_fields(&prev.limits, &effective);
            if !cleared.is_empty() {
                if let Err(e) = ffi::restore_jail_rctl_limits(&jail.name, &ceilings, &cleared) {
                    warn!("jaild: SetGameModeRctl restore_jail_rctl_limits {}: {e}", jail.name);
                    return Response::SyscallFailed {
                        name: "restore_jail_rctl_limits".into(),
                        errno: e.raw_os_error().unwrap_or(0),
                        msg: format!("{e}"),
                    };
                }
            }
        }
        if !effective.is_empty() {
            if let Err(e) = ffi::set_jail_rctl_limits(&jail.name, &effective) {
                warn!("jaild: SetGameModeRctl set_jail_rctl_limits {}: {e}", jail.name);
                return Response::SyscallFailed {
                    name: "set_jail_rctl_limits".into(),
                    errno: e.raw_os_error().unwrap_or(0),
                    msg: format!("{e}"),
                };
            }
        }
        info!("jaild: SetGameModeRctl {} (gen={}) -> {effective:?}", jail.name, jail.jail_gen);
    }

    leases.rctl.insert(
        jail.name.clone(),
        RctlOverride {
            jail_gen: jail.jail_gen,
            conn_fd,
            expires_at: Instant::now() + ttl,
            limits: effective,
        },
    );
    Response::Ok
}

fn handle_clear_gamemode_rctl(
    jail_name: &str,
    jail_gen: u64,
    dry_run: bool,
    state: &PersistentState,
    leases: &mut RuntimeLeases,
) -> Response {
    if let Some(ov) = leases.rctl.get(jail_name).cloned() {
        if ov.jail_gen == jail_gen {
            leases.rctl.remove(jail_name);
            restore_rctl_after_override(jail_name, jail_gen, &ov.limits, state, dry_run);
        }
    }
    Response::Ok
}

fn handle_set_gamemode_net_qos(
    req: GameModeNetQosRequest,
    conn_fd: RawFd,
    dry_run: bool,
    state: &PersistentState,
    leases: &mut RuntimeLeases,
) -> Response {
    let Some(jail) = state.jails.iter().rev().find(|j| j.name == req.jail_name) else {
        return Response::PolicyDenied {
            rule: "network.qos_unknown_jail".into(),
            detail: format!("no jail named {:?} in jaild state", req.jail_name),
        };
    };
    if jail.jail_gen != req.jail_gen {
        return Response::PolicyDenied {
            rule: "network.qos_stale_generation".into(),
            detail: format!(
                "jail {:?} generation mismatch: got {}, live {}",
                req.jail_name, req.jail_gen, jail.jail_gen
            ),
        };
    }
    let Some(net) = state.routed_nets.iter().find(|n| n.jail_name == req.jail_name) else {
        return Response::PolicyDenied {
            rule: "network.qos_no_routed_net".into(),
            detail: format!("jail {:?} holds no routed vnet interface", req.jail_name),
        };
    };
    let bw_kbps = match req.tier {
        NetQosTier::Priority => 0,
        NetQosTier::BulkCap => match crate::routed::validate_bulk_bw_kbps(req.bw_kbps) {
            Ok(bw) => bw,
            Err(detail) => return Response::PolicyDenied { rule: "network.qos_bw".into(), detail },
        },
    };
    let ttl = clamp_gamemode_net_qos_ttl(req.ttl_ms);
    let lease = NetQosLease {
        jail_gen: jail.jail_gen,
        conn_fd,
        expires_at: Instant::now() + ttl,
        tier: req.tier,
    };

    if !dry_run {
        let cfg_res = match req.tier {
            NetQosTier::Priority => crate::routed::configure_dummynet_priority(),
            NetQosTier::BulkCap => crate::routed::configure_dummynet_bulk(bw_kbps),
        };
        if let Err(e) = cfg_res {
            warn!("jaild: SetGameModeNetQos dnctl {}: {e}", jail.name);
            return Response::SyscallFailed {
                name: "dnctl".into(),
                errno: e.raw_os_error().unwrap_or(0),
                msg: format!("{e}"),
            };
        }
        if let Err(e) = crate::routed::load_anchor_with_qos(
            &net.jail_name,
            &net.epair_a,
            net.slot,
            net.grants.as_ref(),
            Some(lease.spec()),
        ) {
            warn!("jaild: SetGameModeNetQos pfctl {}: {e}", jail.name);
            return Response::SyscallFailed {
                name: "pfctl".into(),
                errno: e.raw_os_error().unwrap_or(0),
                msg: format!("{e}"),
            };
        }
        info!("jaild: SetGameModeNetQos {} (gen={}) -> {:?}", jail.name, jail.jail_gen, req.tier);
    }

    leases.net_qos.insert(jail.name.clone(), lease);
    Response::Ok
}

fn handle_clear_gamemode_net_qos(
    jail_name: &str,
    jail_gen: u64,
    dry_run: bool,
    state: &PersistentState,
    leases: &mut RuntimeLeases,
) -> Response {
    if let Some(q) = leases.net_qos.get(jail_name) {
        if q.jail_gen == jail_gen {
            leases.net_qos.remove(jail_name);
            reload_baseline_anchor(jail_name, state, dry_run);
            if !dry_run && leases.net_qos.is_empty() {
                crate::routed::flush_gamemode_dummynet();
            }
        }
    }
    Response::Ok
}

#[cfg(test)]
mod gamemode_lease_tests {
    use super::*;
    use crate::state::JailRecord;

    fn make_jail(name: &str, gen: u64, is_build: bool, ceilings: RctlLimits) -> JailRecord {
        JailRecord {
            name: name.into(),
            jid: 42,
            created_at_unix: 0,
            lo0_alias: None,
            path: format!("/jails/{name}"),
            uid: 1001,
            gid: 1001,
            memory_ceiling_mb: ceilings.memoryuse_mb,
            rctl_ceilings: ceilings,
            jail_gen: gen,
            is_build,
            fuse_mount: None,
            class: None,
            persistent: false,
            filtered: false,
        }
    }

    fn policy_with_rctl() -> Policy {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../etc/jaild.policy.toml");
        let mut p = Policy::load(path).expect("load etc/jaild.policy.toml");
        p.resource_control.allow_rctl = true;
        p
    }

    #[test]
    fn gamemode_rctl_clamps_to_manifest_ceiling_and_permits_build_jail_tightening() {
        let mut st = PersistentState::empty();
        st.jails.push(make_jail(
            "build-fabrica-1",
            7,
            true,
            RctlLimits {
                memoryuse_mb: Some(2048),
                pcpu: Some(400),
                readbps: Some(50_000_000),
                ..Default::default()
            },
        ));
        let policy = policy_with_rctl();
        let mut leases = RuntimeLeases::default();

        // Build jail allows SetGameModeRctl tightening even while regular SetRctl refuses build jails.
        let req = GameModeRctlRequest {
            jail_name: "build-fabrica-1".into(),
            jail_gen: 7,
            ttl_ms: 8_000,
            // Tries to loosen memoryuse (8192 > 2048) and pcpu (800 > 400), while tightening readbps.
            memoryuse_mb: Some(8192),
            pcpu: Some(800),
            readbps: Some(10_000_000),
            writebps: Some(5_000_000),
            readiops: None,
            writeiops: None,
        };
        let resp = handle_set_gamemode_rctl(req, 10, &policy, true, &st, &mut leases);
        assert!(matches!(resp, Response::Ok), "{resp:?}");
        let ov = leases.rctl.get("build-fabrica-1").expect("override stored");
        assert_eq!(ov.limits.memoryuse_mb, Some(2048), "clamped to permanent manifest ceiling");
        assert_eq!(ov.limits.pcpu, Some(400), "clamped to build-jail pcpu ceiling");
        assert_eq!(ov.limits.readbps, Some(10_000_000));
        assert_eq!(ov.limits.writebps, Some(5_000_000));

        // Normal SetRctl still denies build jails.
        let memfed_req = SetRctlRequest {
            jail_name: "build-fabrica-1".into(),
            memoryuse_mb: 1024,
            pcpu: Some(100),
            readbps: None,
            writebps: None,
            readiops: None,
            writeiops: None,
        };
        assert!(matches!(
            handle_set_rctl(memfed_req, &policy, true, &st, &leases),
            Response::PolicyDenied { rule, .. } if rule == "rctl.build_jail"
        ));
    }

    #[test]
    fn stale_generation_is_rejected_for_rctl_and_net_qos() {
        let mut st = PersistentState::empty();
        st.jails.push(make_jail("app-game--1", 9, false, RctlLimits::default()));
        let policy = policy_with_rctl();
        let mut leases = RuntimeLeases::default();

        let resp = handle_set_gamemode_rctl(
            GameModeRctlRequest {
                jail_name: "app-game--1".into(),
                jail_gen: 8,
                ttl_ms: 6_000,
                memoryuse_mb: None,
                pcpu: Some(25),
                readbps: None,
                writebps: None,
                readiops: None,
                writeiops: None,
            },
            11,
            &policy,
            true,
            &st,
            &mut leases,
        );
        assert!(matches!(resp, Response::PolicyDenied { rule, .. } if rule == "rctl.stale_generation"));
        assert!(leases.rctl.is_empty());

        let qresp = handle_set_gamemode_net_qos(
            GameModeNetQosRequest {
                jail_name: "app-game--1".into(),
                jail_gen: 8,
                tier: NetQosTier::Priority,
                bw_kbps: None,
                ttl_ms: 5_000,
            },
            11,
            true,
            &st,
            &mut leases,
        );
        assert!(matches!(qresp, Response::PolicyDenied { rule, .. } if rule == "network.qos_stale_generation"));
    }

    #[test]
    fn memfed_set_rctl_honors_active_gamemode_override_without_loosening() {
        let ceilings = RctlLimits {
            memoryuse_mb: Some(4096),
            pcpu: Some(200),
            readbps: Some(100_000_000),
            ..Default::default()
        };
        let gm = RctlLimits {
            memoryuse_mb: Some(1536),
            pcpu: Some(50),
            writebps: Some(4_000_000),
            ..Default::default()
        };
        let req = SetRctlRequest {
            jail_name: "bg-app".into(),
            memoryuse_mb: 3072,
            pcpu: Some(150),
            readbps: Some(200_000_000),
            writebps: Some(10_000_000),
            readiops: Some(500),
            writeiops: None,
        };
        let eff = effective_set_rctl(&ceilings, &req, Some(&gm));
        assert_eq!(eff.memoryuse_mb, Some(1536));
        assert_eq!(eff.pcpu, Some(50));
        assert_eq!(eff.readbps, Some(100_000_000));
        assert_eq!(eff.writebps, Some(4_000_000));
        assert_eq!(eff.readiops, Some(500));
        assert_eq!(eff.writeiops, None);
    }

    #[test]
    fn ttl_expiry_and_eof_drop_transient_leases_while_preserving_ceilings() {
        let mut st = PersistentState::empty();
        let ceil = RctlLimits {
            memoryuse_mb: Some(2048),
            pcpu: Some(100),
            ..Default::default()
        };
        st.jails.push(make_jail("bg-worker", 5, false, ceil.clone()));
        let mut leases = RuntimeLeases::default();
        leases.rctl.insert(
            "bg-worker".into(),
            RctlOverride {
                jail_gen: 5,
                conn_fd: 9999,
                expires_at: Instant::now() - Duration::from_secs(1),
                limits: RctlLimits {
                    pcpu: Some(25),
                    writebps: Some(1_000_000),
                    ..Default::default()
                },
            },
        );
        let dir = std::env::temp_dir().join(format!("jaild-mux-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("l.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let mux: Mux<LengthPrefixed> = Mux::new(listener).unwrap();
        leases.sweep(&mux, &st, true);
        assert!(leases.rctl.is_empty(), "expired/dead lease swept");
        assert_eq!(st.jails[0].rctl_ceilings, ceil, "permanent ceilings never wiped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
