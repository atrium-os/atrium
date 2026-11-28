//! atrium-portcullisd-bootstrap — system-service launcher +
//! supervisor.
//!
//! Reads `/etc/atrium/services.d/*.toml`, connects to jaild,
//! sends a `CreateJail` request for each enabled manifest in
//! lexicographic order. For exec'd services it then enters a
//! kqueue loop with `EVFILT_PROCDESC` registrations; on
//! `NOTE_EXIT` it consults the manifest's `[supervision].restart`
//! policy and either re-launches (with cooldown + burst cap) or
//! retires the service.
//!
//! Persistent-jail manifests (no `[exec]` block) are launched
//! once and not supervised — they live in jaild's state file
//! until removed.
//!
//! Modes:
//!   default            launch + kqueue-supervise forever
//!   --once             launch + exit (V1 behaviour; the kernel
//!                      closes our procdesc fds → exec'd jails
//!                      die)
//!   --dry-run          parse + log + exit, no jaild calls
//!
//! Usage:
//!     atrium-portcullisd-bootstrap [--socket /var/run/atrium/jaild.sock]
//!                                  [--services-dir /etc/atrium/services.d]
//!                                  [--once] [--dry-run]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use jaild::protocol::{CreateJailRequest, ExecSpec, MountKind, MountSpec, Request, Response, TmpfsOwner};
use log::{error, info, warn};
use portcullisd::host_mount;
use portcullisd::init_phase::{self, InitOutcome};
use portcullisd::jaild_client::Client;
use portcullisd::listeners;
use portcullisd::supervisor::{self, Supervisor};
use portcullisd::system_services::{self, LoadOutcome, ManifestVolumeKind, ServiceManifest};
use portcullisd::volumes_client;

const DEFAULT_SOCKET: &str = "/var/run/atrium/jaild.sock";
const DEFAULT_SVCDIR: &str = "/etc/atrium/services.d";
const DEFAULT_VOLUMES_SOCKET: &str = "/var/run/atrium/atrium-volumes.sock";

/// How long to wait for jaild's and atrium-volumes' sockets at boot.
/// One line per service: ready, or why not (fast-boot.md §6.2).
const BOOT_STATUS: &str = "/var/run/atrium/boot-status";
const JAILD_WAIT:   Duration = Duration::from_secs(30);
const VOLUMES_WAIT: Duration = Duration::from_secs(10);

/// Connect with `f`, retrying while the service is not up yet (its socket
/// does not exist, or exists but nobody listens) until `budget` runs out.
/// Retries start at 5 ms and back off to 100 ms, so a service that comes up
/// in 30 ms costs about 30 ms, not a fixed sleep.
fn connect_when_up<T>(what: &str, budget: Duration,
                      mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    let start = std::time::Instant::now();
    let mut pause = Duration::from_millis(5);
    let mut said = false;
    loop {
        match f() {
            Ok(c) => {
                if said { info!("{what} is up after {} ms", start.elapsed().as_millis()); }
                return Ok(c);
            }
            Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) && start.elapsed() < budget => {
                if !said { info!("waiting for {what} ({e})"); said = true; }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("\
usage:
  atrium-portcullisd-bootstrap
        [--socket <path>]            jaild socket
                                     (default: {DEFAULT_SOCKET})
        [--volumes-socket <path>]    atrium-volumes socket
                                     (default: {DEFAULT_VOLUMES_SOCKET};
                                     pass empty to skip [[volumes]]
                                     resolution — manifests with
                                     persistent volumes will then
                                     fail to launch)
        [--services-dir <path>]      (default: {DEFAULT_SVCDIR})
        [--once]                     launch + exit (no supervision;
                                     exec'd jails die when fd closes)
        [--dry-run]                  parse + log manifests, don't
                                     send anything to jaild
");
    ExitCode::from(2)
}

/// Resolve the main and first-run environments before publishing any socket.
struct PreparedService {
    manifest: ServiceManifest,
    create_req: CreateJailRequest,
    inits: Vec<Option<ExecSpec>>,
    listeners: Vec<std::os::fd::OwnedFd>,
}

fn prepare_service(m: ServiceManifest, bind: bool) -> std::io::Result<PreparedService> {
    let mut req = m.to_create_request()?;
    let mut inits = Vec::with_capacity(m.volumes.len());
    for volume in &m.volumes {
        let init = volume.init.as_ref().map(|e| e.to_exec_spec()).transpose()
            .map_err(|e| std::io::Error::other(format!("volume {:?} init refused: {e}", volume.name)))?;
        inits.push(init);
    }
    let mut fds = Vec::new();
    if bind && !m.sockets.is_empty() {
        match listeners::bind_all(&m.sockets) {
            Ok(bound) => {
                info!("{}: bound {} socket(s) ahead of launch", m.name, bound.len());
                fds = bound;
            }
            Err(e) => {
                warn!("{}: binding its sockets: {e}; it will bind them itself", m.name);
                if let Some(e) = &mut req.exec { e.listen.clear(); }
            }
        }
    }
    Ok(PreparedService { manifest: m, create_req: req, inits, listeners: fds })
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info"),
    ).init();

    /* Catch SIGTERM / SIGINT so the supervisor can run its
     * graceful-shutdown path (close procdescs, unmount each
     * service's mounts, RemoveJail) before we exit. Without
     * this, kqueue blocks forever and a service-stop SIGKILLs
     * us, leaking host-namespace mounts. The handler installs
     * before we open any sockets so we don't miss an early
     * SIGTERM during init. */
    if let Err(e) = supervisor::install_shutdown_handlers() {
        error!("install signal handlers: {e}");
        return ExitCode::FAILURE;
    }

    let mut socket_path     = PathBuf::from(DEFAULT_SOCKET);
    let mut volumes_socket  = Some(PathBuf::from(DEFAULT_VOLUMES_SOCKET));
    let mut services_dir    = PathBuf::from(DEFAULT_SVCDIR);
    let mut once            = false;
    let mut dry_run         = false;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket"          => match args.next() {
                Some(v) => socket_path = v.into(), None => return usage(),
            },
            "--volumes-socket"  => match args.next() {
                Some(v) => {
                    volumes_socket = if v.is_empty() {
                        None
                    } else {
                        Some(v.into())
                    };
                },
                None => return usage(),
            },
            "--services-dir"    => match args.next() {
                Some(v) => services_dir = v.into(), None => return usage(),
            },
            "--once"            => once    = true,
            "--dry-run"         => dry_run = true,
            "--help" | "-h"     => return usage(),
            other => { eprintln!("unknown arg: {other}"); return ExitCode::from(2); }
        }
    }

    let LoadOutcome { manifests, errors } = match system_services::load_dir(&services_dir) {
        Ok(o)  => o,
        Err(e) => {
            error!("read services dir {}: {e}", services_dir.display());
            return ExitCode::FAILURE;
        }
    };
    for (path, err) in &errors {
        warn!("manifest {} skipped: {err}", path.display());
    }

    let enabled: Vec<_> = manifests.into_iter().filter(|m| m.enabled).collect();
    info!("loaded {} enabled service manifest(s) from {}",
        enabled.len(), services_dir.display());

    if dry_run {
        let mut failed = !errors.is_empty();
        for m in enabled {
            let name = m.name.clone();
            match prepare_service(m, false) {
                Ok(p) => info!("dry-run: {name}: name={name} path={} mounts={} exec={}",
                               p.create_req.path, p.create_req.mounts.len(), p.create_req.exec.is_some()),
                Err(e) => { error!("{name}: service launch refused: {e}"); failed = true; }
            }
        }
        return if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS };
    }

    /* jaild and atrium-volumes are started by rc just before us and
     * daemonize, so their sockets appear a moment later (fast-boot.md
     * §4.2). Wait for them here, in our own process, instead of in the rc
     * script, so rc is not blocked. */
    let client = match connect_when_up("jaild", JAILD_WAIT, || Client::connect(&socket_path)) {
        Ok(c) => c,
        Err(e) => {
            error!("connect jaild socket {}: {e}", socket_path.display());
            return ExitCode::FAILURE;
        }
    };

    /* Optional atrium-volumes connection. None = manifests with
     * `[[volumes]]` of `kind = "persistent"` will fail; tmpfs
     * still works (no allocator needed). */
    let mut volumes = match &volumes_socket {
        Some(path) => match connect_when_up("atrium-volumes", VOLUMES_WAIT,
                                            || volumes_client::Client::connect(path)) {
            Ok(c) => {
                info!("connected to atrium-volumes at {}", path.display());
                Some(c)
            }
            /* Storage is optional (the rc script's old rule): without it,
             * only manifests with persistent volumes fail to launch. */
            Err(e) => {
                warn!("atrium-volumes at {} not reachable ({e}); starting without storage",
                    path.display());
                None
            }
        },
        None => None,
    };

    /* The supervisor takes ownership of the jaild connection and
     * reuses it for relaunches — opening a second connection on a
     * single-threaded jaild deadlocks. In --once mode we use
     * the connection directly here and don't supervise. */
    enum Driver { Once(Client), Supervise(Supervisor) }
    let mut driver = if once {
        Driver::Once(client)
    } else {
        match Supervisor::new(client, socket_path.clone()) {
            Ok(s)  => Driver::Supervise(s),
            Err(e) => {
                error!("kqueue init: {e}");
                return ExitCode::FAILURE;
            }
        }
    };
    /* In --once mode each exec'd jail's procdesc fd is held here
     * until process exit; on drop the kernel closes it and the
     * persist=0 jail dies. We also remember the jail's mount
     * destinations + name so we can RemoveJail and unmount the
     * leaked host-namespace mounts before exiting. */
    struct HeldJail { fd: i32, name: String, jail_path: String, mount_dests: Vec<(String, MountKind)>,
                      _listeners: Vec<std::os::fd::OwnedFd> }
    let mut held: Vec<HeldJail> = Vec::new();
    let mut launch_failures = 0;

    /* The boot order (fast-boot.md §6), over every enabled manifest: one
     * whose preparation below fails counts as failed, so whatever is
     * `after` it is held rather than started against a missing service. */
    let graph = portcullisd::boot_graph::BootGraph::new(enabled.iter().map(|m| {
        portcullisd::boot_graph::Node { name: m.name.clone(), after: m.after.clone(), class: m.class }
    }).collect());
    let mut pending: Vec<supervisor::Pending> = Vec::new();

    // All valid services' listeners exist before any service starts. Invalid
    // manifests remain in the dependency graph and never publish a listener.
    let mut prepared = Vec::new();
    for m in enabled {
        let name = m.name.clone();
        match prepare_service(m, true) {
            Ok(p) => prepared.push(p),
            Err(e) => { error!("{name}: service launch refused: {e}"); launch_failures += 1; }
        }
    }
    'manifest: for PreparedService { manifest: m, mut create_req, inits, listeners: listen_fds } in prepared {
        /* --once launches in order and waits for nothing: no readiness pipe. */
        if matches!(driver, Driver::Once(_)) {
            if let Some(e) = create_req.exec.as_mut() { e.ready = false; }
        }

        /* Resolve [[volumes]] before launching: ask atrium-volumes
         * to provision each persistent volume, then append the
         * returned host paths as rw_nullfs mounts. tmpfs volumes
         * become Tmpfs mounts directly (no allocator). cas
         * volumes are V1. */
        let mut persistent_host_paths: Vec<(String, String)> = Vec::new();
        if !m.volumes.is_empty() {
            match resolve_volumes(&m, &mut volumes) {
                Ok((extra_mounts, host_paths)) => {
                    create_req.mounts.extend(extra_mounts);
                    persistent_host_paths = host_paths;
                }
                Err(e) => {
                    error!("{}: volume resolution: {e}", m.name);
                    launch_failures += 1;
                    continue;
                }
            }
        }

        /* Capability-derived mounts. Per `docs/spec/aqueduct.md`
         * §6.1, the capability boundary is the filesystem: jails
         * granted [capabilities] attach_mount = true get the
         * portcullisd socket nullfs-mounted into their chroot,
         * jails without the grant simply don't see the directory.
         * Source path comes from jaild's policy ro_paths
         * allow-list (operator-curated). */
        for mount in capability_mounts(&m) {
            create_req.mounts.push(mount);
        }

        /* First-run init for any volume with [[volumes.init]] and
         * no sentinel. Init runs in a one-shot jail with the same
         * mounts as the real service; bootstrap blocks here until
         * each init completes (kqueue+EVFILT_PROCDESC). On any
         * failure, the manifest's real launch is skipped — better
         * to leave the service down than to start it against a
         * half-initialized volume. */
        for (v, init) in m.volumes.iter().zip(inits) {
            let Some(init_exec) = init else { continue; };
            let Some((_, host_path)) = persistent_host_paths.iter()
                .find(|(name, _)| name == &v.name) else {
                error!("{}: volume {:?} has [init] but no host path \
                        (kind != persistent?)", m.name, v.name);
                launch_failures += 1;
                continue 'manifest;
            };
            let client = match &mut driver {
                Driver::Once(c)      => c,
                Driver::Supervise(s) => s.client_mut(),
            };
            let init_result = init_phase::run_init(
                client,
                &m.name,
                &v.name,
                host_path,
                &m.path,
                create_req.mounts.clone(),
                init_exec,
            );
            match init_result {
                Ok(InitOutcome::Ran)         => { /* sentinel was just written */ }
                Ok(InitOutcome::AlreadyDone) => { /* nothing to do */ }
                Err(e) => {
                    error!("{}: init phase for volume {}: {e}", m.name, v.name);
                    launch_failures += 1;
                    continue 'manifest;
                }
            }
        }

        /* Save the resolved request — Supervise mode keeps it for
         * relaunch (manifest.to_create_request() alone drops
         * [[volumes]] mounts); Once mode keeps the dests for
         * teardown unmount. */
        /* Supervised: the boot order decides when it starts (sup.start). */
        if matches!(driver, Driver::Supervise(_)) {
            pending.push(supervisor::Pending { manifest: m, create_req, listeners: listen_fds });
            continue;
        }
        let saved_req = create_req.clone();
        let mount_dests: Vec<(String, MountKind)> = saved_req.mounts.iter()
            .map(|x| (x.dest.clone(), x.kind))
            .collect();
        let jail_name_for_held = saved_req.name.clone();
        let jail_path_for_held = saved_req.path.clone();

        let req = Request::CreateJail(create_req);
        let send_result = match &mut driver {
            Driver::Once(c)       => supervisor::send_create(c, &req, &listen_fds, None),
            Driver::Supervise(s)  => supervisor::send_create(s.client_mut(), &req, &listen_fds, None),
        };
        match send_result {
            Ok((Response::JailCreated(r), fd)) => {
                info!("launched {}: jid={} pid={} procdesc_attached={}",
                    m.name, r.jid, r.pid, r.procdesc_attached);
                match (fd, &mut driver) {
                    (Some(fd), Driver::Supervise(sup)) => {
                        if let Err(e) = sup.watch(m, fd, r.pid, saved_req, listen_fds) {
                            error!("watch register failed: {e}");
                            launch_failures += 1;
                        }
                    }
                    (Some(fd), Driver::Once(_)) => held.push(HeldJail {
                        fd, name: jail_name_for_held, jail_path: jail_path_for_held, mount_dests,
                        _listeners: listen_fds,
                    }),
                    (None, _) => { /* persistent jail, no fd */ }
                }
            }
            Ok((Response::PolicyDenied { rule, detail }, _)) => {
                error!("policy denied {}: {rule}: {detail}", m.name);
                launch_failures += 1;
            }
            Ok((Response::SyscallFailed { name, errno, msg }, _)) => {
                error!("syscall {} failed for {}: errno={errno} {msg}",
                    name, m.name);
                launch_failures += 1;
            }
            Ok((other, _)) => {
                error!("unexpected response for {}: {other:?}", m.name);
                launch_failures += 1;
            }
            Err(e) => {
                error!("rpc to jaild for {}: {e}", m.name);
                launch_failures += 1;
            }
        }
    }

    match driver {
        Driver::Supervise(mut sup) => {
            /* Launch in boot order: login class first, each service once
             * what it is `after` is ready, idle ones after the login ones. */
            sup.start(graph, pending, Some(PathBuf::from(BOOT_STATUS)));
            /* Drop the persistent jaild connection now that the
             * launch loop is done. While the supervisor is
             * blocked on kqueue, no one in this process holds
             * a connection — leaving jaild free for the
             * portcullisd daemon to forward in-jail
             * AttachMount/DetachMount requests. The supervisor
             * reconnects lazily on its next operation
             * (handle_exit's RemoveJail or a relaunch). */
            sup.release_client();
            info!("bootstrap launched {} supervised + {} held; entering kqueue loop",
                sup.watched_count(), held.len());
            if let Err(e) = sup.run() {
                error!("supervisor.run: {e}");
                return ExitCode::FAILURE;
            }
        }
        Driver::Once(mut client) => {
            info!("bootstrap done; {} held, {} failed (--once mode); cleaning up",
                held.len(), launch_failures);
            /* For each held jail (in reverse launch order, so a
             * later jail's mounts are unmounted before an earlier
             * jail's — relevant if they stack on the same target
             * via init_phase + real-service):
             *   1. close(fd) — kernel kills jailed proc + reaps jail
             *   2. RemoveJail-by-name — clears jaild's state.json
             *      entry + any lo0 alias.
             *   3. unmount each mount dest from the host namespace.
             * Errors at any step are logged but not fatal — best-
             * effort cleanup is still better than dropping fds
             * with no cleanup at all. */
            while let Some(h) = held.pop() {
                if let Err(e) = host_mount::close_fd(h.fd) {
                    warn!("close procdesc for {}: {e}", h.name);
                }
                let rm_req = Request::RemoveJail {
                    jid:  None,
                    name: Some(h.name.clone()),
                };
                if let Err(e) = client.send(&rm_req) {
                    warn!("RemoveJail({}) on cleanup: {e}", h.name);
                }
                for (dest, kind) in &h.mount_dests {
                    if let Err(e) = host_mount::unmount_jail_dest(&h.jail_path, dest) {
                        warn!("cleanup unmount {kind:?} {dest}: {e}");
                    }
                }
            }
        }
    }

    let _ = Duration::from_secs(0);  // silence unused-import lint
    if launch_failures == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Walk the manifest's `[capabilities]` block and emit the
/// per-capability mounts to add to the CreateJailRequest.
///
/// Currently the only capability that materializes as a mount is
/// `attach_mount = true` → ro_nullfs mount of the portcullisd
/// daemon's per-capability directory. Future caps (clipboard,
/// notify, audio, ...) follow the same shape: each has a
/// `/var/run/atrium/caps/<name>/` directory on the host (curated
/// by jaild policy ro_paths) and shows up in the jail at
/// `/atrium/sockets/<name>/`. Per `docs/spec/aqueduct.md` §6.1.
fn capability_mounts(m: &ServiceManifest) -> Vec<MountSpec> {
    let mut out = Vec::new();
    if m.capabilities.attach_mount {
        out.push(MountSpec { noexec: false,
            source: "/var/run/atrium/caps/portcullisd/".into(),
            dest:   "/atrium/sockets/portcullisd/".into(),
            kind:   MountKind::RoNullfs,
            size_mb: None,
            owner: None,
        });
    }
    out
}

/// Walk the manifest's `[[volumes]]` and turn each into a
/// `MountSpec` for the jail. Persistent volumes go through
/// atrium-volumes (Provision returns a host path). Tmpfs
/// volumes are direct (jaild handles the mount; source ignored
/// per atrium-volumes V0).
fn resolve_volumes(
    m:        &ServiceManifest,
    volumes:  &mut Option<volumes_client::Client>,
) -> Result<(Vec<MountSpec>, Vec<(String, String)>), String> {
    use atrium_volumes::protocol::{ProvisionRequest, Request as VReq, Response as VResp};

    let mut mounts:     Vec<MountSpec>          = Vec::with_capacity(m.volumes.len());
    let mut host_paths: Vec<(String, String)>   = Vec::new();
    for v in &m.volumes {
        match v.kind {
            ManifestVolumeKind::Tmpfs => {
                mounts.push(MountSpec { noexec: false,
                    source: format!("tmpfs::{}/{}", m.name, v.name),
                    dest:   v.mount_at.clone(),
                    kind:   MountKind::Tmpfs,
                    // A manifest volume states no size today, so it gets
                    // jaild's policy ceiling — bounded, where it used to be
                    // all of RAM. A per-volume `size_mb` in the manifest is
                    // the natural next step once a service needs less.
                    size_mb: None,
                    // The manifest's mode and owner: the service's own
                    // uid, so a non-root service can write its scratch.
                    owner: Some(TmpfsOwner { mode: v.mode, uid: v.owner_uid, gid: v.owner_gid }),
                });
            }
            ManifestVolumeKind::Persistent => {
                let client = volumes.as_mut().ok_or_else(|| format!(
                    "volume {:?}: kind = \"persistent\" but bootstrap was started \
                     with --volumes-socket \"\" (allocator unavailable)",
                    v.name))?;
                let req = VReq::Provision(ProvisionRequest {
                    jail_name: m.name.clone(),
                    volume:    v.to_volume_spec(),
                });
                let host_path = match client.send(&req) {
                    Ok(VResp::Provisioned { host_path })
                    | Ok(VResp::AlreadyProvisioned { host_path }) => host_path,
                    Ok(VResp::PolicyDenied { rule, detail }) => {
                        return Err(format!("volume {:?}: policy denied: {rule}: {detail}",
                            v.name));
                    }
                    Ok(VResp::BackendUnavailable { name, configured }) => {
                        return Err(format!(
                            "volume {:?}: backend {name:?} not configured (have: {configured:?})",
                            v.name));
                    }
                    Ok(other) => {
                        return Err(format!("volume {:?}: unexpected response: {other:?}",
                            v.name));
                    }
                    Err(e) => return Err(format!("volume {:?}: rpc: {e}", v.name)),
                };
                info!("{}: provisioned volume {} → {}", m.name, v.name, host_path);
                mounts.push(MountSpec { noexec: false,
                    source: host_path.clone(),
                    dest:   v.mount_at.clone(),
                    kind:   MountKind::RwNullfs,
                    size_mb: None,
                    owner: None,
                });
                host_paths.push((v.name.clone(), host_path));
            }
        }
    }
    Ok((mounts, host_paths))
}

#[cfg(test)]
mod account_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn unresolved_main_or_init_account_preserves_the_existing_listener() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("svc.sock");
        // Binding would unlink and replace this live socket. Its inode verifies
        // that neither affected launch reached the socket binding stage.
        let _original = UnixListener::bind(&path).unwrap();
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::symlink_metadata(&path).unwrap().ino();
        let base = format!("name='svc'\npath='/svc'\n[[sockets]]\npath={:?}\n[exec]\npath='/daemon'\nargv=['daemon']\nuid=1\ngid=1", path);
        for suffix in ["[[exec.env]]",
                       "[[volumes]]\nname='store'\nkind='persistent'\nmount_at='/store'\nmode=448\nowner_uid=1\nowner_gid=1\n[volumes.init]\npath='/init'\nargv=['init']\nuid=1\ngid=1\n[[volumes.init.env]]"] {
            let m: ServiceManifest = toml::from_str(&format!("{base}\n{suffix}\nkey='TEST_UID'\naccount='_atrium_fixture_unknown'")).unwrap();
            let Err(e) = prepare_service(m, true) else { panic!("unexpected launch"); };
            assert!(e.to_string().contains("required host account _atrium_fixture_unknown"), "{e}");
            assert_eq!(std::fs::symlink_metadata(&path).unwrap().ino(), inode);
        }
    }
}
