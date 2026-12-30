//! Crash-safe 6-stage installer executor, config renderers, and `SystemOps`
//! abstraction (`docs/spec/conditor.md` §§4.2, 4.3, 5.2–5.5).
//!
//! All privileged subprocess invocations go strictly through `Command::new(abs_path).arg(...)`
//! with allowlist-validated tokens — zero `/bin/sh` or `sh -c`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use atrium_tpm::boot::parse_root_toml_boot_keys;
use atrium_tpm::crypto::{fill_random, verifying_key_to_point};
#[cfg(target_os = "freebsd")]
use atrium_tpm::fde::{FDE_HDR_TPM_PINNED, FDE_POLICY_REF};
use atrium_tpm::fde::{
    derive_fde_subkeys, derive_volume_key, encode_recovery_key, seal_passphrase_or_recovery_slot,
    FdeHeader, FdeHwm, FdeVolumeEntry, FDE_ARGON2_MEM_KIB, FDE_ARGON2_TIME,
    FDE_HDR_HAS_NV_HWM, FDE_HDR_ROOT_REQUIRED, FDE_HDR_VERSION, FDE_HWM_VERSION,
    FDE_NV_HWM_INDEX, FDE_ROLE_DATA, FDE_ROLE_ROOT, FDE_ROLE_ROOT_A,
    FDE_SLOT_PASSPHRASE, FDE_SLOT_RECOVERY, FDE_SUITE_XCHACHA20_POLY,
};
#[cfg(test)]
use atrium_tpm::fde::FDE_SUITE_XAES_256_GCM;
use conditor_proto::{
    validate_dev_node, validate_gpt_label, validate_part_dev_node, validate_payload_path,
    BootLayout, DiskIdentity, ErrorCode, FdeMode, HardwareReport, InstallPlan, InstallProgress,
    InstallStage, InstallState, MatchedGpuDriver, PartitionStrategy, PartitionTableKind,
    PlanValidation, PlannedPartitionRole, ProtoError, TpmTier, DEFAULT_PAYLOAD_DIR,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::disks::DiskProbe;
use crate::probe::primary_gpu_choice;

/// Allowlisted locations for `mkfs-tessera` (live media stages into `/usr/local/bin` or `/sbin`).
pub const MKFS_TESSERA_CANDIDATES: &[&str] = &["/sbin/mkfs-tessera", "/usr/local/bin/mkfs-tessera"];
/// Allowlisted locations for offline `tessera-fsck`.
pub const TESSERA_FSCK_CANDIDATES: &[&str] = &["/sbin/tessera-fsck", "/usr/local/bin/tessera-fsck"];

/// Resolve an allowlisted system tool path, preferring the first existing candidate.
pub fn resolve_tool_path<'a>(ops: &dyn SystemOps, candidates: &'a [&'a str]) -> &'a str {
    for &path in candidates {
        if ops.path_exists(Path::new(path)) {
            return path;
        }
    }
    candidates[0]
}

/// Abstraction over OS/disk mutations so host tests verify every stage deterministically.
pub trait SystemOps: Send + Sync {
    fn run_cmd(&self, program: &str, args: &[&str]) -> Result<String, String>;
    /// Spawn `program` passing `key` (typically 32 bytes) over an inherited pipe fd
    /// (`--key-fd <fd>` appended after `args`). Key bytes NEVER appear in argv/env/files.
    fn run_cmd_with_key_fd(&self, program: &str, args: &[&str], key: &[u8]) -> Result<String, String>;
    /// Load a Tessera volume key into `/dev/tesserakeys` (`TKEY_LOAD`) for Stage 3 mounting.
    fn load_tessera_key(&self, key_id: &[u8; 16], uuid: &[u8; 16], key: &[u8; 32]) -> Result<(), String>;
    /// Drop a Tessera volume key from `/dev/tesserakeys` (`TKEY_DROP`) before Stage 4 fsck.
    fn drop_tessera_key(&self, key_id: &[u8; 16]) -> Result<(), String>;
    fn create_staging_dir(&self, prefix: &str) -> Result<PathBuf, String>;
    fn mount_tessera(&self, dev: &str, mountpoint: &Path) -> Result<(), String>;
    fn mount_ufs(&self, dev: &str, mountpoint: &Path) -> Result<(), String>;
    fn mount_msdos(&self, dev: &str, mountpoint: &Path) -> Result<(), String>;
    fn unmount(&self, mountpoint: &Path) -> Result<(), String>;
    fn sync_filesystems(&self) -> Result<(), String>;
    fn unpack_verified_payload(&self, payload_dir: &Path, target_root: &Path) -> Result<(), String>;
    fn chmod_path(&self, path: &Path, mode: u32) -> Result<(), String>;
    fn write_file_atomic(&self, path: &Path, contents: &[u8], mode: u32) -> Result<(), String>;
    fn read_file_optional(&self, path: &Path) -> Result<Option<String>, String>;
    fn copy_file_atomic(&self, src: &Path, dst: &Path, mode: u32) -> Result<(), String>;
    fn path_exists(&self, path: &Path) -> bool;
    fn remove_dir_all(&self, path: &Path) -> Result<(), String>;
    fn reboot(&self, eject_hint: bool) -> Result<(), String>;
}

/// Real FreeBSD system operations (never invokes a shell).
pub struct RealFreeBsdOps;

impl RealFreeBsdOps {
    fn check_abs_program(program: &str) -> Result<(), String> {
        if !program.starts_with('/') || program.contains("..") {
            return Err(format!("program path must be absolute: '{program}'"));
        }
        Ok(())
    }

    fn fsync_dir(dir: &Path) -> Result<(), String> {
        let f = File::open(dir)
            .map_err(|e| format!("open dir '{}' for fsync failed: {e}", dir.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync dir '{}' failed: {e}", dir.display()))
    }
}

impl SystemOps for RealFreeBsdOps {
    fn run_cmd(&self, program: &str, args: &[&str]) -> Result<String, String> {
        Self::check_abs_program(program)?;
        let out = Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("failed to exec {program}: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(format!(
                "{program} {:?} exited {}: {}{}",
                args,
                out.status,
                stderr.trim(),
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    ""
                }
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn create_staging_dir(&self, prefix: &str) -> Result<PathBuf, String> {
        let base = Path::new("/var/run/conditor");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(base)
            .map_err(|e| format!("create /var/run/conditor failed: {e}"))?;
        let mut rnd = [0u8; 8];
        fill_random_bytes(&mut rnd)?;
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let dir = base.join(format!("{prefix}-{hex}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("create staging dir '{}' failed: {e}", dir.display()))?;
        Ok(dir)
    }

    fn mount_tessera(&self, dev: &str, mountpoint: &Path) -> Result<(), String> {
        std::fs::create_dir_all(mountpoint)
            .map_err(|e| format!("create Tessera mountpoint '{}': {e}", mountpoint.display()))?;
        let mp = mountpoint.to_str().ok_or("non-UTF8 mountpoint")?;
        self.run_cmd("/sbin/mount", &["-t", "tessera", dev, mp])
            .map(|_| ())
    }

    fn mount_ufs(&self, dev: &str, mountpoint: &Path) -> Result<(), String> {
        std::fs::create_dir_all(mountpoint)
            .map_err(|e| format!("create UFS mountpoint '{}': {e}", mountpoint.display()))?;
        let mp = mountpoint.to_str().ok_or("non-UTF8 mountpoint")?;
        self.run_cmd("/sbin/mount", &["-t", "ufs", dev, mp])
            .map(|_| ())
    }

    fn mount_msdos(&self, dev: &str, mountpoint: &Path) -> Result<(), String> {
        let mp = mountpoint.to_str().ok_or("non-UTF8 mountpoint")?;
        self.run_cmd("/sbin/mount", &["-t", "msdosfs", dev, mp])
            .map(|_| ())
    }

    fn unmount(&self, mountpoint: &Path) -> Result<(), String> {
        let mp = mountpoint.to_str().ok_or("non-UTF8 mountpoint")?;
        self.run_cmd("/sbin/umount", &[mp]).map(|_| ())
    }

    fn sync_filesystems(&self) -> Result<(), String> {
        // SAFETY: libc::sync takes no arguments and flushes dirty kernel buffers.
        unsafe { libc::sync() };
        Ok(())
    }

    fn unpack_verified_payload(&self, payload_dir: &Path, target_root: &Path) -> Result<(), String> {
        let manifest_path = payload_dir.join("MANIFEST.sha256");
        let manifest_text = fs::read_to_string(&manifest_path)
            .map_err(|e| format!("failed to read payload manifest '{}': {e}", manifest_path.display()))?;
        let entries = parse_sha256_manifest(&manifest_text)?;
        if entries.is_empty() {
            return Err("payload MANIFEST.sha256 contains no artifacts".into());
        }

        let target_str = target_root.to_str().ok_or("non-UTF8 target root")?;
        for (expected_hex, rel_name) in entries {
            let artifact = payload_dir.join(&rel_name);
            verify_file_sha256(&artifact, &expected_hex)?;
            let art_str = artifact.to_str().ok_or("non-UTF8 artifact path")?;
            if rel_name.ends_with(".tar")
                || rel_name.ends_with(".txz")
                || rel_name.ends_with(".tgz")
                || rel_name.ends_with(".tar.zst")
            {
                self.run_cmd("/usr/bin/tar", &["-xpf", art_str, "-C", target_str])?;
            }
        }
        Ok(())
    }

    fn chmod_path(&self, path: &Path, mode: u32) -> Result<(), String> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {:o} '{}' failed: {e}", mode, path.display()))
    }

    fn write_file_atomic(&self, path: &Path, contents: &[u8], mode: u32) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("path '{}' has no parent directory", path.display()))?;
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all '{}' failed: {e}", parent.display()))?;

        let tmp = unique_tmp_sibling(path)?;
        let write_res = (|| -> Result<(), String> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)
                .map_err(|e| format!("create '{}' failed: {e}", tmp.display()))?;
            f.write_all(contents)
                .map_err(|e| format!("write '{}' failed: {e}", tmp.display()))?;
            // Apply target permissions on the open fd before fsync & close (zero path TOCTOU).
            f.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(|e| format!("fchmod '{}' failed: {e}", tmp.display()))?;
            f.sync_all()
                .map_err(|e| format!("fsync '{}' failed: {e}", tmp.display()))?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "atomic rename '{}' -> '{}' failed: {e}",
                tmp.display(),
                path.display()
            ));
        }
        Self::fsync_dir(parent)?;
        Ok(())
    }

    fn read_file_optional(&self, path: &Path) -> Result<Option<String>, String> {
        let f = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("open '{}' failed: {e}", path.display())),
        };
        let meta = f
            .metadata()
            .map_err(|e| format!("stat '{}' failed: {e}", path.display()))?;
        if meta.len() > 64 * 1024 {
            return Err(format!("optional config '{}' exceeds 64 KiB cap", path.display()));
        }
        let mut buf = Vec::new();
        f.take(64 * 1024 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("read '{}' failed: {e}", path.display()))?;
        if buf.len() > 64 * 1024 {
            return Err(format!("optional config '{}' exceeds 64 KiB cap", path.display()));
        }
        String::from_utf8(buf)
            .map(Some)
            .map_err(|e| format!("invalid UTF-8 in '{}': {e}", path.display()))
    }

    fn copy_file_atomic(&self, src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
        let bytes = fs::read(src)
            .map_err(|e| format!("read source '{}' failed: {e}", src.display()))?;
        self.write_file_atomic(dst, &bytes, mode)
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn remove_dir_all(&self, path: &Path) -> Result<(), String> {
        if path.exists() {
            fs::remove_dir_all(path)
                .map_err(|e| format!("remove_dir_all '{}' failed: {e}", path.display()))?;
        }
        Ok(())
    }

    fn reboot(&self, _eject_hint: bool) -> Result<(), String> {
        self.sync_filesystems()?;
        self.run_cmd("/sbin/shutdown", &["-r", "now"]).map(|_| ())
    }

    fn run_cmd_with_key_fd(&self, program: &str, args: &[&str], key: &[u8]) -> Result<String, String> {
        Self::check_abs_program(program)?;
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-int buffer.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(format!("pipe() failed: {}", std::io::Error::last_os_error()));
        }
        let rfd = fds[0];
        let wfd = fds[1];
        // SAFETY: setting FD_CLOEXEC on newly created pipe descriptors prevents leaks to concurrent children.
        unsafe {
            libc::fcntl(rfd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(wfd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        let fd_str = rfd.to_string();
        let mut cmd = Command::new(program);
        cmd.args(args).args(["--key-fd", &fd_str]);
        // SAFETY: pre_exec runs between fork and exec in async-signal-safe context; clears FD_CLOEXEC on `rfd`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(rfd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| {
            // SAFETY: closing both ends on spawn error.
            unsafe {
                libc::close(rfd);
                libc::close(wfd);
            }
            format!("failed to exec {program}: {e}")
        })?;
        // SAFETY: `rfd` is a valid open descriptor in parent and is not used after spawn.
        unsafe { libc::close(rfd) };
        let write_res = {
            // SAFETY: `wfd` is a valid open pipe write descriptor owned exclusively here.
            let mut wf = unsafe { File::from_raw_fd(wfd) };
            wf.write_all(key)
        };
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wait {program} failed: {e}"))?;
        if let Err(e) = write_res {
            return Err(format!("writing key to {program} --key-fd failed: {e}"));
        }
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("{program} {:?} exited {}: {}", args, out.status, stderr.trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn load_tessera_key(&self, key_id: &[u8; 16], uuid: &[u8; 16], key: &[u8; 32]) -> Result<(), String> {
        #[cfg(target_os = "freebsd")]
        {
            use std::os::fd::AsRawFd;
            #[repr(C)]
            struct TkeyLoad {
                key_id: [u8; 16],
                scope_uuid: [u8; 16],
                scope_group: u64,
                key: [u8; 32],
                high_water: u64,
                owner_uid: u32,
                flags: u32,
                owner_label: [u8; 32],
            }
            let cmd = (0x8000_0000u64
                | ((std::mem::size_of::<TkeyLoad>() as u64 & 0x1fff) << 16)
                | ((b'K' as u64) << 8)
                | 1) as libc::c_ulong;
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tesserakeys")
                .map_err(|e| format!("open /dev/tesserakeys failed: {e}"))?;
            let mut arg = TkeyLoad {
                key_id: *key_id,
                scope_uuid: *uuid,
                scope_group: 0,
                key: *key,
                high_water: 0,
                owner_uid: 0,
                flags: 0,
                owner_label: [0; 32],
            };
            let lbl = b"conditor/install";
            arg.owner_label[..lbl.len()].copy_from_slice(lbl);
            // SAFETY: `arg` matches `struct tkey_load` size & alignment for `_IOW('K', 1, struct tkey_load)`.
            let r = unsafe { libc::ioctl(f.as_raw_fd(), cmd, &mut arg as *mut TkeyLoad) };
            for b in arg.key.iter_mut() {
                // SAFETY: `b` is a valid mutable reference into our stack `arg.key` buffer.
                unsafe { std::ptr::write_volatile(b, 0) };
            }
            if r != 0 {
                return Err(format!("TKEY_LOAD failed: {}", std::io::Error::last_os_error()));
            }
            Ok(())
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = (key_id, uuid, key);
            Ok(())
        }
    }

    fn drop_tessera_key(&self, key_id: &[u8; 16]) -> Result<(), String> {
        #[cfg(target_os = "freebsd")]
        {
            use std::os::fd::AsRawFd;
            #[repr(C)]
            struct TkeyId {
                key_id: [u8; 16],
            }
            let cmd = (0x8000_0000u64
                | ((std::mem::size_of::<TkeyId>() as u64 & 0x1fff) << 16)
                | ((b'K' as u64) << 8)
                | 2) as libc::c_ulong;
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tesserakeys")
                .map_err(|e| format!("open /dev/tesserakeys failed: {e}"))?;
            let mut arg = TkeyId { key_id: *key_id };
            // SAFETY: `arg` matches `struct tkey_id` size & alignment for `_IOW('K', 2, struct tkey_id)`.
            let r = unsafe { libc::ioctl(f.as_raw_fd(), cmd, &mut arg as *mut TkeyId) };
            if r != 0 {
                return Err(format!("TKEY_DROP failed: {}", std::io::Error::last_os_error()));
            }
            Ok(())
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = key_id;
            Ok(())
        }
    }
}

/// Recorded operation log entry from [`MockSystemOps`] for strict test assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedOp {
    Cmd(String, Vec<String>),
    KeyLoad([u8; 16], [u8; 16]),
    KeyDrop([u8; 16]),
    MountTessera(String, PathBuf),
    MountUfs(String, PathBuf),
    MountMsdos(String, PathBuf),
    Unmount(PathBuf),
    Sync,
    UnpackPayload(PathBuf, PathBuf),
    Chmod(PathBuf, u32),
    WriteFile(PathBuf, u32),
    CopyFile(PathBuf, PathBuf, u32),
    Reboot(bool),
}

/// Deterministic in-memory mock [`SystemOps`] supporting fault injection (e.g. fsck failure).
#[derive(Debug, Default)]
pub struct MockSystemOps {
    pub ops: Mutex<Vec<RecordedOp>>,
    pub files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    pub modes: Mutex<BTreeMap<PathBuf, u32>>,
    pub existing_paths: Mutex<Vec<PathBuf>>,
    pub cmd_outputs: Mutex<Vec<(String, String)>>,
    pub fail_fsck: AtomicBool,
    pub fail_cmd_substring: Mutex<Option<String>>,
    pub staging_counter: std::sync::atomic::AtomicU64,
}

impl MockSystemOps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fail_fsck(self) -> Self {
        self.fail_fsck.store(true, Ordering::SeqCst);
        self
    }

    pub fn with_existing_path(self, path: impl Into<PathBuf>) -> Self {
        self.existing_paths.lock().unwrap().push(path.into());
        self
    }

    pub fn with_cmd_output(self, match_sub: impl Into<String>, stdout: impl Into<String>) -> Self {
        self.cmd_outputs
            .lock()
            .unwrap()
            .push((match_sub.into(), stdout.into()));
        self
    }

    pub fn recorded_ops(&self) -> Vec<RecordedOp> {
        self.ops.lock().unwrap().clone()
    }

    pub fn written_file(&self, suffix: &str) -> Option<String> {
        let files = self.files.lock().unwrap();
        files
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with(suffix))
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
    }

    pub fn touched_esp_or_nvram(&self) -> bool {
        self.ops.lock().unwrap().iter().any(|op| match op {
            RecordedOp::MountMsdos(_, _) => true,
            RecordedOp::Cmd(prog, args) => {
                prog.contains("efibootmgr")
                    || (prog.contains("gpart") && args.first().map(String::as_str) == Some("bootcode"))
            }
            RecordedOp::CopyFile(_, dst, _) => dst.to_string_lossy().contains("EFI"),
            _ => false,
        })
    }
}

impl SystemOps for MockSystemOps {
    fn run_cmd(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let arg_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::Cmd(program.to_string(), arg_vec));

        if program.contains("tessera-fsck") && self.fail_fsck.load(Ordering::SeqCst) {
            return Err("mock tessera-fsck reported corrupt superblock".into());
        }
        if let Some(sub) = self.fail_cmd_substring.lock().unwrap().as_deref() {
            if program.contains(sub) || args.iter().any(|a| a.contains(sub)) {
                return Err(format!("mock injected failure on {program} {args:?}"));
            }
        }
        let joined = format!("{program} {}", args.join(" "));
        let outputs = self.cmd_outputs.lock().unwrap();
        for (pat, stdout) in outputs.iter() {
            if joined.contains(pat.as_str()) {
                return Ok(stdout.clone());
            }
        }
        Ok(String::new())
    }

    fn run_cmd_with_key_fd(&self, program: &str, args: &[&str], key: &[u8]) -> Result<String, String> {
        if key.len() != 32 {
            return Err(format!("expected 32-byte key on fd, got {}", key.len()));
        }
        let mut with_fd: Vec<&str> = Vec::with_capacity(args.len() + 2);
        with_fd.extend_from_slice(args);
        with_fd.push("--key-fd");
        with_fd.push("mock");
        self.run_cmd(program, &with_fd)
    }

    fn load_tessera_key(&self, key_id: &[u8; 16], uuid: &[u8; 16], _key: &[u8; 32]) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::KeyLoad(*key_id, *uuid));
        Ok(())
    }

    fn drop_tessera_key(&self, key_id: &[u8; 16]) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedOp::KeyDrop(*key_id));
        Ok(())
    }

    fn create_staging_dir(&self, prefix: &str) -> Result<PathBuf, String> {
        let n = self.staging_counter.fetch_add(1, Ordering::SeqCst);
        Ok(PathBuf::from(format!("/mock/stage/{prefix}-{n}")))
    }

    fn mount_tessera(&self, dev: &str, mountpoint: &Path) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::MountTessera(dev.to_string(), mountpoint.to_path_buf()));
        Ok(())
    }

    fn mount_ufs(&self, dev: &str, mountpoint: &Path) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::MountUfs(dev.to_string(), mountpoint.to_path_buf()));
        Ok(())
    }

    fn mount_msdos(&self, dev: &str, mountpoint: &Path) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::MountMsdos(dev.to_string(), mountpoint.to_path_buf()));
        Ok(())
    }

    fn unmount(&self, mountpoint: &Path) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::Unmount(mountpoint.to_path_buf()));
        Ok(())
    }

    fn sync_filesystems(&self) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedOp::Sync);
        Ok(())
    }

    fn unpack_verified_payload(&self, payload_dir: &Path, target_root: &Path) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedOp::UnpackPayload(
            payload_dir.to_path_buf(),
            target_root.to_path_buf(),
        ));
        Ok(())
    }

    fn chmod_path(&self, path: &Path, mode: u32) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::Chmod(path.to_path_buf(), mode));
        self.modes.lock().unwrap().insert(path.to_path_buf(), mode);
        Ok(())
    }

    fn write_file_atomic(&self, path: &Path, contents: &[u8], mode: u32) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .push(RecordedOp::WriteFile(path.to_path_buf(), mode));
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), contents.to_vec());
        self.modes.lock().unwrap().insert(path.to_path_buf(), mode);
        Ok(())
    }

    fn read_file_optional(&self, path: &Path) -> Result<Option<String>, String> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .get(path)
            .and_then(|b| std::str::from_utf8(b).ok().map(str::to_string)))
    }

    fn copy_file_atomic(&self, src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedOp::CopyFile(
            src.to_path_buf(),
            dst.to_path_buf(),
            mode,
        ));
        let bytes = self
            .files
            .lock()
            .unwrap()
            .get(src)
            .cloned()
            .unwrap_or_else(|| b"EFI_LOADER_BINARY".to_vec());
        self.files.lock().unwrap().insert(dst.to_path_buf(), bytes);
        self.modes.lock().unwrap().insert(dst.to_path_buf(), mode);
        Ok(())
    }

    fn path_exists(&self, path: &Path) -> bool {
        if self.files.lock().unwrap().contains_key(path) {
            return true;
        }
        self.existing_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == path || path.to_string_lossy().ends_with(&*p.to_string_lossy()))
    }

    fn remove_dir_all(&self, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn reboot(&self, eject_hint: bool) -> Result<(), String> {
        self.ops.lock().unwrap().push(RecordedOp::Reboot(eject_hint));
        Ok(())
    }
}

fn unique_tmp_sibling(path: &Path) -> Result<PathBuf, String> {
    let mut rnd = [0u8; 8];
    fill_random_bytes(&mut rnd)?;
    let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    Ok(path.with_file_name(format!(".{name}.{hex}.tmp")))
}

/// Fill `buf` with cryptographically strong random bytes.
pub fn fill_random_bytes(buf: &mut [u8]) -> Result<(), String> {
    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    {
        // SAFETY: `buf.as_mut_ptr()` is valid for `buf.len()` writable bytes.
        unsafe { libc::arc4random_buf(buf.as_mut_ptr().cast(), buf.len()) };
        Ok(())
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
    {
        use std::io::Read;
        let mut f = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
        f.read_exact(buf)
            .map_err(|e| format!("read /dev/urandom: {e}"))
    }
}

/// Parse a `MANIFEST.sha256` file (`<64-hex>  <relative-filename>`).
/// Rejects path traversal (`..`, absolute paths, NULs, invalid hex).
pub fn parse_sha256_manifest(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hex = parts
            .next()
            .ok_or_else(|| format!("manifest line {} missing hash", idx + 1))?;
        let name = parts
            .next()
            .ok_or_else(|| format!("manifest line {} missing filename", idx + 1))?;
        if parts.next().is_some() {
            return Err(format!("manifest line {} has extra tokens", idx + 1));
        }
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("manifest line {} invalid SHA-256 hex", idx + 1));
        }
        if name.starts_with('/')
            || name.contains("..")
            || name.contains('\\')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
        {
            return Err(format!(
                "manifest line {} unsafe artifact path '{name}'",
                idx + 1
            ));
        }
        out.push((hex.to_ascii_lowercase(), name.to_string()));
    }
    Ok(out)
}

/// Verify a file's SHA-256 digest against `expected_hex`.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    use std::io::Read;
    let mut f = File::open(path)
        .map_err(|e| format!("open payload artifact '{}' failed: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read '{}' failed: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != expected_hex.to_ascii_lowercase() {
        return Err(format!(
            "SHA-256 mismatch for '{}': expected {expected_hex}, got {got}",
            path.display()
        ));
    }
    Ok(())
}

/// Render `/etc/fstab` — mounts root by unique GPT label (or MBR slice) and NEVER
/// emits a plain disk swap entry (`atrium_zram` is the sole swap device).
pub fn render_fstab(validation: &PlanValidation, disk_dev: &str) -> String {
    let mut out = String::from("# Atrium OS /etc/fstab — generated by Conditor\n");
    out.push_str("# Plain disk swap is intentionally omitted; atrium_zram is the sole swap.\n");
    match validation.boot_layout {
        BootLayout::UefiGpt => {
            out.push_str(&format!(
                "/dev/gpt/{}\t/\ttessera\trw\t0\t0\n",
                validation.root_gpt_label
            ));
            if let Some(boot_lbl) = &validation.boot_gpt_label {
                out.push_str(&format!("/dev/gpt/{boot_lbl}\t/boot\tufs\tro,noatime\t0\t2\n"));
            }
        }
        BootLayout::BiosGpt { .. } => {
            out.push_str(&format!(
                "/dev/gpt/{}\t/\ttessera\trw\t0\t0\n",
                validation.root_gpt_label
            ));
            if let Some(boot_lbl) = &validation.boot_gpt_label {
                out.push_str(&format!("/dev/gpt/{boot_lbl}\t/boot\tufs\tro,noatime\t0\t2\n"));
            }
        }
        BootLayout::BiosMbr => {
            out.push_str(&format!("/dev/{disk_dev}s1d\t/\ttessera\trw\t0\t0\n"));
            out.push_str(&format!("/dev/{disk_dev}s1a\t/boot\tufs\tro,noatime\t0\t2\n"));
        }
    }
    out
}

/// Validate a backing device token handed to `atrium_zram_backing`:
/// either `gpt/<valid_gpt_label>` or `<valid_part_dev_node>` (never `.eli`).
fn validate_zram_backing_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.strip_prefix("/dev/").unwrap_or(raw);
    if trimmed.ends_with(".eli") {
        return Err(format!(
            "atrium_zram_backing must name the raw partition without .eli suffix: '{raw}'"
        ));
    }
    if let Some(lbl) = trimmed.strip_prefix("gpt/") {
        validate_gpt_label(lbl)?;
        Ok(format!("gpt/{lbl}"))
    } else {
        validate_part_dev_node(trimmed)?;
        Ok(trimmed.to_string())
    }
}

/// Render slot-agnostic `/etc/fstab` for A/B rootfs installs: mounts `/boot`
/// and persistent `/var` (`TesseraData`) by GPT label while leaving `/` slot
/// selection dynamic via `kenv vfs.root.mountfrom` and `atrium_root_rw`.
pub fn render_ab_fstab(validation: &PlanValidation) -> String {
    let mut out = String::from("# Atrium OS A/B /etc/fstab — generated by Conditor\n");
    out.push_str("# Plain disk swap is intentionally omitted; atrium_zram is the sole swap.\n");
    let boot_lbl = validation
        .boot_gpt_label
        .as_deref()
        .unwrap_or("atrium-boot");
    let data_lbl = validation
        .data_gpt_label
        .as_deref()
        .unwrap_or("atrium-data");
    out.push_str(&format!("/dev/gpt/{boot_lbl}\t/boot\tufs\tro,noatime\t0\t2\n"));
    out.push_str(&format!("/dev/gpt/{data_lbl}\t/var\ttessera\trw\t0\t0\n"));
    out
}

/// Render `/etc/rc.conf` — enforces `dumpdev="NO"`, `atrium_zram_enable="YES"`,
/// `atrium_gpu_trial_enable="YES"`, `oobe_pending="YES"`, and NEVER enables `conditord`.
///
/// For optional GELI cold-page backing, emits `atrium_zram_backing="gpt/<label>"`
/// (or `<slice>b`) WITHOUT a `.eli` suffix because `atrium-zram/etc/atrium-zram`
/// invokes `geli onetime /dev/${backing}` and attaches `${backing}.eli` itself.
pub fn render_rc_conf(
    plan: &InstallPlan,
    validation: &PlanValidation,
    zram_backing_dev: Option<&str>,
) -> Result<String, String> {
    conditor_proto::validate_hostname(&plan.account.hostname)?;
    conditor_proto::validate_keymap(&plan.account.keymap)?;
    let mut out = String::from("# Atrium OS /etc/rc.conf — generated by Conditor\n");
    out.push_str(&format!("hostname=\"{}\"\n", plan.account.hostname));
    out.push_str(&format!("keymap=\"{}\"\n", plan.account.keymap));
    out.push_str("dumpdev=\"NO\"\n");
    out.push_str("atrium_zram_enable=\"YES\"\n");
    if let Some(backing) = zram_backing_dev {
        let tok = validate_zram_backing_token(backing)?;
        out.push_str(&format!("atrium_zram_backing=\"{tok}\"\n"));
    }
    out.push_str("atrium_gpu_trial_enable=\"YES\"\n");
    out.push_str("oobe_pending=\"YES\"\n");
    if plan.enable_ab_roots {
        out.push_str("root_rw_mount=\"NO\"\n");
        out.push_str("atrium_root_rw_enable=\"YES\"\n");
    }
    out.push_str("atrium_ab_commit_enable=\"YES\"\n");
    out.push_str("atrium_liveupd_enable=\"YES\"\n");
    out.push_str("entropy_boot_file=\"NO\"\n");
    out.push_str("background_fsck=\"NO\"\n");
    out.push_str("fsck_y_enable=\"YES\"\n");
    let _ = validation;
    Ok(out)
}

/// The app platform's rc.d scripts (`/usr/local/etc/rc.d/<script>`) and the
/// rc.conf name each is enabled by. `build-live-installer.sh` puts all of them
/// in the base payload or none.
pub const APP_PLATFORM_SERVICES: &[(&str, &str)] = &[
    // The services' accounts and folders, at every boot (platform/README.md).
    ("atrium-platform", "atrium_platform"),
    ("atrium-jaild", "atrium_jaild"),
    ("atrium-dispensatord", "atrium_dispensatord"),
    ("atrium-volumes", "atrium_volumes"),
    ("atrium-portcullisd-daemon", "atrium_portcullisd_daemon"),
    ("portcullisd", "portcullisd"),
    ("atrium-opifexd", "atrium_opifexd"),
];

/// What the login screen and the network need besides, listed the same way:
/// the starter of the jailed services in `/etc/atrium/services.d` (display,
/// input, secrets, login), the network, and the console's keyboard.
pub const LOGIN_SCREEN_SERVICES: &[(&str, &str)] = &[
    ("atrium-portcullisd-bootstrap", "atrium_portcullisd_bootstrap"),
    ("atrium-net", "atrium_net"),
    ("atrium-netconf", "atrium_netconf"),
    ("atrium_tactus_console", "atrium_tactus_console"),
];

/// What the unpacked base carries that `/etc/rc.conf` has to turn on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BaseParts {
    pub devfs_rules: bool,
    /// jaild and the services that install and start apps.
    pub app_platform: bool,
    /// Display, input, secrets, login and network.
    pub login_screen: bool,
    pub pf_rules: bool,
    /// `hospes_trap.ko`: Windows apps and Hospes start only while it is loaded.
    pub hospes_trap: bool,
    /// `atrium_bootfb.ko`: the screen the firmware set up, where no graphics driver runs.
    pub bootfb: bool,
}

/// Look at the unpacked base. A base with only some of the app platform's
/// services is refused: it would boot and then fail every app launch.
fn base_parts(ops: &dyn SystemOps, root: &Path) -> Result<BaseParts, String> {
    let rc_d = root.join("usr/local/etc/rc.d");
    let all_or_none = |what: &str, services: &[(&str, &str)]| -> Result<bool, String> {
        let missing: Vec<&str> =
            services.iter().map(|(script, _)| *script).filter(|script| !ops.path_exists(&rc_d.join(script))).collect();
        if !missing.is_empty() && missing.len() != services.len() {
            return Err(format!("the base payload has an incomplete {what}, without: {}", missing.join(", ")));
        }
        Ok(missing.is_empty())
    };
    let app_platform = all_or_none("app platform", APP_PLATFORM_SERVICES)?;
    let login_screen = all_or_none("login screen", LOGIN_SCREEN_SERVICES)?;
    if login_screen && !app_platform {
        return Err("the base payload has a login screen but no app platform to start it".into());
    }
    Ok(BaseParts {
        devfs_rules: ops.path_exists(&root.join("usr/local/etc/atrium/devfs.rules")),
        app_platform,
        login_screen,
        pf_rules: ops.path_exists(&root.join("usr/local/etc/atrium/pf.conf")),
        hospes_trap: ops.path_exists(&root.join("boot/kernel/hospes_trap.ko")),
        bootfb: ops.path_exists(&root.join("boot/kernel/atrium_bootfb.ko")),
    })
}

/// Modules that starting an app loads (`nullfs`, `unionfs`), and that the
/// base's rc.conf loads for it.
fn app_platform_modules(parts: BaseParts) -> Vec<&'static str> {
    let mut m = vec!["nullfs", "unionfs"];
    if parts.pf_rules {
        m.push("pf");
    }
    if parts.hospes_trap {
        m.push("hospes_trap");
    }
    if parts.login_screen {
        m.push("hidraw");
    }
    if parts.bootfb {
        m.push("atrium_bootfb");
    }
    m
}

/// Under `kern.kld.require_sig=1` the kernel refuses a module without a
/// `.ko.sig` beside it, and then no app starts. Refuse such a base here. A
/// module that is not a file may be built into the kernel.
fn check_module_signatures(
    ops: &dyn SystemOps,
    root: &Path,
    parts: BaseParts,
    loader_conf: &str,
) -> Result<(), String> {
    let mut required = false;
    for line in loader_conf.lines() {
        if let Some((key, val)) = line.split_once('=') {
            if key.trim() == "kern.kld.require_sig" {
                required = val.trim().trim_matches('"') != "0";
            }
        }
    }
    if !parts.app_platform || !required {
        return Ok(());
    }
    let dir = root.join("boot/kernel");
    let unsigned: Vec<&str> = app_platform_modules(parts)
        .into_iter()
        .filter(|m| {
            ops.path_exists(&dir.join(format!("{m}.ko"))) && !ops.path_exists(&dir.join(format!("{m}.ko.sig")))
        })
        .collect();
    if unsigned.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the base payload loads only signed kernel modules, but these that apps need have no signature: {}",
        unsigned.join(", ")
    ))
}

/// An account with an empty password lets anyone at the console in.
fn check_no_empty_password(ops: &dyn SystemOps, root: &Path) -> Result<(), String> {
    let Some(passwd) = ops.read_file_optional(&root.join("etc/master.passwd"))? else { return Ok(()) };
    for line in passwd.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let mut f = line.split(':');
        let (Some(name), Some(password)) = (f.next(), f.next()) else { continue };
        // master.passwd(5): the shell is the tenth field, and /bin/sh when empty.
        let shell = f.nth(7).unwrap_or("");
        if password.is_empty() && !shell.ends_with("/nologin") && shell != "/nonexistent" {
            return Err(format!("the base payload's account {name} has an empty password"));
        }
    }
    Ok(())
}

/// The `/etc/rc.conf` lines for what the base carries.
pub fn render_base_parts_rc(parts: BaseParts) -> String {
    let mut out = String::new();
    if parts.devfs_rules {
        // jaild loads the rulesets itself, before the services start; loading
        // them again from rc.d/devfs would empty them under running jails.
        let load = if parts.app_platform { "NO" } else { "YES" };
        out.push_str(&format!("devfs_load_rulesets=\"{load}\"\n"));
        out.push_str(
            "devfs_rulesets=\"/etc/defaults/devfs.rules /etc/devfs.rules /usr/local/etc/atrium/devfs.rules\"\n",
        );
    }
    if parts.pf_rules {
        out.push_str("pf_enable=\"YES\"\npf_rules=\"/usr/local/etc/atrium/pf.conf\"\ngateway_enable=\"YES\"\n");
    }
    if parts.hospes_trap {
        // From rc, not the boot loader: the kernel then checks the module's
        // signature under kern.kld.require_sig=1.
        // Added to the list, so that a module another part asks for stays.
        out.push_str("kld_list=\"${kld_list} hospes_trap\"\n");
    }
    if parts.app_platform {
        for (_, name) in APP_PLATFORM_SERVICES {
            out.push_str(&format!("{name}_enable=\"YES\"\n"));
        }
    }
    if parts.login_screen {
        for (_, name) in LOGIN_SCREEN_SERVICES {
            out.push_str(&format!("{name}_enable=\"YES\"\n"));
        }
        // The resolver atrium-net sets, and the keyboards and mice Tactus reads.
        out.push_str("local_unbound_enable=\"YES\"\nkld_list=\"${kld_list} hidraw\"\n");
        // Tactus reads the mice; the console's own daemon would draw a second pointer.
        out.push_str("moused_nondefault_enable=\"NO\"\n");
    }
    if parts.bootfb {
        out.push_str("kld_list=\"${kld_list} atrium_bootfb\"\n");
    }
    out
}

pub fn render_loader_conf(validation: &PlanValidation, dev: &str) -> String {
    let mut out = String::new();
    out.push_str("tessera_fs_load=\"YES\"\n");
    out.push_str("atrium_ksig_load=\"YES\"\n");
    match validation.boot_layout {
        BootLayout::UefiGpt | BootLayout::BiosGpt { .. } => {
            out.push_str(&format!(
                "vfs.root.mountfrom=\"tessera:/dev/gpt/{}\"\n",
                validation.root_gpt_label
            ));
        }
        BootLayout::BiosMbr => {
            out.push_str(&format!("vfs.root.mountfrom=\"tessera:/dev/{dev}s1d\"\n"));
        }
    }
    out.push_str("vfs.root.mountfrom.options=\"rw\"\n");
    out
}

fn loader_conf_key_allowed(key: &str) -> bool {
    matches!(
        key,
        "kernel"
            | "module_path"
            | "console"
            | "autoboot_delay"
            | "boot_serial"
            | "boot_multicons"
            | "comconsole_port"
            | "comconsole_speed"
            | "comconsole_pcidev"
            | "kern.sched.name"
            | "kern.kld.require_sig"
            | "kern.klp.boot_keys"
    ) || key.starts_with("acpi.")
        || key.starts_with("hint.")
}

/// Merge allowlisted base `/boot/loader.conf` entries from `existing` with the
/// authoritative Tessera root + kernel signature lines from [`render_loader_conf`].
pub fn merge_loader_conf(
    existing: Option<&str>,
    validation: &PlanValidation,
    dev: &str,
) -> String {
    let mut kept = Vec::new();
    let mut has_sched = false;

    if let Some(text) = existing {
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty()
                || line.starts_with('#')
                || line.len() > 1024
                || line.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
            {
                continue;
            }
            if matches!(
                key,
                "tessera_fs_load"
                    | "atrium_ksig_load"
                    | "vfs.root.mountfrom"
                    | "vfs.root.mountfrom.options"
            ) {
                continue;
            }
            if loader_conf_key_allowed(key) {
                if key == "kern.sched.name" {
                    has_sched = true;
                }
                kept.push(format!("{key}={}", raw_val.trim()));
            }
        }
    }

    if !has_sched {
        kept.push("kern.sched.name=\"Laminar\"".to_string());
    }

    let mut out = String::new();
    for line in kept {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&render_loader_conf(validation, dev));
    out
}

fn is_safe_pci_loc(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
}

/// Render `/etc/atrium/hardware.toml` per `docs/spec/conditor.md` §4.2.
/// Refuses invalid tokens rather than escaping.
pub fn render_hardware_toml(
    hw: &HardwareReport,
    validation: &PlanValidation,
    enable_gpu_trial: bool,
) -> Result<String, String> {
    let (driver, pci_loc, eligible) = primary_gpu_choice(hw);
    if !is_safe_pci_loc(&pci_loc) {
        return Err(format!("invalid gpu_pci_loc token: '{pci_loc}'"));
    }
    let trial = enable_gpu_trial && eligible && driver != MatchedGpuDriver::BootFbOnly;
    let tpm_tier = match hw.tpm.tier {
        TpmTier::T => "T",
        TpmTier::M => "M",
        TpmTier::N => "N",
    };
    let audio_kmods = if hw
        .audio_devices
        .iter()
        .any(|a| a.driver.contains("uaudio") || a.description.to_ascii_lowercase().contains("usb"))
    {
        "[\"snd_uaudio\"]"
    } else {
        "[]"
    };
    let power_kmods = if hw.battery.present {
        "[\"backlight\", \"acpi_video\"]"
    } else {
        "[]"
    };

    Ok(format!(
        "schema = 1\n\n\
         [firmware]\n\
         boot_method = \"{boot_method}\"\n\
         tpm_tier_detected = \"{tpm_tier}\"\n\n\
         [display]\n\
         safe_driver = \"atrium_bootfb\"\n\
         native_driver = \"{native_driver}\"\n\
         gpu_pci_loc = \"{pci_loc}\"\n\
         trial_eligible = {trial}\n\n\
         [input]\n\
         kmods = [\"hidraw\", \"iichid\", \"ig4\", \"iicbus\"]\n\n\
         [audio]\n\
         kmods = {audio_kmods}\n\n\
         [power]\n\
         kmods = {power_kmods}\n\
         battery_present = {battery}\n",
        boot_method = validation.boot_layout.as_hardware_toml_str(),
        native_driver = driver.as_hardware_toml_str(),
        battery = hw.battery.present,
    ))
}

/// Render `/var/db/atrium/oobe-pending.toml` for first-boot `atrium-oobe`.
/// Built exclusively from allowlist-validated tokens (refuses invalid text rather than escaping).
pub fn render_oobe_pending_toml(
    plan: &InstallPlan,
    hw: &HardwareReport,
    gpu_trial_armed: bool,
) -> Result<String, String> {
    conditor_proto::validate_username(&plan.account.username)?;
    conditor_proto::validate::validate_full_name(&plan.account.full_name)?;
    conditor_proto::validate_hostname(&plan.account.hostname)?;
    conditor_proto::validate_timezone(&plan.account.timezone)?;
    conditor_proto::validate_keymap(&plan.account.keymap)?;

    let mut out = format!(
        "schema = 1\n\
         username = \"{}\"\n\
         full_name = \"{}\"\n\
         hostname = \"{}\"\n\
         timezone = \"{}\"\n\
         keymap = \"{}\"\n\
         use_24h_clock = {}\n\
         enable_scratch_workspace = {}\n\
         gpu_trial_armed = {}\n\
         tpm_tier_detected = \"{:?}\"\n",
        plan.account.username,
        plan.account.full_name,
        plan.account.hostname,
        plan.account.timezone,
        plan.account.keymap,
        plan.account.use_24h_clock,
        plan.account.enable_scratch_workspace,
        gpu_trial_armed,
        hw.tpm.tier,
    );
    if let Some(wp) = &plan.account.work_persona {
        conditor_proto::validate_persona_name(&wp.name)?;
        conditor_proto::validate_color_token(&wp.color_token)?;
        out.push_str(&format!(
            "\n[work_persona]\nname = \"{}\"\ncolor_token = \"{}\"\ncross_persona_crossing = false\n",
            wp.name, wp.color_token
        ));
    }
    Ok(out)
}

/// Render `/var/db/atrium/gpu-trial.state` matching `ostiarius::gpu_trial::parse_state`
/// (`schema = 1`, `state = "armed"` + `driver = "..."`, or `state = "idle"`).
pub fn render_gpu_trial_state(armed: bool, driver: MatchedGpuDriver) -> String {
    if armed && driver != MatchedGpuDriver::BootFbOnly {
        format!(
            "schema = 1\nstate = \"armed\"\ndriver = \"{}\"\n",
            driver.as_hardware_toml_str()
        )
    } else {
        "schema = 1\nstate = \"idle\"\n".to_string()
    }
}

/// Check physical identity match across GEOM re-reads (ignoring generation bump).
pub fn same_physical_disk(a: &DiskIdentity, b: &DiskIdentity) -> bool {
    a.dev_node == b.dev_node
        && a.serial == b.serial
        && a.wwn_or_eui64 == b.wwn_or_eui64
        && a.size_bytes == b.size_bytes
        && a.logical_sector_size == b.logical_sector_size
        && a.physical_sector_size == b.physical_sector_size
}

struct FdeVolSecret {
    role: u8,
    uuid: [u8; 16],
    key_id: [u8; 16],
    gpt_label: String,
    vk: Zeroizing<[u8; 32]>,
}

struct FdeInstallContext {
    fde_mk: Zeroizing<[u8; 32]>,
    fde_key_id: [u8; 16],
    enc_suite: u8,
    mode: FdeMode,
    require_root_fde: bool,
    enable_data_fde: bool,
    passphrase: Option<Zeroizing<String>>,
    #[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
    pin: Option<Zeroizing<String>>,
    root_vol: Option<FdeVolSecret>,
    data_vol: Option<FdeVolSecret>,
}

impl FdeInstallContext {
    fn from_plan(plan: &InstallPlan, hw: &HardwareReport) -> Result<Option<Self>, ProtoError> {
        let Some(fde) = &plan.fde else {
            return Ok(None);
        };
        if fde.mode == FdeMode::None {
            return Ok(None);
        }
        if matches!(fde.mode, FdeMode::TpmUnattended | FdeMode::TpmPin) && hw.tpm.tier == TpmTier::N {
            return Err(ProtoError::new(
                ErrorCode::InvalidPlan,
                "TPM FDE modes require Tier T or Tier M TPM 2.0 hardware",
            ));
        }
        let mut fde_mk = Zeroizing::new([0u8; 32]);
        let mut fde_key_id = [0u8; 16];
        fill_random(&mut *fde_mk)
            .and_then(|()| fill_random(&mut fde_key_id))
            .map_err(|e| ProtoError::new(ErrorCode::IoError, format!("CSPRNG failed: {e}")))?;

        Ok(Some(Self {
            fde_mk,
            fde_key_id,
            enc_suite: fde.enc_suite,
            mode: fde.mode,
            require_root_fde: fde.require_root_fde,
            enable_data_fde: fde.enable_data_fde,
            passphrase: fde.passphrase.clone().map(Zeroizing::new),
            pin: fde.pin.clone().map(Zeroizing::new),
            root_vol: None,
            data_vol: None,
        }))
    }
}

fn hex_lower<const N: usize>(b: &[u8; N]) -> String {
    let mut s = String::with_capacity(N * 2);
    for &x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn format_tessera_vol(
    ops: &dyn SystemOps,
    mkfs_bin: &str,
    dev_path: &str,
    gpt_label: &str,
    role: u8,
    fde: Option<&mut FdeInstallContext>,
) -> Result<(), String> {
    if let Some(ctx) = fde {
        let mut vol_uuid = [0u8; 16];
        fill_random(&mut vol_uuid).map_err(|e| format!("UUID CSPRNG failed: {e}"))?;
        let mut vol_key_id = ctx.fde_key_id;
        // Differentiate volume key_id per volume while keeping lookup unambiguous for loader/kernel.
        vol_key_id[15] ^= role;
        let vk = derive_volume_key(&ctx.fde_mk, role, &vol_uuid)
            .map_err(|e| format!("derive FDE volume key failed: {e}"))?;
        let suite_str = match ctx.enc_suite {
            FDE_SUITE_XCHACHA20_POLY => "xchacha",
            _ => "xaes",
        };
        let kid_hex = hex_lower(&vol_key_id);
        let uuid_hex = hex_lower(&vol_uuid);
        ops.run_cmd_with_key_fd(
            mkfs_bin,
            &[
                "--sealed",
                "--key-groups",
                "--suite",
                suite_str,
                "--key-id",
                &kid_hex,
                "--uuid",
                &uuid_hex,
                dev_path,
            ],
            &*vk,
        )?;
        let slot = FdeVolSecret {
            role,
            uuid: vol_uuid,
            key_id: vol_key_id,
            gpt_label: gpt_label.to_string(),
            vk,
        };
        if role == FDE_ROLE_DATA {
            ctx.data_vol = Some(slot);
        } else {
            ctx.root_vol = Some(slot);
        }
        Ok(())
    } else {
        ops.run_cmd(mkfs_bin, &[dev_path]).map(|_| ())
    }
}

/// Extract the release `"boot"` public key point from `boot/root.toml` when present.
/// Fails closed if `root.toml` is malformed or lacks an authorized `"boot"` key.
fn resolve_boot_signer_point(
    ops: &dyn SystemOps,
    boot_dir: &Path,
) -> Result<Option<atrium_tpm::wire::TpmsEccPoint>, String> {
    let Some(text) = ops.read_file_optional(&boot_dir.join("root.toml"))? else {
        return Ok(None);
    };
    let keys = parse_root_toml_boot_keys(&text)
        .map_err(|e| format!("invalid /boot/root.toml for TPM FDE PolicyAuthorize: {e}"))?;
    let pt = verifying_key_to_point(&keys[0])
        .map_err(|e| format!("invalid /boot/root.toml boot key coordinate: {e}"))?;
    Ok(Some(pt))
}

fn build_and_stage_fde_headers(
    ctx: &FdeInstallContext,
    hw: &HardwareReport,
    ops: &dyn SystemOps,
    boot_dir: &Path,
) -> Result<Zeroizing<String>, String> {
    let mut rec_raw = Zeroizing::new([0u8; 16]);
    fill_random(&mut *rec_raw).map_err(|e| format!("recovery key RNG failed: {e}"))?;
    let rec_str = encode_recovery_key(&rec_raw);
    let rec_slot = seal_passphrase_or_recovery_slot(
        FDE_SLOT_RECOVERY,
        &ctx.fde_key_id,
        &*rec_raw,
        &ctx.fde_mk,
        FDE_ARGON2_MEM_KIB,
        FDE_ARGON2_TIME,
    )
    .map_err(|e| format!("seal FDE recovery slot: {e}"))?;

    let mut slots = Vec::new();
    let mut srk_pub_x = [0u8; 32];
    let mut srk_pub_y = [0u8; 32];
    #[cfg_attr(not(target_os = "freebsd"), allow(unused_mut))]
    let mut flags = if ctx.require_root_fde { FDE_HDR_ROOT_REQUIRED } else { 0 };
    #[cfg_attr(not(target_os = "freebsd"), allow(unused_mut))]
    let mut nv_counter = 1u64;

    if let Some(pw) = ctx.passphrase.as_ref() {
        slots.push(
            seal_passphrase_or_recovery_slot(
                FDE_SLOT_PASSPHRASE,
                &ctx.fde_key_id,
                pw.as_bytes(),
                &ctx.fde_mk,
                FDE_ARGON2_MEM_KIB,
                FDE_ARGON2_TIME,
            )
            .map_err(|e| format!("seal FDE passphrase slot: {e}"))?,
        );
    }

    if matches!(ctx.mode, FdeMode::TpmUnattended | FdeMode::TpmPin) {
        // Seal TPM2 PolicyAuthorize to the release `"boot"` public key from `/boot/root.toml`.
        // If `root.toml` or `/dev/tpm0` is absent during install, leave recovery active so
        // `atrium-fde reseal-tpm` enrolls cleanly on first boot.
        let signer_pt_opt = resolve_boot_signer_point(ops, boot_dir)?;
        #[cfg(target_os = "freebsd")]
        if let Some(signer_pt) = signer_pt_opt {
            if let Ok(dev) = atrium_tpm::DevTpm::open_default() {
                let mut client = atrium_tpm::TpmClient::new(dev);
                if let Ok(srk) = client.create_primary(
                    atrium_tpm::wire::TPM_RH_OWNER,
                    &[],
                    &atrium_tpm::wire::TpmtPublic::srk_p256(),
                    atrium_tpm::Auth::empty_password(),
                ) {
                    let pin_bytes = ctx.pin.as_deref().map(|s| s.as_bytes());
                    if let Ok(blob) = atrium_tpm::fde::seal_fde_mk_to_tpm(
                        &mut client,
                        srk.handle,
                        &srk.out_public,
                        &signer_pt,
                        FDE_POLICY_REF,
                        pin_bytes,
                        &ctx.fde_mk,
                    ) {
                        srk_pub_x = blob.srk_pub_x;
                        srk_pub_y = blob.srk_pub_y;
                        flags |= FDE_HDR_TPM_PINNED;
                        if let Ok(nv_val) = atrium_tpm::fde::ensure_fde_nv_counter(
                            &mut client,
                            FDE_NV_HWM_INDEX,
                            1,
                        ) {
                            nv_counter = nv_val;
                            flags |= FDE_HDR_HAS_NV_HWM;
                        }
                        if let Ok(slot) = atrium_tpm::fde::tpm_slot_from_blob(
                            &blob,
                            pin_bytes.is_some(),
                            hw.firmware.secure_boot,
                        ) {
                            slots.push(slot);
                        }
                    }
                    let _ = client.flush_context(srk.handle);
                }
            }
        }
        #[cfg(not(target_os = "freebsd"))]
        let _ = (&signer_pt_opt, hw);
        let _ = (&mut srk_pub_x, &mut srk_pub_y, flags);
    }

    slots.push(rec_slot);

    let mut vols = Vec::new();
    if let Some(rv) = &ctx.root_vol {
        vols.push(
            FdeVolumeEntry::set_label(rv.role, rv.uuid, rv.key_id, &rv.gpt_label)
                .map_err(|e| format!("FDE root volume entry: {e}"))?,
        );
    }
    if let Some(dv) = &ctx.data_vol {
        vols.push(
            FdeVolumeEntry::set_label(dv.role, dv.uuid, dv.key_id, &dv.gpt_label)
                .map_err(|e| format!("FDE data volume entry: {e}"))?,
        );
    }

    let mut hdr = FdeHeader {
        version: FDE_HDR_VERSION,
        flags,
        fde_key_id: ctx.fde_key_id,
        fde_check: [0; 32],
        tpm_nv_index: if (flags & FDE_HDR_HAS_NV_HWM) != 0 {
            FDE_NV_HWM_INDEX
        } else {
            0
        },
        enc_suite: ctx.enc_suite,
        srk_pub_x,
        srk_pub_y,
        vols,
        slots,
        hdr_mac: [0; 32],
    };
    let hdr_raw = hdr
        .seal_and_encode(&ctx.fde_mk)
        .map_err(|e| format!("encode FDE header: {e}"))?;

    let (k_hdr, _, _) = derive_fde_subkeys(&ctx.fde_mk, &ctx.fde_key_id);
    let mut hwm = FdeHwm {
        version: FDE_HWM_VERSION,
        fde_key_id: ctx.fde_key_id,
        nv_counter,
        gen_root: 0,
        gen_root_a: 0,
        gen_root_b: 0,
        gen_data: 0,
        hwm_mac: [0; 32],
    };
    let hwm_raw = hwm.seal_and_encode(&k_hdr);

    ops.write_file_atomic(&boot_dir.join("fde.hdr"), &hdr_raw, 0o600)?;
    ops.write_file_atomic(&boot_dir.join("fde.hdr.bak"), &hdr_raw, 0o600)?;
    ops.write_file_atomic(&boot_dir.join("fde.hwm"), &hwm_raw, 0o600)?;
    ops.write_file_atomic(&boot_dir.join("fde.hwm.bak"), &hwm_raw, 0o600)?;
    Ok(rec_str)
}

/// Resolved target partition device paths produced by Stage 2.
struct ResolvedDevices {
    esp_dev: Option<String>,
    esp_is_fresh: bool,
    ufs_boot_dev: Option<String>,
    root_dev: String,
    #[allow(dead_code)]
    root_b_dev: Option<String>,
    data_dev: Option<String>,
    zram_backing_dev: Option<String>,
}

fn format_plain_ufs_boot(ops: &dyn SystemOps, boot_dev: &str) -> Result<(), String> {
    // FreeBSD 16 newfs(8) enables Soft Updates by default; explicitly disable -n so
    // /boot stays plain UFS without Soft Updates or journaling (tessera-fde.md §5).
    ops.run_cmd("/sbin/newfs", &[boot_dev])?;
    ops.run_cmd("/sbin/tunefs", &["-n", "disable", boot_dev])?;
    Ok(())
}

/// Execute the full 6-stage crash-safe installation pipeline (`docs/spec/conditor.md` §5.5).
#[allow(clippy::too_many_arguments)]
pub fn execute_install_pipeline<F>(
    plan: &InstallPlan,
    validation: &PlanValidation,
    hw: &HardwareReport,
    disk_probe: &dyn DiskProbe,
    ops: &dyn SystemOps,
    cancel_flag: &Arc<AtomicBool>,
    stage_tracker: &Arc<Mutex<Option<InstallStage>>>,
    mut emit: F,
) -> Result<(), ProtoError>
where
    F: FnMut(InstallProgress),
{
    let dev = plan.target_disk.dev_node.as_str();
    validate_dev_node(dev).map_err(|e| ProtoError::new(ErrorCode::InvalidPlan, e))?;

    let mut report = |stage: InstallStage, percent: u8, msg: &str, logs: Vec<String>| {
        *stage_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(stage);
        emit(InstallProgress {
            stage,
            stage_index: stage.index(),
            total_stages: 6,
            percent,
            state: InstallState::Running,
            message: msg.to_string(),
            log_lines: logs,
            error: None,
            recovery_key: None,
        });
    };

    let mut fde_ctx = FdeInstallContext::from_plan(plan, hw)?;

    // ── Stage 1: Pre-flight verify ──────────────────────────────────────────
    report(
        InstallStage::PreflightVerify,
        5,
        "Re-verifying disk identity and ensuring zero active mounts",
        vec![format!(
            "Checking physical disk {} (serial {})",
            plan.target_disk.dev_node, plan.target_disk.serial
        )],
    );

    if cancel_flag.load(Ordering::SeqCst) {
        return Err(ProtoError::new(
            ErrorCode::InstallFailed,
            "installation cancelled before Stage 2",
        ));
    }

    let fresh_disks = disk_probe
        .list_disks(plan.target_disk.generation.saturating_add(1))
        .map_err(|e| ProtoError::new(ErrorCode::IoError, format!("disk re-probe failed: {e}")))?;
    let target_disk = fresh_disks
        .disks
        .iter()
        .find(|d| d.identity.dev_node == dev)
        .ok_or_else(|| {
            ProtoError::new(
                ErrorCode::DiskTopologyChanged,
                format!("target disk '{dev}' disappeared before write"),
            )
        })?;
    if !same_physical_disk(&plan.target_disk, &target_disk.identity) {
        return Err(ProtoError::new(
            ErrorCode::DiskTopologyChanged,
            format!("disk '{dev}' identity changed between arming and execution"),
        ));
    }
    if let Some(reason) = &target_disk.blocked_reason {
        return Err(ProtoError::new(
            ErrorCode::DiskBlocked,
            format!("target disk '{dev}' became blocked: {reason:?}"),
        ));
    }
    if target_disk.partitions.iter().any(|p| p.mounted_at.is_some())
        || target_disk.partitions.iter().any(|p| p.active_swap)
    {
        return Err(ProtoError::new(
            ErrorCode::DiskBlocked,
            format!("target disk '{dev}' has active mounts or swap"),
        ));
    }

    let target_table_kind = target_disk.table_kind;

    // ── Stage 2: Partition & format ─────────────────────────────────────────
    report(
        InstallStage::PartitionAndFormat,
        20,
        "Partitioning target disk and formatting Tessera root",
        vec![format!(
            "Applying {:?} layout on /dev/{dev}",
            validation.boot_layout
        )],
    );

    let resolved = stage2_partition_and_format(
        plan,
        validation,
        dev,
        target_table_kind,
        ops,
        fde_ctx.as_mut(),
    )
    .map_err(|e| ProtoError::new(ErrorCode::InstallFailed, e))?;

    // ── Stage 3: Unpack & configure target root ─────────────────────────────
    report(
        InstallStage::UnpackAndConfigure,
        45,
        "Mounting target root, verifying payload SHA-256, and writing system config",
        vec![format!("Formatting complete; root device {}", resolved.root_dev)],
    );

    let stage_dir = ops
        .create_staging_dir("root")
        .map_err(|e| ProtoError::new(ErrorCode::InstallFailed, e))?;
    let mut boot_mounted = false;
    let mut data_mounted = false;
    let mut root_key_loaded = false;
    let mut data_key_loaded = false;
    let mut recovery_key_once: Option<Zeroizing<String>> = None;
    let stage3_res = (|| -> Result<(), String> {
        if let Some(rv) = fde_ctx.as_ref().and_then(|c| c.root_vol.as_ref()) {
            ops.load_tessera_key(&rv.key_id, &rv.uuid, &*rv.vk)?;
            root_key_loaded = true;
        }
        ops.mount_tessera(&resolved.root_dev, &stage_dir)?;
        if let Some(boot_dev) = &resolved.ufs_boot_dev {
            let boot_mp = stage_dir.join("boot");
            ops.mount_ufs(boot_dev, &boot_mp)?;
            boot_mounted = true;
        }
        if let Some(data_dev) = &resolved.data_dev {
            if let Some(dv) = fde_ctx.as_ref().and_then(|c| c.data_vol.as_ref()) {
                ops.load_tessera_key(&dv.key_id, &dv.uuid, &*dv.vk)?;
                data_key_loaded = true;
            }
            let var_mp = stage_dir.join("var");
            ops.mount_tessera(data_dev, &var_mp)?;
            data_mounted = true;
        }

        let payload_str = plan
            .payload_source
            .as_deref()
            .unwrap_or(DEFAULT_PAYLOAD_DIR);
        validate_payload_path(payload_str)?;
        ops.unpack_verified_payload(Path::new(payload_str), &stage_dir)?;

        // Enforce target `/` mode 0755 (prevents Portcullis rejecting policy ancestors under 0775).
        ops.chmod_path(&stage_dir, 0o755)?;

        // Write /etc/fstab (slot-agnostic when A/B enabled; no plain disk swap!)
        let fstab = if plan.enable_ab_roots {
            render_ab_fstab(validation)
        } else {
            render_fstab(validation, dev)
        };
        ops.write_file_atomic(&stage_dir.join("etc/fstab"), fstab.as_bytes(), 0o644)?;

        if resolved.ufs_boot_dev.is_some() {
            let boot_link = stage_dir.join("boot/boot");
            let boot_link_s = boot_link.to_str().ok_or("non-UTF8 /boot symlink")?;
            ops.run_cmd("/bin/ln", &["-sfn", ".", boot_link_s])?;

            let etc_root_toml = stage_dir.join("etc/atrium/opifex/root.toml");
            if ops.path_exists(&etc_root_toml) {
                ops.copy_file_atomic(&etc_root_toml, &stage_dir.join("boot/root.toml"), 0o644)?;
            }
        }
        if plan.enable_ab_roots && resolved.ufs_boot_dev.is_some() {
            let ab_conf = format!(
                "kernel=\"kernel.A\"\nvfs.root.mountfrom=\"tessera:/dev/gpt/{}\"\nvfs.root.mountfrom.options=\"rw\"\n",
                validation.root_gpt_label
            );
            ops.write_file_atomic(
                &stage_dir.join("boot/loader.conf.d/atrium-ab.conf"),
                ab_conf.as_bytes(),
                0o644,
            )?;
        }
        if let Some(ctx) = &fde_ctx {
            let boot_mp = stage_dir.join("boot");
            recovery_key_once = Some(build_and_stage_fde_headers(ctx, hw, ops, &boot_mp)?);
        }

        // Write /etc/rc.conf (dumpdev="NO", atrium_zram_enable="YES", no conditord!)
        let mut rc_conf = render_rc_conf(plan, validation, resolved.zram_backing_dev.as_deref())?;
        check_no_empty_password(ops, &stage_dir)?;
        let parts = base_parts(ops, &stage_dir)?;
        rc_conf.push_str(&render_base_parts_rc(parts));
        ops.write_file_atomic(&stage_dir.join("etc/rc.conf"), rc_conf.as_bytes(), 0o644)?;

        // Write /boot/loader.conf (preserve allowlisted base boot-trust/console tunables + Tessera root)
        let loader_conf_path = stage_dir.join("boot/loader.conf");
        let existing_loader_conf = ops.read_file_optional(&loader_conf_path)?;
        let mut loader_conf = merge_loader_conf(existing_loader_conf.as_deref(), validation, dev);
        check_module_signatures(ops, &stage_dir, parts, &loader_conf)?;
        if parts.app_platform {
            // Memory limits of jails need the kernel's accounting, which only
            // the boot loader can turn on.
            loader_conf.push_str("kern.racct.enable=\"1\"\n");
        }
        if parts.bootfb {
            // FreeBSD's virtio-gpu driver takes the firmware's screen away and
            // gives Atrium none in its place.
            loader_conf.push_str("hint.vtgpu.0.disabled=\"1\"\n");
        }
        ops.write_file_atomic(
            &loader_conf_path,
            loader_conf.as_bytes(),
            0o644,
        )?;

        // Write /etc/atrium/hardware.toml
        let hw_toml = render_hardware_toml(hw, validation, plan.enable_gpu_trial)?;
        ops.write_file_atomic(
            &stage_dir.join("etc/atrium/hardware.toml"),
            hw_toml.as_bytes(),
            0o644,
        )?;

        // Write /var/db/atrium/gpu-trial.state (0600) and oobe-pending.toml (0600)
        let (gpu_driver, _, gpu_eligible) = primary_gpu_choice(hw);
        let gpu_trial_armed =
            plan.enable_gpu_trial && gpu_eligible && gpu_driver != MatchedGpuDriver::BootFbOnly;
        let trial_state = render_gpu_trial_state(gpu_trial_armed, gpu_driver);
        ops.write_file_atomic(
            &stage_dir.join("var/db/atrium/gpu-trial.state"),
            trial_state.as_bytes(),
            0o600,
        )?;

        let oobe_toml = render_oobe_pending_toml(plan, hw, gpu_trial_armed)?;
        ops.write_file_atomic(
            &stage_dir.join("var/db/atrium/oobe-pending.toml"),
            oobe_toml.as_bytes(),
            0o600,
        )?;

        // Run kldxref on the target kernel directory.
        // Note: `opifex refresh-base` talks to the running host's `opifexd` IPC and
        // does not operate offline on a staged root; first-boot `opifexd` refreshes
        // the freshly installed base tree automatically.
        let kdir = stage_dir.join("boot/kernel");
        let kdir_s = kdir.to_str().ok_or("non-UTF8 kernel dir")?;
        ops.run_cmd("/usr/sbin/kldxref", &[kdir_s])?;

        Ok(())
    })();

    if let Err(err) = stage3_res {
        let _ = ops.sync_filesystems();
        if data_mounted {
            let _ = ops.unmount(&stage_dir.join("var"));
        }
        if boot_mounted {
            let _ = ops.unmount(&stage_dir.join("boot"));
        }
        let _ = ops.unmount(&stage_dir);
        let _ = ops.remove_dir_all(&stage_dir);
        if data_key_loaded {
            if let Some(dv) = fde_ctx.as_ref().and_then(|c| c.data_vol.as_ref()) {
                let _ = ops.drop_tessera_key(&dv.key_id);
            }
        }
        if root_key_loaded {
            if let Some(rv) = fde_ctx.as_ref().and_then(|c| c.root_vol.as_ref()) {
                let _ = ops.drop_tessera_key(&rv.key_id);
            }
        }
        return Err(ProtoError::new(ErrorCode::InstallFailed, err));
    }

    // ── Stage 4: Sync, unmount & offline tessera-fsck ───────────────────────
    let fsck_bin = resolve_tool_path(ops, TESSERA_FSCK_CANDIDATES);
    report(
        InstallStage::SyncAndFsck,
        70,
        "Syncing, unmounting, and running offline tessera-fsck before touching ESP/NVRAM",
        vec![format!("Running {fsck_bin} {}", resolved.root_dev)],
    );

    let stage4_res = (|| -> Result<(), String> {
        ops.sync_filesystems()?;
        if data_mounted {
            ops.unmount(&stage_dir.join("var"))?;
            data_mounted = false;
        }
        if boot_mounted {
            ops.unmount(&stage_dir.join("boot"))?;
            boot_mounted = false;
        }
        ops.unmount(&stage_dir)?;
        let _ = ops.remove_dir_all(&stage_dir);
        if data_key_loaded {
            if let Some(dv) = fde_ctx.as_ref().and_then(|c| c.data_vol.as_ref()) {
                ops.drop_tessera_key(&dv.key_id)?;
            }
            data_key_loaded = false;
        }
        if root_key_loaded {
            if let Some(rv) = fde_ctx.as_ref().and_then(|c| c.root_vol.as_ref()) {
                ops.drop_tessera_key(&rv.key_id)?;
            }
            root_key_loaded = false;
        }
        let _ = (data_key_loaded, root_key_loaded);
        // Offline fsck MUST succeed before Stage 5 (ESP) or Stage 6 (NVRAM) is touched!
        if let Some(rv) = fde_ctx.as_ref().and_then(|c| c.root_vol.as_ref()) {
            ops.run_cmd_with_key_fd(fsck_bin, &[&resolved.root_dev], &*rv.vk)?;
        } else {
            ops.run_cmd(fsck_bin, &[&resolved.root_dev])?;
        }
        if let Some(data_dev) = &resolved.data_dev {
            if let Some(dv) = fde_ctx.as_ref().and_then(|c| c.data_vol.as_ref()) {
                ops.run_cmd_with_key_fd(fsck_bin, &[data_dev], &*dv.vk)?;
            } else {
                ops.run_cmd(fsck_bin, &[data_dev])?;
            }
        }
        Ok(())
    })();

    if let Err(err) = stage4_res {
        if data_mounted {
            let _ = ops.unmount(&stage_dir.join("var"));
        }
        if boot_mounted {
            let _ = ops.unmount(&stage_dir.join("boot"));
        }
        let _ = ops.unmount(&stage_dir);
        let _ = ops.remove_dir_all(&stage_dir);
        if data_key_loaded {
            if let Some(dv) = fde_ctx.as_ref().and_then(|c| c.data_vol.as_ref()) {
                let _ = ops.drop_tessera_key(&dv.key_id);
            }
        }
        if root_key_loaded {
            if let Some(rv) = fde_ctx.as_ref().and_then(|c| c.root_vol.as_ref()) {
                let _ = ops.drop_tessera_key(&rv.key_id);
            }
        }
        return Err(ProtoError::new(
            ErrorCode::InstallFailed,
            format!("Stage 4 verification failed (ESP/NVRAM untouched): {err}"),
        ));
    }

    if cancel_flag.load(Ordering::SeqCst) {
        return Err(ProtoError::new(
            ErrorCode::InstallFailed,
            "installation cancelled before Stage 5 bootloader write",
        ));
    }

    // ── Stage 5: Atomic ESP stage (UEFI) or bootcode install (BIOS) ─────────
    report(
        InstallStage::StageBootloader,
        85,
        "Atomically staging bootloader",
        vec![format!("Boot layout: {:?}", validation.boot_layout)],
    );

    stage5_bootloader(validation, dev, &resolved, &hw.arch, ops)
        .map_err(|e| ProtoError::new(ErrorCode::InstallFailed, e))?;

    // ── Stage 6: NVRAM registration (UEFI) ──────────────────────────────────
    report(
        InstallStage::RegisterBootEntry,
        95,
        "Registering boot entry",
        vec!["Finalizing firmware boot registration".into()],
    );

    stage6_register_boot(plan, validation, &resolved, ops)
        .map_err(|e| ProtoError::new(ErrorCode::InstallFailed, e))?;

    *stage_tracker
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(InstallStage::RegisterBootEntry);
    emit(InstallProgress {
        stage: InstallStage::RegisterBootEntry,
        stage_index: 6,
        total_stages: 6,
        percent: 100,
        state: InstallState::Completed,
        message: "Atrium OS installation completed successfully".into(),
        log_lines: vec![
            format!("Root GPT label: {}", validation.root_gpt_label),
            "First boot will complete TPM/Arca enrollment and user OOBE".into(),
        ],
        error: None,
        recovery_key: recovery_key_once.map(|z| (*z).clone()),
    });

    Ok(())
}

fn stage2_partition_and_format(
    plan: &InstallPlan,
    validation: &PlanValidation,
    dev: &str,
    target_table_kind: PartitionTableKind,
    ops: &dyn SystemOps,
    mut fde_ctx: Option<&mut FdeInstallContext>,
) -> Result<ResolvedDevices, String> {
    let sector = u64::from(plan.target_disk.logical_sector_size.max(512));
    let mkfs_bin = resolve_tool_path(ops, MKFS_TESSERA_CANDIDATES);
    validate_gpt_label(&validation.root_gpt_label)?;

    match &plan.strategy {
        PartitionStrategy::GuidedErase { boot_layout } => {
            // Destroy existing partition table (ignore error if disk is blank).
            let _ = ops.run_cmd("/sbin/gpart", &["destroy", "-F", dev]);

            match boot_layout {
                BootLayout::UefiGpt if plan.enable_ab_roots => {
                    ops.run_cmd("/sbin/gpart", &["create", "-s", "gpt", dev])?;
                    let esp_label = validation
                        .layout_preview
                        .iter()
                        .find(|p| matches!(p.role, PlannedPartitionRole::EfiSystem { .. }))
                        .and_then(|p| p.label.as_deref())
                        .unwrap_or("atrium-efi");
                    validate_gpt_label(esp_label)?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &["add", "-t", "efi", "-a", "1m", "-s", "512M", "-l", esp_label, dev],
                    )?;

                    let boot_label = validation
                        .boot_gpt_label
                        .as_deref()
                        .unwrap_or("atrium-boot");
                    validate_gpt_label(boot_label)?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            "512M",
                            "-l",
                            boot_label,
                            dev,
                        ],
                    )?;

                    let root_a_part = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::TesseraRoot)
                        .ok_or("missing TesseraRoot in validated A/B layout")?;
                    let root_a_mib = format!("{}M", root_a_part.size_bytes / (1024 * 1024));
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            &root_a_mib,
                            "-l",
                            &validation.root_gpt_label,
                            dev,
                        ],
                    )?;

                    let root_b_part = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::TesseraRootB)
                        .ok_or("missing TesseraRootB in validated A/B layout")?;
                    let root_b_label = validation
                        .root_b_gpt_label
                        .as_deref()
                        .unwrap_or("atrium-root-b");
                    validate_gpt_label(root_b_label)?;
                    let root_b_mib = format!("{}M", root_b_part.size_bytes / (1024 * 1024));
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            &root_b_mib,
                            "-l",
                            root_b_label,
                            dev,
                        ],
                    )?;

                    let data_part = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::TesseraData)
                        .ok_or("missing TesseraData in validated A/B layout")?;
                    let data_label = validation
                        .data_gpt_label
                        .as_deref()
                        .unwrap_or("atrium-data");
                    validate_gpt_label(data_label)?;
                    let data_mib = format!("{}M", data_part.size_bytes / (1024 * 1024));
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            &data_mib,
                            "-l",
                            data_label,
                            dev,
                        ],
                    )?;

                    let zram_backing_dev = add_gpt_zram_backing_if_planned(validation, dev, ops)?;

                    let esp_dev = format!("/dev/{dev}p1");
                    let boot_dev = format!("/dev/{dev}p2");
                    let root_dev = format!("/dev/{dev}p3");
                    let root_b_dev = format!("/dev/{dev}p4");
                    let data_dev = format!("/dev/{dev}p5");
                    ops.run_cmd("/sbin/newfs_msdos", &["-F", "32", "-c", "1", &esp_dev])?;
                    format_plain_ufs_boot(ops, &boot_dev)?;
                    format_tessera_vol(
                        ops,
                        mkfs_bin,
                        &root_dev,
                        &validation.root_gpt_label,
                        FDE_ROLE_ROOT_A,
                        fde_ctx.as_deref_mut(),
                    )?;
                    let data_label = validation
                        .data_gpt_label
                        .as_deref()
                        .unwrap_or("atrium-data");
                    let data_fde = if fde_ctx.as_ref().is_some_and(|c| c.enable_data_fde) {
                        fde_ctx.as_deref_mut()
                    } else {
                        None
                    };
                    format_tessera_vol(
                        ops,
                        mkfs_bin,
                        &data_dev,
                        data_label,
                        FDE_ROLE_DATA,
                        data_fde,
                    )?;

                    Ok(ResolvedDevices {
                        esp_dev: Some(esp_dev),
                        esp_is_fresh: true,
                        ufs_boot_dev: Some(boot_dev),
                        root_dev,
                        root_b_dev: Some(root_b_dev),
                        data_dev: Some(data_dev),
                        zram_backing_dev,
                    })
                }
                BootLayout::UefiGpt => {
                    ops.run_cmd("/sbin/gpart", &["create", "-s", "gpt", dev])?;
                    let esp_label = validation
                        .layout_preview
                        .iter()
                        .find(|p| matches!(p.role, PlannedPartitionRole::EfiSystem { .. }))
                        .and_then(|p| p.label.as_deref())
                        .unwrap_or("atrium-efi");
                    validate_gpt_label(esp_label)?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &["add", "-t", "efi", "-a", "1m", "-s", "512M", "-l", esp_label, dev],
                    )?;

                    let boot_label = validation
                        .boot_gpt_label
                        .as_deref()
                        .unwrap_or("atrium-boot");
                    validate_gpt_label(boot_label)?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            "512M",
                            "-l",
                            boot_label,
                            dev,
                        ],
                    )?;

                    let root_part = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::TesseraRoot)
                        .ok_or("missing TesseraRoot in validated layout")?;
                    let root_mib = format!("{}M", root_part.size_bytes / (1024 * 1024));
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            &root_mib,
                            "-l",
                            &validation.root_gpt_label,
                            dev,
                        ],
                    )?;

                    let zram_backing_dev = add_gpt_zram_backing_if_planned(validation, dev, ops)?;

                    let esp_dev = format!("/dev/{dev}p1");
                    let boot_dev = format!("/dev/{dev}p2");
                    let root_dev = format!("/dev/{dev}p3");
                    ops.run_cmd("/sbin/newfs_msdos", &["-F", "32", "-c", "1", &esp_dev])?;
                    format_plain_ufs_boot(ops, &boot_dev)?;
                    format_tessera_vol(
                        ops,
                        mkfs_bin,
                        &root_dev,
                        &validation.root_gpt_label,
                        FDE_ROLE_ROOT,
                        fde_ctx.as_deref_mut(),
                    )?;

                    Ok(ResolvedDevices {
                        esp_dev: Some(esp_dev),
                        esp_is_fresh: true,
                        ufs_boot_dev: Some(boot_dev),
                        root_dev,
                        root_b_dev: None,
                        data_dev: None,
                        zram_backing_dev,
                    })
                }
                BootLayout::BiosGpt { .. } => {
                    ops.run_cmd("/sbin/gpart", &["create", "-s", "gpt", dev])?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &["add", "-t", "freebsd-boot", "-a", "4k", "-s", "512K", dev],
                    )?;
                    let boot_label = validation
                        .boot_gpt_label
                        .as_deref()
                        .unwrap_or("atrium-boot");
                    validate_gpt_label(boot_label)?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            "512M",
                            "-l",
                            boot_label,
                            dev,
                        ],
                    )?;
                    let root_part = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::TesseraRoot)
                        .ok_or("missing TesseraRoot in validated layout")?;
                    let root_mib = format!("{}M", root_part.size_bytes / (1024 * 1024));
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-a",
                            "1m",
                            "-s",
                            &root_mib,
                            "-l",
                            &validation.root_gpt_label,
                            dev,
                        ],
                    )?;

                    let zram_backing_dev = add_gpt_zram_backing_if_planned(validation, dev, ops)?;

                    let boot_dev = format!("/dev/{dev}p2");
                    let root_dev = format!("/dev/{dev}p3");
                    format_plain_ufs_boot(ops, &boot_dev)?;
                    format_tessera_vol(
                        ops,
                        mkfs_bin,
                        &root_dev,
                        &validation.root_gpt_label,
                        FDE_ROLE_ROOT,
                        fde_ctx.as_deref_mut(),
                    )?;

                    Ok(ResolvedDevices {
                        esp_dev: None,
                        esp_is_fresh: false,
                        ufs_boot_dev: Some(boot_dev),
                        root_dev,
                        root_b_dev: None,
                        data_dev: None,
                        zram_backing_dev,
                    })
                }
                BootLayout::BiosMbr => {
                    ops.run_cmd("/sbin/gpart", &["create", "-s", "mbr", dev])?;
                    ops.run_cmd("/sbin/gpart", &["add", "-t", "freebsd", "-a", "1m", dev])?;
                    ops.run_cmd("/sbin/gpart", &["set", "-a", "active", "-i", "1", dev])?;
                    let slice = format!("{dev}s1");
                    ops.run_cmd("/sbin/gpart", &["create", "-s", "bsd", &slice])?;
                    ops.run_cmd(
                        "/sbin/gpart",
                        &["add", "-t", "freebsd-ufs", "-s", "512M", "-i", "1", &slice],
                    )?;

                    let root_part = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::TesseraRoot)
                        .ok_or("missing TesseraRoot in BIOS+MBR layout")?;
                    let root_mib = format!("{}M", root_part.size_bytes / (1024 * 1024));
                    ops.run_cmd(
                        "/sbin/gpart",
                        &[
                            "add",
                            "-t",
                            "freebsd-ufs",
                            "-s",
                            &root_mib,
                            "-i",
                            "4",
                            &slice,
                        ],
                    )?;

                    let mut zram_backing_dev = None;
                    if let Some(zp) = validation
                        .layout_preview
                        .iter()
                        .find(|p| p.role == PlannedPartitionRole::ZramBackingGeli)
                    {
                        let z_mib = format!("{}M", zp.size_bytes / (1024 * 1024));
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-swap",
                                "-s",
                                &z_mib,
                                "-i",
                                "2",
                                &slice,
                            ],
                        )?;
                        zram_backing_dev = Some(format!("{slice}b"));
                    }

                    let boot_dev = format!("/dev/{slice}a");
                    let root_dev = format!("/dev/{slice}d");
                    format_plain_ufs_boot(ops, &boot_dev)?;
                    format_tessera_vol(
                        ops,
                        mkfs_bin,
                        &root_dev,
                        &root_dev,
                        FDE_ROLE_ROOT,
                        fde_ctx.as_deref_mut(),
                    )?;

                    Ok(ResolvedDevices {
                        esp_dev: None,
                        esp_is_fresh: false,
                        ufs_boot_dev: Some(boot_dev),
                        root_dev,
                        root_b_dev: None,
                        data_dev: None,
                        zram_backing_dev,
                    })
                }
            }
        }

        PartitionStrategy::DualBootAlongside {
            existing_esp_dev,
            offset_bytes,
            size_bytes,
            ..
        } => {
            validate_part_dev_node(existing_esp_dev)?;
            let start_lba = (offset_bytes / sector).to_string();
            let root_part = validation
                .layout_preview
                .iter()
                .find(|p| p.role == PlannedPartitionRole::TesseraRoot)
                .ok_or("missing TesseraRoot in dual-boot plan")?;
            let root_sectors = (root_part.size_bytes / sector).to_string();
            let _ = size_bytes;
            // NEVER destroy partition table and NEVER format existing ESP!
            ops.run_cmd(
                "/sbin/gpart",
                &[
                    "add",
                    "-t",
                    "freebsd-ufs",
                    "-b",
                    &start_lba,
                    "-s",
                    &root_sectors,
                    "-l",
                    &validation.root_gpt_label,
                    dev,
                ],
            )?;

            let mut zram_backing_dev = None;
            if let Some(zp) = validation
                .layout_preview
                .iter()
                .find(|p| p.role == PlannedPartitionRole::ZramBackingGeli)
            {
                let z_label = zp.label.as_deref().unwrap_or("atrium-zram");
                validate_gpt_label(z_label)?;
                let z_start = (zp.offset_bytes / sector).to_string();
                let z_sectors = (zp.size_bytes / sector).to_string();
                ops.run_cmd(
                    "/sbin/gpart",
                    &[
                        "add",
                        "-t",
                        "freebsd-swap",
                        "-b",
                        &z_start,
                        "-s",
                        &z_sectors,
                        "-l",
                        z_label,
                        dev,
                    ],
                )?;
                zram_backing_dev = Some(format!("gpt/{z_label}"));
            }

            let root_dev = format!("/dev/gpt/{}", validation.root_gpt_label);
            ops.run_cmd(mkfs_bin, &[&root_dev])?;

            Ok(ResolvedDevices {
                esp_dev: Some(format!("/dev/{existing_esp_dev}")),
                esp_is_fresh: false,
                ufs_boot_dev: None,
                root_dev,
                root_b_dev: None,
                data_dev: None,
                zram_backing_dev,
            })
        }

        PartitionStrategy::Custom { boot_layout, .. } => {
            if matches!(boot_layout, BootLayout::BiosMbr) {
                return Err(
                    "custom partitioning is supported only for GPT layouts (UefiGpt / BiosGpt)"
                        .into(),
                );
            }

            let has_preserved = validation.layout_preview.iter().any(|p| {
                matches!(
                    p.role,
                    PlannedPartitionRole::PreserveExisting
                        | PlannedPartitionRole::EfiSystem { format: false }
                )
            });
            if target_table_kind == PartitionTableKind::Empty && !has_preserved {
                ops.run_cmd("/sbin/gpart", &["create", "-s", "gpt", dev])?;
            }

            let mut esp_dev = None;
            let mut esp_is_fresh = false;
            let mut ufs_boot_dev = None;
            let mut root_dev = None;
            let mut root_b_dev = None;
            let mut data_dev = None;
            let mut zram_backing_dev = None;

            for part in &validation.layout_preview {
                let start_lba = (part.offset_bytes / sector).to_string();
                let count_lba = (part.size_bytes / sector).to_string();
                match part.role {
                    PlannedPartitionRole::PreserveExisting => {}
                    PlannedPartitionRole::EfiSystem { format } => {
                        if format {
                            let lbl = part.label.as_deref().unwrap_or("atrium-efi");
                            validate_gpt_label(lbl)?;
                            ops.run_cmd(
                                "/sbin/gpart",
                                &[
                                    "add",
                                    "-t",
                                    "efi",
                                    "-b",
                                    &start_lba,
                                    "-s",
                                    &count_lba,
                                    "-l",
                                    lbl,
                                    dev,
                                ],
                            )?;
                            let d = format!("/dev/gpt/{lbl}");
                            ops.run_cmd("/sbin/newfs_msdos", &["-F", "32", "-c", "1", &d])?;
                            esp_dev = Some(d);
                            esp_is_fresh = true;
                        } else {
                            let ex = part
                                .existing_dev
                                .as_deref()
                                .ok_or("reused ESP missing existing_dev")?;
                            validate_part_dev_node(ex)?;
                            esp_dev = Some(format!("/dev/{ex}"));
                            esp_is_fresh = false;
                        }
                    }
                    PlannedPartitionRole::BiosBoot => {
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-boot",
                                "-b",
                                &start_lba,
                                "-s",
                                &count_lba,
                                dev,
                            ],
                        )?;
                    }
                    PlannedPartitionRole::UfsBoot => {
                        let lbl = part
                            .label
                            .as_deref()
                            .or(validation.boot_gpt_label.as_deref())
                            .unwrap_or("atrium-boot");
                        validate_gpt_label(lbl)?;
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-ufs",
                                "-b",
                                &start_lba,
                                "-s",
                                &count_lba,
                                "-l",
                                lbl,
                                dev,
                            ],
                        )?;
                        let d = format!("/dev/gpt/{lbl}");
                        format_plain_ufs_boot(ops, &d)?;
                        ufs_boot_dev = Some(d);
                    }
                    PlannedPartitionRole::TesseraRoot => {
                        let lbl = part
                            .label
                            .as_deref()
                            .unwrap_or(&validation.root_gpt_label);
                        validate_gpt_label(lbl)?;
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-ufs",
                                "-b",
                                &start_lba,
                                "-s",
                                &count_lba,
                                "-l",
                                lbl,
                                dev,
                            ],
                        )?;
                        let d = format!("/dev/gpt/{lbl}");
                        format_tessera_vol(
                            ops,
                            mkfs_bin,
                            &d,
                            lbl,
                            if plan.enable_ab_roots { FDE_ROLE_ROOT_A } else { FDE_ROLE_ROOT },
                            fde_ctx.as_deref_mut(),
                        )?;
                        root_dev = Some(d);
                    }
                    PlannedPartitionRole::TesseraRootB => {
                        let lbl = part.label.as_deref().unwrap_or("atrium-root-b");
                        validate_gpt_label(lbl)?;
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-ufs",
                                "-b",
                                &start_lba,
                                "-s",
                                &count_lba,
                                "-l",
                                lbl,
                                dev,
                            ],
                        )?;
                        root_b_dev = Some(format!("/dev/gpt/{lbl}"));
                    }
                    PlannedPartitionRole::TesseraData => {
                        let lbl = part.label.as_deref().unwrap_or("atrium-data");
                        validate_gpt_label(lbl)?;
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-ufs",
                                "-b",
                                &start_lba,
                                "-s",
                                &count_lba,
                                "-l",
                                lbl,
                                dev,
                            ],
                        )?;
                        let d = format!("/dev/gpt/{lbl}");
                        let data_fde = if fde_ctx.as_ref().is_some_and(|c| c.enable_data_fde) {
                            fde_ctx.as_deref_mut()
                        } else {
                            None
                        };
                        format_tessera_vol(ops, mkfs_bin, &d, lbl, FDE_ROLE_DATA, data_fde)?;
                        data_dev = Some(d);
                    }
                    PlannedPartitionRole::ZramBackingGeli => {
                        let lbl = part.label.as_deref().unwrap_or("atrium-zram");
                        validate_gpt_label(lbl)?;
                        ops.run_cmd(
                            "/sbin/gpart",
                            &[
                                "add",
                                "-t",
                                "freebsd-swap",
                                "-b",
                                &start_lba,
                                "-s",
                                &count_lba,
                                "-l",
                                lbl,
                                dev,
                            ],
                        )?;
                        zram_backing_dev = Some(format!("gpt/{lbl}"));
                    }
                }
            }

            Ok(ResolvedDevices {
                esp_dev,
                esp_is_fresh,
                ufs_boot_dev,
                root_dev: root_dev.ok_or("custom plan produced no TesseraRoot device")?,
                root_b_dev,
                data_dev,
                zram_backing_dev,
            })
        }
    }
}

fn add_gpt_zram_backing_if_planned(
    validation: &PlanValidation,
    dev: &str,
    ops: &dyn SystemOps,
) -> Result<Option<String>, String> {
    let Some(zp) = validation
        .layout_preview
        .iter()
        .find(|p| p.role == PlannedPartitionRole::ZramBackingGeli)
    else {
        return Ok(None);
    };
    let z_label = zp.label.as_deref().unwrap_or("atrium-zram");
    validate_gpt_label(z_label)?;
    let z_mib = format!("{}M", zp.size_bytes / (1024 * 1024));
    ops.run_cmd(
        "/sbin/gpart",
        &[
            "add",
            "-t",
            "freebsd-swap",
            "-a",
            "1m",
            "-s",
            &z_mib,
            "-l",
            z_label,
            dev,
        ],
    )?;
    Ok(Some(format!("gpt/{z_label}")))
}

fn stage5_bootloader(
    validation: &PlanValidation,
    dev: &str,
    resolved: &ResolvedDevices,
    arch: &str,
    ops: &dyn SystemOps,
) -> Result<(), String> {
    match validation.boot_layout {
        BootLayout::UefiGpt => {
            let esp_dev = resolved
                .esp_dev
                .as_deref()
                .ok_or("UEFI install missing ESP device")?;
            let esp_mp = ops.create_staging_dir("esp")?;
            let res = (|| -> Result<(), String> {
                ops.mount_msdos(esp_dev, &esp_mp)?;
                let loader_src = Path::new("/boot/loader.efi");
                let atrium_loader = esp_mp.join("EFI/atrium/loader.efi");
                ops.copy_file_atomic(loader_src, &atrium_loader, 0o644)?;

                // Write fallback \EFI\BOOT\BOOT{AA64,X64}.EFI ONLY on fresh ESPs or if absent.
                // NEVER touch \EFI\Microsoft\Boot\*.
                let fallback_name = if arch == "aarch64" {
                    "BOOTAA64.EFI"
                } else {
                    "BOOTX64.EFI"
                };
                let fallback_dst = esp_mp.join("EFI/BOOT").join(fallback_name);
                if resolved.esp_is_fresh || !ops.path_exists(&fallback_dst) {
                    ops.copy_file_atomic(loader_src, &fallback_dst, 0o644)?;
                }
                if resolved.ufs_boot_dev.is_some() {
                    ops.write_file_atomic(
                        &esp_mp.join("efi/freebsd/loader.env"),
                        b"currdev=\"disk0p2:\"\n",
                        0o644,
                    )?;
                }
                ops.sync_filesystems()?;
                Ok(())
            })();
            let umount_res = ops.unmount(&esp_mp);
            let _ = ops.remove_dir_all(&esp_mp);
            res?;
            umount_res
        }
        BootLayout::BiosGpt { set_active_pmbr } => {
            ops.run_cmd(
                "/sbin/gpart",
                &[
                    "bootcode",
                    "-b",
                    "/boot/pmbr",
                    "-p",
                    "/boot/gptboot",
                    "-i",
                    "1",
                    dev,
                ],
            )?;
            if set_active_pmbr {
                ops.run_cmd("/sbin/gpart", &["set", "-a", "active", dev])?;
            }
            Ok(())
        }
        BootLayout::BiosMbr => {
            ops.run_cmd("/sbin/gpart", &["bootcode", "-b", "/boot/boot0", dev])?;
            let slice = format!("{dev}s1");
            ops.run_cmd("/sbin/gpart", &["bootcode", "-b", "/boot/boot", &slice])?;
            Ok(())
        }
    }
}

/// Parse `BootOrder: 0001, 0002` tokens from `efibootmgr` output.
pub fn parse_efibootmgr_boot_order(stdout: &str) -> Vec<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("BootOrder:") {
            return rest
                .split(',')
                .map(str::trim)
                .filter(|t| t.len() == 4 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|t| t.to_ascii_uppercase())
                .collect();
        }
    }
    Vec::new()
}

/// Parse the 4-hex-digit boot entry number for an `Atrium` entry from `efibootmgr` output
/// (e.g. `Boot0005* Atrium` or `+Boot0005* Atrium`).
pub fn parse_efibootmgr_atrium_bootnum(stdout: &str) -> Option<String> {
    let mut found = None;
    for line in stdout.lines() {
        let trimmed = line.trim().trim_start_matches('+');
        if let Some(after_boot) = trimmed.strip_prefix("Boot") {
            if after_boot.len() >= 4 && after_boot[..4].bytes().all(|b| b.is_ascii_hexdigit()) {
                let code = after_boot[..4].to_ascii_uppercase();
                let rest = after_boot[4..].trim_start_matches('*').trim();
                if rest == "Atrium" || rest.starts_with("Atrium ") || rest.starts_with("Atrium\t") {
                    found = Some(code);
                }
            }
        }
    }
    found
}

fn stage6_register_boot(
    plan: &InstallPlan,
    validation: &PlanValidation,
    resolved: &ResolvedDevices,
    ops: &dyn SystemOps,
) -> Result<(), String> {
    if validation.boot_layout != BootLayout::UefiGpt {
        return Ok(());
    }
    let esp_dev = resolved
        .esp_dev
        .as_deref()
        .ok_or("UEFI NVRAM registration missing ESP device")?;

    let (preserve_boot_order, boot_next_once) = match plan.strategy {
        PartitionStrategy::DualBootAlongside {
            preserve_boot_order,
            boot_next_once,
            ..
        } => (preserve_boot_order, boot_next_once),
        _ => (false, false),
    };

    // Snapshot existing BootOrder before `-c` prepends the new Atrium entry.
    let prior_order = if preserve_boot_order {
        ops.run_cmd("/usr/sbin/efibootmgr", &[])
            .map(|out| parse_efibootmgr_boot_order(&out))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    // Always pass `-a` so the newly created Atrium boot entry is active!
    let loader_spec = format!("{esp_dev}:/efi/atrium/loader.efi");
    let create_out = ops.run_cmd(
        "/usr/sbin/efibootmgr",
        &["-a", "-c", "-l", &loader_spec, "-L", "Atrium"],
    )?;

    if preserve_boot_order || boot_next_once {
        let new_num = parse_efibootmgr_atrium_bootnum(&create_out).or_else(|| {
            ops.run_cmd("/usr/sbin/efibootmgr", &[])
                .ok()
                .and_then(|out| parse_efibootmgr_atrium_bootnum(&out))
        });

        if let Some(num) = new_num {
            if preserve_boot_order && !prior_order.is_empty() {
                let mut order = prior_order;
                if !order.iter().any(|e| e == &num) {
                    order.push(num.clone());
                }
                let csv = order.join(",");
                ops.run_cmd("/usr/sbin/efibootmgr", &["-o", &csv])?;
            }
            if boot_next_once {
                ops.run_cmd("/usr/sbin/efibootmgr", &["-n", "-b", &num])?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disks::MockDiskProbe;
    use crate::probe::MockHardwareProbe;
    use conditor_proto::{
        validate_plan_invariants, UserAccountConfig, WorkPersonaConfig,
    };

    fn make_plan(disk: &DiskIdentity, strategy: PartitionStrategy) -> InstallPlan {
        InstallPlan {
            target_disk: disk.clone(),
            strategy,
            account: UserAccountConfig {
                username: "alice".into(),
                full_name: "Alice".into(),
                hostname: "atrium-test".into(),
                timezone: "UTC".into(),
                keymap: "us".into(),
                use_24h_clock: true,
                work_persona: Some(WorkPersonaConfig {
                    name: "work".into(),
                    color_token: "teal".into(),
                }),
                enable_scratch_workspace: false,
            },
            enable_gpu_trial: true,
            zram_geli_backing_bytes: None,
            payload_source: Some("/atrium/install-payload".into()),
            enable_ab_roots: false,
            fde: None,
        }
    }

    #[test]
    fn ab_roots_6_stage_mock_install_provisions_slot_agnostic_configs_and_fscks_data() {
        let hw = MockHardwareProbe::default_uefi().report;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let mut plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        plan.enable_ab_roots = true;
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid, "errors: {:?}", validation.errors);
        assert_eq!(validation.layout_preview.len(), 5);
        assert!(validation.boot_gpt_label.is_some());
        assert!(validation.root_b_gpt_label.is_some());
        assert!(validation.data_gpt_label.is_some());

        let ops = MockSystemOps::new().with_existing_path("etc/atrium/opifex/root.toml");
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        let mut events = Vec::new();
        execute_install_pipeline(
            &plan,
            &validation,
            &hw,
            &disk_probe,
            &ops,
            &cancel,
            &tracker,
            |ev| events.push(ev),
        )
        .unwrap();
        assert_eq!(events.last().unwrap().state, InstallState::Completed);

        let fstab = ops.written_file("etc/fstab").unwrap();
        assert!(!fstab.contains("\t/\ttessera"));
        assert!(fstab.contains(&format!("/dev/gpt/{}\t/boot\tufs", validation.boot_gpt_label.as_ref().unwrap())));
        assert!(fstab.contains(&format!("/dev/gpt/{}\t/var\ttessera", validation.data_gpt_label.as_ref().unwrap())));

        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(rc.contains("root_rw_mount=\"NO\""));
        assert!(rc.contains("atrium_root_rw_enable=\"YES\""));
        assert!(rc.contains("atrium_ab_commit_enable=\"YES\""));

        let ab = ops.written_file("boot/loader.conf.d/atrium-ab.conf").unwrap();
        assert!(ab.contains("kernel=\"kernel.A\""));
        assert!(ab.contains(&format!(
            "vfs.root.mountfrom=\"tessera:/dev/gpt/{}\"",
            validation.root_gpt_label
        )));
        assert_eq!(
            ops.written_file("efi/freebsd/loader.env").as_deref(),
            Some("currdev=\"disk0p2:\"\n")
        );
        let rec = ops.recorded_ops();
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("tessera-fsck") && a == &vec!["/dev/nda0p3".to_string()])));
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("tessera-fsck") && a == &vec!["/dev/nda0p5".to_string()])));
    }

    #[test]
    fn full_6_stage_mock_install_writes_all_configs_and_sets_0755() {
        let hw = MockHardwareProbe::default_uefi().report;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid);

        let ops = MockSystemOps::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        let mut events = Vec::new();

        execute_install_pipeline(
            &plan,
            &validation,
            &hw,
            &disk_probe,
            &ops,
            &cancel,
            &tracker,
            |ev| events.push(ev),
        )
        .unwrap();

        // All 6 stages + final Completed event emitted
        assert_eq!(events.last().unwrap().state, InstallState::Completed);
        assert_eq!(events.last().unwrap().percent, 100);

        // Verify / mode 0755 enforced
        assert!(ops
            .recorded_ops()
            .iter()
            .any(|op| matches!(op, RecordedOp::Chmod(p, 0o755) if p.to_string_lossy().contains("root"))));

        // Verify /etc/fstab has GPT label and NO plain disk swap
        let fstab = ops.written_file("etc/fstab").unwrap();
        assert!(fstab.contains(&format!("/dev/gpt/{}", validation.root_gpt_label)));
        assert!(!fstab.contains("\tswap\t"));

        // Verify /etc/rc.conf sets dumpdev="NO", atrium_zram_enable="YES", bootless update daemons, no conditord
        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(rc.contains("dumpdev=\"NO\""));
        assert!(rc.contains("atrium_zram_enable=\"YES\""));
        assert!(rc.contains("atrium_gpu_trial_enable=\"YES\""));
        assert!(rc.contains("atrium_ab_commit_enable=\"YES\""));
        assert!(rc.contains("atrium_liveupd_enable=\"YES\""));
        assert!(!rc.contains("conditord"));

        let lc = ops.written_file("boot/loader.conf").unwrap();
        assert!(lc.contains("tessera_fs_load=\"YES\""));
        assert!(lc.contains("atrium_ksig_load=\"YES\""));
        assert!(lc.contains(&format!(
            "vfs.root.mountfrom=\"tessera:/dev/gpt/{}\"",
            validation.root_gpt_label
        )));
        assert!(lc.contains("vfs.root.mountfrom.options=\"rw\""));

        // Verify hardware.toml & oobe-pending.toml & gpu-trial.state
        let hwt = ops.written_file("etc/atrium/hardware.toml").unwrap();
        assert!(hwt.contains("native_driver = \"atrium_virtio_gpu\""));
        assert!(hwt.contains("trial_eligible = true"));

        let trial = ops.written_file("var/db/atrium/gpu-trial.state").unwrap();
        assert!(trial.contains("schema = 1\n"));
        assert!(trial.contains("state = \"armed\"\n"));
        assert!(trial.contains("driver = \"atrium_virtio_gpu\"\n"));

        let oobe = ops.written_file("var/db/atrium/oobe-pending.toml").unwrap();
        assert!(oobe.contains("username = \"alice\""));
        assert!(oobe.contains("name = \"work\""));

        // Verify ESP staged and efibootmgr called
        assert!(ops.touched_esp_or_nvram());
    }

    #[test]
    fn fsck_failure_aborts_before_touching_esp_or_nvram() {
        let hw = MockHardwareProbe::default_uefi().report;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid);

        let ops = MockSystemOps::new().with_fail_fsck();
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));

        let err = execute_install_pipeline(
            &plan,
            &validation,
            &hw,
            &disk_probe,
            &ops,
            &cancel,
            &tracker,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InstallFailed);
        assert!(err.message.contains("ESP/NVRAM untouched"));
        assert!(
            !ops.touched_esp_or_nvram(),
            "Stage 5/6 MUST NOT run when Stage 4 tessera-fsck fails!"
        );
    }

    #[test]
    fn sha256_manifest_parser_rejects_traversal_and_bad_hex() {
        let good = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  base.txz\n";
        assert_eq!(parse_sha256_manifest(good).unwrap().len(), 1);

        let traversal =
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  ../etc/passwd\n";
        assert!(parse_sha256_manifest(traversal).is_err());

        let bad_hex = "not-a-hash  base.txz\n";
        assert!(parse_sha256_manifest(bad_hex).is_err());
    }

    #[test]
    fn zram_backing_emits_no_eli_suffix_and_runs_for_bios_and_dualboot() {
        let hw = MockHardwareProbe::default_uefi().report;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();

        // 1. GuidedErase::BiosGpt with zram GELI backing + /usr/local/bin tool resolution
        let mut bios_gpt_plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::BiosGpt {
                    set_active_pmbr: false,
                },
            },
        );
        bios_gpt_plan.zram_geli_backing_bytes = Some(1024 * 1024 * 1024);
        let validation = validate_plan_invariants(&bios_gpt_plan, target, &hw.firmware);
        assert!(validation.valid, "errors: {:?}", validation.errors);

        let ops = MockSystemOps::new()
            .with_existing_path("/usr/local/bin/mkfs-tessera")
            .with_existing_path("/usr/local/bin/tessera-fsck");
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        execute_install_pipeline(
            &bios_gpt_plan,
            &validation,
            &hw,
            &disk_probe,
            &ops,
            &cancel,
            &tracker,
            |_| {},
        )
        .unwrap();

        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(
            rc.contains("atrium_zram_backing=\"gpt/atrium-zram-"),
            "expected gpt/atrium-zram-... in rc.conf, got:\n{rc}"
        );
        assert!(rc.contains("atrium_ab_commit_enable=\"YES\""));
        assert!(rc.contains("atrium_liveupd_enable=\"YES\""));
        assert!(
            !rc.contains(".eli"),
            "rc.conf must NOT emit double .eli suffix; atrium-zram appends .eli itself:\n{rc}"
        );
        let lc = ops.written_file("boot/loader.conf").unwrap();
        assert!(lc.contains("tessera_fs_load=\"YES\""));
        assert!(lc.contains("vfs.root.mountfrom=\"tessera:/dev/gpt/"));
        assert!(lc.contains("atrium_ksig_load=\"YES\""));
        assert!(lc.contains("vfs.root.mountfrom.options=\"rw\""));
        let recorded = ops.recorded_ops();
        assert!(recorded
            .iter()
            .any(|op| matches!(op, RecordedOp::Cmd(p, _) if p == "/usr/local/bin/mkfs-tessera")));
        assert!(recorded
            .iter()
            .any(|op| matches!(op, RecordedOp::Cmd(p, _) if p == "/usr/local/bin/tessera-fsck")));
        assert!(!recorded
            .iter()
            .any(|op| matches!(op, RecordedOp::Cmd(p, _) if p.contains("opifex"))));

        // 2. GuidedErase::BiosMbr with zram GELI backing uses slice b (nda0s1b)
        let mut mbr_plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::BiosMbr,
            },
        );
        mbr_plan.zram_geli_backing_bytes = Some(1024 * 1024 * 1024);
        let mbr_val = validate_plan_invariants(&mbr_plan, target, &hw.firmware);
        assert!(mbr_val.valid, "errors: {:?}", mbr_val.errors);
        let mbr_ops = MockSystemOps::new();
        execute_install_pipeline(
            &mbr_plan,
            &mbr_val,
            &hw,
            &disk_probe,
            &mbr_ops,
            &cancel,
            &tracker,
            |_| {},
        )
        .unwrap();
        let mbr_rc = mbr_ops.written_file("etc/rc.conf").unwrap();
        assert!(mbr_rc.contains("atrium_zram_backing=\"nda0s1b\""));
        assert!(!mbr_rc.contains(".eli"));
        let mbr_lc = mbr_ops.written_file("boot/loader.conf").unwrap();
        assert!(mbr_lc.contains("tessera_fs_load=\"YES\""));
        assert!(mbr_lc.contains("vfs.root.mountfrom=\"tessera:/dev/nda0s1d\""));
        assert!(mbr_lc.contains("atrium_ksig_load=\"YES\""));
        assert!(mbr_lc.contains("vfs.root.mountfrom.options=\"rw\""));
    }

    #[test]
    fn custom_on_empty_disk_creates_gpt_and_matches_fstab_root_label() {
        let gib = 1024 * 1024 * 1024u64;
        let hw = MockHardwareProbe::default_uefi().report;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();

        let plan = make_plan(
            &target.identity,
            PartitionStrategy::Custom {
                boot_layout: BootLayout::UefiGpt,
                partitions: vec![
                    conditor_proto::PlannedPartition {
                        role: PlannedPartitionRole::EfiSystem { format: true },
                        label: Some("custom-efi".into()),
                        offset_bytes: conditor_proto::ALIGNMENT_BYTES,
                        size_bytes: conditor_proto::MIN_ESP_NEW_BYTES,
                        existing_dev: None,
                    },
                    conditor_proto::PlannedPartition {
                        role: PlannedPartitionRole::TesseraRoot,
                        label: Some("custom-root".into()),
                        offset_bytes: conditor_proto::ALIGNMENT_BYTES + conditor_proto::MIN_ESP_NEW_BYTES,
                        size_bytes: 32 * gib,
                        existing_dev: None,
                    },
                ],
            },
        );
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid, "errors: {:?}", validation.errors);
        assert_eq!(validation.root_gpt_label, "custom-root");

        let ops = MockSystemOps::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        execute_install_pipeline(&plan, &validation, &hw, &disk_probe, &ops, &cancel, &tracker, |_| {})
            .unwrap();

        // Must have created GPT on the Empty disk before adding partitions
        let recorded = ops.recorded_ops();
        assert!(recorded.iter().any(|op| matches!(
            op,
            RecordedOp::Cmd(p, a) if p == "/sbin/gpart" && a == &["create", "-s", "gpt", "nda0"]
        )));
        let fstab = ops.written_file("etc/fstab").unwrap();
        assert!(fstab.contains("/dev/gpt/custom-root\t/\ttessera"));
    }

    #[test]
    fn dual_boot_efibootmgr_keeps_active_preserves_order_and_sets_bootnext() {
        let gib = 1024 * 1024 * 1024u64;
        let hw = MockHardwareProbe::default_uefi().report;
        let base_mock = MockDiskProbe::default_dual_disk();
        let mut nvme = base_mock.disks[1].clone();
        nvme.identity.size_bytes = 128 * gib;
        nvme.table_kind = PartitionTableKind::Gpt;
        nvme.partitions = vec![conditor_proto::PartitionInfo {
            index: 1,
            dev_node: "nda0p1".into(),
            label: Some("EFI".into()),
            part_type: "efi".into(),
            offset_bytes: conditor_proto::ALIGNMENT_BYTES,
            size_bytes: 260 * 1024 * 1024,
            detected_os: conditor_proto::DetectedOs::EfiSystemPartition {
                has_microsoft_boot: true,
                has_atrium_boot: false,
                has_freebsd_boot: false,
                free_bytes: Some(180 * 1024 * 1024),
            },
            mounted_at: None,
            active_swap: false,
        }];
        nvme.free_regions = vec![conditor_proto::FreeRegion {
            offset_bytes: 61 * gib,
            size_bytes: 66 * gib,
        }];

        let probe = MockDiskProbe {
            disks: vec![base_mock.disks[0].clone(), nvme.clone()],
        };
        let mut plan = make_plan(
            &nvme.identity,
            PartitionStrategy::DualBootAlongside {
                existing_esp_dev: "nda0p1".into(),
                offset_bytes: 61 * gib,
                size_bytes: 64 * gib,
                preserve_boot_order: true,
                boot_next_once: true,
            },
        );
        plan.zram_geli_backing_bytes = Some(1024 * 1024 * 1024);
        let validation = validate_plan_invariants(&plan, &nvme, &hw.firmware);
        assert!(validation.valid, "errors: {:?}", validation.errors);

        let ops = MockSystemOps::new()
            .with_cmd_output(
                "/usr/sbin/efibootmgr -a -c",
                "BootOrder: 0005, 0001, 0002\n+Boot0005* Atrium\n Boot0001* Windows Boot Manager\n Boot0002* Ubuntu\n",
            )
            .with_cmd_output(
                "/usr/sbin/efibootmgr ",
                "BootOrder: 0001, 0002\n Boot0001* Windows Boot Manager\n Boot0002* Ubuntu\n",
            );

        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        execute_install_pipeline(&plan, &validation, &hw, &probe, &ops, &cancel, &tracker, |_| {})
            .unwrap();

        let recorded = ops.recorded_ops();
        // 1. Entry created ACTIVE (`-a -c`)
        assert!(recorded.iter().any(|op| matches!(
            op,
            RecordedOp::Cmd(p, a) if p == "/usr/sbin/efibootmgr" && a.contains(&"-a".into()) && a.contains(&"-c".into())
        )));
        // 2. Prior BootOrder preserved with new Atrium entry appended (`-o 0001,0002,0005`)
        assert!(recorded.iter().any(|op| matches!(
            op,
            RecordedOp::Cmd(p, a) if p == "/usr/sbin/efibootmgr" && a == &["-o", "0001,0002,0005"]
        )));
        // 3. BootNext set to 0005 (`-n -b 0005`)
        assert!(recorded.iter().any(|op| matches!(
            op,
            RecordedOp::Cmd(p, a) if p == "/usr/sbin/efibootmgr" && a == &["-n", "-b", "0005"]
        )));
        // 4. DualBoot zram backing partition created and written to rc.conf without `.eli`
        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(rc.contains("atrium_zram_backing=\"gpt/atrium-zram-"));
        assert!(!rc.contains(".eli"));
    }

    #[test]
    fn merge_loader_conf_preserves_boot_trust_and_filters_unsafe_tunables() {
        let hw = MockHardwareProbe::default_uefi().report;
        let disks = MockDiskProbe::default_dual_disk().list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid);
        let existing = "\
            # comment\n\
            kernel=\"kernel\"\n\
            console=\"comconsole,efi\"\n\
            kern.klp.boot_keys=\"deadbeef:04cafe\"\n\
            kern.kld.require_sig=\"1\"\n\
            boot_single=\"YES\"\n\
            kern.securelevel=\"-1\"\n\
            vfs.root.mountfrom=\"ufs:/dev/gpt/wrong\"\n";
        let merged = merge_loader_conf(Some(existing), &validation, "nda0");
        assert!(merged.contains("kernel=\"kernel\"\n"));
        assert!(merged.contains("console=\"comconsole,efi\"\n"));
        assert!(merged.contains("kern.klp.boot_keys=\"deadbeef:04cafe\"\n"));
        assert!(merged.contains("kern.kld.require_sig=\"1\"\n"));
        assert!(merged.contains("kern.sched.name=\"Laminar\"\n"));
        assert!(merged.contains(&format!(
            "vfs.root.mountfrom=\"tessera:/dev/gpt/{}\"\n",
            validation.root_gpt_label
        )));
        assert!(!merged.contains("boot_single"));
        assert!(!merged.contains("kern.securelevel"));
        assert!(!merged.contains("ufs:/dev/gpt/wrong"));
    }

    #[test]
    fn rc_conf_includes_atrium_devfs_rulesets_when_present() {
        let hw = MockHardwareProbe::default_uefi().report;
        let probe = MockDiskProbe::default_dual_disk();
        let disks = probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid);

        let ops = MockSystemOps::new().with_existing_path("usr/local/etc/atrium/devfs.rules");
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        execute_install_pipeline(&plan, &validation, &hw, &probe, &ops, &cancel, &tracker, |_| {})
            .unwrap();

        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(rc.contains("devfs_load_rulesets=\"YES\"\n"));
        assert!(rc.contains(
            "devfs_rulesets=\"/etc/defaults/devfs.rules /etc/devfs.rules /usr/local/etc/atrium/devfs.rules\"\n"
        ));
    }

    /// An install onto the mock whose unpacked base holds `paths` and, when
    /// given, this `/etc/master.passwd`.
    fn install_with_base(paths: &[&str], passwd: Option<&str>) -> (Result<(), ProtoError>, MockSystemOps) {
        install_with_base_files(paths, passwd, None)
    }

    fn install_with_base_files(
        paths: &[&str],
        passwd: Option<&str>,
        loader_conf: Option<&str>,
    ) -> (Result<(), ProtoError>, MockSystemOps) {
        let hw = MockHardwareProbe::default_uefi().report;
        let probe = MockDiskProbe::default_dual_disk();
        let disks = probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase { boot_layout: BootLayout::UefiGpt },
        );
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        let ops = paths.iter().fold(MockSystemOps::new(), |o, p| o.with_existing_path(*p));
        for (path, text) in [("etc/master.passwd", passwd), ("boot/loader.conf", loader_conf)] {
            if let Some(text) = text {
                ops.files.lock().unwrap().insert(Path::new("/mock/stage/root-0").join(path), text.as_bytes().to_vec());
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        let r = execute_install_pipeline(&plan, &validation, &hw, &probe, &ops, &cancel, &tracker, |_| {});
        (r.map(|_| ()), ops)
    }

    const PLATFORM_SCRIPTS: &[&str] = &[
        "usr/local/etc/rc.d/atrium-platform",
        "usr/local/etc/rc.d/atrium-jaild",
        "usr/local/etc/rc.d/atrium-dispensatord",
        "usr/local/etc/rc.d/atrium-volumes",
        "usr/local/etc/rc.d/atrium-portcullisd-daemon",
        "usr/local/etc/rc.d/portcullisd",
        "usr/local/etc/rc.d/atrium-opifexd",
    ];

    #[test]
    fn a_base_with_the_app_platform_starts_it_at_boot() {
        let mut paths = PLATFORM_SCRIPTS.to_vec();
        paths.extend([
            "usr/local/etc/atrium/devfs.rules",
            "usr/local/etc/atrium/pf.conf",
            "boot/kernel/hospes_trap.ko",
        ]);
        let (r, ops) = install_with_base(&paths, Some("root:*:0:0::0:0:Charlie &:/root:/bin/sh\n"));
        r.unwrap();
        let rc = ops.written_file("etc/rc.conf").unwrap();
        for line in [
            "atrium_jaild_enable=\"YES\"",
            "atrium_dispensatord_enable=\"YES\"",
            "atrium_volumes_enable=\"YES\"",
            "atrium_portcullisd_daemon_enable=\"YES\"",
            "portcullisd_enable=\"YES\"",
            "atrium_opifexd_enable=\"YES\"",
            "kld_list=\"${kld_list} hospes_trap\"",
            "devfs_load_rulesets=\"NO\"",
            "pf_enable=\"YES\"",
            "pf_rules=\"/usr/local/etc/atrium/pf.conf\"",
        ] {
            assert_eq!(rc.lines().filter(|l| *l == line).count(), 1, "{line}");
        }
        let loader = ops.written_file("boot/loader.conf").unwrap();
        assert!(loader.contains("kern.racct.enable=\"1\"\n"));
        assert!(!loader.contains("hospes_trap"), "the module is loaded where its signature is checked");
    }

    #[test]
    fn a_base_with_the_login_screen_starts_it_at_boot() {
        let login: Vec<String> = LOGIN_SCREEN_SERVICES.iter().map(|(f, _)| format!("usr/local/etc/rc.d/{f}")).collect();
        let mut paths = PLATFORM_SCRIPTS.to_vec();
        paths.push("boot/kernel/atrium_bootfb.ko");
        paths.extend(login.iter().map(String::as_str));
        let (r, ops) = install_with_base(&paths, None);
        r.unwrap();
        let rc = ops.written_file("etc/rc.conf").unwrap();
        for line in [
            "atrium_platform_enable=\"YES\"",
            "atrium_portcullisd_bootstrap_enable=\"YES\"",
            "atrium_net_enable=\"YES\"",
            "atrium_netconf_enable=\"YES\"",
            "atrium_tactus_console_enable=\"YES\"",
            "local_unbound_enable=\"YES\"",
            "kld_list=\"${kld_list} hidraw\"",
            "kld_list=\"${kld_list} atrium_bootfb\"",
            "moused_nondefault_enable=\"NO\"",
        ] {
            assert_eq!(rc.lines().filter(|l| *l == line).count(), 1, "{line}");
        }
        let loader = ops.written_file("boot/loader.conf").unwrap();
        assert!(loader.contains("hint.vtgpu.0.disabled=\"1\"\n") && !loader.contains("atrium_bootfb"));
        // Half of it, or without what starts it: refused before the disk boots.
        for bad in [&paths[..paths.len() - 1], &paths[PLATFORM_SCRIPTS.len() + 1..]] {
            let (r, ops) = install_with_base(bad, None);
            assert!(r.unwrap_err().message.contains("login screen"));
            assert!(!ops.touched_esp_or_nvram());
        }
    }

    #[test]
    fn the_trap_module_joins_modules_listed_before_and_after() {
        let ours = render_base_parts_rc(BaseParts { hospes_trap: true, ..Default::default() });
        let rc = format!("kld_list=\"first\"\n{ours}kld_list=\"${{kld_list}} last\"\necho $kld_list\n");
        let out = std::process::Command::new("sh").args(["-eu", "-c", &rc]).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "first hospes_trap last\n");
    }

    #[test]
    fn a_base_without_the_app_platform_turns_nothing_of_it_on() {
        let (r, ops) = install_with_base(&[], None);
        r.unwrap();
        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(!rc.contains("jaild") && !rc.contains("opifexd") && !rc.contains("kld_list"));
        assert!(!ops.written_file("boot/loader.conf").unwrap().contains("racct"));
    }

    #[test]
    fn a_base_that_wants_signed_modules_must_carry_the_signatures_apps_need() {
        let root = Path::new("/mock/stage/root-0");
        let parts = BaseParts { devfs_rules: true, app_platform: true, pf_rules: true, hospes_trap: true, login_screen: false, bootfb: true };
        let want = "kern.kld.require_sig=\"1\"\n";
        let kos = ["nullfs", "pf", "hospes_trap", "atrium_bootfb"]; // unionfs built into the kernel
        let bare = kos.iter().fold(MockSystemOps::new(), |o, m| o.with_existing_path(format!("boot/kernel/{m}.ko")));
        let e = check_module_signatures(&bare, root, parts, want).unwrap_err();
        assert!(e.ends_with(": nullfs, pf, hospes_trap, atrium_bootfb"), "{e}");
        for off in ["", "kern.kld.require_sig=\"0\"\n"] {
            check_module_signatures(&bare, root, parts, off).unwrap();
        }
        check_module_signatures(&bare, root, BaseParts::default(), want).unwrap();
        let signed = kos.iter().fold(bare, |o, m| o.with_existing_path(format!("boot/kernel/{m}.ko.sig")));
        check_module_signatures(&signed, root, parts, want).unwrap();
    }

    #[test]
    fn an_account_anyone_can_log_in_to_stops_the_install_before_the_esp() {
        for bad in ["root::0:0::0:0:Charlie &:/root:/bin/sh\n", "# x\nroot:*:0:0::0:0::/root:/bin/sh\ntoor::0:0::0:0::/root:\n"] {
            let (r, ops) = install_with_base(&[], Some(bad));
            assert!(r.unwrap_err().message.contains("empty password"), "{bad}");
            assert!(!ops.touched_esp_or_nvram());
        }
        let ok = "#root::0\nroot:*:0:0::0:0::/root:/bin/sh\nnobody::65534:65534::0:0::/:/usr/sbin/nologin\n";
        install_with_base(&[], Some(ok)).0.unwrap();
    }

    #[test]
    fn an_install_from_an_unsigned_base_stops_before_the_esp() {
        let mut paths = PLATFORM_SCRIPTS.to_vec();
        paths.push("boot/kernel/nullfs.ko");
        let passwd = Some("root:*:0:0::0:0::/root:/bin/sh\n");
        let (r, ops) = install_with_base_files(&paths, passwd, Some("kern.kld.require_sig=\"1\"\n"));
        assert!(r.unwrap_err().message.contains("nullfs"));
        assert!(!ops.touched_esp_or_nvram());
        let (r, _) = install_with_base_files(&paths, passwd, None);
        r.unwrap();
    }

    #[test]
    fn half_an_app_platform_stops_the_install_before_the_esp() {
        let (r, ops) = install_with_base(&PLATFORM_SCRIPTS[..6], Some("root:*:0:0::0:0::/root:/bin/sh\n"));
        let e = r.unwrap_err();
        assert!(e.message.contains("atrium-opifexd"), "{}", e.message);
        assert!(!ops.touched_esp_or_nvram());
    }

    #[test]
    fn fde_hardened_ufs_boot_and_sealed_install_checks_no_su_no_secret_leak() {
        let mut hw = MockHardwareProbe::default_uefi().report;
        hw.tpm.tier = TpmTier::N;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let mut plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        plan.enable_ab_roots = true;
        plan.fde = Some(conditor_proto::FdePlan {
            mode: FdeMode::Passphrase,
            enc_suite: FDE_SUITE_XAES_256_GCM,
            passphrase: Some("super-secret-passphrase-99".into()),
            pin: None,
            require_root_fde: true,
            enable_data_fde: true,
        });
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid, "errors: {:?}", validation.errors);

        let ops = MockSystemOps::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        let mut events = Vec::new();
        execute_install_pipeline(
            &plan,
            &validation,
            &hw,
            &disk_probe,
            &ops,
            &cancel,
            &tracker,
            |ev| events.push(ev),
        )
        .unwrap();

        let rec = ops.recorded_ops();
        // Plain UFS /boot: NO -U Soft Updates and NO -j!
        let newfs_cmds: Vec<_> = rec
            .iter()
            .filter_map(|op| match op {
                RecordedOp::Cmd(p, a) if p == "/sbin/newfs" => Some(a),
                _ => None,
            })
            .collect();
        assert!(!newfs_cmds.is_empty());
        for args in newfs_cmds {
            assert!(!args.iter().any(|a| a == "-U" || a == "-j"), "newfs args: {args:?}");
        }
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::Cmd(p, a) if p == "/sbin/tunefs" && a.len() >= 2 && a[0] == "-n" && a[1] == "disable")));

        // No passphrase leak in any recorded command or config file
        for op in &rec {
            if let RecordedOp::Cmd(p, a) = op {
                assert!(!p.contains("super-secret") && !a.iter().any(|x| x.contains("super-secret")));
            }
        }

        // /etc/fstab mounts /boot ro,noatime pass 2; rc.conf disables entropy/bg_fsck & sets fsck_y
        let fstab = ops.written_file("etc/fstab").unwrap();
        assert!(fstab.contains("\t/boot\tufs\tro,noatime\t0\t2\n"), "fstab:\n{fstab}");
        let rc = ops.written_file("etc/rc.conf").unwrap();
        assert!(rc.contains("entropy_boot_file=\"NO\"\n"));
        assert!(rc.contains("background_fsck=\"NO\"\n"));
        assert!(rc.contains("fsck_y_enable=\"YES\"\n"));

        // mkfs-tessera --sealed + --key-groups + --key-fd & tessera-fsck --key-fd used
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("mkfs-tessera") && a.contains(&"--sealed".to_string()) && a.contains(&"--key-groups".to_string()) && a.contains(&"--key-fd".to_string()))));
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::Cmd(p, a) if p.contains("tessera-fsck") && a.contains(&"--key-fd".to_string()))));
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::KeyLoad(_, _))));
        assert!(rec.iter().any(|op| matches!(op, RecordedOp::KeyDrop(_))));

        // Valid fde.hdr / fde.hdr.bak / fde.hwm / fde.hwm.bak written
        let files = ops.files.lock().unwrap();
        let hdr_raw = files.iter().find(|(p, _)| p.ends_with("boot/fde.hdr")).unwrap().1.clone();
        assert_eq!(hdr_raw.len(), atrium_tpm::fde::FDE_HDR_SIZE);
        let hdr_bak = files.iter().find(|(p, _)| p.ends_with("boot/fde.hdr.bak")).unwrap().1.clone();
        assert_eq!(hdr_raw, hdr_bak);
        let hwm_raw = files.iter().find(|(p, _)| p.ends_with("boot/fde.hwm")).unwrap().1.clone();
        assert_eq!(hwm_raw.len(), atrium_tpm::fde::FDE_HWM_SIZE);
        let parsed = atrium_tpm::fde::FdeHeader::decode(&hdr_raw).unwrap();
        assert_eq!(parsed.vols.len(), 2);
        assert_eq!(parsed.tpm_nv_index, 0);
        assert_eq!(parsed.flags & FDE_HDR_HAS_NV_HWM, 0);

        // Final completion event returns valid 6x5 Crockford recovery key
        let code = events.last().unwrap().recovery_key.as_ref().unwrap();
        atrium_tpm::fde::decode_recovery_key(code).unwrap();
    }

    #[test]
    fn resolve_boot_signer_point_extracts_root_toml_boot_key_and_fails_closed() {
        let root_sk = p256::ecdsa::SigningKey::from_slice(&[0x40u8; 32]).unwrap();
        let cat_sk = p256::ecdsa::SigningKey::from_slice(&[0x41u8; 32]).unwrap();
        let boot_sk = p256::ecdsa::SigningKey::from_slice(&[0x42u8; 32]).unwrap();
        let root_pem = atrium_tpm::boot::verifying_key_to_pem(root_sk.verifying_key()).unwrap();
        let cat_pem = atrium_tpm::boot::verifying_key_to_pem(cat_sk.verifying_key()).unwrap();
        let boot_vk = *boot_sk.verifying_key();
        let boot_pem = atrium_tpm::boot::verifying_key_to_pem(&boot_vk).unwrap();
        let root_toml = format!(
            "schema = \"atrium-catalog-root/1\"\n\
             name = \"Atrium\"\n\
             version = 1\n\
             expires = 2000000000\n\
             threshold = 1\n\n\
             [[key]]\n\
             pem = \"\"\"\n{root_pem}\"\"\"\n\
             roles = [\"root\"]\n\n\
             [[key]]\n\
             pem = \"\"\"\n{cat_pem}\"\"\"\n\
             roles = [\"catalog\"]\n\n\
             [[key]]\n\
             pem = \"\"\"\n{boot_pem}\"\"\"\n\
             roles = [\"boot\"]\n"
        );

        let ops = MockSystemOps::new();
        let boot_dir = PathBuf::from("/mock/boot");
        assert!(resolve_boot_signer_point(&ops, &boot_dir).unwrap().is_none());

        ops.write_file_atomic(&boot_dir.join("root.toml"), root_toml.as_bytes(), 0o644)
            .unwrap();
        let pt = resolve_boot_signer_point(&ops, &boot_dir).unwrap().unwrap();
        let expected_pt = verifying_key_to_point(&boot_vk).unwrap();
        assert_eq!(pt, expected_pt);

        ops.write_file_atomic(&boot_dir.join("root.toml"), b"not valid toml [[[", 0o644)
            .unwrap();
        assert!(resolve_boot_signer_point(&ops, &boot_dir).is_err());
    }

    #[test]
    fn fde_stage3_failure_drops_loaded_volume_keys() {
        let mut hw = MockHardwareProbe::default_uefi().report;
        hw.tpm.tier = TpmTier::N;
        let disk_probe = MockDiskProbe::default_dual_disk();
        let disks = disk_probe.list_disks(1).unwrap();
        let target = disks.disks.iter().find(|d| d.identity.dev_node == "nda0").unwrap();
        let mut plan = make_plan(
            &target.identity,
            PartitionStrategy::GuidedErase {
                boot_layout: BootLayout::UefiGpt,
            },
        );
        plan.enable_ab_roots = true;
        plan.fde = Some(conditor_proto::FdePlan {
            mode: FdeMode::Passphrase,
            enc_suite: FDE_SUITE_XAES_256_GCM,
            passphrase: Some("super-secret-passphrase-99".into()),
            pin: None,
            require_root_fde: true,
            enable_data_fde: true,
        });
        let validation = validate_plan_invariants(&plan, target, &hw.firmware);
        assert!(validation.valid);

        let ops = MockSystemOps::new();
        *ops.fail_cmd_substring.lock().unwrap() = Some("kldxref".into());
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(Mutex::new(None));
        let res = execute_install_pipeline(
            &plan,
            &validation,
            &hw,
            &disk_probe,
            &ops,
            &cancel,
            &tracker,
            |_| {},
        );
        assert!(res.is_err());

        let rec = ops.recorded_ops();
        let loaded: Vec<[u8; 16]> = rec
            .iter()
            .filter_map(|op| match op {
                RecordedOp::KeyLoad(kid, _) => Some(*kid),
                _ => None,
            })
            .collect();
        let dropped: Vec<[u8; 16]> = rec
            .iter()
            .filter_map(|op| match op {
                RecordedOp::KeyDrop(kid) => Some(*kid),
                _ => None,
            })
            .collect();
        assert_eq!(loaded.len(), 2);
        for kid in loaded {
            assert!(dropped.contains(&kid), "missing KeyDrop for {kid:02x?}");
        }
    }
}
