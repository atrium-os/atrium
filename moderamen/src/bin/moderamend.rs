//! `moderamend` — unprivileged Focus Lease coordinator daemon (`docs/spec/game-mode.md` §2).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use moderamen::downstream::{
    AsyncDownstream, ChoragusdClient, FrescodClient, MemfedClient, MultiDownstream,
    PortcullisLeaseClient, PraecodClient, SocketIdentityProvider, DEFAULT_CHORAGUS_GAMEMODE_SOCK,
    DEFAULT_FRESCOD_GAMEMODE_SOCK, DEFAULT_MEMFED_SOCK,
};
use moderamen::laminar_ctl::{DevLaminarCtl, LaminarCtlClient, LAMINAR_CTL_DEV_PATH};
use moderamen::lease::LeaseConfig;
use moderamen::proto::{DEFAULT_STATUS_SOCKET, DEFAULT_WM_SOCKET};
use moderamen::seat;
use moderamen::server::{run_server, ServerConfig};

fn env_path(name: &str, default: &str) -> PathBuf {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(default))
}

fn main() -> ExitCode {
    let wm_socket = env_path("MODERAMEN_WM_SOCKET", DEFAULT_WM_SOCKET);
    let status_socket = env_path("MODERAMEN_STATUS_SOCKET", DEFAULT_STATUS_SOCKET);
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
    downstream.push(Box::new(FrescodClient::new(frescod_sock)));

    let laminar_dev = env_path("MODERAMEN_LAMINAR_CTL", LAMINAR_CTL_DEV_PATH);
    downstream.push(Box::new(LaminarCtlClient::new(DevLaminarCtl::new(
        laminar_dev.to_string_lossy().into_owned(),
    ))));

    let stop = Arc::new(AtomicBool::new(false));
    let mut async_downstream = AsyncDownstream::new(Box::new(downstream));
    eprintln!(
        "moderamend: wm_sock={} status_sock={} registry={} seat={}",
        cfg.wm_socket.display(),
        cfg.status_socket.display(),
        cfg.registry_path.display(),
        cfg.seat_path.display()
    );

    match run_server(cfg, &identity, &mut async_downstream, stop) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("moderamend: fatal: {e}");
            ExitCode::FAILURE
        }
    }
}
