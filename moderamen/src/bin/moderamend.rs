//! `moderamend` — unprivileged Focus Lease & Power Policy coordinator daemon
//! (`docs/spec/game-mode.md` §2, `docs/spec/power-and-sleep.md` D1/D3).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use moderamen::acpi_probe;
use moderamen::downstream::{
    AsyncDownstream, ChoragusdClient, FrescodClient, GpuBrokerClient, MemfedClient, MultiDownstream,
    PortcullisLeaseClient, PraecodClient, SocketIdentityProvider, DEFAULT_CHORAGUS_GAMEMODE_SOCK,
    DEFAULT_FRESCOD_GAMEMODE_SOCK, DEFAULT_GPU_BROKER_MODERAMEN_SOCK, DEFAULT_MEMFED_SOCK,
};
use moderamen::laminar_ctl::{DevLaminarCtl, LaminarCtlClient, LAMINAR_CTL_DEV_PATH};
use moderamen::lease::LeaseConfig;
use moderamen::power_actuator::{HostPowerActuator, DEFAULT_OSTIARIUS_SOCKET};
use moderamen::proto::{IdleTimeouts, DEFAULT_POWER_SOCKET, DEFAULT_STATUS_SOCKET, DEFAULT_WM_SOCKET};
use moderamen::seat;
use moderamen::server::{run_server_with_power, PowerServerOptions, ServerConfig};

fn env_path(name: &str, default: &str) -> PathBuf {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn bind_power_listener(
    path: &std::path::Path,
) -> Option<std::os::unix::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    match atrium_listen::listener(path) {
        Ok((listener, origin)) => {
            if origin == atrium_listen::Origin::Bound {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666));
            }
            Some(listener)
        }
        Err(e) => {
            // Stripped Game-Mode-only test jails may not mount `/var/run/atrium/moderamen-power`;
            // degrade cleanly to Game Mode coordination without crashing.
            eprintln!(
                "moderamend: power socket {} unavailable ({e}); power IPC disabled",
                path.display()
            );
            None
        }
    }
}

fn main() -> ExitCode {
    use std::os::unix::fs::PermissionsExt;

    let wm_socket = env_path("MODERAMEN_WM_SOCKET", DEFAULT_WM_SOCKET);
    let status_socket = env_path("MODERAMEN_STATUS_SOCKET", DEFAULT_STATUS_SOCKET);
    let power_socket = env_path("MODERAMEN_POWER_SOCKET", DEFAULT_POWER_SOCKET);
    let registry_path = env_path(
        "MODERAMEN_APP_REGISTRY",
        portcullis_peer::DEFAULT_REGISTRY,
    );
    let seat_path = seat::default_path();

    let cfg = ServerConfig {
        wm_socket,
        status_socket,
        registry_path,
        seat_path,
        lease: LeaseConfig::default(),
    };

    let identity = SocketIdentityProvider::from_env();
    let mut downstream = MultiDownstream::new();

    if let Some(portcullis_sock) = identity.portcullis_sock.clone() {
        downstream.push(Box::new(PortcullisLeaseClient::new(portcullis_sock)));
    }
    let memfed_sock = env_path("MODERAMEN_MEMFED_SOCK", DEFAULT_MEMFED_SOCK);
    downstream.push(Box::new(MemfedClient::new(memfed_sock)));

    let praeco_sock = PraecodClient::default_socket_path();
    downstream.push(Box::new(PraecodClient::new(praeco_sock)));

    let choragus_sock = env_path("MODERAMEN_CHORAGUS_SOCK", DEFAULT_CHORAGUS_GAMEMODE_SOCK);
    downstream.push(Box::new(ChoragusdClient::new(choragus_sock)));

    let frescod_sock = env_path("MODERAMEN_FRESCOD_SOCK", DEFAULT_FRESCOD_GAMEMODE_SOCK);
    downstream.push(Box::new(FrescodClient::new(frescod_sock.clone())));

    let gpu_broker_sock = env_path(
        "MODERAMEN_GPU_BROKER_SOCK",
        DEFAULT_GPU_BROKER_MODERAMEN_SOCK,
    );
    downstream.push(Box::new(GpuBrokerClient::new(gpu_broker_sock)));

    let ostiarius_sock = env_path("MODERAMEN_OSTIARIUS_SOCK", DEFAULT_OSTIARIUS_SOCKET);

    let laminar_dev = env_path("MODERAMEN_LAMINAR_CTL", LAMINAR_CTL_DEV_PATH);
    downstream.push(Box::new(LaminarCtlClient::new(DevLaminarCtl::new(
        laminar_dev.to_string_lossy().into_owned(),
    ))));

    let (wm_listener, wm_origin) = match atrium_listen::listener(&cfg.wm_socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("moderamend: wm listener {}: {e}", cfg.wm_socket.display());
            return ExitCode::FAILURE;
        }
    };
    if wm_origin == atrium_listen::Origin::Bound {
        let _ = std::fs::set_permissions(&cfg.wm_socket, std::fs::Permissions::from_mode(0o666));
    }

    let (status_listener, status_origin) = match atrium_listen::listener(&cfg.status_socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("moderamend: status listener {}: {e}", cfg.status_socket.display());
            return ExitCode::FAILURE;
        }
    };
    if status_origin == atrium_listen::Origin::Bound {
        let _ = std::fs::set_permissions(&cfg.status_socket, std::fs::Permissions::from_mode(0o666));
    }

    let power_listener = bind_power_listener(&power_socket);
    let mut power_actuator = HostPowerActuator::new(ostiarius_sock, frescod_sock);
    let initial_supply = acpi_probe::read_supply_state(0, false);

    let stop = Arc::new(AtomicBool::new(false));
    let mut async_downstream = AsyncDownstream::new(Box::new(downstream));
    eprintln!(
        "moderamend: wm_sock={} status_sock={} power_sock={} registry={} seat={}",
        cfg.wm_socket.display(),
        cfg.status_socket.display(),
        power_socket.display(),
        cfg.registry_path.display(),
        cfg.seat_path.display()
    );

    let opts = PowerServerOptions {
        power_listener,
        initial_supply,
        timeouts: IdleTimeouts::default(),
        watch_acpi: true,
    };

    match run_server_with_power(
        cfg,
        wm_listener,
        status_listener,
        opts,
        &identity,
        &mut async_downstream,
        &mut power_actuator,
        stop,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("moderamend: fatal: {e}");
            ExitCode::FAILURE
        }
    }
}
