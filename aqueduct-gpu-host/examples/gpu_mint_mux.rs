//! Serialized per-session GPU executor multiplexer and live worker fd auditor
//! for single-owner RDNA2 iGPU silicon gates (zero Python dependency in guest).
//!
//! Modes:
//!   1. Mux (default):
//!      `gpu_mint_mux --mint-exec PATH [--vk-sock PATH --vk-exec PATH [--vk-cache-dir PATH]]`
//!      `[--native-sock PATH --native-exec PATH [--native-aot PATH] [--native-cache-dir PATH]`
//!      `[--attest-key-file PATH]] --log PATH --ready-file PATH [--session-timeout SECS]`
//!      Accepts one client connection at a time across the configured Vulkan and
//!      Native Unix sockets, spawns `<mint-exec> 0 <worker>` with fd 0 = client
//!      socket, and waits for the worker to exit before accepting the next
//!      connection. This guarantees strict single-queue serialization on RDNA2.
//!
//!   2. Live worker fd audit:
//!      `gpu_mint_mux --audit-worker-fds --worker PATH --shaders PATH --native-sock PATH`
//!      `[--compiler PATH] [--attest-key-file PATH]`
//!      Spawns a live `ludus-worker --backend native`, waits for its backend and
//!      adapter banners while it stays blocked on its stdin socketpair, audits
//!      open file descriptors (`procstat -f` on FreeBSD, `/proc/<pid>/fd` on
//!      Linux) to confirm zero `/dev/atrium-gpu*` descriptors, then shuts it down
//!      cleanly.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `handle_signal` only performs an async-signal-safe atomic store.
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink directory: {}", path.display()));
        }
    }
    fs::create_dir_all(path).map_err(|e| format!("create_dir_all({}): {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod 0700 {}: {e}", path.display()))?;
    Ok(())
}

fn bind_private_socket(path: &Path) -> Result<UnixListener, String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink socket path: {}", path.display()));
        }
        fs::remove_file(path).map_err(|e| format!("remove_file({}): {e}", path.display()))?;
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    // SAFETY: Single-threaded startup; temporarily tighten umask so the bound
    // socket node is never world- or group-accessible even briefly.
    let old_umask = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(path);
    // SAFETY: Restore previous process umask immediately after bind.
    unsafe { libc::umask(old_umask) };
    let listener = bound.map_err(|e| format!("UnixListener::bind({}): {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 {}: {e}", path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking({}): {e}", path.display()))?;
    Ok(listener)
}

fn write_log(log: &mut File, msg: &str) {
    let _ = writeln!(log, "{msg}");
    let _ = log.flush();
}

#[derive(Clone, Copy)]
enum ListenerKind {
    Vulkan,
    Native,
}

impl ListenerKind {
    fn label(self) -> &'static str {
        match self {
            ListenerKind::Vulkan => "vk",
            ListenerKind::Native => "native",
        }
    }
}

struct MuxConfig {
    mint_exec: PathBuf,
    vk_sock: Option<PathBuf>,
    vk_exec: Option<PathBuf>,
    vk_cache_dir: Option<PathBuf>,
    native_sock: Option<PathBuf>,
    native_exec: Option<PathBuf>,
    native_aot: Option<PathBuf>,
    native_cache_dir: Option<PathBuf>,
    attest_key_file: Option<PathBuf>,
    log_path: PathBuf,
    ready_file: PathBuf,
    session_timeout: Duration,
}

fn wait_child_bounded(child: &mut Child, timeout: Duration) -> Result<Option<i32>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code()),
            Ok(None) => {}
            Err(e) => return Err(format!("try_wait failed: {e}")),
        }
        if STOP.load(Ordering::SeqCst) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn run_mux(cfg: MuxConfig) -> Result<(), String> {
    install_signal_handlers();

    if let Some(ref d) = cfg.vk_cache_dir {
        ensure_private_dir(d)?;
    }
    if let Some(ref d) = cfg.native_cache_dir {
        ensure_private_dir(d)?;
    }

    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cfg.log_path)
        .map_err(|e| format!("open log {}: {e}", cfg.log_path.display()))?;

    let mut listeners: Vec<(ListenerKind, PathBuf, UnixListener)> = Vec::new();
    if let Some(ref path) = cfg.vk_sock {
        listeners.push((ListenerKind::Vulkan, path.clone(), bind_private_socket(path)?));
    }
    if let Some(ref path) = cfg.native_sock {
        listeners.push((ListenerKind::Native, path.clone(), bind_private_socket(path)?));
    }
    if listeners.is_empty() {
        return Err("at least one of --vk-sock or --native-sock is required".into());
    }

    let tmp_ready = PathBuf::from(format!("{}.tmp.{}", cfg.ready_file.display(), std::process::id()));
    fs::write(&tmp_ready, format!("pid={}\n", std::process::id()))
        .map_err(|e| format!("write ready file: {e}"))?;
    fs::rename(&tmp_ready, &cfg.ready_file).map_err(|e| format!("rename ready file: {e}"))?;

    let names: Vec<&str> = listeners.iter().map(|(k, _, _)| k.label()).collect();
    write_log(
        &mut log,
        &format!("gpu-mint-mux: ready pid={} listeners={names:?}", std::process::id()),
    );

    let mut session_idx: u64 = 0;
    while !STOP.load(Ordering::SeqCst) {
        let mut pfds: Vec<libc::pollfd> = listeners
            .iter()
            .map(|(_, _, l)| libc::pollfd {
                fd: l.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `pfds` points to a contiguous slice of `pfds.len()` valid pollfd structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 250) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            write_log(&mut log, &format!("gpu-mint-mux: poll error: {err}"));
            break;
        }
        if rc == 0 {
            continue;
        }

        for (idx, (kind, _, listener)) in listeners.iter().enumerate() {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            if (pfds[idx].revents & libc::POLLIN) == 0 {
                continue;
            }
            let stream = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => {
                    write_log(&mut log, &format!("gpu-mint-mux: accept({}) error: {e}", kind.label()));
                    continue;
                }
            };
            if let Err(e) = stream.set_nonblocking(false) {
                write_log(&mut log, &format!("gpu-mint-mux: set_nonblocking(false): {e}"));
                continue;
            }

            session_idx += 1;
            let t0 = Instant::now();
            write_log(&mut log, &format!("gpu-mint-mux: session {session_idx} ({}) start", kind.label()));

            let mut cmd = Command::new(&cfg.mint_exec);
            cmd.arg("0");
            match kind {
                ListenerKind::Vulkan => {
                    let Some(ref vk_exec) = cfg.vk_exec else {
                        write_log(&mut log, "gpu-mint-mux: missing --vk-exec");
                        continue;
                    };
                    cmd.arg(vk_exec)
                        .arg("--backend")
                        .arg("rdna4-direct")
                        .arg("--transport")
                        .arg("stdin");
                    if let Some(ref cdir) = cfg.vk_cache_dir {
                        cmd.env("ATRIUM_RDNA4_ISA_CACHE_DIR", cdir);
                    }
                }
                ListenerKind::Native => {
                    let Some(ref native_exec) = cfg.native_exec else {
                        write_log(&mut log, "gpu-mint-mux: missing --native-exec");
                        continue;
                    };
                    cmd.arg(native_exec)
                        .arg("--backend")
                        .arg("gpu")
                        .arg("--transport")
                        .arg("stdin");
                    if let Some(ref aot) = cfg.native_aot {
                        cmd.arg("--aot").arg(aot);
                    }
                    if let Some(ref cdir) = cfg.native_cache_dir {
                        cmd.arg("--cache-dir").arg(cdir);
                    }
                    if let Some(ref key) = cfg.attest_key_file {
                        cmd.env("ATRIUM_SHADER_ATTEST_KEY_FILE", key);
                    }
                }
            }
            if std::env::var_os("RUST_LOG").is_none() {
                cmd.env("RUST_LOG", "info");
            }

            let out_fd = log
                .try_clone()
                .map_err(|e| format!("clone log fd for stdout: {e}"))?;
            let err_fd = log
                .try_clone()
                .map_err(|e| format!("clone log fd for stderr: {e}"))?;
            let owned_conn: OwnedFd = stream.into();
            cmd.stdin(Stdio::from(owned_conn))
                .stdout(Stdio::from(out_fd))
                .stderr(Stdio::from(err_fd));

            match cmd.spawn() {
                Ok(mut child) => {
                    let code = wait_child_bounded(&mut child, cfg.session_timeout)?;
                    let dt = t0.elapsed().as_secs_f64();
                    write_log(
                        &mut log,
                        &format!(
                            "gpu-mint-mux: session {session_idx} ({}) exit code={code:?} dt={dt:.3}s",
                            kind.label()
                        ),
                    );
                }
                Err(e) => {
                    write_log(
                        &mut log,
                        &format!("gpu-mint-mux: session {session_idx} ({}) spawn failed: {e}", kind.label()),
                    );
                }
            }
        }
    }

    for (_, path, _) in listeners {
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_symlink() {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let _ = fs::remove_file(&cfg.ready_file);
    Ok(())
}

fn inspect_pid_fds(pid: u32) -> Result<(&'static str, usize, usize), String> {
    #[cfg(target_os = "freebsd")]
    {
        let out = Command::new("procstat")
            .arg("-f")
            .arg(pid.to_string())
            .output()
            .map_err(|e| format!("procstat -f {pid}: {e}"))?;
        if !out.status.success() {
            return Err(format!("procstat -f {pid} failed: status={}", out.status));
        }
        let pid_str = pid.to_string();
        let mut total = 0usize;
        let mut gpu = 0usize;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let toks: Vec<&str> = line.split_whitespace().collect();
            if toks.len() >= 3 && toks[0] == pid_str {
                if toks[2].chars().all(|c| c.is_ascii_digit()) {
                    total += 1;
                }
                if line.contains("atrium-gpu") {
                    gpu += 1;
                }
            }
        }
        Ok(("procstat", total, gpu))
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
        let entries = fs::read_dir(&fd_dir).map_err(|e| format!("read_dir({}): {e}", fd_dir.display()))?;
        let mut total = 0usize;
        let mut gpu = 0usize;
        for ent in entries.flatten() {
            total += 1;
            if let Ok(tgt) = fs::read_link(ent.path()) {
                if tgt.to_string_lossy().contains("atrium-gpu") {
                    gpu += 1;
                }
            }
        }
        Ok(("procfs", total, gpu))
    }
}

fn run_audit_worker_fds(
    worker: &Path,
    shaders: &Path,
    native_sock: &Path,
    compiler: Option<&Path>,
    attest_key: Option<&Path>,
) -> Result<(), String> {
    let (s1, s2) = UnixStream::pair().map_err(|e| format!("UnixStream::pair: {e}"))?;
    let owned_s2: OwnedFd = s2.into();

    let mut cmd = Command::new(worker);
    cmd.args([
        "--backend",
        "native",
        "--token",
        "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
        "--generation",
        "1",
        "--scene-limit",
        "1048576",
        "--extent",
        "128x72",
        "--shadow-side",
        "128",
        "--shaders",
    ])
    .arg(shaders)
    .stdin(Stdio::from(owned_s2))
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .env("LUDUS_BACKEND", "native")
    .env("LUDUS_NATIVE_GPU_SOCK", native_sock)
    .env("LUDUS_NATIVE_SOCKET", native_sock)
    .env_remove("LUDUS_NATIVE_GPU_EXEC")
    .env_remove("ATRIUM_GPU_NATIVE_EXECUTOR")
    .env_remove("LUDUS_NATIVE_GPU_AOT")
    .env_remove("ATRIUM_GPU_NATIVE_AOT");

    if let Some(c) = compiler {
        cmd.env("ATRIUM_SHADER_COMPILE_BIN", c)
            .env("ATRIUM_SHADER_COMPILE", c);
    }
    if let Some(k) = attest_key {
        cmd.env("ATRIUM_SHADER_ATTEST_KEY_FILE", k);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", worker.display()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "missing piped stderr".to_string())?;

    // Put stderr into non-blocking mode so we can poll with a bounded deadline.
    let err_fd = stderr.as_raw_fd();
    // SAFETY: `err_fd` is an open pipe fd owned by `stderr`.
    let flags = unsafe { libc::fcntl(err_fd, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: Setting O_NONBLOCK on our own pipe read end.
        let _ = unsafe { libc::fcntl(err_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    let mut stderr_buf = Vec::new();
    let mut ready = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut tmp = [0u8; 4096];
    while Instant::now() < deadline {
        let mut pfd = libc::pollfd {
            fd: err_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Single valid pollfd pointing to `err_fd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc > 0 {
            match stderr.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    stderr_buf.extend_from_slice(&tmp[..n]);
                    let txt = String::from_utf8_lossy(&stderr_buf);
                    if txt.contains("ludus-worker: backend: native")
                        && txt.contains("ludus-worker: adapter:")
                    {
                        ready = true;
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        } else if child.try_wait().ok().flatten().is_some() {
            break;
        }
    }

    let alive = child.try_wait().ok().flatten().is_none();
    let audit = if ready && alive {
        Some(inspect_pid_fds(child.id())?)
    } else {
        None
    };

    // Close socketpair so the live worker exits cleanly.
    drop(s1);
    let drain_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < drain_deadline {
        let mut pfd = libc::pollfd {
            fd: err_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Single valid pollfd pointing to `err_fd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc > 0 {
            match stderr.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => stderr_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        } else if child.try_wait().ok().flatten().is_some() {
            break;
        }
    }
    let status = match wait_child_bounded(&mut child, Duration::from_secs(10))? {
        Some(code) => code,
        None => -1,
    };

    let stderr_text = String::from_utf8_lossy(&stderr_buf)
        .trim()
        .replace('\n', " | ");

    let Some((method, total_fds, gpu_fds)) = audit else {
        return Err(format!(
            "zero live ludus-worker processes inspected (ready={ready} alive={alive} rc={status} stderr={stderr_text})"
        ));
    };
    if total_fds < 3 {
        return Err(format!(
            "live ludus-worker fd audit resolved too few fds (method={method} total_fds={total_fds})"
        ));
    }
    if gpu_fds != 0 {
        return Err(format!(
            "ludus-worker gpu-fds {gpu_fds} (inspected=1 method={method} total_fds={total_fds})"
        ));
    }
    if status != 0 {
        return Err(format!(
            "live ludus-worker exited non-zero (rc={status}): {stderr_text}"
        ));
    }
    println!("ludus-worker gpu-fds 0 (inspected=1 method={method} total_fds={total_fds})");
    Ok(())
}

fn next_arg(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("missing argument for {flag}"))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut audit_mode = false;
    let mut mint_exec: Option<PathBuf> = None;
    let mut vk_sock: Option<PathBuf> = None;
    let mut vk_exec: Option<PathBuf> = None;
    let mut vk_cache_dir: Option<PathBuf> = None;
    let mut native_sock: Option<PathBuf> = None;
    let mut native_exec: Option<PathBuf> = None;
    let mut native_aot: Option<PathBuf> = None;
    let mut native_cache_dir: Option<PathBuf> = None;
    let mut attest_key_file: Option<PathBuf> = None;
    let mut log_path: Option<PathBuf> = None;
    let mut ready_file: Option<PathBuf> = None;
    let mut session_timeout_secs: u64 = 900;
    let mut worker_bin: Option<PathBuf> = None;
    let mut shaders_dir: Option<PathBuf> = None;
    let mut compiler_bin: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        let res = (|| -> Result<(), String> {
            match arg.as_str() {
                "--audit-worker-fds" => audit_mode = true,
                "--mint-exec" => mint_exec = Some(PathBuf::from(next_arg(&mut args, "--mint-exec")?)),
                "--vk-sock" => vk_sock = Some(PathBuf::from(next_arg(&mut args, "--vk-sock")?)),
                "--vk-exec" => vk_exec = Some(PathBuf::from(next_arg(&mut args, "--vk-exec")?)),
                "--vk-cache-dir" => vk_cache_dir = Some(PathBuf::from(next_arg(&mut args, "--vk-cache-dir")?)),
                "--native-sock" => native_sock = Some(PathBuf::from(next_arg(&mut args, "--native-sock")?)),
                "--native-exec" => native_exec = Some(PathBuf::from(next_arg(&mut args, "--native-exec")?)),
                "--native-aot" => native_aot = Some(PathBuf::from(next_arg(&mut args, "--native-aot")?)),
                "--native-cache-dir" => native_cache_dir = Some(PathBuf::from(next_arg(&mut args, "--native-cache-dir")?)),
                "--attest-key-file" => attest_key_file = Some(PathBuf::from(next_arg(&mut args, "--attest-key-file")?)),
                "--log" => log_path = Some(PathBuf::from(next_arg(&mut args, "--log")?)),
                "--ready-file" => ready_file = Some(PathBuf::from(next_arg(&mut args, "--ready-file")?)),
                "--session-timeout" => {
                    let s = next_arg(&mut args, "--session-timeout")?;
                    let v: u64 = s.parse().map_err(|_| format!("invalid --session-timeout: {s}"))?;
                    if v < 10 {
                        return Err("--session-timeout must be >= 10".into());
                    }
                    session_timeout_secs = v;
                }
                "--worker" => worker_bin = Some(PathBuf::from(next_arg(&mut args, "--worker")?)),
                "--shaders" => shaders_dir = Some(PathBuf::from(next_arg(&mut args, "--shaders")?)),
                "--compiler" => compiler_bin = Some(PathBuf::from(next_arg(&mut args, "--compiler")?)),
                other => return Err(format!("unknown argument: {other}")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("gpu-mint-mux: {e}");
            std::process::exit(2);
        }
    }

    let result = if audit_mode {
        match (worker_bin, shaders_dir, native_sock) {
            (Some(w), Some(s), Some(n)) => run_audit_worker_fds(
                &w,
                &s,
                &n,
                compiler_bin.as_deref(),
                attest_key_file.as_deref(),
            ),
            _ => Err("--audit-worker-fds requires --worker, --shaders, and --native-sock".into()),
        }
    } else {
        match (mint_exec, log_path, ready_file) {
            (Some(m), Some(l), Some(r)) => run_mux(MuxConfig {
                mint_exec: m,
                vk_sock,
                vk_exec,
                vk_cache_dir,
                native_sock,
                native_exec,
                native_aot,
                native_cache_dir,
                attest_key_file,
                log_path: l,
                ready_file: r,
                session_timeout: Duration::from_secs(session_timeout_secs),
            }),
            _ => Err("mux mode requires --mint-exec, --log, and --ready-file".into()),
        }
    };

    if let Err(e) = result {
        eprintln!("FAIL: {e}");
        std::process::exit(1);
    }
}
