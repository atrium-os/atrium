//! Sandboxed inspector child binary (`peregrinus-wrap-inspect`).
//!
//! Receives:
//! - `fd 3`: read-only regular file (downloaded `.exe`, ELF64, or `.zip`)
//! - `fd 4`: open staging directory fd
//!
//! On FreeBSD, narrows capability rights on `fd 3`, `fd 4`, stdout, and stderr,
//! and calls `cap_enter()` BEFORE reading a single byte from `fd 3`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::process::ExitCode;

use peregrinus_manifest::Target;
use peregrinus_wrap::inspect_report::{validate_entry_name, ExtractedFile, InspectKind, InspectReport};
use peregrinus_wrap::pe_elf::{self, ProbeKind, MAX_SINGLE_FILE_BYTES};
use peregrinus_wrap::zip_safe::{self, ExtractedZipEntry, MAX_ZIP_ARCHIVE_BYTES};

const INPUT_FD: RawFd = 3;
const STAGE_DIR_FD: RawFd = 4;

fn check_fd_open(fd: RawFd) -> Result<(), String> {
    // SAFETY: `fcntl(F_GETFD)` inspects descriptor validity without side effects.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(format!("fd {fd} is not open: {}", io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn enter_capsicum_sandbox() -> Result<bool, String> {
    use libc::{
        cap_rights_limit, cap_rights_t, __cap_rights_init, CAP_CREATE, CAP_FCHMOD, CAP_FSTAT,
        CAP_LOOKUP, CAP_MKDIRAT, CAP_READ, CAP_RIGHTS_VERSION, CAP_SEEK, CAP_WRITE,
    };

    // SAFETY: Each `cap_rights_t` is stack-owned, zero-initialized, populated via
    // `__cap_rights_init` with a 0-terminated variadic list, and passed to `cap_rights_limit`.
    unsafe {
        let mut r_in: cap_rights_t = std::mem::zeroed();
        __cap_rights_init(
            CAP_RIGHTS_VERSION,
            &mut r_in,
            CAP_READ,
            CAP_FSTAT,
            CAP_SEEK,
            0u64,
        );
        if cap_rights_limit(INPUT_FD, &r_in) != 0 {
            return Err(format!(
                "cap_rights_limit(fd 3): {}",
                io::Error::last_os_error()
            ));
        }

        let mut r_dir: cap_rights_t = std::mem::zeroed();
        __cap_rights_init(
            CAP_RIGHTS_VERSION,
            &mut r_dir,
            CAP_LOOKUP,
            CAP_CREATE,
            CAP_WRITE,
            CAP_MKDIRAT,
            CAP_FSTAT,
            CAP_FCHMOD,
            0u64,
        );
        if cap_rights_limit(STAGE_DIR_FD, &r_dir) != 0 {
            return Err(format!(
                "cap_rights_limit(fd 4): {}",
                io::Error::last_os_error()
            ));
        }

        for std_fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            let mut r_out: cap_rights_t = std::mem::zeroed();
            __cap_rights_init(CAP_RIGHTS_VERSION, &mut r_out, CAP_WRITE, CAP_FSTAT, 0u64);
            if cap_rights_limit(std_fd, &r_out) != 0 {
                return Err(format!(
                    "cap_rights_limit(fd {std_fd}): {}",
                    io::Error::last_os_error()
                ));
            }
        }
    }

    atrium_worker::enter_capability_mode().map_err(|e| format!("cap_enter: {e}"))?;
    Ok(true)
}

#[cfg(not(target_os = "freebsd"))]
fn enter_capsicum_sandbox() -> Result<bool, String> {
    let _ = atrium_worker::enter_capability_mode();
    Ok(false)
}

fn fstat_fd(fd: RawFd) -> Result<libc::stat, String> {
    // SAFETY: `st` is valid stack storage passed to `fstat` on an open fd.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(format!("fstat(fd {fd}): {}", io::Error::last_os_error()));
        }
        Ok(st)
    }
}

fn copy_standalone_to_stage(
    input: &mut File,
    file_len: u64,
    stage_dirfd: RawFd,
    filename: &str,
) -> Result<(), String> {
    if file_len > MAX_SINGLE_FILE_BYTES {
        return Err(format!(
            "standalone binary exceeds {MAX_SINGLE_FILE_BYTES} bytes"
        ));
    }
    let c_name = CString::new(filename).map_err(|_| "NUL in entry filename".to_owned())?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `stage_dirfd` is an open directory fd, `c_name` is a validated single segment, and `O_CREAT | O_EXCL | O_NOFOLLOW` fails on existing files or symlinks.
    let out_fd = unsafe {
        libc::openat(
            stage_dirfd,
            c_name.as_ptr(),
            flags,
            0o644 as libc::c_uint,
        )
    };
    if out_fd < 0 {
        return Err(format!(
            "openat stage entry {filename:?}: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `out_fd` is a freshly created regular file descriptor owned by us.
    let mut out = unsafe { File::from_raw_fd(out_fd) };

    input
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek input: {e}"))?;
    let mut buf = [0u8; 32 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = input
            .read(&mut buf)
            .map_err(|e| format!("read input: {e}"))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(u64::try_from(n).map_err(|_| "byte count overflow".to_owned())?)
            .ok_or_else(|| "byte count overflow".to_owned())?;
        if total > MAX_SINGLE_FILE_BYTES {
            return Err("input grew past MAX_SINGLE_FILE_BYTES during copy".into());
        }
        let slice = buf.get(..n).ok_or_else(|| "read slice bounds".to_owned())?;
        out.write_all(slice)
            .map_err(|e| format!("write stage entry: {e}"))?;
    }
    // SAFETY: `out` is a valid open file descriptor owned by us.
    if unsafe { libc::fchmod(out.as_raw_fd(), 0o755) } != 0 {
        return Err(format!("fchmod stage entry: {}", io::Error::last_os_error()));
    }
    out.flush().map_err(|e| format!("flush stage entry: {e}"))?;
    Ok(())
}

fn is_shared_lib_name(path: &str) -> bool {
    let fname = path.rsplit('/').next().unwrap_or(path);
    fname.ends_with(".so") || fname.contains(".so.")
}

fn select_zip_entrypoint<'a>(
    entries: &'a [ExtractedZipEntry],
    entry_hint: Option<&str>,
) -> Result<&'a ExtractedZipEntry, String> {
    let candidates: Vec<&ExtractedZipEntry> = entries
        .iter()
        .filter(|e| e.probe.as_ref().is_some_and(|p| !p.is_dll))
        .collect();
    if candidates.is_empty() {
        return Err("zip archive contains no runnable PE32+ or ELF64 executable".into());
    }

    let first_target = candidates[0]
        .probe
        .as_ref()
        .ok_or_else(|| "missing probe".to_owned())?
        .target;
    for c in &candidates {
        let t = c
            .probe
            .as_ref()
            .ok_or_else(|| "missing probe".to_owned())?
            .target;
        if t != first_target {
            return Err("zip archive mixes Windows PE32+ and Linux ELF64 executables".into());
        }
    }

    if let Some(hint) = entry_hint {
        if let Some(found) = candidates.iter().copied().find(|c| {
            let fname = c.path.rsplit('/').next().unwrap_or(&c.path);
            if first_target == Target::WindowsX86_64 {
                c.path.eq_ignore_ascii_case(hint) || fname.eq_ignore_ascii_case(hint)
            } else {
                c.path == hint || fname == hint
            }
        }) {
            return Ok(found);
        }
    }

    let mut sorted = candidates;
    sorted.sort_by(|a, b| {
        let a_probe = a.probe.as_ref();
        let b_probe = b.probe.as_ref();
        let a_is_so = first_target == Target::LinuxX86_64 && is_shared_lib_name(&a.path);
        let b_is_so = first_target == Target::LinuxX86_64 && is_shared_lib_name(&b.path);
        let a_is_et_dyn = a_probe.and_then(|p| p.elf_type) == Some(3);
        let b_is_et_dyn = b_probe.and_then(|p| p.elf_type) == Some(3);
        let a_depth = a.path.bytes().filter(|&x| x == b'/').count();
        let b_depth = b.path.bytes().filter(|&x| x == b'/').count();

        a_is_so
            .cmp(&b_is_so)
            .then_with(|| a_is_et_dyn.cmp(&b_is_et_dyn))
            .then_with(|| a_depth.cmp(&b_depth))
            .then_with(|| a.path.len().cmp(&b.path.len()))
            .then_with(|| a.path.cmp(&b.path))
    });

    sorted
        .into_iter()
        .next()
        .ok_or_else(|| "no entrypoint candidate selected".to_owned())
}

fn run(args: &[String]) -> Result<(), String> {
    let mut entry_name_hint: Option<String> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--entry-name" => {
                let val = it.next().ok_or("--entry-name requires a value")?;
                validate_entry_name(val)?;
                entry_name_hint = Some(val.clone());
            }
            other => return Err(format!("unknown inspector flag {other:?}")),
        }
    }

    check_fd_open(INPUT_FD)?;
    check_fd_open(STAGE_DIR_FD)?;

    // Enter Capsicum capability mode BEFORE reading a single byte from fd 3.
    let cap_entered = enter_capsicum_sandbox()?;

    let in_st = fstat_fd(INPUT_FD)?;
    if (in_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err("fd 3 input must be a regular file".into());
    }
    let file_len = u64::try_from(in_st.st_size).map_err(|_| "negative input size".to_owned())?;

    let dir_st = fstat_fd(STAGE_DIR_FD)?;
    if (dir_st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err("fd 4 stage_dir must be a directory".into());
    }

    // SAFETY: `INPUT_FD` was verified open and owned by this child process.
    let mut input_file = unsafe { File::from_raw_fd(INPUT_FD) };
    input_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek input: {e}"))?;

    let mut magic4 = [0u8; 4];
    let is_zip = match input_file.read_exact(&mut magic4) {
        Ok(()) => magic4 == [0x50, 0x4b, 0x03, 0x04] || magic4 == [0x50, 0x4b, 0x05, 0x06],
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => false,
        Err(e) => return Err(format!("read input magic: {e}")),
    };

    let report = if is_zip {
        if file_len > MAX_ZIP_ARCHIVE_BYTES {
            return Err(format!("zip archive exceeds {MAX_ZIP_ARCHIVE_BYTES} bytes"));
        }
        input_file
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek zip start: {e}"))?;
        let entries = zip_safe::unpack_to_dirfd(&mut input_file, file_len, STAGE_DIR_FD)
            .map_err(|e| e.to_string())?;
        let entry = select_zip_entrypoint(&entries, entry_name_hint.as_deref())?;
        let entry_probe = entry
            .probe
            .as_ref()
            .ok_or_else(|| "selected entrypoint lacks probe metadata".to_owned())?;
        let extracted_files = entries
            .iter()
            .map(|e| ExtractedFile {
                path: e.path.clone(),
                size: e.size,
                executable: e.executable,
            })
            .collect();
        InspectReport {
            kind: InspectKind::Zip,
            target: entry_probe.target,
            detected_mode: entry_probe.detected_mode,
            entrypoint: entry.path.clone(),
            extracted_files,
            cap_entered,
        }
    } else {
        input_file
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek input start: {e}"))?;
        let probe =
            pe_elf::probe_reader(&mut input_file, Some(file_len)).map_err(|e| e.to_string())?;
        if probe.is_dll {
            return Err("standalone DLL cannot be wrapped as an executable entrypoint".into());
        }
        let staged_name = match entry_name_hint {
            Some(name) => name,
            None => match probe.kind {
                ProbeKind::Pe32Plus => "app.exe".to_owned(),
                ProbeKind::Elf64 => "app".to_owned(),
            },
        };
        copy_standalone_to_stage(&mut input_file, file_len, STAGE_DIR_FD, &staged_name)?;
        InspectReport {
            kind: InspectKind::from(probe.kind),
            target: probe.target,
            detected_mode: probe.detected_mode,
            entrypoint: staged_name.clone(),
            extracted_files: vec![ExtractedFile {
                path: staged_name,
                size: file_len,
                executable: true,
            }],
            cap_entered,
        }
    };

    let json = serde_json::to_string(&report).map_err(|e| format!("serialize report: {e}"))?;
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(json.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|e| format!("write stdout: {e}"))?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("peregrinus-wrap-inspect: {e}");
            ExitCode::FAILURE
        }
    }
}
