//! Guest CLI (`klpctl`) for FreeBSD `aarch64` `/dev/klp`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitCode;

use atrium_klp::abi::{
    copy_cstr_padded, read_cstr, KlpIocApply, KlpIocRevert, KlpIocStatus, KLP_IOC_APPLY,
    KLP_IOC_REVERT, KLP_IOC_STATUS, KLP_MAX_ELF_SIZE, KLP_MAX_SIG_SIZE, KLP_PATCH_NAME_MAX,
    KLP_TIMEOUT_MAX_MS, KLP_TIMEOUT_MIN_MS,
};

const DEV_KLP: &str = "/dev/klp";

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         klpctl status [--json]\n  \
         klpctl apply <patch.klp.ko> <patch.sig> [--timeout-ms N]\n  \
         klpctl revert <name> [--timeout-ms N]"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_usage();
        return if args.is_empty() {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        };
    }

    let res = match args[0].as_str() {
        "status" => cmd_status(&args[1..]),
        "apply" => cmd_apply(&args[1..]),
        "revert" => cmd_revert(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("klpctl: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn open_dev_klp(write: bool) -> Result<libc::c_int, String> {
    let c_path = CString::new(DEV_KLP).unwrap();
    let flags = if write {
        libc::O_RDWR | libc::O_CLOEXEC
    } else {
        libc::O_RDONLY | libc::O_CLOEXEC
    };
    // SAFETY: `c_path` is NUL-terminated and lives across the syscall.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(format_open_error(err));
    }
    Ok(fd)
}

fn format_open_error(err: io::Error) -> String {
    match err.raw_os_error() {
        Some(libc::ENOENT) => format!("{DEV_KLP} not found (is kernel built with options KLP?)"),
        Some(libc::EPERM) | Some(libc::EACCES) => {
            format!("permission denied opening {DEV_KLP} (requires root / PRIV_KLD_LOAD)")
        }
        _ => format!("failed to open {DEV_KLP}: {err}"),
    }
}

fn format_ioctl_error(op: &str, err: io::Error) -> String {
    match err.raw_os_error() {
        Some(libc::EACCES) => format!(
            "{op} rejected (EACCES): signature verification failed, expired epoch, build-id mismatch, or no in-kernel verifier registered"
        ),
        Some(libc::EPERM) => format!("{op} denied (EPERM): requires PRIV_KLD_LOAD outside jails"),
        Some(libc::EBUSY) => format!(
            "{op} timed out (EBUSY): threads did not converge within timeout; patch reverted"
        ),
        Some(libc::EINVAL) => format!(
            "{op} rejected (EINVAL): malformed patch ELF, denylisted/nopatch symbol, invalid prologue, or invalid arguments"
        ),
        Some(libc::EEXIST) => format!("{op} rejected (EEXIST): patch with that name is already active"),
        Some(libc::ENOENT) => format!("{op} failed (ENOENT): target patch or kernel object not found"),
        _ => format!("{op} failed: {err}"),
    }
}

fn parse_timeout(args: &[String], start: usize) -> Result<u32, String> {
    let mut timeout_ms = 0u32;
    let mut i = start;
    while i < args.len() {
        if args[i] == "--timeout-ms" {
            i += 1;
            if i >= args.len() {
                return Err("missing value for --timeout-ms".into());
            }
            let v: u32 = args[i]
                .parse()
                .map_err(|e| format!("invalid --timeout-ms '{}': {e}", args[i]))?;
            if v != 0 && !(KLP_TIMEOUT_MIN_MS..=KLP_TIMEOUT_MAX_MS).contains(&v) {
                return Err(format!(
                    "--timeout-ms {v} out of range ({KLP_TIMEOUT_MIN_MS}..={KLP_TIMEOUT_MAX_MS})"
                ));
            }
            timeout_ms = v;
        } else {
            return Err(format!("unexpected argument '{}'", args[i]));
        }
        i += 1;
    }
    Ok(timeout_ms)
}

fn read_bounded(path: &Path, max_len: usize, label: &str) -> Result<Vec<u8>, String> {
    let mut file = File::open(path).map_err(|e| format!("open {label} '{}': {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("stat {label}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{label} '{}' is not a regular file", path.display()));
    }
    if meta.len() == 0 || meta.len() > max_len as u64 {
        return Err(format!(
            "{label} '{}' size {} out of bounds (1..={max_len})",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.by_ref()
        .take((max_len as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {label}: {e}"))?;
    if buf.is_empty() || buf.len() > max_len {
        return Err(format!("{label} '{}' exceeds {max_len} bytes", path.display()));
    }
    Ok(buf)
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let mut json = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
    }

    let fd = open_dev_klp(false)?;
    let mut st = KlpIocStatus::default();
    // SAFETY: `fd` is a valid open descriptor on `/dev/klp` and `st` matches `struct klp_ioc_status`.
    let rc = unsafe { libc::ioctl(fd, KLP_IOC_STATUS, &mut st as *mut KlpIocStatus) };
    let err = io::Error::last_os_error();
    // SAFETY: `fd` is owned by this function.
    unsafe { libc::close(fd) };
    if rc < 0 {
        return Err(format_ioctl_error("KLP_IOC_STATUS", err));
    }

    let active_name = read_cstr(&st.active_name);
    if json {
        let escaped = active_name.replace('\\', "\\\\").replace('"', "\\\"");
        println!(
            "{{\"min_epoch\":{},\"active_epoch\":{},\"active_count\":{},\"transitions_ok\":{},\"transitions_timeout\":{},\"require_sig\":{},\"verifier_registered\":{},\"active_name\":\"{}\"}}",
            st.min_epoch,
            st.active_epoch,
            st.active_count,
            st.transitions_ok,
            st.transitions_timeout,
            st.require_sig != 0,
            st.verifier_registered != 0,
            escaped
        );
    } else {
        println!("active_name: {}", if active_name.is_empty() { "<none>" } else { &active_name });
        println!("active_count: {}", st.active_count);
        println!("active_epoch: {}", st.active_epoch);
        println!("min_epoch: {}", st.min_epoch);
        println!("transitions_ok: {}", st.transitions_ok);
        println!("transitions_timeout: {}", st.transitions_timeout);
        println!("require_sig: {}", st.require_sig != 0);
        println!("verifier_registered: {}", st.verifier_registered != 0);
    }
    Ok(())
}

fn cmd_apply(args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err("usage: klpctl apply <patch.klp.ko> <patch.sig> [--timeout-ms N]".into());
    }
    let patch_path = Path::new(&args[0]);
    let sig_path = Path::new(&args[1]);
    let timeout_ms = parse_timeout(args, 2)?;

    let elf = read_bounded(patch_path, KLP_MAX_ELF_SIZE, "patch")?;
    let sig = read_bounded(sig_path, KLP_MAX_SIG_SIZE, "signature")?;

    let req = KlpIocApply {
        elf_ptr: elf.as_ptr(),
        elf_len: elf.len(),
        sig_ptr: sig.as_ptr(),
        sig_len: sig.len(),
        timeout_ms,
        flags: 0,
    };

    let fd = open_dev_klp(true)?;
    // SAFETY: `fd` is `/dev/klp`, and `req` points to live `elf` and `sig` slices for the ioctl duration.
    let rc = unsafe { libc::ioctl(fd, KLP_IOC_APPLY, &req as *const KlpIocApply) };
    let err = io::Error::last_os_error();
    // SAFETY: `fd` is owned by this function.
    unsafe { libc::close(fd) };
    if rc < 0 {
        return Err(format_ioctl_error("KLP_IOC_APPLY", err));
    }

    println!("applied {}", patch_path.display());
    Ok(())
}

fn cmd_revert(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: klpctl revert <name> [--timeout-ms N]".into());
    }
    let name = copy_cstr_padded::<KLP_PATCH_NAME_MAX>(&args[0])?;
    let timeout_ms = parse_timeout(args, 1)?;

    let req = KlpIocRevert {
        name,
        timeout_ms,
        flags: 0,
    };

    let fd = open_dev_klp(true)?;
    // SAFETY: `fd` is `/dev/klp` and `req` matches `struct klp_ioc_revert`.
    let rc = unsafe { libc::ioctl(fd, KLP_IOC_REVERT, &req as *const KlpIocRevert) };
    let err = io::Error::last_os_error();
    // SAFETY: `fd` is owned by this function.
    unsafe { libc::close(fd) };
    if rc < 0 {
        return Err(format_ioctl_error("KLP_IOC_REVERT", err));
    }

    println!("reverted {}", args[0]);
    Ok(())
}
