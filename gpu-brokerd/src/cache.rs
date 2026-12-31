//! Per-boot CSPRNG HMAC-SHA256 attestation key (`memfd` sealed read-only,
//! 40 bytes: `key[32] || key_gen_le[8]`) and per-persona leaf shader cache
//! directory handoff (`0700` root, `02770` leaf, `O_NOFOLLOW | O_DIRECTORY`,
//! spec §2.4 & §5.2.3).

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use atrium_gpu_native_proto::hmac_sha256;
use sha2::{Digest, Sha256};

use crate::proto::{TargetBudget, MAX_TARGET_FRAME_US};

/// Exact sealed attestation memfd payload for `org.atrium.shader-compile`:
/// `key[32] || key_gen_le[8]`.
pub const ATTESTATION_KEY_GEN_BYTES: usize = 40;
/// Exact sealed attestation + budget memfd payload for `org.atrium.aqueduct.gpu-native`:
/// `key[32] || key_gen_le[8] || target_frame_us_le[4] || quality_bias[1] || thermal_tier[1] || reserved[2]`.
pub const ATTESTATION_KEY_GEN_BUDGET_BYTES: usize = 48;

/// Per-boot in-memory HMAC attestation key (`key[32] || key_gen_le[8]`).
/// Never persisted to disk (Q2 approved); each worker receives its own fresh
/// sealed read-only `memfd` so concurrent workers never race on a shared
/// kernel `f_offset` (H2).
pub struct AttestationKey {
    payload: [u8; ATTESTATION_KEY_GEN_BYTES],
    key_gen: u64,
}

impl Drop for AttestationKey {
    fn drop(&mut self) {
        for b in &mut self.payload {
            // SAFETY: volatile zeroization of owned byte array prevents dead-store elision.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

impl AttestationKey {
    /// Generate a fresh CSPRNG 32-byte key and monotonic `key_gen` (`>= 1`),
    /// verifying that sealed `memfd` creation succeeds before returning.
    pub fn generate(key_gen: u64) -> io::Result<Self> {
        let key_gen = key_gen.max(1);
        let mut payload = [0u8; ATTESTATION_KEY_GEN_BYTES];
        fill_csprng(&mut payload[..32])?;
        payload[32..40].copy_from_slice(&key_gen.to_le_bytes());

        // Fail closed at startup if the kernel refuses sealed memfds.
        let _probe = create_sealed_memfd(b"atrium-gpu-hmac\0", &payload)?;
        Ok(Self { payload, key_gen })
    }

    pub fn key_gen(&self) -> u64 {
        self.key_gen
    }

    /// Derive an isolated per-(owner_uid, app_scope) 32-byte attestation subkey
    /// via RFC 2104 HMAC-SHA256 over the boot key so a compromised compile jail
    /// for one app/persona can never forge signed ISA for another app's executor.
    pub fn derive_app_key(&self, owner_uid: u32, app_scope: &str) -> [u8; 32] {
        let scope = canonical_app_scope(app_scope);
        let mut msg = Vec::with_capacity(32 + scope.len());
        msg.extend_from_slice(b"atrium-shader-attest-v2\0");
        msg.extend_from_slice(&owner_uid.to_le_bytes());
        msg.push(0u8);
        msg.extend_from_slice(scope.as_bytes());
        hmac_sha256(&self.payload[..32], &msg)
    }

    /// Mint a fresh sealed read-only 40-byte `memfd` positioned at offset 0
    /// exclusively for one worker launch (independent open file description).
    pub fn dup_for_worker(&self) -> io::Result<OwnedFd> {
        create_sealed_memfd(b"atrium-gpu-hmac\0", &self.payload)
    }

    /// Mint a fresh sealed read-only 40-byte `memfd` carrying the per-app derived
    /// HMAC subkey `(app_key[32] || key_gen_le[8])` for `org.atrium.shader-compile`.
    pub fn dup_for_app_compiler(&self, owner_uid: u32, app_scope: &str) -> io::Result<OwnedFd> {
        let mut buf = [0u8; ATTESTATION_KEY_GEN_BYTES];
        let mut sub = self.derive_app_key(owner_uid, app_scope);
        buf[..32].copy_from_slice(&sub);
        buf[32..40].copy_from_slice(&self.key_gen.to_le_bytes());
        let res = create_sealed_memfd(b"atrium-gpu-hmac\0", &buf);
        zeroize_bytes(&mut sub);
        zeroize_bytes(&mut buf);
        res
    }

    /// Mint a fresh sealed read-only 48-byte `memfd` positioned at offset 0
    /// for `org.atrium.aqueduct.gpu-native`, carrying `(key[32] || key_gen_le[8] || TargetBudget[8])`.
    /// Fails closed on out-of-range `TargetBudget` fields.
    pub fn dup_for_native_worker(&self, budget: TargetBudget) -> io::Result<OwnedFd> {
        self.seal_native_worker_payload(&self.payload[..32], budget)
    }

    /// Mint a fresh sealed read-only 48-byte `memfd` carrying the per-app derived
    /// HMAC subkey `(app_key[32] || key_gen_le[8] || TargetBudget[8])` for
    /// `org.atrium.aqueduct.gpu-native`.
    pub fn dup_for_app_native_worker(
        &self,
        owner_uid: u32,
        app_scope: &str,
        budget: TargetBudget,
    ) -> io::Result<OwnedFd> {
        let mut sub = self.derive_app_key(owner_uid, app_scope);
        let res = self.seal_native_worker_payload(&sub, budget);
        zeroize_bytes(&mut sub);
        res
    }

    fn seal_native_worker_payload(
        &self,
        key32: &[u8],
        budget: TargetBudget,
    ) -> io::Result<OwnedFd> {
        if budget.target_frame_us > MAX_TARGET_FRAME_US
            || budget.quality_bias > 3
            || budget.thermal_headroom_tier > 3
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid TargetBudget fields for sealed native worker memfd",
            ));
        }
        let mut buf = [0u8; ATTESTATION_KEY_GEN_BUDGET_BYTES];
        buf[..32].copy_from_slice(key32);
        buf[32..40].copy_from_slice(&self.key_gen.to_le_bytes());
        buf[40..44].copy_from_slice(&budget.target_frame_us.to_le_bytes());
        buf[44] = budget.quality_bias;
        buf[45] = budget.thermal_headroom_tier;
        buf[46] = 0;
        buf[47] = 0;
        let res = create_sealed_memfd(b"atrium-gpu-hmac\0", &buf);
        zeroize_bytes(&mut buf);
        res
    }
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf {
        // SAFETY: volatile zeroization of owned stack key buffer prevents dead-store elision.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

fn fill_csprng(out: &mut [u8]) -> io::Result<()> {
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(out)
}

fn create_sealed_memfd(name_nul: &[u8], data: &[u8]) -> io::Result<OwnedFd> {
    #[cfg(target_os = "freebsd")]
    let raw_fd = {
        // SAFETY: `name_nul` is NUL-terminated; `MFD_CLOEXEC | MFD_ALLOW_SEALING`
        // creates an anonymous in-memory file ready for sealing.
        unsafe {
            libc::memfd_create(
                name_nul.as_ptr().cast(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        }
    };
    #[cfg(target_os = "linux")]
    let raw_fd = {
        // SAFETY: `name_nul` is NUL-terminated; `MFD_CLOEXEC | MFD_ALLOW_SEALING`
        // creates an anonymous in-memory file ready for sealing.
        unsafe {
            libc::memfd_create(
                name_nul.as_ptr().cast(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        }
    };
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    let raw_fd: i32 = {
        let _ = (name_nul, data);
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sealed memfd unsupported on this OS",
        ));
    };

    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` was just returned by `memfd_create`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut written = 0usize;
    while written < data.len() {
        // SAFETY: valid slice pointer within `data` and open `fd`.
        let n = unsafe {
            libc::write(
                fd.as_raw_fd(),
                data[written..].as_ptr().cast(),
                data.len() - written,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        written += n as usize;
    }

    // SAFETY: rewind to byte 0 before sealing.
    if unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) } < 0 {
        return Err(io::Error::last_os_error());
    }

    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    // SAFETY: `fd` is a valid sealable memfd; fail closed if kernel rejects sealing.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(fd)
}

/// Strip per-launch `--<tag>` instance suffixes while preserving app identity
/// and persona isolation across all Portcullis naming formats (`__p_<persona>`,
/// `__p-<persona>`, and `--p-<persona>`). Already-authoritative `persona\0app_id`
/// scopes from [`format_isolation_scope`] are preserved verbatim.
pub fn canonical_app_scope(jail_name: &str) -> &str {
    if jail_name.contains('\0') {
        return jail_name;
    }
    if let Some((base, rest)) = jail_name.split_once("--") {
        let first_tag = rest.split("--").next().unwrap_or(rest);
        if first_tag.starts_with("p-") && first_tag.len() > 2 {
            return &jail_name[..base.len() + 2 + first_tag.len()];
        }
        return base;
    }
    jail_name
}

/// Construct an authoritative per-(persona, app_id) isolation scope string
/// (`<persona>\0<app_id>`) from `portcullisd`'s `InstanceSnapshotEntry`.
pub fn format_isolation_scope(persona: &str, app_id: &str) -> String {
    format!("{persona}\0{app_id}")
}

/// Extract an explicit persona suffix from a jail name (`__p_<persona>`,
/// `__p-<persona>`, or `--p-<persona>`). Returns `None` when no explicit
/// persona suffix is present so callers fail closed rather than guessing
/// `"personal"` when authoritative `portcullisd` metadata is unavailable.
pub fn persona_from_jail_name(jail_name: &str) -> Option<&str> {
    let scope = canonical_app_scope(jail_name);
    for marker in ["__p_", "__p-", "--p-"] {
        if let Some((_, p)) = scope.rsplit_once(marker) {
            if !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Some(p);
            }
        }
    }
    None
}

/// Deterministic, non-reversible per-persona leaf cache directory name:
/// `hex(SHA-256(owner_uid_le || 0x00 || canonical_app_scope || 0x00 || target))` (spec §2.4).
pub fn persona_leaf_name(owner_uid: u32, app_scope: &str, target: &str) -> String {
    let scope = canonical_app_scope(app_scope);
    let mut h = Sha256::new();
    h.update(owner_uid.to_le_bytes());
    h.update([0u8]);
    h.update(scope.as_bytes());
    h.update([0u8]);
    h.update(target.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Open (creating if absent) the per-persona leaf shader cache directory under
/// `cache_root` (`0700` root, `02770` setgid leaf so executor uid `65015` with
/// supplementary gid `65014` can read/write only its own leaf dirfd; spec §2.4).
///
/// Fails closed on any symlink, non-directory, or permission-setting error.
pub fn open_persona_cache_dir(
    cache_root: &Path,
    owner_uid: u32,
    app_scope: &str,
    target: &str,
) -> io::Result<OwnedFd> {
    if app_scope.is_empty() || target.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "app_scope and target must be non-empty",
        ));
    }

    // Ensure root exists with mode 0700 and is not a symlink.
    if !cache_root.exists() {
        fs::create_dir_all(cache_root)?;
    }
    let root_meta = fs::symlink_metadata(cache_root)?;
    if !root_meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "shader cache root is not a real directory",
        ));
    }
    fs::set_permissions(cache_root, fs::Permissions::from_mode(0o700))?;

    let root_c = CString::new(cache_root.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in cache_root"))?;
    // SAFETY: NUL-terminated path; `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `root_fd` is newly opened and owned by this scope.
    let root_owned = unsafe { OwnedFd::from_raw_fd(root_fd) };

    let leaf = persona_leaf_name(owner_uid, app_scope, target);
    let leaf_c = CString::new(leaf.as_str())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in leaf"))?;

    // Create leaf via mkdirat (ignore EEXIST; fail on any other error).
    // SAFETY: `root_owned` is an open directory fd and `leaf_c` is a single hex component.
    if unsafe { libc::mkdirat(root_owned.as_raw_fd(), leaf_c.as_ptr(), 0o2770) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }

    // Open leaf strictly with O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC.
    // SAFETY: `root_owned` is an open directory fd and `leaf_c` is NUL-terminated.
    let leaf_fd = unsafe {
        libc::openat(
            root_owned.as_raw_fd(),
            leaf_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if leaf_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `leaf_fd` is newly opened and owned here.
    let leaf_owned = unsafe { OwnedFd::from_raw_fd(leaf_fd) };

    // Explicitly enforce mode 02770 (independent of process umask) via fchmod; fail closed.
    // SAFETY: `leaf_owned` is an open directory fd.
    if unsafe { libc::fchmod(leaf_owned.as_raw_fd(), 0o2770) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(leaf_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sealed_attestation_memfd_has_exact_40_bytes_and_refuses_writes() {
        let ak = AttestationKey::generate(7).expect("generate attestation key");
        assert_eq!(ak.key_gen(), 7);
        let dup1 = ak.dup_for_worker().expect("dup_for_worker 1");
        let dup2 = ak.dup_for_worker().expect("dup_for_worker 2");

        let mut f1 = File::from(dup1);
        let mut f2 = File::from(dup2);
        let mut buf1 = Vec::new();
        let mut buf2 = Vec::new();
        f1.read_to_end(&mut buf1).expect("read memfd 1");
        f2.read_to_end(&mut buf2).expect("read memfd 2");

        assert_eq!(buf1.len(), ATTESTATION_KEY_GEN_BYTES);
        assert_eq!(buf1, buf2, "independent memfds must deliver identical 40-byte key");
        assert_eq!(u64::from_le_bytes(buf1[32..40].try_into().unwrap()), 7);
        assert_ne!(&buf1[..32], &[0u8; 32]);

        let write_res = f1.write(&[1, 2, 3]);
        assert!(write_res.is_err(), "sealed memfd must reject writes");
    }

    #[test]
    fn sealed_native_worker_memfd_has_exact_48_bytes_validates_budget_and_refuses_writes() {
        let ak = AttestationKey::generate(42).expect("generate attestation key");
        let budget = TargetBudget {
            target_frame_us: 8_333,
            quality_bias: 2,
            thermal_headroom_tier: 1,
        };
        let fd40 = ak.dup_for_worker().expect("40B worker fd");
        let fd48 = ak
            .dup_for_native_worker(budget)
            .expect("48B native worker fd");

        let mut b40 = Vec::new();
        File::from(fd40).read_to_end(&mut b40).expect("read 40B");
        let mut f48 = File::from(fd48);
        let mut b48 = Vec::new();
        f48.read_to_end(&mut b48).expect("read 48B");

        assert_eq!(b48.len(), ATTESTATION_KEY_GEN_BUDGET_BYTES);
        assert_eq!(&b48[..40], &b40[..]);
        assert_eq!(u32::from_le_bytes(b48[40..44].try_into().unwrap()), 8_333);
        assert_eq!(b48[44], 2);
        assert_eq!(b48[45], 1);
        assert_eq!(&b48[46..48], &[0, 0]);
        assert!(
            f48.write(&[0]).is_err(),
            "48-byte sealed memfd must reject writes"
        );

        // Out-of-range fields fail closed.
        for bad in [
            TargetBudget {
                target_frame_us: MAX_TARGET_FRAME_US + 1,
                quality_bias: 1,
                thermal_headroom_tier: 0,
            },
            TargetBudget {
                target_frame_us: 0,
                quality_bias: 4,
                thermal_headroom_tier: 0,
            },
            TargetBudget {
                target_frame_us: 0,
                quality_bias: 1,
                thermal_headroom_tier: 4,
            },
        ] {
            assert!(
                ak.dup_for_native_worker(bad).is_err(),
                "invalid budget {bad:?} must fail closed"
            );
        }
    }

    #[test]
    fn canonical_scope_strips_instance_tag_but_preserves_persona() {
        assert_eq!(
            persona_leaf_name(1001, "app-org-atrium-ludus--run1", "gfx1036"),
            persona_leaf_name(1001, "app-org-atrium-ludus--run2", "gfx1036"),
        );
        assert_ne!(
            persona_leaf_name(1001, "app-org-atrium-ludus__p-work--run1", "gfx1036"),
            persona_leaf_name(1001, "app-org-atrium-ludus__p-home--run1", "gfx1036"),
        );
        // Real Portcullis formats: `<base>__p_<persona>` and `app-<id>--p-<persona>`.
        assert_eq!(
            canonical_app_scope("app_org_atrium_ludus__p_work--run2"),
            "app_org_atrium_ludus__p_work"
        );
        assert_eq!(
            canonical_app_scope("app-org-atrium-ludus--p-work--run2"),
            "app-org-atrium-ludus--p-work"
        );
        assert_eq!(
            persona_from_jail_name("app_org_atrium_ludus__p_work--run2"),
            Some("work")
        );
        assert_eq!(
            persona_from_jail_name("app-org-atrium-ludus--p-work--run2"),
            Some("work")
        );
        assert_eq!(persona_from_jail_name("app-org-atrium-ludus--run1"), None);
        assert_ne!(
            persona_leaf_name(1001, "app-org-atrium-ludus--p-work", "gfx1036"),
            persona_leaf_name(1001, "app-org-atrium-ludus", "gfx1036"),
        );
        // Authoritative persona\0app_id isolation scopes never collide across personas.
        let s_personal = format_isolation_scope("personal", "org.atrium.ludus");
        let s_work = format_isolation_scope("work", "org.atrium.ludus");
        assert_ne!(
            persona_leaf_name(1001, &s_personal, "gfx1036"),
            persona_leaf_name(1001, &s_work, "gfx1036"),
        );
        let ak = AttestationKey::generate(5).expect("key");
        assert_ne!(
            ak.derive_app_key(1001, &s_personal),
            ak.derive_app_key(1001, &s_work),
        );
        assert_ne!(
            ak.derive_app_key(1001, "app-org-atrium-ludus--p-work"),
            ak.derive_app_key(1001, "app-org-atrium-ludus"),
        );
    }

    #[test]
    fn persona_cache_dir_isolates_personas_and_refuses_symlinks() {
        let base = std::env::temp_dir().join(format!("gpu-brokerd-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("shaders");

        let leaf_a = persona_leaf_name(1001, "org.example.game", "gfx1201");
        let leaf_b = persona_leaf_name(1002, "org.example.game", "gfx1201");
        assert_ne!(leaf_a, leaf_b);
        assert_eq!(leaf_a.len(), 64);

        let dir_fd = open_persona_cache_dir(&root, 1001, "org.example.game", "gfx1201")
            .expect("open persona leaf");
        assert!(dir_fd.as_raw_fd() >= 0);

        let root_mode = fs::metadata(&root).expect("root meta").permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700);
        let leaf_mode = fs::metadata(root.join(&leaf_a))
            .expect("leaf meta")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(leaf_mode & 0o770, 0o770);

        // Symlink planted at leaf_b must fail closed with ELOOP/ENOTDIR.
        let target_dir = base.join("evil");
        fs::create_dir_all(&target_dir).expect("mkdir evil");
        std::os::unix::fs::symlink(&target_dir, root.join(&leaf_b)).expect("symlink");
        assert!(open_persona_cache_dir(&root, 1002, "org.example.game", "gfx1201").is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn per_app_derived_attestation_keys_isolate_apps_and_match_compiler_executor() {
        let ak = AttestationKey::generate(9).expect("generate boot key");
        let budget = TargetBudget {
            target_frame_us: 16_667,
            quality_bias: 1,
            thermal_headroom_tier: 0,
        };
        let mut comp_a = File::from(
            ak.dup_for_app_compiler(1001, "app-org-example-a--run1")
                .expect("compiler A"),
        );
        let mut exec_a = File::from(
            ak.dup_for_app_native_worker(1001, "app-org-example-a--run2", budget)
                .expect("executor A"),
        );
        let mut comp_b = File::from(
            ak.dup_for_app_compiler(1001, "app-org-example-b--run1")
                .expect("compiler B"),
        );
        let mut comp_other_uid = File::from(
            ak.dup_for_app_compiler(1002, "app-org-example-a--run1")
                .expect("compiler other uid"),
        );
        let mut raw_boot = File::from(ak.dup_for_worker().expect("boot"));

        let mut ka = Vec::new();
        let mut ea = Vec::new();
        let mut kb = Vec::new();
        let mut ku = Vec::new();
        let mut kr = Vec::new();
        comp_a.read_to_end(&mut ka).unwrap();
        exec_a.read_to_end(&mut ea).unwrap();
        comp_b.read_to_end(&mut kb).unwrap();
        comp_other_uid.read_to_end(&mut ku).unwrap();
        raw_boot.read_to_end(&mut kr).unwrap();

        assert_eq!(ka.len(), ATTESTATION_KEY_GEN_BYTES);
        assert_eq!(ea.len(), ATTESTATION_KEY_GEN_BUDGET_BYTES);
        assert_eq!(&ka[..40], &ea[..40], "same canonical app scope shares subkey+gen");
        assert_ne!(&ka[..32], &kb[..32], "distinct apps must not share signing key");
        assert_ne!(&ka[..32], &ku[..32], "distinct owners must not share signing key");
        assert_ne!(&ka[..32], &kr[..32], "derived subkey must never equal raw boot key");
    }

    #[test]
    fn derive_app_key_known_answer_vector_and_rfc4231() {
        // RFC 4231 Test Case 1 via shared atrium_gpu_native_proto::hmac_sha256.
        assert_eq!(
            hmac_sha256(&[0x0bu8; 20], b"Hi There"),
            [
                0xb0, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53, 0x5c, 0xa8, 0xaf, 0xce, 0xaf, 0x0b,
                0xf1, 0x2b, 0x88, 0x1d, 0xc2, 0x00, 0xc9, 0x83, 0x3d, 0xa7, 0x26, 0xe9, 0x37, 0x6c,
                0x2e, 0x32, 0xcf, 0xf7,
            ]
        );
        // RFC 4231 Test Case 2.
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
            [
                0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
                0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
                0x64, 0xec, 0x38, 0x43,
            ]
        );

        // Independent KAT for AttestationKey::derive_app_key(1001, "personal\0org.atrium.ludus")
        // under boot key 0x01..=0x20 (verified against Python hmac.new(..., hashlib.sha256)).
        let mut payload = [0u8; ATTESTATION_KEY_GEN_BYTES];
        for i in 0..32 {
            payload[i] = (i as u8) + 1;
        }
        payload[32..40].copy_from_slice(&1u64.to_le_bytes());
        let ak = AttestationKey { payload, key_gen: 1 };
        let scope = format_isolation_scope("personal", "org.atrium.ludus");
        let derived = ak.derive_app_key(1001, &scope);
        assert_eq!(
            derived,
            [
                0x4f, 0x69, 0x69, 0x2f, 0xbc, 0x9a, 0xee, 0xa7, 0x60, 0xdb, 0x36, 0x94, 0x66, 0x93,
                0xd5, 0x29, 0x65, 0xfa, 0x3d, 0xba, 0xa1, 0x37, 0xbb, 0x34, 0x20, 0xa9, 0xa4, 0x1e,
                0x82, 0x50, 0x01, 0x4a,
            ]
        );
    }
}
