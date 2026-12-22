//! Guest helper probe for `scripts/game-mode-rctl-dummynet-vm-check.sh`.
//!
//! Creates real FreeBSD 16 jails through `atrium-jaild` (`app-org-atrium-forum-wm`,
//! `app-gm-u0`, `app-gm-u2`, and `system-fabrica-gm1`), drives `moderamend-wm.sock`
//! as `forum-wm` (`uid 50001`), and supplies `--sleep` for jailed processes.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jaild::client::Client;
use jaild::protocol::{
    CreateJailRequest, ExecSpec, MountKind, MountSpec, NetDest, NetGrants, NetworkConfig,
    RctlLimits, Request, Response,
};
use serde::{Deserialize, Serialize};

const JAILD_SOCK: &str = "/var/run/atrium/jaild.sock";
const SLEEPER_BIN: &str = "/usr/local/bin/atrium-gm-sleeper";
const FORUM_WM_UID: u32 = 50_001;
const MAX_WM_FRAME: usize = 64 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `on_signal` is an async-signal-safe handler storing to an AtomicBool;
    // SIG_IGN ignores SIGPIPE so dropped peer sockets return EPIPE cleanly.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

#[derive(Serialize)]
struct JailRecordOut {
    name: String,
    jid: i32,
    pid: i32,
    jail_gen: u64,
}

#[derive(Serialize)]
struct SetupOut {
    jails: Vec<JailRecordOut>,
}

fn ro_mount(source: &str, dest: &str) -> MountSpec {
    MountSpec {
        source: source.into(),
        dest: dest.into(),
        kind: MountKind::RoNullfs,
        size_mb: None,
        noexec: false,
        owner: None,
    }
}

fn base_app_request(
    name: &str,
    uid: u32,
    mac: &str,
    grants: NetGrants,
    rctl: RctlLimits,
) -> CreateJailRequest {
    CreateJailRequest {
        name: name.into(),
        path: format!("/var/lib/atrium/jails/{name}"),
        children_max: 0,
        mounts: vec![
            ro_mount("/lib", "lib"),
            ro_mount("/libexec", "libexec"),
            ro_mount("/usr/lib", "usr/lib"),
            ro_mount("/usr/local/bin", "usr/local/bin"),
        ],
        devfs_ruleset: 22,
        network: NetworkConfig::Routed {
            mac: mac.into(),
            grants: Some(grants),
            fib: None,
        },
        exec: Some(ExecSpec {
            path: SLEEPER_BIN.into(),
            argv: vec!["atrium-gm-sleeper".into(), "--sleep".into(), "600".into()],
            env: Vec::new(),
            uid,
            gid: uid,
            groups: Vec::new(),
            cwd: None,
            stdio: false,
            listen: Vec::new(),
            ready: false,
        }),
        rctl: Some(rctl),
        hostname: None,
        hostid: None,
        hostuuid: None,
        allow_mlock: false,
        allow_tessera_keys: false,
        allow_tessera_backup: false,
        syscall_profile: None,
        fuse: None,
        devfs_grant: None,
        devfs_grants: Vec::new(),
        devices: Vec::new(),
        class: None,
    }
}

fn fabrica_build_request() -> CreateJailRequest {
    CreateJailRequest {
        name: "system-fabrica-gm1".into(),
        path: "/var/db/atrium/fabrica/gm1/root".into(),
        children_max: 0,
        mounts: vec![
            ro_mount("/lib", "/lib"),
            ro_mount("/libexec", "/libexec"),
            ro_mount("/usr/lib", "/usr/lib"),
            ro_mount("/usr/bin", "/usr/bin"),
            ro_mount("/bin", "/bin"),
            MountSpec {
                source: "/var/db/atrium/fabrica/gm1/work".into(),
                dest: "/build/work".into(),
                kind: MountKind::RwNullfs,
                size_mb: None,
                noexec: false,
                owner: None,
            },
        ],
        devfs_ruleset: 22,
        network: NetworkConfig::Isolated,
        exec: Some(ExecSpec {
            path: "/usr/bin/env".into(),
            argv: vec!["env".into(), "/bin/sleep".into(), "600".into()],
            env: Vec::new(),
            uid: 65_058,
            gid: 65_058,
            groups: Vec::new(),
            cwd: None,
            stdio: false,
            listen: Vec::new(),
            ready: false,
        }),
        rctl: Some(RctlLimits {
            memoryuse_mb: Some(512),
            pcpu: Some(100),
            ..Default::default()
        }),
        hostname: None,
        hostid: None,
        hostuuid: None,
        allow_mlock: false,
        allow_tessera_keys: false,
        allow_tessera_backup: false,
        syscall_profile: Some("develop".into()),
        fuse: None,
        devfs_grant: None,
        devfs_grants: Vec::new(),
        devices: Vec::new(),
        class: None,
    }
}

fn create_jail(
    client: &mut Client,
    req: CreateJailRequest,
    fds: &mut Vec<OwnedFd>,
    records: &mut Vec<JailRecordOut>,
) -> io::Result<()> {
    let name = req.name.clone();
    let (resp, rec_fd) = client.send(&Request::CreateJail(req))?;
    match resp {
        Response::JailCreated(r) => {
            if let Some(raw_fd) = rec_fd {
                // SAFETY: `rec_fd` is a newly received SCM_RIGHTS procdesc fd owned by this client.
                fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            }
            records.push(JailRecordOut {
                name,
                jid: r.jid,
                pid: r.pid,
                jail_gen: r.jail_gen,
            });
            Ok(())
        }
        other => Err(io::Error::other(format!("CreateJail {name} failed: {other:?}"))),
    }
}

fn remove_known_jails() {
    let Ok(mut client) = Client::connect(JAILD_SOCK) else {
        return;
    };
    for name in [
        "system-fabrica-gm1",
        "app-gm-u2",
        "app-gm-u0",
        "app-org-atrium-forum-wm",
    ] {
        let _ = client.send(&Request::RemoveJail {
            jid: None,
            name: Some(name.into()),
        });
    }
}

fn cmd_setup_jails(out_json: &str, ready_file: &str) -> i32 {
    install_signal_handlers();
    let specs = vec![
        base_app_request(
            "app-org-atrium-forum-wm",
            FORUM_WM_UID,
            "02:aa:bb:00:00:01",
            NetGrants {
                app_key: "fedcba9876543210".into(),
                outbound_any: false,
                outbound: vec![NetDest {
                    cidr: "203.0.113.2/32".into(),
                    port: Some(443),
                    udp: false,
                }],
                peers: Vec::new(),
                inbound: Vec::new(),
                no_resolver: true,
                tag: None,
                listen: Vec::new(),
            },
            RctlLimits {
                memoryuse_mb: Some(256),
                readbps: Some(20_000_000),
                writebps: Some(10_000_000),
                ..Default::default()
            },
        ),
        base_app_request(
            "app-gm-u0",
            50_010,
            "02:aa:bb:00:00:10",
            NetGrants {
                app_key: "0123456789abcdef".into(),
                outbound_any: true,
                outbound: Vec::new(),
                peers: Vec::new(),
                inbound: Vec::new(),
                no_resolver: true,
                tag: None,
                listen: Vec::new(),
            },
            RctlLimits {
                memoryuse_mb: Some(256),
                readbps: Some(20_000_000),
                writebps: Some(10_000_000),
                ..Default::default()
            },
        ),
        base_app_request(
            "app-gm-u2",
            50_012,
            "02:aa:bb:00:00:12",
            NetGrants {
                app_key: "0123456789abcdef".into(),
                outbound_any: false,
                outbound: vec![NetDest {
                    cidr: "203.0.113.1/32".into(),
                    port: Some(443),
                    udp: false,
                }],
                peers: Vec::new(),
                inbound: Vec::new(),
                no_resolver: true,
                tag: None,
                listen: Vec::new(),
            },
            RctlLimits {
                memoryuse_mb: Some(128),
                readbps: Some(30_000_000),
                writebps: Some(5_000_000),
                ..Default::default()
            },
        ),
        fabrica_build_request(),
    ];

    let mut client = match Client::connect(JAILD_SOCK) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("gm_rctl_dn_probe: connect {JAILD_SOCK}: {e}");
            return 1;
        }
    };
    let mut fds = Vec::new();
    let mut records = Vec::new();
    for spec in specs {
        if let Err(e) = create_jail(&mut client, spec, &mut fds, &mut records) {
            eprintln!("gm_rctl_dn_probe: {e}");
            drop(fds);
            remove_known_jails();
            return 1;
        }
    }
    let body = match serde_json::to_vec_pretty(&SetupOut { jails: records }) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("gm_rctl_dn_probe: json: {e}");
            return 1;
        }
    };
    if let Err(e) = fs::write(out_json, body) {
        eprintln!("gm_rctl_dn_probe: write {out_json}: {e}");
        return 1;
    }
    if let Err(e) = fs::write(ready_file, b"ready\n") {
        eprintln!("gm_rctl_dn_probe: write {ready_file}: {e}");
        return 1;
    }
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(fds);
    remove_known_jails();
    0
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WmFrameOut {
    Acquire {
        lease_id: u64,
        focused_uid: u32,
        surface_id: u32,
        output_id: u32,
        profile: &'static str,
        target_period_us: u64,
        activated_by: &'static str,
    },
    Heartbeat {
        lease_id: u64,
    },
    Revoke {
        lease_id: u64,
    },
}

#[derive(Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WmReplyIn {
    Granted {
        lease_id: u64,
        owner: String,
        jail_name: String,
        jail_gen: u64,
    },
    HeartbeatOk {
        #[allow(dead_code)]
        lease_id: u64,
    },
    Denied {
        reason: String,
    },
    Revoked {
        #[allow(dead_code)]
        lease_id: u64,
    },
    FocusDebounce {
        #[allow(dead_code)]
        lease_id: u64,
    },
}

fn write_wm_frame(stream: &mut UnixStream, frame: &WmFrameOut) -> io::Result<()> {
    let body = serde_json::to_vec(frame)?;
    let len = u32::try_from(body.len()).map_err(|_| io::Error::other("frame too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn read_wm_frame(stream: &mut UnixStream) -> io::Result<WmReplyIn> {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr)?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_WM_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid wm reply length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("wm json: {e}")))
}

fn cmd_acquire_lease(wm_sock: &str, focused_uid: u32, lease_id: u64, ready_file: &str) -> i32 {
    install_signal_handlers();
    // SAFETY: setgid/setuid drop to the session `org.atrium.forum-wm` UID/GID (50001)
    // before connecting to `moderamend-wm.sock` so peer-UID auth runs identically.
    unsafe {
        if libc::setgid(FORUM_WM_UID) != 0 || libc::setuid(FORUM_WM_UID) != 0 {
            eprintln!("gm_rctl_dn_probe: setuid/setgid {FORUM_WM_UID} failed");
            return 1;
        }
    }
    let mut stream = match UnixStream::connect(wm_sock) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("gm_rctl_dn_probe: connect {wm_sock}: {e}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let acq = WmFrameOut::Acquire {
        lease_id,
        focused_uid,
        surface_id: 1,
        output_id: 1,
        profile: "interactive_realtime",
        target_period_us: 16_667,
        activated_by: "manual",
    };
    if let Err(e) = write_wm_frame(&mut stream, &acq) {
        eprintln!("gm_rctl_dn_probe: send acquire: {e}");
        return 1;
    }
    match read_wm_frame(&mut stream) {
        Ok(WmReplyIn::Granted {
            lease_id: id,
            owner,
            jail_name,
            jail_gen,
        }) => {
            println!("granted lease={id} owner={owner} jail={jail_name} gen={jail_gen}");
            if let Err(e) = fs::write(
                ready_file,
                format!("granted\t{id}\t{owner}\t{jail_name}\t{jail_gen}\n"),
            ) {
                eprintln!("gm_rctl_dn_probe: write {ready_file}: {e}");
                return 1;
            }
        }
        Ok(WmReplyIn::Denied { reason }) => {
            eprintln!("gm_rctl_dn_probe: acquire denied: {reason}");
            return 1;
        }
        Ok(other) => {
            eprintln!("gm_rctl_dn_probe: unexpected reply: {other:?}");
            return 1;
        }
        Err(e) => {
            eprintln!("gm_rctl_dn_probe: read acquire reply: {e}");
            return 1;
        }
    }

    while !STOP.load(Ordering::SeqCst) {
        for _ in 0..15 {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if write_wm_frame(&mut stream, &WmFrameOut::Heartbeat { lease_id }).is_err() {
            break;
        }
        match read_wm_frame(&mut stream) {
            Ok(WmReplyIn::HeartbeatOk { .. }) => {}
            _ => break,
        }
    }
    let _ = write_wm_frame(&mut stream, &WmFrameOut::Revoke { lease_id });
    0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let rc = match args.get(1).map(String::as_str) {
        Some("--sleep") => {
            let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(600);
            install_signal_handlers();
            let mut rem = secs * 10;
            while rem > 0 && !STOP.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(100));
                rem -= 1;
            }
            0
        }
        Some("--setup-jails") if args.len() == 4 => cmd_setup_jails(&args[2], &args[3]),
        Some("--acquire-lease") if args.len() == 6 => {
            let uid: u32 = args[3].parse().unwrap_or(0);
            let lease_id: u64 = args[4].parse().unwrap_or(1);
            cmd_acquire_lease(&args[2], uid, lease_id, &args[5])
        }
        Some("--remove-jails") => {
            remove_known_jails();
            0
        }
        _ => {
            eprintln!(
                "usage:\n  {p} --sleep <secs>\n  {p} --setup-jails <state.json> <ready>\n  {p} --acquire-lease <wm.sock> <uid> <lease_id> <ready>\n  {p} --remove-jails",
                p = args.first().map(String::as_str).unwrap_or("gm_rctl_dn_probe")
            );
            2
        }
    };
    std::process::exit(rc);
}
