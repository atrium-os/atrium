//! `atrium-shader-compile` CLI binary.
//!
//! Modes:
//! - `--stdio`: enter sandbox BEFORE reading stdin, compile one bounded
//!   `CompileRequest`, write bounded `CompileResponse` on stdout, exit.
//! - `--sandbox-check <path>`: enter sandbox and prove opening `<path>` fails
//!   with `EACCES`/`EPERM`/`ECAPMODE` (and zero GPU fds are open).
//! - `--aot-ludus --shaders <dir> --out <file> --target gfx1036|gfx12`:
//!   build, validate, round-trip verify, and write the 47-entry Ludus AOT archive.

#![deny(clippy::undocumented_unsafe_blocks)]

mod sandbox;

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use atrium_gpu_native_proto::{
    read_compile_request, write_compile_response, AotArchive, CompileResponse, ShaderTarget,
    SystemShaderId, MAX_COMPILE_REQUEST_BYTES,
};
use atrium_shader_compile::{build_ludus_archive, compile_request};
use sandbox::{Level, SandboxError};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--stdio") if args.len() == 1 => run_stdio(),
        Some("--sandbox-check") if args.len() == 2 => run_sandbox_check(&args[1]),
        Some("--aot-ludus") => run_aot_ludus(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  \
                 atrium-shader-compile --stdio\n  \
                 atrium-shader-compile --sandbox-check <path>\n  \
                 atrium-shader-compile --aot-ludus --shaders <dir> --out <file> --target gfx1036|gfx12"
            );
            ExitCode::from(2)
        }
    }
}

fn run_stdio() -> ExitCode {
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

    // Bound total bytes read from stdin to prevent memory exhaustion.
    let mut stdin = io::stdin()
        .lock()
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
        Ok(compiled) => {
            let mut stdout = io::stdout().lock();
            if let Err(e) =
                write_compile_response(&mut stdout, &CompileResponse::Ok(Box::new(compiled)))
            {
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

    // Round-trip verify whole-archive SHA-256, every entry manifest, and all 26 base system IDs.
    let verified = match AotArchive::decode(&encoded) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("--aot-ludus: round-trip verify failed: {e}");
            return ExitCode::from(2);
        }
    };
    for id in 1..=26u16 {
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
