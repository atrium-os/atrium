//! Per-backend plugin trait + V0 implementations:
//!
//!   tessera (default): mkdir + chown on Tessera mount
//!   plain:             mkdir + chown on whatever's mounted
//!   tmpfs:             sentinel host-path; jaild does the mount
//!
//! zfs is V1 (separate commit; shells out to `zfs(8)`).
//!
//! Spec: `docs/spec/atrium-volumes.md` §6.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use log::debug;

use crate::ffi;
use crate::policy::{BackendConfig, BackendKind};
use crate::protocol::{valid_volume_token, VolumeSpec};

pub trait BackendPlugin: Send + Sync {
    fn kind(&self) -> &'static str;

    /// What this backend supports. Used by validator and by
    /// `Response::Backends`.
    fn features(&self) -> &'static [&'static str];

    /// Provision a persistent volume. Idempotent: a re-call for
    /// an existing volume returns the existing host path.
    /// Returns the host path the caller (atrium-volumes' server)
    /// can record in state and pass back as a mount source.
    fn provision(
        &self,
        backend: &BackendConfig,
        jail_name: &str,
        spec: &VolumeSpec,
    ) -> io::Result<String>;

    /// Destroy. The supplied `host_path` was returned by
    /// provision earlier (atrium-volumes verifies this against
    /// its state file before calling). Should refuse if path
    /// is somewhere unexpected.
    fn destroy(
        &self,
        backend: &BackendConfig,
        host_path: &str,
    ) -> io::Result<()>;
}

// =====================================================================
// Tessera plugin (default).
//
// Tessera-the-FS handles CAS dedup transparently at the chunk
// layer; atrium-volumes does not touch any of that. From this
// daemon's perspective, the operations are mkdir + chown + chmod.
// =====================================================================

pub struct TesseraPlugin;

impl BackendPlugin for TesseraPlugin {
    fn kind(&self) -> &'static str { "tessera" }

    fn features(&self) -> &'static [&'static str] {
        &["dedup", "snapshot"]
    }

    fn provision(
        &self,
        backend: &BackendConfig,
        jail_name: &str,
        spec: &VolumeSpec,
    ) -> io::Result<String> {
        let path = compose_host_path(backend, jail_name, &spec.name)?;
        ensure_dir(&path, spec.mode)?;
        ffi::chown(Path::new(&path), spec.owner_uid, spec.owner_gid)?;
        // Enforce size_max as a Tessera per-directory quota (the volume root
        // becomes a quota domain; everything under it counts against it).
        // Best-effort + loud: if the backend root isn't actually a Tessera
        // mount (or the kmod predates the ioctl) we get ENOTTY and log a
        // warning rather than fail the provision — the dir is still usable,
        // just unbounded. Idempotent: re-provisioning re-sets the limit.
        //
        // The dedup policy rides on the same record, so a volume that asks
        // for one needs a domain even when it has no size_max — a limit of 0
        // means unlimited, which is exactly "a domain of my own, no cap".
        // Spec-declared policy wins over the backend-wide default.
        let policy = resolve_dedup_policy(spec, backend);
        let limit = spec.size_max.or(policy.map(|_| 0));
        if let Some(limit) = limit {
            match ffi::tessera_set_quota(Path::new(&path), limit) {
                Ok(()) => debug!("tessera: quota {} bytes on {}", limit, path),
                Err(e) => log::warn!(
                    "tessera: size_max={} not enforced on {} ({}) — \
                     volume is unbounded", limit, path, e),
            }
        }
        // Same best-effort-and-loud contract as the quota: a volume that
        // silently stayed `global` when the operator asked for `deferred` is
        // a security control that isn't there, so it must show up in the log.
        if let Some(policy) = policy {
            match ffi::tessera_set_dedup_policy(
                Path::new(&path), policy.as_ioctl_arg())
            {
                Ok(()) => debug!("tessera: dedup_policy={:?} on {}", policy, path),
                Err(e) => log::warn!(
                    "tessera: dedup_policy={:?} NOT applied to {} ({}) — \
                     the volume dedups against the rest of the filesystem",
                    policy, path, e),
            }
        }
        debug!("tessera: provisioned {} (mode={:#o} {}:{})",
            path, spec.mode, spec.owner_uid, spec.owner_gid);
        Ok(path)
    }

    fn destroy(&self, _backend: &BackendConfig, host_path: &str) -> io::Result<()> {
        // Release the quota/dedup domain BEFORE removing the tree. Afterwards
        // there is no directory left to name it, and the record is stranded
        // pointing at a freed inode — the table is capped, so enough
        // provision/destroy cycles exhaust it and every later volume silently
        // loses both its quota and its dedup policy.
        //
        // Best-effort for the same reasons the provision side is: a volume on
        // a non-Tessera backend, or one that never got a domain, must still be
        // destroyable. ENOTTY and EINVAL are the expected "nothing to release"
        // answers and are not worth a warning; anything else means a domain is
        // being leaked and has to be visible.
        match ffi::tessera_detach_quota_domain(Path::new(host_path)) {
            Ok(()) => debug!("tessera: released quota domain on {}", host_path),
            Err(e) => {
                let expected = matches!(e.raw_os_error(),
                    Some(libc::ENOTTY) | Some(libc::EINVAL));
                if !expected {
                    log::warn!(
                        "tessera: quota domain on {} NOT released ({}) — \
                         the record is leaked", host_path, e);
                }
            }
        }
        rm_rf_safe(host_path)
    }
}

// =====================================================================
// Plain plugin.
//
// Universal compatibility — works on any POSIX-mounted directory.
// No features (no quota, no snapshot). Same code as tessera at
// V0; the difference is what `features()` reports.
// =====================================================================

pub struct PlainPlugin;

impl BackendPlugin for PlainPlugin {
    fn kind(&self) -> &'static str { "plain" }

    fn features(&self) -> &'static [&'static str] { &[] }

    fn provision(
        &self,
        backend: &BackendConfig,
        jail_name: &str,
        spec: &VolumeSpec,
    ) -> io::Result<String> {
        let path = compose_host_path(backend, jail_name, &spec.name)?;
        ensure_dir(&path, spec.mode)?;
        ffi::chown(Path::new(&path), spec.owner_uid, spec.owner_gid)?;
        debug!("plain: provisioned {}", path);
        Ok(path)
    }

    fn destroy(&self, _backend: &BackendConfig, host_path: &str) -> io::Result<()> {
        rm_rf_safe(host_path)
    }
}

// =====================================================================
// Tmpfs plugin.
//
// Doesn't actually allocate — tmpfs volumes are mounted by jaild
// at jail-create time. The "host path" is a sentinel string
// jaild's mount path interprets specially.
//
// Kept as a plugin for symmetry; could be collapsed into a
// short-circuit in the dispatcher later.
// =====================================================================

pub struct TmpfsPlugin;

impl BackendPlugin for TmpfsPlugin {
    fn kind(&self) -> &'static str { "tmpfs" }

    fn features(&self) -> &'static [&'static str] { &[] }

    fn provision(
        &self,
        _backend: &BackendConfig,
        jail_name: &str,
        spec: &VolumeSpec,
    ) -> io::Result<String> {
        Ok(format!("tmpfs::{jail_name}/{}", spec.name))
    }

    fn destroy(&self, _backend: &BackendConfig, _host_path: &str) -> io::Result<()> {
        // No allocation to release.
        Ok(())
    }
}

// =====================================================================
// Helpers.
// =====================================================================

pub fn compose_host_path(
    backend: &BackendConfig,
    jail_name: &str,
    volume_name: &str,
) -> io::Result<String> {
    let root = backend.root.as_ref().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput,
            format!("backend {:?} ({:?}) has no root configured",
                backend.name, backend.kind))
    })?;
    /* Defence in depth: refuse empty, dot, or traversal jail/volume names. */
    if !valid_volume_token(jail_name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("jail name {jail_name:?} is invalid")));
    }
    if !valid_volume_token(volume_name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("volume name {volume_name:?} is invalid")));
    }
    let mut p = PathBuf::from(root);
    p.push("jails");
    p.push(jail_name);
    p.push(volume_name);
    Ok(p.to_string_lossy().into_owned())
}

/// Which dedup policy this volume gets: the one its own spec names, else the
/// backend-wide default, else none (inherit the parent tree's domain). The
/// per-volume answer wins because a manifest describes one app's data, while
/// the backend default describes a whole tree — an app asking for `deferred`
/// on a `global` backend must not be quietly downgraded.
fn resolve_dedup_policy(
    spec: &VolumeSpec,
    backend: &BackendConfig,
) -> Option<crate::protocol::DedupPolicy> {
    spec.dedup_policy.or(backend.dedup_policy)
}

fn ensure_dir(path: &str, mode: u32) -> io::Result<()> {
    /* Idempotent mkdir -p with the requested mode. If the
     * directory already exists, we ensure perms still match. */
    let pp = Path::new(path);
    if !pp.exists() {
        fs::create_dir_all(pp)?;
    }
    let perms = fs::Permissions::from_mode(mode);
    fs::set_permissions(pp, perms)?;
    Ok(())
}

fn is_safe_managed_volume_path(host_path: &str) -> bool {
    let bytes = host_path.as_bytes();
    if bytes.is_empty() || bytes[0] != b'/' {
        return false;
    }
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    // Check every segment is NUL-free, non-traversal, and extract the final 3 segments.
    let mut segs: [&str; 3] = ["", "", ""];
    let mut count = 0usize;
    let mut seg_start = 1usize;
    let mut i = 1usize;
    while i <= end {
        if i == end || bytes[i] == b'/' {
            let seg = match host_path.get(seg_start..i) {
                Some(s) => s,
                None => return false,
            };
            if seg == "." || seg == ".." {
                return false;
            }
            if !seg.is_empty() {
                segs[0] = segs[1];
                segs[1] = segs[2];
                segs[2] = seg;
                count += 1;
            }
            seg_start = i + 1;
        } else if bytes[i] == b'\0' {
            return false;
        }
        i += 1;
    }
    // Check any trailing slashes beyond `end` are also NUL-free (already guaranteed not NUL since == b'/').
    // Must end in .../jails/<jail_name>/<volume_name> where both are valid tokens.
    count >= 3 && segs[0] == "jails" && valid_volume_token(segs[1]) && valid_volume_token(segs[2])
}

fn rm_rf_safe(host_path: &str) -> io::Result<()> {
    /* Refuse paths outside our managed .../jails/<jail>/<vol> area as a final
     * defence — caller should already have validated against state, but this
     * catches programmer errors and dot/empty-segment paths. */
    if !is_safe_managed_volume_path(host_path) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("refusing rm-rf on suspicious path {host_path:?}")));
    }
    let pp = Path::new(host_path);
    if pp.exists() {
        fs::remove_dir_all(pp)?;
    }
    Ok(())
}

/// Construct the right plugin for a backend kind.
pub fn plugin_for(kind: BackendKind) -> Option<Box<dyn BackendPlugin>> {
    match kind {
        BackendKind::Tessera => Some(Box::new(TesseraPlugin)),
        BackendKind::Plain   => Some(Box::new(PlainPlugin)),
        BackendKind::Tmpfs   => Some(Box::new(TmpfsPlugin)),
        BackendKind::Zfs     => None,   // V1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn spec_data() -> VolumeSpec {
        /* chown to our own uid/gid; non-root callers can't chown
         * to anything else. In the VM smoke (running as root)
         * any uid works. */
        let uid = unsafe_getuid();
        let gid = unsafe_getgid();
        VolumeSpec {
            name:      "data".into(),
            kind:      crate::protocol::VolumeKind::Persistent,
            backend:   None,
            mount_at:  "/var/db/mysql".into(),
            mode:      0o700,
            owner_uid: uid,
            owner_gid: gid,
            size_max:  None,
            dedup_policy: None,
        }
    }

    fn unsafe_getuid() -> u32 {
        #[allow(unsafe_code)]
        // SAFETY: `getuid()` has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }
    fn unsafe_getgid() -> u32 {
        #[allow(unsafe_code)]
        // SAFETY: `getgid()` has no preconditions and cannot fail.
        unsafe { libc::getgid() }
    }

    #[test]
    fn plain_provision_round_trip() {
        let dir = tempdir().unwrap();
        let backend = BackendConfig {
            name: "default".into(),
            kind: BackendKind::Plain,
            root: Some(dir.path().to_string_lossy().into_owned()),
            default: true,
            dedup_policy: None,
        };
        let p = PlainPlugin;
        let host_path = p.provision(&backend, "mysqld", &spec_data())
            .unwrap_or_else(|e| panic!("provision: {e}"));
        let host = std::path::Path::new(&host_path);
        assert!(host.exists());
        assert!(host.is_dir());
        let meta = std::fs::metadata(host).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn plain_destroy_round_trip() {
        let dir = tempdir().unwrap();
        let backend = BackendConfig {
            name: "default".into(),
            kind: BackendKind::Plain,
            root: Some(dir.path().to_string_lossy().into_owned()),
            default: true,
            dedup_policy: None,
        };
        let p = PlainPlugin;
        let host_path = p.provision(&backend, "mysqld", &spec_data()).unwrap();
        assert!(std::path::Path::new(&host_path).exists());
        p.destroy(&backend, &host_path).unwrap();
        assert!(!std::path::Path::new(&host_path).exists());
    }

    #[test]
    fn destroy_refuses_paths_outside_managed_area() {
        let p = PlainPlugin;
        let backend = BackendConfig {
            name: "x".into(),
            kind: BackendKind::Plain,
            root: Some("/tmp".into()),
            default: true,
            dedup_policy: None,
        };
        let err = p.destroy(&backend, "/etc/passwd").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn tmpfs_returns_sentinel() {
        let backend = BackendConfig {
            name: "tmpfs".into(),
            kind: BackendKind::Tmpfs,
            root: None,
            default: false,
            dedup_policy: None,
        };
        let p = TmpfsPlugin;
        let path = p.provision(&backend, "mysqld", &spec_data()).unwrap();
        assert!(path.starts_with("tmpfs::"));
    }

    #[test]
    fn compose_path_rejects_traversal() {
        let backend = BackendConfig {
            name: "x".into(),
            kind: BackendKind::Plain,
            root: Some("/var/lib".into()),
            default: true,
            dedup_policy: None,
        };
        assert!(compose_host_path(&backend, "../escape", "data").is_err());
        assert!(compose_host_path(&backend, "ok",         "../bad").is_err());
        assert!(compose_host_path(&backend, "ok/inner",   "data").is_err());
    }

    #[test]
    fn provision_idempotent() {
        let dir = tempdir().unwrap();
        let backend = BackendConfig {
            name: "default".into(),
            kind: BackendKind::Plain,
            root: Some(dir.path().to_string_lossy().into_owned()),
            default: true,
            dedup_policy: None,
        };
        let p = PlainPlugin;
        let h1 = p.provision(&backend, "mysqld", &spec_data()).unwrap();
        let h2 = p.provision(&backend, "mysqld", &spec_data()).unwrap();
        assert_eq!(h1, h2);
    }

    #[test]
    fn dedup_policy_precedence() {
        use crate::protocol::DedupPolicy;
        let mut backend = BackendConfig {
            name: "overlays".into(),
            kind: BackendKind::Tessera,
            root: Some("/var/lib/atrium".into()),
            default: false,
            dedup_policy: None,
        };
        let mut spec = spec_data();

        // Nothing set anywhere: leave the volume in its inherited domain.
        assert_eq!(resolve_dedup_policy(&spec, &backend), None);

        // Backend-wide default applies when the spec is silent.
        backend.dedup_policy = Some(DedupPolicy::Deferred);
        assert_eq!(resolve_dedup_policy(&spec, &backend),
                   Some(DedupPolicy::Deferred));

        // The spec overrides the backend, including downward.
        spec.dedup_policy = Some(DedupPolicy::Global);
        assert_eq!(resolve_dedup_policy(&spec, &backend),
                   Some(DedupPolicy::Global));
    }

    #[test]
    fn plugin_dispatch() {
        assert_eq!(plugin_for(BackendKind::Tessera).unwrap().kind(), "tessera");
        assert_eq!(plugin_for(BackendKind::Plain).unwrap().kind(),   "plain");
        assert_eq!(plugin_for(BackendKind::Tmpfs).unwrap().kind(),   "tmpfs");
        assert!(plugin_for(BackendKind::Zfs).is_none());
    }

    #[test]
    fn compose_and_destroy_reject_empty_and_dot_segments() {
        let dir = tempdir().unwrap();
        let jails_dir = dir.path().join("jails");
        let sentinel_dir = jails_dir.join("real-jail").join("data");
        fs::create_dir_all(&sentinel_dir).unwrap();
        let backend = BackendConfig {
            name: "x".into(),
            kind: BackendKind::Plain,
            root: Some(dir.path().to_string_lossy().into_owned()),
            default: true,
            dedup_policy: None,
        };
        assert!(compose_host_path(&backend, "", "data").is_err());
        assert!(compose_host_path(&backend, "ok", "").is_err());
        assert!(compose_host_path(&backend, ".", "data").is_err());
        assert!(compose_host_path(&backend, "ok", ".").is_err());

        let p = PlainPlugin;
        let slash_jails = format!("{}/", jails_dir.display());
        let dot_jails = format!("{}/.", jails_dir.display());
        let dotdot_jails = format!("{}/real-jail/data/..", jails_dir.display());
        assert!(p.destroy(&backend, &slash_jails).is_err());
        assert!(p.destroy(&backend, &dot_jails).is_err());
        assert!(p.destroy(&backend, &dotdot_jails).is_err());
        assert!(sentinel_dir.exists(), "existing jail volume must remain intact");
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(14)]
    fn prove_safe_managed_volume_path_containment() {
        assert!(is_safe_managed_volume_path("/jails/a/d"));
        assert!(!is_safe_managed_volume_path("/jails/"));
        assert!(!is_safe_managed_volume_path("/jails/."));
        assert!(!is_safe_managed_volume_path("/jails/a/."));
        assert!(!is_safe_managed_volume_path("/jails/a/.."));
        assert!(!is_safe_managed_volume_path("/etc/passwd"));
        assert!(!is_safe_managed_volume_path("jails/a/d"));

        let pick: u8 = kani::any();
        let jail_ok = pick & 1 == 0;
        let vol_ok = pick & 2 == 0;
        let jail = if jail_ok { "a" } else { "." };
        let vol = if vol_ok { "d" } else { "a/b" };
        assert_eq!(valid_volume_token(jail) && valid_volume_token(vol), jail_ok && vol_ok);
    }
}
