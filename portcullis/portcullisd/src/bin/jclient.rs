//! atrium-portcullisd-jclient — small CLI that exercises
//! portcullisd's `jaild_client` library against a running
//! `atrium-jaild`. Same usage as scratch/jail-smoke/jaild_client.py
//! but in Rust, so cross-language equivalence of the SCM_RIGHTS
//! recv path can be checked.
//!
//! Eventually deprecated when portcullisd-the-daemon uses
//! `jaild_client` directly. For Phase 4 v0 it's the smoke harness.
//!
//! Usage:
//!     atrium-portcullisd-jclient <socket> ping
//!     atrium-portcullisd-jclient <socket> create <name> <path> [<children_max>]
//!     atrium-portcullisd-jclient <socket> remove <jid>
//!     atrium-portcullisd-jclient <socket> exec <name> <path> <bin> [<arg>...]
//!     atrium-portcullisd-jclient <socket> persona-net <jail> <mac> <person> <persona>
//!     atrium-portcullisd-jclient <socket> release-net <jail>
//!
//! `persona-net` is the jail(8) lane's network as portcullisd launches it
//! for a persona (vpn.md §5.3): the persona's route domain from the
//! person's policy and atrium-net, then jaild's epair in that table.
//! Prints `fib=N epair_b app_addr host_addr` (fib=0: the host's table).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::process::ExitCode;

use jaild::protocol::{
    AttachMountRequest, CreateJailRequest, DetachMountRequest, EnvPair,
    ExecSpec, FuseServe, MountKind, MountSpec, NetworkConfig, Request, Response,
};
use portcullisd::jaild_client::Client;

fn usage() -> ExitCode {
    eprintln!("\
usage:
  atrium-portcullisd-jclient <socket> ping
  atrium-portcullisd-jclient <socket> create <name> <path> [<children_max>]
  atrium-portcullisd-jclient <socket> remove <jid>
  atrium-portcullisd-jclient <socket> exec <name> <path> <bin> [<arg>...]
  atrium-portcullisd-jclient <socket> attach <jail> <source> <dest> <kind>
  atrium-portcullisd-jclient <socket> detach <jail> <dest> [force]
  atrium-portcullisd-jclient <socket> persona-net <jail> <mac> <person> <persona>
  atrium-portcullisd-jclient <socket> release-net <jail>

kind = ro_nullfs | rw_nullfs | tmpfs
");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 { return usage(); }
    let socket_path = &args[0];
    let cmd         = &args[1];
    let rest        = &args[2..];

    if cmd == "persona-net" {
        if rest.len() < 4 { return usage(); }
        let fib = match portcullisd::route_domain::for_persona(&rest[2], Some(rest[3].as_str())) {
            Ok(f) => f,
            Err(e) => { eprintln!("route domain: {e}"); return ExitCode::FAILURE; }
        };
        return match jaild::client::allocate_net_in(std::path::Path::new(socket_path), &rest[0], &rest[1], None, fib) {
            Ok((b, app, host)) => { println!("fib={} {b} {app} {host}", fib.unwrap_or(0)); ExitCode::SUCCESS }
            Err(e) => { eprintln!("{e}"); ExitCode::FAILURE }
        };
    }
    if cmd == "release-net" {
        if rest.is_empty() { return usage(); }
        jaild::client::release_net(std::path::Path::new(socket_path), &rest[0]);
        return ExitCode::SUCCESS;
    }

    let mut client = match Client::connect(socket_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("connect {socket_path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let req = match cmd.as_str() {
        "ping" => Request::Ping,
        "create" => {
            if rest.len() < 2 { return usage(); }
            Request::CreateJail(CreateJailRequest {
                class: None,
                devices: vec![],
                rctl: None,
                name:          rest[0].clone(),
                path:          rest[1].clone(),
                children_max:  rest.get(2).and_then(|s| s.parse().ok()).unwrap_or(0),
                mounts:        vec![],
                devfs_ruleset: devfs_ruleset_env(),
                network:       NetworkConfig::Disable,
                exec:          None,
                hostname: None,
                hostid: None,
                hostuuid: None,
                allow_mlock: false,
                allow_tessera_keys: false,
                allow_tessera_backup: false,
                allow_vmm: false,
                syscall_profile: None,
                devfs_grant: None,
                devfs_grants: vec![],
                fuse: None,
            })
        }
        "remove" => {
            if rest.len() < 1 { return usage(); }
            // jid OR name; numeric → jid, else → name.
            if let Ok(jid) = rest[0].parse::<i32>() {
                Request::RemoveJail { jid: Some(jid), name: None }
            } else {
                Request::RemoveJail { jid: None, name: Some(rest[0].clone()) }
            }
        }
        "exec" => {
            if rest.len() < 3 { return usage(); }
            let name = rest[0].clone();
            let path = rest[1].clone();
            let bin  = rest[2].clone();
            let argv: Vec<String> = rest[2..].to_vec();
            let (uid, gid) = env_ids();
            Request::CreateJail(CreateJailRequest {
                class: None,
                devices: vec![],
                rctl: None,
                name,
                path,
                children_max:  0,
                mounts:        env_mounts_ro(),
                devfs_ruleset: devfs_ruleset_env(),
                network:       NetworkConfig::Disable,
                exec: Some(ExecSpec { cwd: None,
                    groups: vec![],
                    path: bin,
                    argv,
                    env:  vec![EnvPair {
                        key:   "PATH".into(),
                        value: "/bin:/usr/bin".into(),
                    }],
                    uid,
                    gid,
                    stdio: false,
                    listen: Vec::new(), ready: false,
                }),
                hostname: None,
                hostid: None,
                hostuuid: None,
                allow_mlock: false,
                allow_tessera_keys: false,
                allow_tessera_backup: false,
                allow_vmm: false,
                syscall_profile: std::env::var("ATRIUM_JCLIENT_SYSFIL").ok(),
                devfs_grant: None,
                devfs_grants: vec![],
                fuse: env_fuse(),
            })
        }
        "attach" => {
            if rest.len() < 4 { return usage(); }
            let kind = match rest[3].as_str() {
                "ro_nullfs" => MountKind::RoNullfs,
                "rw_nullfs" => MountKind::RwNullfs,
                "tmpfs"     => MountKind::Tmpfs,
                _ => { eprintln!("bad kind: {:?}", rest[3]); return usage(); }
            };
            Request::AttachMount(AttachMountRequest {
                jail_name:  rest[0].clone(),
                source:     rest[1].clone(),
                dest:       rest[2].clone(),
                mount_kind: kind,
                size_mb:    None,
            })
        }
        "detach" => {
            if rest.len() < 2 { return usage(); }
            let force = rest.get(2).map(|s| s == "force").unwrap_or(false);
            Request::DetachMount(DetachMountRequest {
                jail_name: rest[0].clone(),
                dest:      rest[1].clone(),
                force,
            })
        }
        _ => return usage(),
    };

    match client.send(&req) {
        Ok((resp, fd)) => {
            println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
            if let Some(fd) = fd {
                eprintln!("[procdesc fd received: {fd}]");
                /* ★ Closing the procdesc KILLS the child: jaild pdforks
                 * without PD_DAEMON and hands the only lifecycle handle to
                 * us. Closing it at once, as this did, meant nothing about
                 * the child could be observed — it was killed a few
                 * microseconds after it began setting itself up, and whatever
                 * it would have logged was a race. ATRIUM_JCLIENT_HOLD=<secs>
                 * keeps it alive long enough to report. */
                if let Some(secs) = std::env::var("ATRIUM_JCLIENT_HOLD").ok()
                    .and_then(|v| v.parse::<u64>().ok())
                {
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                }
                let _ = unsafe_close(fd);
            }
            match resp {
                Response::Ok | Response::JailCreated(_) => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            }
        }
        Err(e) => {
            eprintln!("send: {e}");
            ExitCode::FAILURE
        }
    }
}

/// One-line wrapper for `libc::close(fd)`. The crate is
/// `#![deny(unsafe_code)]`; this is the only call site that
/// needs it in a binary. (jaild_client itself contains all the
/// unsafe for the protocol.)
fn unsafe_close(fd: i32) -> std::io::Result<()> {
    // SAFETY: caller received ownership of `fd` from `jaild_client` and closes it once.
    #[allow(unsafe_code)]
    unsafe {
        if libc::close(fd) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// `ATRIUM_JCLIENT_DEVFS=<id>` sets the request's devfs ruleset (default 0).
/// For proving jaild's fail-closed check: an unloaded id must be refused with
/// `devfs_ruleset.not_loaded`, a loaded one must mount a /dev that hides the
/// host's.
fn devfs_ruleset_env() -> u32 {
    std::env::var("ATRIUM_JCLIENT_DEVFS").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// `ATRIUM_JCLIENT_UID=<uid>`/`ATRIUM_JCLIENT_GID=<gid>` for `exec` (default
/// 1001/1001).
fn env_ids() -> (u32, u32) {
    let get = |k: &str| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(1001);
    (get("ATRIUM_JCLIENT_UID"), get("ATRIUM_JCLIENT_GID"))
}

/// `ATRIUM_JCLIENT_MOUNTS_RO=/lib,/libexec`: read-only nullfs mounts at the
/// same paths inside the jail, for `exec`.
fn env_mounts_ro() -> Vec<MountSpec> {
    std::env::var("ATRIUM_JCLIENT_MOUNTS_RO").ok().map(|v| v.split(',').filter(|s| !s.is_empty())
        .map(|p| MountSpec { noexec: false, source: p.into(), dest: p.into(), kind: MountKind::RoNullfs, size_mb: None, owner: None })
        .collect()).unwrap_or_default()
}

/// `ATRIUM_JCLIENT_FUSE=<device>:<mountpoint>[:ro]` for `exec`: jaild opens
/// the device and /dev/fuse, mounts fusefs, and passes them as fd 3 and 4
/// (device-assignment.md §6.4).
fn env_fuse() -> Option<FuseServe> {
    let v = std::env::var("ATRIUM_JCLIENT_FUSE").ok()?;
    let mut it = v.split(':');
    let device = it.next()?.to_string();
    let mountpoint = it.next()?.to_string();
    Some(FuseServe { device, mountpoint, read_only: it.next() == Some("ro"), control: false, root_dir: String::new(), disk: false })
}
