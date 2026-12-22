//! `sigillumd`, Sigillum's broker (docs/spec/sigillum.md §7).
//!
//! Runs as `_sigillum` (65028) in a jail with no devices and no network.
//!
//! Environment:
//! - `SIGILLUM_WEB_BROKER`: `app_id publisher-hex`, the app that may run
//!   WebAuthn for any RP ID (Navigator's broker); unset, none may.
//! - `SIGILLUM_APP_REGISTRY` (default the launch registry).
//! - `SIGILLUM_ARCA_UID`, `SIGILLUM_OSTIARIUS_UID`: the uids allowed
//!   `VerifyUser`. Unset = nobody.
//! - `SIGILLUM_DEV_UID` (default 65029), `SIGILLUM_UI_UID` (default 65030):
//!   the only uids served on the driver and UI sockets.
//! - `SIGILLUM_SOCKET`, `SIGILLUM_DRIVER_SOCKET`, `SIGILLUM_UI_SOCKET`:
//!   override the socket paths (tests).
//! - `SIGILLUM_ARCA_SOCKET` (default `/atrium/sockets/arca/arcad.sock`):
//!   arcad, for Arca's passkeys (§9.2); `none` turns Arca off. arcad
//!   serves the passkey ops to sigillumd only when its `ARCA_SERVICES`
//!   names `sigillumd` with this uid.
//! - `SIGILLUM_OSTIARIUS_VERIFY` (default
//!   `/atrium/sockets/ostiarius/verify.sock`): ostiarius's passcode checks
//!   (`ostiarius::verify`); `none` refuses every passcode.
//!
//! It hardens itself before anything else (no core dumps, not traceable)
//! and never opens a device or a network socket.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::process::ExitCode;
use std::sync::Arc;

use sigillumd::broker::{Config, CEREMONY_MS};
use sigillumd::daemon::{Daemon, NoPasscode, Settings};
use sigillumd::resolve::{parse_web_broker, Resolver};

fn env_uid(name: &str) -> Option<u32> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn harden() -> std::io::Result<()> {
    let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscalls on this process with valid arguments.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(target_os = "freebsd")]
    {
        let mut arg: libc::c_int = libc::PROC_TRACE_CTL_DISABLE;
        // SAFETY: `arg` is a valid writable `c_int` for `PROC_TRACE_CTL` on the current process (`P_PID`, 0).
        if unsafe { libc::procctl(libc::P_PID, 0, libc::PROC_TRACE_CTL, &mut arg as *mut _ as *mut libc::c_void) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "linux")]
    // SAFETY: `PR_SET_DUMPABLE` with `0` has no pointer arguments and only updates this process's dumpable flag.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Err(e) = harden() {
        eprintln!("sigillumd: cannot harden process: {e}");
        return ExitCode::FAILURE;
    }
    let web_broker = std::env::var("SIGILLUM_WEB_BROKER").ok().and_then(|s| parse_web_broker(&s));
    if std::env::var("SIGILLUM_WEB_BROKER").is_ok() && web_broker.is_none() {
        eprintln!("sigillumd: SIGILLUM_WEB_BROKER is malformed; no web broker");
    }
    let resolver = Resolver {
        registry: std::env::var("SIGILLUM_APP_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into()).into(),
        arca_uid: env_uid("SIGILLUM_ARCA_UID"),
        ostiarius_uid: env_uid("SIGILLUM_OSTIARIUS_UID"),
        // portcullisd runs as root; `SIGILLUM_PORTCULLIS_UID=none` turns it off.
        portcullis_uid: match std::env::var("SIGILLUM_PORTCULLIS_UID").as_deref() {
            Ok("none") => None,
            Ok(_) => env_uid("SIGILLUM_PORTCULLIS_UID"),
            Err(_) => Some(0),
        },
        horreum_uid: env_uid("SIGILLUM_HORREUM_UID"),
    };
    // `SIGILLUM_MAIL_SIGNERS`: `app_id publisher-hex` entries, `;` between.
    let mail_signers = std::env::var("SIGILLUM_MAIL_SIGNERS").map(|v| v.split(';').filter(|e| !e.trim().is_empty()).filter_map(parse_web_broker).collect()).unwrap_or_default();
    let mut settings = Settings::standard(Config { web_broker, mail_signers, ceremony_ms: CEREMONY_MS });
    if let Some(u) = env_uid("SIGILLUM_DEV_UID") {
        settings.dev_uid = u;
    }
    if let Some(u) = env_uid("SIGILLUM_UI_UID") {
        settings.ui_uid = u;
    }
    for (var, slot) in [
        ("SIGILLUM_SOCKET", &mut settings.client_socket),
        ("SIGILLUM_DRIVER_SOCKET", &mut settings.driver_socket),
        ("SIGILLUM_UI_SOCKET", &mut settings.ui_socket),
    ] {
        if let Ok(p) = std::env::var(var) {
            *slot = p.into();
        }
    }
    let arca = std::env::var("SIGILLUM_ARCA_SOCKET").unwrap_or_else(|_| sigillumd::platform::DEFAULT_SOCKET.into());
    let passcode: Box<dyn sigillumd::daemon::Passcode> = match std::env::var("SIGILLUM_OSTIARIUS_VERIFY") {
        Ok(v) if v == "none" => Box::new(NoPasscode),
        v => Box::new(sigillumd::daemon::Ostiarius(v.unwrap_or_else(|_| sigillumd::daemon::OSTIARIUS_VERIFY.into()).into())),
    };
    let daemon = match Daemon::bind(settings.clone(), Arc::new(resolver), passcode) {
        Ok(d) if arca == "none" => d,
        Ok(d) => d.with_platform(Box::new(sigillumd::platform::Arca(sigillumd::platform::Socket(arca.into())))),
        Err(e) => {
            eprintln!("sigillumd: bind: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Users' enrolled security keys (§12): SIGILLUM_KEY_DIR, a directory only _sigillum writes.
    let daemon = match std::env::var("SIGILLUM_KEY_DIR") {
        Ok(d) => daemon.with_keys(Box::new(sigillumd::keys::FileKeys(d.into()))),
        Err(_) => daemon,
    };
    eprintln!(
        "sigillumd: clients {}, drivers {} (uid {}), ui {} (uid {})",
        settings.client_socket.display(),
        settings.driver_socket.display(),
        settings.dev_uid,
        settings.ui_socket.display(),
        settings.ui_uid
    );
    daemon.run();
    ExitCode::SUCCESS
}
