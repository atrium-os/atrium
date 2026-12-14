//! `conditord` — privileged live-media-only Atrium OS installer daemon (`CLASS_INSTALLER = 22`).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use conditord::disks::{BsdDiskProbe, DiskProbe, MockDiskProbe};
use conditord::install::{MockSystemOps, RealFreeBsdOps, SystemOps};
use conditord::probe::{BsdHardwareProbe, HardwareProbe, MockHardwareProbe};
use conditord::server::{bind_listener, serve_forever, DaemonContext, ServerConfig};

fn usage() {
    eprintln!(
        "Usage: conditord [OPTIONS]\n\
         \n\
         Options:\n\
         \x20 --socket <PATH>        Unix socket path (default: {})\n\
         \x20 --live-marker <PATH>   Live-media marker file (default: {})\n\
         \x20 --dry-run              Use mock disk/system backend (no real disk writes)\n\
         \x20 --allow-uid <UID>      Allow an additional peer UID (repeatable, for testing)\n\
         \x20 -h, --help             Show this help",
        conditor_proto::DEFAULT_SOCKET_PATH,
        conditor_proto::DEFAULT_LIVE_MARKER,
    );
}

fn parse_args() -> Result<ServerConfig, String> {
    let mut cfg = ServerConfig::default_production();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let val = args.next().ok_or("--socket requires a path")?;
                cfg.socket_path = PathBuf::from(val);
            }
            "--live-marker" => {
                let val = args.next().ok_or("--live-marker requires a path")?;
                cfg.live_marker_path = PathBuf::from(val);
            }
            "--dry-run" => {
                cfg.dry_run = true;
                // In dry-run mode on non-root hosts, allow the daemon's own UID for local testing.
                // SAFETY: geteuid takes no arguments.
                let me = unsafe { libc::geteuid() };
                if !cfg.allowed_uids.contains(&me) {
                    cfg.allowed_uids.push(me);
                }
            }
            "--allow-uid" => {
                let val = args.next().ok_or("--allow-uid requires a numeric UID")?;
                let uid: u32 = val
                    .parse()
                    .map_err(|_| format!("invalid UID '{val}'"))?;
                if !cfg.allowed_uids.contains(&uid) {
                    cfg.allowed_uids.push(uid);
                }
            }
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("conditord: {e}");
            usage();
            std::process::exit(2);
        }
    };

    let (hw_probe, disk_probe, ops): (
        Arc<dyn HardwareProbe>,
        Arc<dyn DiskProbe>,
        Arc<dyn SystemOps>,
    ) = if cfg.dry_run {
        (
            Arc::new(MockHardwareProbe::default_uefi()),
            Arc::new(MockDiskProbe::default_dual_disk()),
            Arc::new(MockSystemOps::new()),
        )
    } else {
        (
            Arc::new(BsdHardwareProbe),
            Arc::new(BsdDiskProbe),
            Arc::new(RealFreeBsdOps),
        )
    };

    let listener = match bind_listener(&cfg) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("conditord: {e}");
            std::process::exit(1);
        }
    };

    eprintln!(
        "conditord: listening on {} (dry_run={})",
        cfg.socket_path.display(),
        cfg.dry_run
    );

    let ctx = DaemonContext::new(cfg, hw_probe, disk_probe, ops);
    let shutdown = Arc::new(AtomicBool::new(false));
    if let Err(e) = serve_forever(listener, ctx, shutdown) {
        eprintln!("conditord: server error: {e}");
        std::process::exit(1);
    }
}
