//! Where a session component's jail is: its name and its root folder
//! (docs/spec/ostiarius-privsep.md §2.1).
//!
//! Several people can be signed in, each with a dock. A person's components
//! have the uid they run as (their own, for that person) at the end of both,
//! so that nothing asked about one person's reaches another's. The login
//! screen is the machine's, and has the name its manifest gives.

use std::path::{Component, Path};

use jaild::protocol::{CreateJailRequest, MountKind, MountSpec};

use crate::system_services::ServiceManifest;

/// The owner of the login and lock screen.
pub const LOGIN_USER: &str = "_login";

/// Give `req`, made from a component's manifest, the place it has for
/// `owner`, for whom it runs as `uid`.
pub fn place(req: &mut CreateJailRequest, owner: &str, uid: u32) {
    if owner != LOGIN_USER {
        req.name = format!("{}-{uid}", req.name);
        req.path = format!("{}-{uid}", req.path);
    }
}

/// The component whose jail is called `jail_name`, and that jail's root:
/// `None` for a jail that isn't a session component's.
pub fn of<'a>(manifests: &'a [ServiceManifest], jail_name: &str) -> Option<(&'a ServiceManifest, String)> {
    if let Some(m) = manifests.iter().find(|m| m.name == jail_name) {
        return Some((m, m.path.clone()));
    }
    let (name, uid) = jail_name.rsplit_once('-')?;
    if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    manifests.iter().find(|m| m.name == name).map(|m| (m, format!("{}-{uid}", m.path)))
}

/// Make the empty files that single files are mounted over, in a root folder
/// only root writes to: jaild makes a jail's folders, never a file.
pub fn make_file_mount_points(root: &str, mounts: &[MountSpec]) -> std::io::Result<()> {
    for m in mounts {
        if m.kind == MountKind::Tmpfs || !std::fs::metadata(&m.source).is_ok_and(|md| md.is_file()) {
            continue;
        }
        let dest = Path::new(m.dest.trim_start_matches('/'));
        if !dest.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} is no path in a jail", m.dest)));
        }
        let at = Path::new(root).join(dest);
        if let Some(folder) = at.parent() {
            std::fs::create_dir_all(folder)?;
        }
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&at) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn component(name: &str) -> ServiceManifest {
        toml::from_str(&format!("name = \"app-{name}\"\npath = \"/jails/{name}\"\n")).unwrap()
    }

    #[test]
    fn two_people_have_a_dock_each_and_the_machine_one_login_screen() {
        let all = [component("dock"), component("login")];
        let at = |c: usize, owner: &str, uid: u32| {
            let mut r = all[c].to_create_request().unwrap();
            place(&mut r, owner, uid);
            (r.name, r.path)
        };
        let (a, b) = (at(0, "alice", 50001), at(0, "bob", 50002));
        assert_eq!(a, ("app-dock-50001".to_string(), "/jails/dock-50001".to_string()));
        assert!(a.0 != b.0 && a.1 != b.1);
        assert_eq!(at(1, LOGIN_USER, 50003), ("app-login".to_string(), "/jails/login".to_string()));
        for (name, path) in [a, b, at(1, LOGIN_USER, 50003)] {
            let (_, found) = of(&all, &name).unwrap();
            assert_eq!(found, path, "a name leads back to its own root");
        }
        for other in ["app-other", "app-dock-", "app-dock-x1", "app-dockx-50001", "50001", "", "atrium-arcad"] {
            assert!(of(&all, other).is_none(), "{other}");
        }
    }

    #[test]
    fn a_file_gets_a_file_to_be_mounted_over_and_a_folder_nothing() {
        let d = std::env::temp_dir().join(format!("portcullisd-points-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("folder")).unwrap();
        std::fs::write(d.join("file"), "x").unwrap();
        let root = d.join("root");
        let mount = |source: &str, dest: &str| MountSpec {
            noexec: false, source: d.join(source).to_string_lossy().into_owned(), dest: dest.into(),
            kind: MountKind::RoNullfs, size_mb: None, owner: None,
        };
        let root = root.to_str().unwrap();
        for _ in 0..2 {
            make_file_mount_points(root, &[mount("file", "var/run/registry"), mount("folder", "lib")]).unwrap();
        }
        assert_eq!(std::fs::read(Path::new(root).join("var/run/registry")).unwrap(), b"");
        assert!(!Path::new(root).join("lib").exists(), "jaild makes the folders");
        assert!(make_file_mount_points(root, &[mount("file", "../out")]).is_err());
        assert!(!d.join("out").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
