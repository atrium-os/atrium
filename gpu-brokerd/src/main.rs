//! `atrium-gpu-brokerd` — standalone minimal Atrium GPU broker daemon
//! (`docs/spec/gpu-brokerd.md`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use log::{error, info, warn};

use gpu_brokerd::cache::AttestationKey;
use gpu_brokerd::ctl::GpuManager;
use gpu_brokerd::doors::{spawn_door_subscriber, LaunchPool};
use gpu_brokerd::policy::write_drawing_status;
use gpu_brokerd::reactor::{ControlAuthConfig, ControlListeners, ControlReactor};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sig(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `handle_sig` performs only a single async-signal-safe atomic store.
    unsafe {
        libc::signal(libc::SIGTERM, handle_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn env_path(key: &str, default: &str) -> PathBuf {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn env_uid(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(default)
}

fn main() {
    // `ATRIUM_`, since jaild passes a service no other name of its own choice.
    env_logger::Builder::from_env(env_logger::Env::default().filter_or("ATRIUM_GPU_BROKER_LOG", "info")).init();
    install_signal_handlers();

    let portcullis_sock = env_path("PORTCULLIS_SOCK", "/atrium/sockets/portcullis.sock");
    let cache_root = env_path("GPU_BROKER_SHADER_CACHE_DIR", "/var/cache/shaders");
    let compositor_sock = env_path(
        "GPU_BROKER_COMPOSITOR_SOCK",
        "/var/run/atrium/gpu-broker-compositor/compositor.sock",
    );
    let moderamen_sock = env_path(
        "GPU_BROKER_MODERAMEN_SOCK",
        "/var/run/atrium/gpu-broker-moderamen/moderamen.sock",
    );
    let memfed_sock = env_path(
        "GPU_BROKER_MEMFED_SOCK",
        "/var/run/atrium/gpu-broker-memfed/memfed.sock",
    );
    let status_sock = env_path(
        "GPU_BROKER_STATUS_SOCK",
        "/var/run/atrium/gpu-broker-status/status.sock",
    );
    let status_dir = status_sock
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/run/atrium/gpu-broker-status"));

    // 1. Mint fresh in-memory CSPRNG HMAC key (never persisted to disk; Q2).
    let key_gen = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_nanos() as u64).max(1))
        .unwrap_or(1);
    let attestation = match AttestationKey::generate(key_gen) {
        Ok(k) => Arc::new(k),
        Err(e) => {
            error!("gpu-brokerd: failed to create sealed HMAC attestation memfd: {e}");
            std::process::exit(1);
        }
    };

    // 2. Discover /dev/atrium-gpu*ctl and reconcile live usage & reset bans.
    let gpu_mgr = Arc::new(GpuManager::discover());
    let mut summary = format!(
        "gpu: proven_gpus={} total_gpus={} key_gen={}\n",
        gpu_mgr.proven_gpu_count(),
        gpu_mgr.compositor_caps().len(),
        attestation.key_gen()
    );
    for cap in gpu_mgr.compositor_caps() {
        use std::fmt::Write;
        let _ = writeln!(
            summary,
            "gpu: unit={} isa={} proven={} vram_mib={}",
            cap.gpu_index,
            cap.isa_name,
            cap.proven_isolation,
            cap.vram_bytes >> 20
        );
    }
    if let Err(e) = write_drawing_status(&status_dir, &summary) {
        warn!("gpu-brokerd: could not publish drawing status: {e}");
    }

    // 3. Inherit supervisor-bound sockets (atrium-listen) or bind in dev/tests.
    let bind_or_inherit = |p: &PathBuf| match atrium_listen::listener(p) {
        Ok((l, origin)) => {
            info!("gpu-brokerd: listening on {} ({origin:?})", p.display());
            l
        }
        Err(e) => {
            error!("gpu-brokerd: failed to acquire listener {}: {e}", p.display());
            std::process::exit(1);
        }
    };
    let listeners = ControlListeners {
        compositor: bind_or_inherit(&compositor_sock),
        moderamen: bind_or_inherit(&moderamen_sock),
        memfed: bind_or_inherit(&memfed_sock),
        status: bind_or_inherit(&status_sock),
    };

    let auth = ControlAuthConfig {
        frescod_uid: env_uid("GPU_BROKER_FRESCOD_UID", 65010),
        moderamen_uid: env_uid("GPU_BROKER_MODERAMEN_UID", 65059),
        memfed_uid: env_uid("GPU_BROKER_MEMFED_UID", 50091),
        memoryd_uid: env_uid("GPU_BROKER_MEMORYD_UID", 50090),
        watchdog_uid: 0,
        require_service_snapshot: std::env::var("GPU_BROKER_SKIP_SNAPSHOT").is_err(),
        test_snapshot: None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    let _ = std::thread::Builder::new()
        .name("gpu-sig-bridge".into())
        .spawn(move || {
            while !STOP.load(Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            stop_sig.store(true, Ordering::Release);
        });

    // 4. Start bounded 16-thread launch pool + portcullis-doors subscriber.
    let db_root = env_path("GPU_BROKER_DB_ROOT", "/var/db/atrium");
    let launch_pool = Arc::new(LaunchPool::start(
        portcullis_sock.clone(),
        cache_root,
        db_root,
        Arc::clone(&gpu_mgr),
        Arc::clone(&attestation),
        Arc::clone(&stop),
    ));
    let doors = Arc::new(Mutex::new(Vec::new()));
    spawn_door_subscriber(portcullis_sock.clone(), Arc::clone(&doors), Arc::clone(&stop));

    let mut reactor = match ControlReactor::new(
        listeners,
        portcullis_sock,
        auth,
        gpu_mgr,
        Some(Arc::clone(&launch_pool)),
        doors,
        attestation.key_gen(),
        Arc::clone(&stop),
    ) {
        Ok(r) => r,
        Err(e) => {
            error!("gpu-brokerd: reactor init failed: {e}");
            std::process::exit(1);
        }
    };

    // Signal readiness if launched with `[ready] notify = true`.
    let _ = atrium_listen::ready();
    info!("gpu-brokerd: ready (key_gen={})", attestation.key_gen());
    reactor.run();
    launch_pool.shutdown();
    info!("gpu-brokerd: exited cleanly");
}
