//! opifexd, the installer (docs/spec/opifex.md §7; build step C2).
//!
//! Listens on `/atrium/sockets/opifex/opifex.sock` (0666: anyone may ask the
//! read-only questions). One JSON request per line, one answer per line; the
//! caller's uid decides what it may ask (proto.rs). Runs as root, because it
//! writes `/var/lib/atrium/apps`; it reads no archive itself (opifex-check
//! does, sandboxed) and has no network: `opifex-fetch`, a launched bundle with `net-fetch`, brings
//! it bytes, which it checks (fetch.rs).
//!
//! Settings: `OPIFEX_SOCKET`, `OPIFEX_ROOT` (/var/lib/atrium), `OPIFEX_STATE`
//! (/var/db/atrium/opifex), `OPIFEX_ROOT_TOML` (/etc/atrium/opifex/root.toml),
//! `OPIFEX_CHECK` (/usr/local/libexec/opifex-check), `OPIFEX_SHEET_UID`
//! (65042, the install sheet's uid, which may send `InstallApproved`),
//! `OPIFEX_FETCH` (how to start the fetcher, `portcullis launch --no-prompt
//! org.atrium.opifex.fetch`), `OPIFEX_CATALOG_URL` (the first sync's base),
//! `OPIFEX_FONTS` (/usr/share/fonts/atrium-extra), `OPIFEX_SYSTEM` (/, where
//! drivers and firmware go), `PRAECO_SOCKET` (`praeco::client::socket`'s, for the notice about
//! waiting updates; `none` turns it off), `OPIFEX_DAILY` (`0` turns off the
//! daily round of §8: sync, background updates, one notice).
//!
//! Source-rebuild settings (`RebuildSourceApproved`, §10.5): `OPIFEX_FABRICA`
//! (explicit `fabrica` binary path), `OPIFEX_FABRICA_JAILD_SOCKET` (explicit
//! `jaild` Unix socket path), `OPIFEX_FABRICA_FETCH_CMD` (explicit fetcher
//! binary), `OPIFEX_FABRICA_FETCH_DIR` (explicit fetcher fixture directory),
//! `OPIFEX_FABRICA_TIMEOUT` (wall-clock seconds in `1..=7200`, default `1800`).
//! Jail isolation (`--jail` via `sandbox = true`), `--enforce-license`, and
//! provenance fetching (no local source/vendor overrides) cannot be disabled.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opifex::daemon::{Daemon, SourceRebuildConfig};
use opifex::proto::{Request, Response, MAX_LINE, SOCKET};

const MAX_FABRICA_TIMEOUT_SECS: u64 = 7200;
const MAX_JAILD_SOCKET_PATH_BYTES: usize = 104;
const REBUILD_ENV_VARS: &[&str] = &[
    "OPIFEX_FABRICA",
    "OPIFEX_FABRICA_JAILD_SOCKET",
    "OPIFEX_FABRICA_FETCH_CMD",
    "OPIFEX_FABRICA_FETCH_DIR",
    "OPIFEX_FABRICA_TIMEOUT",
];

#[cfg(not(target_os = "linux"))]
fn peer_uid(s: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid on a connected socket we own, into two locals.
    (unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

#[cfg(target_os = "linux")]
fn peer_uid(s: &UnixStream) -> Option<u32> {
    // SAFETY: `libc::ucred` is a C POD struct of integer fields.
    let mut c: libc::ucred = unsafe { std::mem::zeroed() };
    let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt into a ucred we own, its size given.
    (unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut c as *mut libc::ucred).cast(), &mut n) } == 0).then_some(c.uid)
}

fn env(k: &str, d: &str) -> PathBuf { std::env::var_os(k).map(PathBuf::from).unwrap_or_else(|| d.into()) }

fn parse_abs_path(key: &str, value: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Err(format!("{key} must not be empty"));
    }
    if raw.starts_with('-') || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("{key} contains disallowed characters"));
    }
    let path = PathBuf::from(&raw);
    if !path.is_absolute() {
        return Err(format!("{key} must be an absolute path"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{key} must not contain '..'"));
    }
    Ok(Some(path))
}

fn parse_jaild_socket(key: &str, value: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(path) = parse_abs_path(key, value)? else {
        return Ok(None);
    };
    let raw = path.to_str().unwrap_or("");
    if raw.len() > MAX_JAILD_SOCKET_PATH_BYTES {
        return Err(format!(
            "{key} exceeds {MAX_JAILD_SOCKET_PATH_BYTES}-byte Unix socket path limit"
        ));
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{key} must contain printable ASCII without whitespace"
        ));
    }
    Ok(Some(path))
}

/// Parse production `SourceRebuildConfig` from environment variables.
/// Fails closed on empty, malformed, or out-of-range values and pins
/// security-critical fields (`use_jail`, `enforce_license`, local overrides).
fn parse_rebuild_config(get: impl Fn(&str) -> Option<String>) -> Result<SourceRebuildConfig, String> {
    let fabrica_bin = parse_abs_path("OPIFEX_FABRICA", get("OPIFEX_FABRICA"))?;
    let jaild_socket = parse_jaild_socket(
        "OPIFEX_FABRICA_JAILD_SOCKET",
        get("OPIFEX_FABRICA_JAILD_SOCKET"),
    )?;
    let fetch_cmd = parse_abs_path("OPIFEX_FABRICA_FETCH_CMD", get("OPIFEX_FABRICA_FETCH_CMD"))?;
    let fetch_dir = parse_abs_path("OPIFEX_FABRICA_FETCH_DIR", get("OPIFEX_FABRICA_FETCH_DIR"))?;
    let timeout = match get("OPIFEX_FABRICA_TIMEOUT") {
        None => SourceRebuildConfig::default().timeout,
        Some(raw) => {
            if raw.is_empty() {
                return Err("OPIFEX_FABRICA_TIMEOUT must not be empty".into());
            }
            if !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "OPIFEX_FABRICA_TIMEOUT must be an integer in 1..={MAX_FABRICA_TIMEOUT_SECS} (got {raw:?})"
                ));
            }
            let secs: u64 = raw.parse().map_err(|_| {
                format!(
                    "OPIFEX_FABRICA_TIMEOUT must be an integer in 1..={MAX_FABRICA_TIMEOUT_SECS} (got {raw:?})"
                )
            })?;
            if !(1..=MAX_FABRICA_TIMEOUT_SECS).contains(&secs) {
                return Err(format!(
                    "OPIFEX_FABRICA_TIMEOUT must be within 1..={MAX_FABRICA_TIMEOUT_SECS}s (got {secs})"
                ));
            }
            Duration::from_secs(secs)
        }
    };
    // Hard invariants for root opifexd: always inherit Daemon::sandbox (true),
    // always enforce permissive licensing, and never bypass provenance fetching
    // via local source/vendor overrides.
    Ok(SourceRebuildConfig {
        fabrica_bin,
        source_dir: None,
        vendor_dir: None,
        vendor_archive: None,
        fetch_cmd,
        fetch_dir,
        use_jail: None,
        jaild_socket,
        enforce_license: true,
        timeout,
    })
}

fn dispatch(
    d: &Daemon,
    uid: u32,
    req: Request,
    file: Option<std::os::fd::OwnedFd>,
    rebuild: &SourceRebuildConfig,
) -> Response {
    match (req, file) {
        (req @ Request::PreviewLocal { .. }, Some(f)) => d.handle_with(uid, req, Some(f)),
        (req, unused_file) => {
            drop(unused_file);
            d.handle_with_rebuild(uid, req, rebuild)
        }
    }
}

fn serve(d: &Daemon, rebuild: &SourceRebuildConfig, mut s: UnixStream) {
    let Some(uid) = peer_uid(&s) else { return };
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    // A side-load preview carries the file itself (fdpass).
    let Ok((line, file)) = opifex::fdpass::read_line(&s, MAX_LINE) else { return };
    if line.is_empty() {
        return;
    }
    let answer = match serde_json::from_str::<Request>(line.trim()) {
        Ok(req) => {
            let what = format!("{req:?}");
            let a = dispatch(d, uid, req, file, rebuild);
            eprintln!("opifexd: uid {uid}: {} -> {}", what.split([' ', '{']).next().unwrap_or(""),
                      match &a { Response::Error { message } => format!("error: {message}"), _ => "ok".into() });
            a
        }
        Err(e) => Response::Error { message: format!("bad request: {e}") },
    };
    let mut out = serde_json::to_string(&answer).unwrap_or_else(|_| "{}".into());
    out.push('\n');
    let _ = s.write_all(out.as_bytes());
}

/// The daily round, at a time of day picked at random when opifexd starts so
/// that machines don't all ask the catalog host at once; the first one comes
/// 10 to 70 minutes after boot.
fn daily(d: &Daemon) {
    let mut b = [0u8; 4];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    let r = u32::from_le_bytes(b) as u64;
    std::thread::sleep(Duration::from_secs(600 + r % 3600));
    loop {
        let gm_active = opifex::moderamen::is_game_mode_active();
        match d.tick(true) {
            Ok(Response::Ticked { installed, waiting }) => {
                if gm_active && installed.is_empty() && waiting == 0 {
                    eprintln!("opifexd: daily: deferred while Game Mode is active; rechecking in 30m");
                } else {
                    eprintln!("opifexd: daily: {} updated in the background, {waiting} waiting", installed.len());
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("opifexd: daily: {e}"),
        }
        let sleep_secs = if gm_active {
            1_800
        } else {
            86_400 - 1800 + (r >> 12) % 3600
        };
        std::thread::sleep(Duration::from_secs(sleep_secs));
    }
}

fn main() {
    for k in REBUILD_ENV_VARS {
        if matches!(std::env::var(k), Err(std::env::VarError::NotUnicode(_))) {
            eprintln!("opifexd: invalid UTF-8 in {k}");
            std::process::exit(1);
        }
    }
    let rebuild = Arc::new(parse_rebuild_config(|k| std::env::var(k).ok()).unwrap_or_else(|e| {
        eprintln!("opifexd: {e}");
        std::process::exit(1);
    }));
    let sock = env("OPIFEX_SOCKET", SOCKET);
    let d = Arc::new(Daemon {
        root: env("OPIFEX_ROOT", "/var/lib/atrium"),
        state: env("OPIFEX_STATE", "/var/db/atrium/opifex"),
        root_toml: env("OPIFEX_ROOT_TOML", "/etc/atrium/opifex/root.toml"),
        check_bin: env("OPIFEX_CHECK", "/usr/local/libexec/opifex-check"),
        sandbox: true,
        worker_uid: 65041,
        // The install sheet (_opifexsheet); OPIFEX_SHEET_UID=none turns it off.
        sheet_uid: match std::env::var("OPIFEX_SHEET_UID").ok().as_deref() {
            Some("none") => None,
            Some(u) => u.parse().ok(),
            None => Some(65042),
        },
        trust: portcullis_trust::Trust::load(),
        require_content: opifex::app::require_content(std::path::Path::new(portcullis_trust::TRUST_CONFIG)),
        fetch_cmd: std::env::var("OPIFEX_FETCH").map(|v| v.split_whitespace().map(String::from).collect())
            .unwrap_or_else(|_| opifex::fetch::FETCH_CMD.iter().map(|s| s.to_string()).collect()),
        fetch_any_cmd: std::env::var("OPIFEX_FETCH_ANY").map(|v| v.split_whitespace().map(String::from).collect())
            .unwrap_or_else(|_| opifex::fetch::FETCH_ANY_CMD.iter().map(|s| s.to_string()).collect()),
        catalog_url: std::env::var("OPIFEX_CATALOG_URL").unwrap_or_else(|_| opifex::fetch::CATALOG_URL.into()),
        fonts: env("OPIFEX_FONTS", opifex::font::SYSTEM_FONTS),
        system: env("OPIFEX_SYSTEM", "/"),
        sysroot: PathBuf::from("/"),
        app_registry: env("OPIFEX_APP_REGISTRY", portcullis_peer::DEFAULT_REGISTRY),
        praeco: match std::env::var("PRAECO_SOCKET").ok().as_deref() {
            Some("none") => None,
            // Looked up at each notice: praecod may start after opifexd.
            _ => Some(Box::new(praeco::client::socket)),
        },
        lock: Mutex::new(()),
    });
    if let Err(e) = opifex::revision::recover(&d.root, &d.state) {
        eprintln!("opifexd: recovering active revision: {e}");
        std::process::exit(1);
    }
    // Base files in app trees: a base update since the last start is caught
    // here even if its installer didn't run `opifex refresh-base`.
    {
        let d = Arc::clone(&d);
        std::thread::spawn(move || match d.handle(0, opifex::proto::Request::RefreshBase) {
            opifex::proto::Response::Refreshed { apps, failed } if !apps.is_empty() || !failed.is_empty() =>
                eprintln!("opifexd: base files refreshed for {} app(s), {} failed", apps.len(), failed.len()),
            _ => {}
        });
    }
    if std::env::var("OPIFEX_DAILY").ok().as_deref() != Some("0") {
        let d = Arc::clone(&d);
        std::thread::spawn(move || daily(&d));
    }
    if let Some(dir) = sock.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(&sock);
    let l = UnixListener::bind(&sock).unwrap_or_else(|e| {
        eprintln!("opifexd: bind {}: {e}", sock.display());
        std::process::exit(1)
    });
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666));
    eprintln!("opifexd: listening on {}", sock.display());
    for s in l.incoming().flatten() {
        let d = Arc::clone(&d);
        let rebuild = Arc::clone(&rebuild);
        std::thread::spawn(move || serve(&d, &rebuild, s));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};

    fn from_pairs(pairs: &[(&str, &str)]) -> Result<SourceRebuildConfig, String> {
        let map: HashMap<&str, String> = pairs.iter().map(|(k, v)| (*k, (*v).to_string())).collect();
        parse_rebuild_config(|k| map.get(k).cloned())
    }

    #[test]
    fn parse_rebuild_config_defaults() {
        let cfg = parse_rebuild_config(|_| None).unwrap();
        assert_eq!(cfg.fabrica_bin, None);
        assert_eq!(cfg.jaild_socket, None);
        assert_eq!(cfg.fetch_cmd, None);
        assert_eq!(cfg.fetch_dir, None);
        assert_eq!(cfg.use_jail, None);
        assert!(cfg.enforce_license);
        assert_eq!(cfg.source_dir, None);
        assert_eq!(cfg.vendor_dir, None);
        assert_eq!(cfg.vendor_archive, None);
        assert_eq!(cfg.timeout, Duration::from_secs(1800));
    }

    #[test]
    fn parse_rebuild_config_valid_explicit_paths_and_timeout() {
        let cfg = from_pairs(&[
            ("OPIFEX_FABRICA", "/usr/local/bin/fabrica"),
            ("OPIFEX_FABRICA_JAILD_SOCKET", "/atrium/sockets/jaild/jaild.sock"),
            ("OPIFEX_FABRICA_FETCH_CMD", "/usr/local/bin/opifex-fetch"),
            ("OPIFEX_FABRICA_FETCH_DIR", "/var/db/atrium/fetch-fixtures"),
            ("OPIFEX_FABRICA_TIMEOUT", "600"),
        ])
        .unwrap();
        assert_eq!(cfg.fabrica_bin, Some(PathBuf::from("/usr/local/bin/fabrica")));
        assert_eq!(
            cfg.jaild_socket,
            Some(PathBuf::from("/atrium/sockets/jaild/jaild.sock"))
        );
        assert_eq!(cfg.fetch_cmd, Some(PathBuf::from("/usr/local/bin/opifex-fetch")));
        assert_eq!(
            cfg.fetch_dir,
            Some(PathBuf::from("/var/db/atrium/fetch-fixtures"))
        );
        assert_eq!(cfg.timeout, Duration::from_secs(600));
        // Security invariants remain locked regardless of env vars.
        assert_eq!(cfg.use_jail, None);
        assert!(cfg.enforce_license);
        assert_eq!(cfg.source_dir, None);
        assert_eq!(cfg.vendor_dir, None);
        assert_eq!(cfg.vendor_archive, None);

        // Inclusive timeout bounds: 1 and 7200 both succeed.
        assert_eq!(
            from_pairs(&[("OPIFEX_FABRICA_TIMEOUT", "1")]).unwrap().timeout,
            Duration::from_secs(1)
        );
        assert_eq!(
            from_pairs(&[("OPIFEX_FABRICA_TIMEOUT", "7200")]).unwrap().timeout,
            Duration::from_secs(7200)
        );
    }

    #[test]
    fn parse_rebuild_config_rejects_invalid_timeouts() {
        for bad in [
            "",
            "   ",
            " 60 ",
            "60\n",
            "\t60",
            "60\r\n",
            "0",
            "7201",
            "999999999999999999999999",
            "-1",
            "+60",
            "60s",
            "abc",
        ] {
            let err = from_pairs(&[("OPIFEX_FABRICA_TIMEOUT", bad)]).unwrap_err();
            assert!(
                err.contains("OPIFEX_FABRICA_TIMEOUT"),
                "expected OPIFEX_FABRICA_TIMEOUT error for {bad:?}, got {err}"
            );
        }
    }

    #[test]
    fn parse_rebuild_config_rejects_empty_and_unsafe_paths() {
        for key in [
            "OPIFEX_FABRICA",
            "OPIFEX_FABRICA_JAILD_SOCKET",
            "OPIFEX_FABRICA_FETCH_CMD",
            "OPIFEX_FABRICA_FETCH_DIR",
        ] {
            for bad in ["", "   ", "fabrica", "./fabrica", "/usr/local/../bin/x", "-x", "/tmp/a\nb"] {
                let err = from_pairs(&[(key, bad)]).unwrap_err();
                assert!(err.contains(key), "expected {key} error for {bad:?}, got {err}");
            }
        }
        // Socket-specific length and ASCII graphic constraints.
        let too_long = format!("/{}", "a".repeat(MAX_JAILD_SOCKET_PATH_BYTES));
        assert!(from_pairs(&[("OPIFEX_FABRICA_JAILD_SOCKET", &too_long)]).is_err());
        assert!(from_pairs(&[("OPIFEX_FABRICA_JAILD_SOCKET", "/tmp/bad socket.sock")]).is_err());
        let max_ok = format!("/{}", "a".repeat(MAX_JAILD_SOCKET_PATH_BYTES - 1));
        assert!(from_pairs(&[("OPIFEX_FABRICA_JAILD_SOCKET", &max_ok)]).is_ok());
    }

    #[test]
    fn serve_dispatches_rebuild_config_and_preview_local() {
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        let base = std::env::temp_dir().join(format!("opifexd-wire-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let make_daemon = |sheet_uid: Option<u32>| Daemon {
            root: base.join("root"),
            state: base.join("state"),
            root_toml: base.join("root.toml"),
            check_bin: base.join("no-check"),
            sandbox: true,
            worker_uid: 65041,
            sheet_uid,
            trust: portcullis_trust::Trust::new(base.join("pubs"), true),
            require_content: true,
            fetch_cmd: vec![],
            fetch_any_cmd: vec![],
            catalog_url: "https://example.org/".into(),
            fonts: base.join("fonts"),
            system: base.join("sys"),
            sysroot: base.join("sysroot"),
            app_registry: base.join("app-registry"),
            praeco: None,
            lock: Mutex::new(()),
        };

        // 1. Verify serve() forwards custom SourceRebuildConfig into handle_with_rebuild:
        // a deliberately invalid zero timeout hits Daemon's timeout guard before catalog lookup.
        let d = make_daemon(Some(me));
        let cfg = SourceRebuildConfig {
            timeout: Duration::ZERO,
            ..SourceRebuildConfig::default()
        };
        let (client, server) = UnixStream::pair().unwrap();
        let req = Request::RebuildSourceApproved {
            id: "org.atrium.hello".into(),
            manifest_sha256: "ab".repeat(32),
            for_uid: me,
        };
        let h = std::thread::spawn(move || serve(&d, &cfg, server));
        let mut wire = serde_json::to_vec(&req).unwrap();
        wire.push(b'\n');
        (&client).write_all(&wire).unwrap();
        let mut resp_line = String::new();
        BufReader::new(client).read_line(&mut resp_line).unwrap();
        h.join().unwrap();
        let resp: Response = serde_json::from_str(resp_line.trim()).unwrap();
        assert!(
            matches!(resp, Response::Error { ref message } if message.contains("timeout must be within 1..=7200s")),
            "expected rebuild timeout validation via custom SourceRebuildConfig, got {resp:?}"
        );

        // 2. Verify PreviewLocal with an fdpass descriptor still routes through handle_with.
        let d2 = make_daemon(None);
        let cfg2 = SourceRebuildConfig::default();
        let (client2, server2) = UnixStream::pair().unwrap();
        let h2 = std::thread::spawn(move || serve(&d2, &cfg2, server2));
        let dummy = base.join("dummy.insula");
        std::fs::write(&dummy, b"not-an-archive").unwrap();
        let f = std::fs::File::open(&dummy).unwrap();
        let mut line2 = serde_json::to_vec(&Request::PreviewLocal { for_uid: me }).unwrap();
        line2.push(b'\n');
        opifex::fdpass::write_line(&client2, &line2, Some(f.as_raw_fd())).unwrap();
        let mut resp_line2 = String::new();
        BufReader::new(client2).read_line(&mut resp_line2).unwrap();
        h2.join().unwrap();
        let resp2: Response = serde_json::from_str(resp_line2.trim()).unwrap();
        match resp2 {
            Response::Error { message } => {
                assert_ne!(
                    message, "a preview comes with the file itself",
                    "PreviewLocal fd was dropped instead of routed to handle_with"
                );
                if me != 0 {
                    assert_eq!(message, "only the install sheet previews a file");
                }
            }
            other => panic!("expected error for dummy PreviewLocal, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
