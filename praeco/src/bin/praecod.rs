//! `praecod` — notifications (docs/spec/tabula.md §5).
//!
//! `PRAECO_SOCKET` (default `/var/run/atrium/praecod.sock`, mounted into
//! jails with `notify = true`); apps are named from the Portcullis launch
//! registry (`PRAECO_APP_REGISTRY`, default
//! `portcullis_peer::DEFAULT_REGISTRY`), re-read when it changes; only
//! the uids in `PRAECO_SUBSCRIBERS` (comma-separated; Forum's) may
//! subscribe. `PRAECO_SYSTEM_POSTERS` (comma-separated `uid:name`) names
//! system services that may post too, as `name`, to every user's shelf
//! (`proto::SYSTEM_USER`): Forum, telling the user about a monitor.
//! `PRAECO_FRESCOD_ACTIVATION` (default
//! `/var/run/atrium/fresco-activation.sock`): frescod's activation
//! socket, where praecod (as `_praeco`) spends the press behind each
//! notification action (tabula.md §5.3).

#![deny(clippy::undocumented_unsafe_blocks)]

use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;

fn bind_praeco_listener_with<F>(
    sock: &std::path::Path,
    acquire: F,
) -> std::io::Result<(std::os::unix::net::UnixListener, atrium_listen::Origin)>
where
    F: FnOnce(
        &std::path::Path,
    ) -> std::io::Result<(std::os::unix::net::UnixListener, atrium_listen::Origin)>,
{
    if let Some(parent) = sock.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let (listener, origin) = acquire(sock)?;
    if origin == atrium_listen::Origin::Bound {
        let _ = std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o666));
    }
    Ok((listener, origin))
}

fn main() -> ExitCode {
    let sock = std::env::var("PRAECO_SOCKET").unwrap_or_else(|_| "/var/run/atrium/praecod.sock".into());
    let registry = std::env::var("PRAECO_APP_REGISTRY").unwrap_or_else(|_| portcullis_peer::DEFAULT_REGISTRY.into());
    let subscribers: Vec<u32> = std::env::var("PRAECO_SUBSCRIBERS").unwrap_or_default()
        .split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let system: Vec<(u32, String)> = std::env::var("PRAECO_SYSTEM_POSTERS").unwrap_or_default()
        .split(',').filter_map(|s| {
            let (uid, name) = s.trim().split_once(':')?;
            Some((uid.parse().ok()?, name.to_string())).filter(|(_, n): &(u32, String)| !n.is_empty())
        }).collect();
    let (listener, _origin) = match bind_praeco_listener_with(
        std::path::Path::new(&sock),
        |p| atrium_listen::listener(p),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("praecod: bind {sock}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let seat = praeco::seat::default_path();
    let quiet = praeco::quiet::path_from_env(praeco::quiet::ENV_QUIET_POLICY);
    eprintln!(
        "praecod: listening on {sock}; registry {registry}; seat {}; quiet {:?}; subscribers {subscribers:?}; system posters {system:?}",
        seat.display(),
        quiet
    );
    // The registry changes as apps launch: read it per lookup (it is a
    // small file; posts are rate-limited).
    let reminders = std::sync::Arc::new(praeco::reminders::Mailbox::with_policy(
        registry.clone(),
        seat,
        quiet.clone(),
    ));
    let registry2 = registry.clone();
    let resolve = move |uid: u32| {
        if let Some((_, name)) = system.iter().find(|(u, _)| *u == uid) {
            return Some((praeco::proto::SYSTEM_USER.to_string(), name.clone()));
        }
        let reg = portcullis_peer::AppRegistry::load(&registry2).ok()?;
        let (u, a) = reg.resolve(uid)?;
        if u == praeco::proto::SYSTEM_USER {
            return None;
        }
        Some((u.to_string(), a.to_string()))
    };
    let reg2 = registry.clone();
    let persona_of = move |uid: u32| {
        let reg = portcullis_peer::AppRegistry::load(&reg2).ok()?;
        reg.persona(uid).flatten().map(str::to_string)
    };
    let moderamen_uid = match std::env::var("PRAECO_MODERAMEN_UID") {
        Ok(v) if !v.trim().is_empty() => v.trim().parse::<u32>().ok(),
        _ => portcullis_peer::account_uid("_moderamen")
            .ok()
            .flatten()
            .or(Some(praeco::proto::DEFAULT_MODERAMEN_UID)),
    };
    let act = std::env::var("PRAECO_FRESCOD_ACTIVATION").unwrap_or_else(|_| "/var/run/atrium/fresco-activation.sock".into());
    let gate = tabula::gate::Frescod::new(&act);
    let shared = praeco::server::Shared::with(Box::new(resolve), subscribers, Box::new(persona_of), Box::new(gate));
    shared.set_quiet_policy_path(quiet);
    shared.set_moderamen_uid(moderamen_uid);
    reminders.attach_shared(&shared);
    {
        let shared_sweep = shared.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            shared_sweep.sweep_expired(std::time::Instant::now());
        });
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let Ok((uid, _)) = portcullis_peer::uid_gid(stream.as_raw_fd()) else { continue };
        let shared = shared.clone();
        let reminders = reminders.clone();
        std::thread::spawn(move || {
            if let Ok(conn) = aqueduct::Connection::wrap(stream) {
                let _ = praeco::server::serve_with_reminders(conn, uid, shared, Some(&reminders));
            }
        });
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::bind_praeco_listener_with;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn praeco_listener_preserves_inherited_mode_and_inode_and_sets_0666_when_bound() {
        let dir = std::path::PathBuf::from("/tmp")
            .join(format!("praecod-listen-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Inherited path: preserve existing inode, 0o600 mode, and queued backlog clients.
        let inh_path = dir.join("inherited.sock");
        let prebound = UnixListener::bind(&inh_path).unwrap();
        std::fs::set_permissions(&inh_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ino_before = std::fs::metadata(&inh_path).unwrap().ino();
        let _pending_client = UnixStream::connect(&inh_path).unwrap();

        let (adopted, origin) = bind_praeco_listener_with(&inh_path, |_| {
            Ok((prebound, atrium_listen::Origin::Inherited))
        })
        .unwrap();
        assert_eq!(origin, atrium_listen::Origin::Inherited);
        let md_after = std::fs::metadata(&inh_path).unwrap();
        assert_eq!(md_after.ino(), ino_before, "inherited socket must not be unlinked/rebound");
        assert_eq!(
            md_after.permissions().mode() & 0o777,
            0o600,
            "inherited socket permissions must not be overwritten to 0o666"
        );
        adopted.accept().expect("pre-connected client must remain queued");

        // Bound path: uses real atrium_listen::listener fallback and sets 0o666.
        let bound_path = dir.join("bound.sock");
        let (_bound, bound_origin) =
            bind_praeco_listener_with(&bound_path, |p| atrium_listen::listener(p)).unwrap();
        assert_eq!(bound_origin, atrium_listen::Origin::Bound);
        assert_eq!(
            std::fs::metadata(&bound_path).unwrap().permissions().mode() & 0o777,
            0o666
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
