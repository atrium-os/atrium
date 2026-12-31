//! `atrium-shader-compile` CLI binary.
//!
//! Modes:
//! - (no arguments) or `--stdio`: load optional per-boot HMAC attestation key,
//!   enter sandbox BEFORE reading stdin, compile one bounded `CompileRequest`,
//!   sign with HMAC-SHA256 when keyed, write bounded `CompileResponse` on
//!   stdout, exit.
//! - `--sandbox-check <path>`: enter sandbox and prove opening `<path>` fails
//!   with `EACCES`/`EPERM`/`ECAPMODE` (and zero GPU fds are open).
//! - `--aot-ludus --shaders <dir> --out <file> --target gfx1036|gfx12`:
//!   build, validate, round-trip verify, and write the 48-entry Ludus AOT archive.

#![deny(clippy::undocumented_unsafe_blocks)]

mod sandbox;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use atrium_gpu_native_proto::{
    read_compile_request, write_compile_response, AotArchive, CompileResponse, ShaderTarget,
    SystemShaderId, ATTESTATION_KEY_BYTES, MAX_COMPILE_REQUEST_BYTES,
};
use atrium_shader_compile::{build_ludus_archive, compile_request};
use sandbox::{Level, SandboxError};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => run_stdio(),
        Some("--stdio") if args.len() == 1 => run_stdio(),
        Some("--sandbox-check") if args.len() == 2 => run_sandbox_check(&args[1]),
        Some("--aot-ludus") => run_aot_ludus(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  \
                 atrium-shader-compile [--stdio]\n  \
                 atrium-shader-compile --sandbox-check <path>\n  \
                 atrium-shader-compile --aot-ludus --shaders <dir> --out <file> --target gfx1036|gfx12"
            );
            ExitCode::from(2)
        }
    }
}

fn read_key_and_gen(
    file: &mut File,
    size: libc::off_t,
    label: &str,
) -> Result<([u8; ATTESTATION_KEY_BYTES], u64), String> {
    let has_gen = if size == ATTESTATION_KEY_BYTES as libc::off_t {
        false
    } else if size == atrium_gpu_native_proto::ATTESTATION_KEY_GEN_BYTES as libc::off_t {
        true
    } else {
        return Err(format!(
            "{label} has size {size} (expected {ATTESTATION_KEY_BYTES} or {})",
            atrium_gpu_native_proto::ATTESTATION_KEY_GEN_BYTES
        ));
    };
    let mut key = [0u8; ATTESTATION_KEY_BYTES];
    file.read_exact(&mut key)
        .map_err(|e| format!("read {label}: {e}"))?;
    let key_gen = if has_gen {
        let mut g = [0u8; 8];
        file.read_exact(&mut g)
            .map_err(|e| format!("read {label} key_gen: {e}"))?;
        u64::from_le_bytes(g)
    } else {
        0
    };
    let mut extra = [0u8; 1];
    loop {
        match file.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(format!("{label} has trailing bytes")),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("verify EOF on {label}: {e}")),
        }
    }
    Ok((key, key_gen))
}

/// Read an exact 32-byte (or 40-byte generation-tagged) per-boot HMAC
/// attestation key from an already-open regular-file descriptor (`S_IFREG`)
/// and close it before entering the sandbox.
fn read_key_from_reg_fd(fd: RawFd) -> Result<([u8; ATTESTATION_KEY_BYTES], u64), String> {
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `st` is a valid stack output buffer for `fstat`.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(format!(
            "fstat(attest_key_fd={fd}): {}",
            io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!(
            "attestation key fd {fd} is not a regular file/memfd"
        ));
    }
    // SAFETY: `fd >= 3` was explicitly dedicated to the attestation key; taking
    // ownership ensures it is closed immediately when `file` drops before sandboxing.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut file = File::from(owned);
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek attestation key fd {fd}: {e}"))?;
    read_key_and_gen(&mut file, st.st_size, &format!("attestation key fd {fd}"))
}

fn read_key_from_file(path: &Path) -> Result<([u8; ATTESTATION_KEY_BYTES], u64), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open attestation key file {}: {e}", path.display()))?;
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    use std::os::unix::io::AsRawFd;
    // SAFETY: `file` is an open regular file descriptor and `st` is valid for writes.
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        return Err(format!(
            "fstat attestation key file {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!(
            "attestation key file {} is not a regular file",
            path.display()
        ));
    }
    #[allow(clippy::useless_conversion)]
    let mode = u32::from(st.st_mode);
    // Require private permissions (no group/other access) owned by our effective uid or root.
    // SAFETY: `geteuid` has no preconditions or failure modes.
    let euid = unsafe { libc::geteuid() };
    if (mode & 0o077) != 0 || (st.st_uid != euid && st.st_uid != 0) {
        return Err(format!(
            "attestation key file {} has insecure mode/owner (mode={:#o}, uid={})",
            path.display(),
            mode & 0o7777,
            st.st_uid
        ));
    }
    read_key_and_gen(
        &mut file,
        st.st_size,
        &format!("attestation key file {}", path.display()),
    )
}

fn is_exact_key_reg_fd(fd: RawFd) -> bool {
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `fstat` safely returns `-1` (`EBADF`) if `fd` is not open.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG
        && (st.st_size == ATTESTATION_KEY_BYTES as libc::off_t
            || st.st_size == atrium_gpu_native_proto::ATTESTATION_KEY_GEN_BYTES as libc::off_t)
}

/// Load the optional per-boot 32-byte (or 40-byte generation-tagged) HMAC
/// attestation key BEFORE entering the sandbox. Any opened key fd is closed
/// immediately so `assert_no_gpu_fds()` and `close_extra_fds()` still see zero extras.
fn load_attestation_key() -> Result<Option<([u8; ATTESTATION_KEY_BYTES], u64)>, String> {
    let env_fd = std::env::var("ATRIUM_SHADER_ATTEST_KEY_FD").ok();
    let env_file = std::env::var("ATRIUM_SHADER_ATTEST_KEY_FILE").ok();
    let required = std::env::var("ATRIUM_SHADER_ATTEST_REQUIRED")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    // SAFETY: Startup is strictly single-threaded before any worker threads exist.
    unsafe {
        std::env::remove_var("ATRIUM_SHADER_ATTEST_KEY_FD");
        std::env::remove_var("ATRIUM_SHADER_ATTEST_KEY_FILE");
        std::env::remove_var("ATRIUM_SHADER_ATTEST_REQUIRED");
    }

    let key = if let Some(raw_s) = env_fd.filter(|s| !s.trim().is_empty()) {
        let fd = raw_s
            .trim()
            .parse::<RawFd>()
            .map_err(|_| format!("invalid ATRIUM_SHADER_ATTEST_KEY_FD: {raw_s:?}"))?;
        if fd < 3 {
            return Err(format!("ATRIUM_SHADER_ATTEST_KEY_FD must be >= 3 (got {fd})"));
        }
        Some(read_key_from_reg_fd(fd)?)
    } else if let Some(path_s) = env_file.filter(|s| !s.trim().is_empty()) {
        Some(read_key_from_file(Path::new(&path_s))?)
    } else if is_exact_key_reg_fd(3) {
        // Broker-spawned `org.atrium.shader-compile` receives the sealed
        // per-boot HMAC memfd at fd 3 (never a char device; any `S_IFCHR` at fd 3
        // is left untouched so `sandbox::assert_no_gpu_fds()` catches and rejects it).
        Some(read_key_from_reg_fd(3)?)
    } else {
        None
    };

    if required && key.is_none() {
        return Err("ATRIUM_SHADER_ATTEST_REQUIRED=1 set but no attestation key was supplied".into());
    }
    Ok(key)
}

/// Maximum wall-clock seconds allowed for reading a compile request from stdin.
const COMPILE_STDIN_TIMEOUT_SECS: u64 = 15;
/// Hard wall-clock SIGALRM cap (seconds) for a single one-shot compile jail.
const COMPILE_WALL_CLOCK_ALARM_SECS: u32 = 30;

/// Bounded wall-clock reader over a raw fd using `poll(POLLIN)` so an idle or
/// slow-loris peer cannot hold a compile jail slot indefinitely (RLIMIT_CPU
/// consumes zero CPU while sleeping).
struct TimeoutReader {
    fd: RawFd,
    deadline: std::time::Instant,
}

impl TimeoutReader {
    fn new(fd: RawFd, timeout: std::time::Duration) -> Self {
        Self {
            fd,
            deadline: std::time::Instant::now() + timeout,
        }
    }
}

impl Read for TimeoutReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let now = std::time::Instant::now();
            if now >= self.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "compile request wall-clock read deadline exceeded",
                ));
            }
            let rem = self.deadline.saturating_duration_since(now);
            let wait_ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack `pollfd` passed for one descriptor.
            let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
            if prc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if prc == 0 {
                continue;
            }
            // SAFETY: `buf` is a valid mutable slice and `self.fd` is an open fd.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            return Ok(n as usize);
        }
    }
}

fn run_stdio() -> ExitCode {
    let attest_key = match load_attestation_key() {
        Ok(k) => k,
        Err(msg) => {
            let _ = write_err_response(&msg);
            eprintln!("atrium-shader-compile: attestation key error: {msg}");
            return ExitCode::from(2);
        }
    };

    // Arm hard wall-clock alarm BEFORE sandboxing so even a blocked write or
    // non-CPU stall terminates the one-shot compile jail cleanly.
    // SAFETY: `libc::alarm` sets a standard process-wide SIGALRM timer with no pointers.
    unsafe {
        libc::alarm(COMPILE_WALL_CLOCK_ALARM_SECS);
    }

    // Enter sandbox BEFORE reading a single byte of untrusted SPIR-V from stdin.
    let level = match sandbox::enter_all() {
        Ok(lvl) => lvl,
        Err(SandboxError::GpuFdInherited { fd, detail }) => {
            eprintln!("atrium-shader-compile: forbidden GPU/device fd {fd}: {detail}");
            return ExitCode::from(5);
        }
        Err(SandboxError::System(msg)) => {
            eprintln!("atrium-shader-compile: sandbox setup failed: {msg}");
            return ExitCode::from(2);
        }
    };

    #[cfg(target_os = "freebsd")]
    if level != Level::Full {
        eprintln!("atrium-shader-compile: Capsicum confinement required on FreeBSD");
        return ExitCode::from(2);
    }
    let _ = level;

    // Bound both total bytes and wall-clock time spent reading stdin.
    let mut stdin = TimeoutReader::new(
        libc::STDIN_FILENO,
        std::time::Duration::from_secs(COMPILE_STDIN_TIMEOUT_SECS),
    )
    .take((MAX_COMPILE_REQUEST_BYTES as u64) + 64);
    let req = match read_compile_request(&mut stdin) {
        Ok(req) => req,
        Err(e) => {
            let msg = format!("bad compile request: {e}");
            let _ = write_err_response(&msg);
            eprintln!("atrium-shader-compile: {msg}");
            return ExitCode::from(1);
        }
    };

    match compile_request(&req) {
        Ok(mut compiled) => {
            let mut signed_gen = 0u64;
            if let Some((ref key, key_gen)) = attest_key {
                if let Err(e) = compiled.sign_with_gen(key, key_gen) {
                    let msg = format!("shader attestation signing failed: {e}");
                    let _ = write_err_response(&msg);
                    eprintln!("atrium-shader-compile: {msg}");
                    return ExitCode::from(2);
                }
                signed_gen = key_gen;
            }
            let resp = if signed_gen != 0 {
                CompileResponse::OkGen {
                    key_gen: signed_gen,
                    shader: Box::new(compiled),
                }
            } else {
                CompileResponse::Ok(Box::new(compiled))
            };
            let mut stdout = io::stdout().lock();
            if let Err(e) = write_compile_response(&mut stdout, &resp) {
                eprintln!("atrium-shader-compile: stdout write failed: {e}");
                return ExitCode::from(2);
            }
            if let Err(e) = stdout.flush() {
                eprintln!("atrium-shader-compile: stdout flush failed: {e}");
                return ExitCode::from(2);
            }
            ExitCode::SUCCESS
        }
        Err(err_msg) => {
            let truncated = truncate_msg(&err_msg, 240);
            let _ = write_err_response(&truncated);
            eprintln!("atrium-shader-compile: compile rejected: {truncated}");
            ExitCode::from(1)
        }
    }
}

fn write_err_response(msg: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    let _ = write_compile_response(
        &mut stdout,
        &CompileResponse::Err(truncate_msg(msg, 240)),
    );
    stdout.flush()
}

fn truncate_msg(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn run_sandbox_check(path: &str) -> ExitCode {
    let level = match sandbox::enter_all() {
        Ok(lvl) => lvl,
        Err(SandboxError::GpuFdInherited { fd, detail }) => {
            eprintln!("sandbox-check: inherited forbidden GPU/device fd {fd}: {detail}");
            return ExitCode::from(5);
        }
        Err(SandboxError::System(msg)) => {
            eprintln!("sandbox-check: sandbox enter failed: {msg}");
            return ExitCode::from(4);
        }
    };

    if level != Level::Full {
        eprintln!("sandbox-check: kernel confinement unavailable (Level::LimitsOnly)");
        return ExitCode::from(4);
    }

    match std::fs::File::open(path) {
        Ok(_) => {
            eprintln!("sandbox-check: ESCAPE — opening {path:?} succeeded inside sandbox");
            ExitCode::from(3)
        }
        Err(e) => {
            let errno = e.raw_os_error();
            let expected = matches!(errno, Some(libc::EACCES) | Some(libc::EPERM));
            #[cfg(target_os = "freebsd")]
            let expected = expected || errno == Some(libc::ECAPMODE);
            if expected {
                ExitCode::SUCCESS
            } else {
                eprintln!(
                    "sandbox-check: unexpected error opening {path:?} (expected EACCES/EPERM/ECAPMODE): {e} (errno={errno:?})"
                );
                ExitCode::from(4)
            }
        }
    }
}

fn run_aot_ludus(args: &[String]) -> ExitCode {
    let mut shaders_dir: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut target: Option<ShaderTarget> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--shaders" if i + 1 < args.len() => {
                shaders_dir = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--target" if i + 1 < args.len() => {
                target = match args[i + 1].as_str() {
                    "gfx1036" => Some(ShaderTarget::Gfx1036),
                    "gfx12" => Some(ShaderTarget::Gfx12),
                    other => {
                        eprintln!("--aot-ludus: unsupported target {other:?} (expected gfx1036|gfx12)");
                        return ExitCode::from(2);
                    }
                };
                i += 2;
            }
            other => {
                eprintln!("--aot-ludus: unknown or incomplete argument {other:?}");
                return ExitCode::from(2);
            }
        }
    }

    let (Some(shaders_dir), Some(out_path), Some(target)) = (shaders_dir, out_path, target) else {
        eprintln!("--aot-ludus requires --shaders <dir> --out <file> --target gfx1036|gfx12");
        return ExitCode::from(2);
    };

    let archive = match build_ludus_archive(&shaders_dir, target) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("--aot-ludus: compile error: {e}");
            return ExitCode::from(1);
        }
    };

    let encoded = match archive.encode() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("--aot-ludus: encode error: {e}");
            return ExitCode::from(2);
        }
    };

    // Round-trip verify whole-archive SHA-256, every entry manifest, and all 58 system IDs.
    let verified = match AotArchive::decode(&encoded) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("--aot-ludus: round-trip verify failed: {e}");
            return ExitCode::from(2);
        }
    };
    for id in 1..=58u16 {
        if verified.get_by_id(SystemShaderId(id)).is_none() {
            eprintln!("--aot-ludus: missing SystemShaderId({id}) after decode");
            return ExitCode::from(2);
        }
    }

    if let Err(e) = std::fs::write(&out_path, &encoded) {
        eprintln!("--aot-ludus: failed writing {}: {e}", out_path.display());
        return ExitCode::from(2);
    }

    println!(
        "atrium-shader-compile: wrote {} ({} entries, {} bytes, target {:?})",
        out_path.display(),
        verified.entries.len(),
        encoded.len(),
        target
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[test]
    fn timeout_reader_fails_closed_on_idle_peer() {
        let (_tx, rx) = UnixStream::pair().expect("pair");
        let mut reader = TimeoutReader::new(rx.as_raw_fd(), Duration::from_millis(60));
        let t0 = Instant::now();
        let mut buf = [0u8; 16];
        let err = reader.read(&mut buf).expect_err("idle peer must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            t0.elapsed() < Duration::from_millis(400),
            "TimeoutReader stalled for {:?}",
            t0.elapsed()
        );
    }
}
