//! `peregrinus-wrap` — sandboxed wrapper CLI converting untrusted downloaded
//! PE32+, ELF64, or `.zip` artifacts into least-privilege, locally signed
//! `.insula` bundles (`docs/spec/peregrinus.md` §7.4).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod inspect_report;
pub mod keygen;
pub mod pe_elf;
pub mod stage_io;
pub mod tar_pack;
pub mod zip_safe;

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use peregrinus_manifest::{IsolationMode, Mode, Target};
use peregrinus_pack::{pack_app, AppPackSpec, DEFAULT_RUNTIME_ABI};
use portcullis_toml::validate::is_valid_app_id;
use thiserror::Error;

use crate::inspect_report::{validate_entry_name, validate_report, InspectReport, MAX_INSPECT_REPORT_BYTES};
use crate::keygen::{ensure_local_wrap_key, KeygenError, LocalWrapKeys};

const MAX_INSPECT_STDERR_BYTES: usize = 64 * 1024;
const MAX_APP_ID_LEN: usize = 128;

#[derive(Debug, Error)]
pub enum WrapError {
    #[error("invalid app id {0:?}: {1}")]
    InvalidAppId(String, &'static str),
    #[error("invalid option: {0}")]
    InvalidOption(String),
    #[error("inspector failed: {0}")]
    InspectorFailed(String),
    #[error("key store error: {0}")]
    Keygen(#[from] KeygenError),
    #[error("pack error: {0}")]
    Pack(#[from] peregrinus_pack::PackError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Options controlling a `peregrinus-wrap` invocation.
#[derive(Debug, Clone)]
pub struct WrapOptions {
    pub input_path: PathBuf,
    pub out_dir: PathBuf,
    pub archive_out: Option<PathBuf>,
    pub launch_bin: PathBuf,
    pub worker_bin: Option<PathBuf>,
    pub isolation: IsolationMode,
    pub app_id: Option<String>,
    pub app_name: Option<String>,
    pub app_version: String,
    pub mode: Option<Mode>,
    pub runtime_abi: String,
    pub key_dir: Option<PathBuf>,
    pub inspector_bin: Option<PathBuf>,
}

/// Result of wrapping a foreign download into an `.insula` bundle.
#[derive(Debug)]
pub struct WrapResult {
    pub app_id: String,
    pub app_name: String,
    pub report: InspectReport,
    pub keys: LocalWrapKeys,
    pub manifest: portcullis_toml::Manifest,
}

/// Validate an explicit `--id` value, refusing `org.atrium.*` and `dev.*` namespaces.
pub fn validate_wrap_app_id(app_id: &str) -> Result<(), WrapError> {
    if app_id.len() > MAX_APP_ID_LEN || !is_valid_app_id(app_id) {
        return Err(WrapError::InvalidAppId(
            app_id.to_owned(),
            "must match ^[a-z][a-z0-9.-]*$ and <= 128 bytes",
        ));
    }
    if app_id == "org.atrium" || app_id.starts_with("org.atrium.") {
        return Err(WrapError::InvalidAppId(
            app_id.to_owned(),
            "org.atrium.* namespace is reserved for platform packages",
        ));
    }
    if app_id == "dev" || app_id.starts_with("dev.") {
        return Err(WrapError::InvalidAppId(
            app_id.to_owned(),
            "dev.* namespace is reserved for local dev publisher",
        ));
    }
    Ok(())
}

/// Derive a safe `local.wrap.<slug>` app ID from an input file path.
pub fn derive_local_wrap_app_id(input_path: &Path) -> Result<String, WrapError> {
    let raw_stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("app");

    let mut slug = String::new();
    let mut last_dash = false;
    for ch in raw_stem.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("app");
    }

    let prefix = "local.wrap.";
    let max_slug = MAX_APP_ID_LEN - prefix.len();
    if slug.len() > max_slug {
        slug.truncate(max_slug);
        while slug.ends_with('-') {
            slug.pop();
        }
        if slug.is_empty() {
            slug.push_str("app");
        }
    }

    let id = format!("{prefix}{slug}");
    validate_wrap_app_id(&id)?;
    Ok(id)
}

fn derive_app_name(input_path: &Path) -> String {
    let raw = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Wrapped App");
    let clean: String = raw
        .chars()
        .filter(|&c| !c.is_control() && c != '"' && c != '\\')
        .take(128)
        .collect();
    if clean.trim().is_empty() {
        "Wrapped App".to_owned()
    } else {
        clean
    }
}

fn sanitize_entry_hint(input_path: &Path) -> Option<String> {
    let fname = input_path.file_name()?.to_str()?;
    let lower = fname.to_ascii_lowercase();
    if lower.ends_with(".zip") {
        return None;
    }
    if validate_entry_name(fname).is_ok() {
        Some(fname.to_owned())
    } else {
        None
    }
}

pub fn default_key_dir() -> Result<PathBuf, WrapError> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        WrapError::InvalidOption("HOME is unset and --key-dir was not provided".to_owned())
    })?;
    if home.is_empty() {
        return Err(WrapError::InvalidOption(
            "HOME is empty and --key-dir was not provided".to_owned(),
        ));
    }
    Ok(PathBuf::from(home).join(".atrium").join("local-wrap-keys"))
}

fn resolve_inspector_bin(explicit: Option<&Path>) -> Result<PathBuf, WrapError> {
    if let Some(p) = explicit {
        if !p.is_file() {
            return Err(WrapError::InvalidOption(format!(
                "inspector binary {} does not exist or is not a regular file",
                p.display()
            )));
        }
        return Ok(p.to_path_buf());
    }
    let exe = std::env::current_exe()?;
    let sibling = exe
        .parent()
        .ok_or_else(|| WrapError::InvalidOption("current_exe has no parent".to_owned()))?
        .join("peregrinus-wrap-inspect");
    if !sibling.is_file() {
        return Err(WrapError::InvalidOption(format!(
            "sibling inspector {} not found (pass --inspector)",
            sibling.display()
        )));
    }
    Ok(sibling)
}

fn open_dir_readonly_nofollow(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
}

fn spawn_inspector(
    inspector_bin: &Path,
    input_fd: RawFd,
    stage_dir_fd: RawFd,
    entry_hint: Option<&str>,
) -> Result<InspectReport, WrapError> {
    let mut cmd = Command::new(inspector_bin);
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(hint) = entry_hint {
        cmd.arg("--entry-name").arg(hint);
    }

    // SAFETY: `pre_exec` runs between `fork` and `execve` using only async-signal-safe
    // `fcntl(F_DUPFD_CLOEXEC)` and `dup2` on descriptors borrowed from the parent.
    unsafe {
        cmd.pre_exec(move || {
            // Move both fds above 5 first so neither dup2 target (3, 4) can clobber the other.
            let tmp_in = libc::fcntl(input_fd, libc::F_DUPFD_CLOEXEC, 8);
            if tmp_in < 0 {
                return Err(io::Error::last_os_error());
            }
            let tmp_dir = libc::fcntl(stage_dir_fd, libc::F_DUPFD_CLOEXEC, 8);
            if tmp_dir < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(tmp_in, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(tmp_dir, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            if tmp_in != 3 {
                let _ = libc::close(tmp_in);
            }
            if tmp_dir != 4 {
                let _ = libc::close(tmp_dir);
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| WrapError::InspectorFailed(format!("spawn {}: {e}", inspector_bin.display())))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| WrapError::InspectorFailed("missing inspector stdout".to_owned()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| WrapError::InspectorFailed("missing inspector stderr".to_owned()))?;

    let stderr_handle = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut err_buf = Vec::new();
        let limit = u64::try_from(MAX_INSPECT_STDERR_BYTES + 1).unwrap_or(65_537);
        stderr_pipe.take(limit).read_to_end(&mut err_buf)?;
        Ok(err_buf)
    });

    let mut out_buf = Vec::new();
    let out_limit = u64::try_from(MAX_INSPECT_REPORT_BYTES + 1).unwrap_or(4 * 1024 * 1024 + 1);
    stdout_pipe.take(out_limit).read_to_end(&mut out_buf)?;

    let status = child.wait()?;
    let err_buf = stderr_handle
        .join()
        .map_err(|_| WrapError::InspectorFailed("stderr reader panicked".to_owned()))??;
    let err_text = String::from_utf8_lossy(&err_buf);

    if !status.success() {
        return Err(WrapError::InspectorFailed(format!(
            "exit {}: {}",
            status,
            err_text.trim()
        )));
    }
    if out_buf.len() > MAX_INSPECT_REPORT_BYTES {
        return Err(WrapError::InspectorFailed(
            "inspector JSON report exceeds MAX_INSPECT_REPORT_BYTES".to_owned(),
        ));
    }

    let report: InspectReport = serde_json::from_slice(&out_buf)
        .map_err(|e| WrapError::InspectorFailed(format!("invalid inspector JSON: {e}")))?;
    validate_report(&report).map_err(WrapError::InspectorFailed)?;
    Ok(report)
}

/// Inspect and wrap a downloaded PE32+, ELF64, or `.zip` artifact into a
/// least-privilege, locally signed Peregrinus `.insula` bundle.
pub fn wrap_artifact(opts: &WrapOptions) -> Result<WrapResult, WrapError> {
    if !opts.launch_bin.is_file() {
        return Err(WrapError::InvalidOption(format!(
            "launch binary {} does not exist or is not a regular file",
            opts.launch_bin.display()
        )));
    }
    if opts.isolation == IsolationMode::Worker {
        match opts.worker_bin {
            Some(ref w) if w.is_file() => {}
            _ => {
                return Err(WrapError::InvalidOption(
                    "--worker <path> must name an existing binary when isolation = worker"
                        .to_owned(),
                ))
            }
        }
    }

    let app_id = match opts.app_id {
        Some(ref id) => {
            validate_wrap_app_id(id)?;
            id.clone()
        }
        None => derive_local_wrap_app_id(&opts.input_path)?,
    };
    let app_name = opts
        .app_name
        .clone()
        .unwrap_or_else(|| derive_app_name(&opts.input_path));
    if opts.runtime_abi.is_empty() {
        return Err(WrapError::InvalidOption("runtime_abi cannot be empty".into()));
    }

    let key_dir = match opts.key_dir {
        Some(ref d) => d.clone(),
        None => default_key_dir()?,
    };
    let keys = ensure_local_wrap_key(&key_dir)?;
    let inspector_bin = resolve_inspector_bin(opts.inspector_bin.as_deref())?;

    // Open untrusted download with O_RDONLY | O_NOFOLLOW (rejecting symlinks).
    let input_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&opts.input_path)?;
    let in_meta = input_file.metadata()?;
    if !in_meta.is_file() {
        return Err(WrapError::InvalidOption(format!(
            "input {} is not a regular file",
            opts.input_path.display()
        )));
    }

    // Create private 0700 staging directory and open its dirfd.
    let stage_temp = tempfile::Builder::new()
        .prefix("peregrinus-wrap-")
        .tempdir()?;
    fs::set_permissions(stage_temp.path(), Permissions::from_mode(0o700))?;
    let stage_dir_file = open_dir_readonly_nofollow(stage_temp.path())?;

    let entry_hint = sanitize_entry_hint(&opts.input_path);
    let report = spawn_inspector(
        &inspector_bin,
        input_file.as_raw_fd(),
        stage_dir_file.as_raw_fd(),
        entry_hint.as_deref(),
    )?;
    drop(stage_dir_file);
    drop(input_file);

    if cfg!(target_os = "freebsd") && !report.cap_entered {
        return Err(WrapError::InspectorFailed(
            "inspector did not enter Capsicum capability mode on FreeBSD".to_owned(),
        ));
    }

    let mode = opts.mode.unwrap_or(report.detected_mode);
    let entrypoint = format!("guest/{}", report.entrypoint);

    let (_stage_guard, guest_source, guest_image) = match report.target {
        Target::WindowsX86_64 => {
            let clean_dir = tempfile::Builder::new()
                .prefix("peregrinus-wrap-clean-")
                .tempdir()?;
            fs::set_permissions(clean_dir.path(), Permissions::from_mode(0o700))?;
            stage_io::copy_validated_stage_files(
                stage_temp.path(),
                clean_dir.path(),
                &report.extracted_files,
            )
            .map_err(|e| WrapError::InspectorFailed(format!("validate stage copy: {e}")))?;
            let clean_path = clean_dir.path().to_path_buf();
            (Some(clean_dir), Some(clean_path), None)
        }
        Target::LinuxX86_64 => {
            let tar_dir = tempfile::Builder::new()
                .prefix("peregrinus-wrap-tar-")
                .tempdir()?;
            fs::set_permissions(tar_dir.path(), Permissions::from_mode(0o700))?;
            let tar_path = tar_dir.path().join("rootfs.tar");
            tar_pack::pack_stage_to_rootfs_tar(
                stage_temp.path(),
                &report.extracted_files,
                &tar_path,
            )
            .map_err(|e| WrapError::InspectorFailed(format!("pack rootfs.tar: {e}")))?;
            (
                Some(tar_dir),
                Some(tar_path),
                Some("guest/rootfs.tar".to_owned()),
            )
        }
    };

    let runtime_abi = if opts.runtime_abi.is_empty() {
        DEFAULT_RUNTIME_ABI.to_owned()
    } else {
        opts.runtime_abi.clone()
    };

    let manifest = pack_app(&AppPackSpec {
        app_id: app_id.clone(),
        app_name: app_name.clone(),
        app_version: opts.app_version.clone(),
        target: report.target,
        mode,
        isolation: opts.isolation,
        entrypoint,
        launch_bin: opts.launch_bin.clone(),
        worker_bin: opts.worker_bin.clone(),
        guest_source,
        guest_image,
        runtime_abi,
        out_dir: opts.out_dir.clone(),
        archive_out: opts.archive_out.clone(),
        signing_key_pem: Some(keys.private_pem.clone()),
    })?;

    Ok(WrapResult {
        app_id,
        app_name,
        report,
        keys,
        manifest,
    })
}

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn pe_elf_zip_path_and_eocd_guards() {
        assert!(pe_elf::probe_bytes(b"#!/bin/sh\necho hi").is_err());
        assert!(pe_elf::probe_bytes(&[0xfe, 0xed, 0xfa, 0xcf, 0, 0]).is_err());

        let mut elf = [0u8; 64];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[7] = 3;
        elf[16..18].copy_from_slice(&3u16.to_le_bytes());
        elf[18..20].copy_from_slice(&62u16.to_le_bytes());
        let probed = pe_elf::probe_bytes(&elf).unwrap();
        assert_eq!(probed.kind, pe_elf::ProbeKind::Elf64);
        assert_eq!(probed.target, Target::LinuxX86_64);

        assert_eq!(zip_safe::valid_zip_path_bytes(b"bin/app"), Ok((7, false)));
        assert_eq!(zip_safe::valid_zip_path_bytes(b"dir/"), Ok((3, true)));
        assert!(zip_safe::valid_zip_path_bytes(b"../evil").is_err());
        assert!(zip_safe::valid_zip_path_bytes(b"C:evil").is_err());
        assert!(zip_safe::valid_zip_path_bytes(b"a//b").is_err());

        let mut eocd = [0u8; 22];
        eocd[0..4].copy_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        eocd[8..10].copy_from_slice(&1u16.to_le_bytes());
        eocd[10..12].copy_from_slice(&1u16.to_le_bytes());
        eocd[12..16].copy_from_slice(&64u32.to_le_bytes());
        eocd[16..20].copy_from_slice(&100u32.to_le_bytes());
        let parsed = zip_safe::validate_eocd_record(&eocd, 200).unwrap();
        assert_eq!((parsed.entries, parsed.cd_size, parsed.cd_offset), (1, 64, 100));
        assert!(zip_safe::validate_eocd_record(&eocd, 163).is_err());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_pe_elf_classification_fail_closed() {
        let pe_off: u32 = kani::any();
        let size_of_opt: u16 = kani::any();
        let machine: u16 = kani::any();
        let opt_magic: u16 = kani::any();
        let subsystem: u16 = kani::any();
        let characteristics: u16 = kani::any();
        let buf_len: usize = kani::any();
        if let Ok(res) = pe_elf::classify_pe32_plus_fields(
            pe_off,
            size_of_opt,
            machine,
            opt_magic,
            subsystem,
            characteristics,
            buf_len,
        ) {
            assert_eq!(res.kind, pe_elf::ProbeKind::Pe32Plus);
            assert_eq!(res.target, Target::WindowsX86_64);
            assert!((pe_off as usize) >= 0x40);
            assert!((pe_off as usize) < pe_elf::MAX_READ_HEADER);
            let opt_end = (pe_off as usize) + 24 + (size_of_opt as usize);
            assert!(opt_end <= buf_len);
        }

        let ei_class: u8 = kani::any();
        let ei_data: u8 = kani::any();
        let ei_version: u8 = kani::any();
        let ei_osabi: u8 = kani::any();
        let e_type: u16 = kani::any();
        let e_machine: u16 = kani::any();
        let e_ehsize: u16 = kani::any();
        if let Ok(res) = pe_elf::classify_elf64_fields(
            ei_class, ei_data, ei_version, ei_osabi, e_type, e_machine, e_ehsize,
        ) {
            assert_eq!(res.kind, pe_elf::ProbeKind::Elf64);
            assert_eq!(res.target, Target::LinuxX86_64);
            assert_eq!(res.detected_mode, Mode::Cli);
            assert!(!res.is_dll);
            assert!(e_type == 2 || e_type == 3);
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_valid_zip_path_bytes_blocks_traversal_and_controls() {
        let len: usize = kani::any();
        kani::assume(len <= 10);
        let buf: [u8; 10] = kani::any();
        let raw = &buf[..len];
        if let Ok((clean_len, is_dir)) = zip_safe::valid_zip_path_bytes(raw) {
            assert!(clean_len >= 1 && clean_len <= len);
            assert_ne!(raw[0], b'/');
            assert_ne!(raw[0], b':');
            if is_dir {
                assert_eq!(raw[len - 1], b'/');
                assert_eq!(clean_len, len - 1);
            } else {
                assert_eq!(clean_len, len);
            }
            assert_ne!(raw[clean_len - 1], b'/');
        }
    }

    #[kani::proof]
    fn prove_validate_eocd_record_enforces_caps_and_non_overlap() {
        let rec: [u8; 22] = kani::any();
        let eocd_offset: u64 = kani::any();
        if let Ok(eocd) = zip_safe::validate_eocd_record(&rec, eocd_offset) {
            assert!(eocd.entries <= zip_safe::MAX_ZIP_ENTRIES);
            assert!(eocd.cd_size <= 16 * 1024 * 1024);
            let cd_end = eocd.cd_offset.checked_add(eocd.cd_size as u64);
            assert!(cd_end.is_some());
            assert!(cd_end.unwrap() <= eocd_offset);
        }
    }
}
