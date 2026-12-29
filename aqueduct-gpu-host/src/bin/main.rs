//! aqueduct-gpu-host daemon entry point.
//!
//! Phase 1.3a landed the daemon scaffolding + StubBackend.
//! Phase 1.3b lands MoltenVkBackend (binds ash::Entry::load,
//!   real Vulkan instance + device, frame stream → VkCommandBuffer).
//! Phase 1.3c lands SoftwareBackend (tiny-skia rasterisation of
//!   Atrium-native bundle ops; the stub is in place but submit_frame
//!   panics until the tiny-skia integration lands).
//!
//! Usage:
//!     aqueduct-gpu-host [--socket /tmp/aqueduct-gpu.sock]
//!                       [--backend stub|software|moltenvk|tier2|rdna4]
//!                       [--tier2]
//!                       [--cache-root PATH]
//!                       [--compile-binary PATH]
//!
//! `--backend` defaults to `stub` (protocol-correct, no GPU work).
//! See `docs/spec/aqueduct-gpu.md` §6.5 for backend tier semantics.
//!
//! `--backend tier2` selects [`Tier2Backend`], which actually runs
//! the SPIR-V shaders compiled by atrium-spv-compile through
//! atrium-spv-runtime.  Requires `--tier2` to also be passed so
//! the matching [`Tier2Registry`] is attached to the listener;
//! without it, every SPIR-V upload would arrive with
//! `tier2_id=None` and every draw would be skipped.  The
//! end-to-end "real Vulkan app exercises atrium-spv-*" path:
//!
//!     aqueduct-gpu-host --backend tier2 --tier2 \
//!         --cache-root /tmp/atrium-shaders \
//!         --compile-binary ./target/debug/atrium-spv-compile
//!
//! `--tier2` without `--backend tier2` attaches the registry so
//! SPIR-V uploads get compiled + cached, but the dispatch backend
//! (stub / software / moltenvk) ignores the `tier2_id`.  Useful
//! for warming the compile cache from a CI run that doesn't
//! care about the dispatch output.
//!
//! `--cache-root` / `--compile-binary` override
//! [`LoaderConfig::production`]'s defaults
//! (`/var/atrium/shaders` and `/usr/local/libexec/atrium-spv-
//! compile`).  Dev runs that lack root point both at workspace-
//! local paths.
//!
//! Logs honour `RUST_LOG`. Default level: `info`.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};

use aqueduct_gpu_host::{
    detect_cpu_profile, detect_device_profile, gpu_power_model_from_probe, Backend,
    CalibrationProfile, CostModelBackend, DeviceProfile, EnergySurface, GpuPowerModel,
    GpuTelemetryCaps, Listener, MoltenVkBackend, MoltenVkError, RouteMode, RoutingBackend,
    SoftwareBackend, StubBackend, SysctlEnergySurface, Tier2Backend, Tier2Registry,
};
use atrium_spv_loader::LoaderConfig;

const DEFAULT_SOCKET: &str = "/tmp/aqueduct-gpu.sock";
const DEFAULT_CARILLON_SOCK: &str = "/tmp/carillon.sock";
const DEFAULT_CARILLON_SHM: &str = "/tmp/carillon.shm";

/// Where the daemon listens for client work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    /// Unix-socket aqueduct envelope listener (host dev / CI default).
    Socket,
    /// Carillon ivshmem-doorbell endpoint (the FreeBSD-VM path): stand up
    /// an `IvshmemServer`, wait for QEMU, and run `serve_ivshmem` against
    /// the selected backend. See docs/spec/carillon.md.
    Carillon,
    /// Per-app jails: accept, and hand each connection to a worker of
    /// its own (`aqueduct_gpu_host::broker`). Reads nothing itself.
    Broker,
    /// Worker: serve one session on fd 0 (the client socket the broker
    /// passed), then exit.
    Stdin,
}

/// Backend kind selected at daemon startup. Cannot change mid-run
/// in Phase 1; live policy switching deferred to Phase 2+.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    /// `StubBackend` — protocol-correct, no GPU work. The Phase 1
    /// test target; useful for wire-path verification without a
    /// real GPU stack.
    Stub,
    /// `SoftwareBackend` — tier-1 tiny-skia rasterisation of
    /// Atrium-native bundle ops.  Rejects third-party SPIR-V
    /// (tier-2 territory).
    Software,
    /// `MoltenVkBackend` — real GPU via Apple's MoltenVK on macOS.
    MoltenVk,
    /// `Tier2Backend` — runs SPIR-V shaders compiled by atrium-spv-
    /// compile through atrium-spv-runtime.  Requires `--tier2` to
    /// also be passed so the matching `Tier2Registry` is attached
    /// to the listener; without it, every SPIR-V upload would
    /// arrive with `tier2_id=None` and every draw would be skipped.
    Tier2,
    /// `RoutingBackend` — the energy router *acting*: owns a Tier-2
    /// (`Tier2Backend`) and a Tier-3 (`MoltenVkBackend`) backend and
    /// dispatches each surface's frames to the tier its `RoutingPolicy`
    /// assigns, gated on tier-equivalence certification. Requires
    /// `--tier2`. See docs/spec/energy-policy.md §"Acting on the verdict".
    Routing,
    /// Per-connection native R9700 compute worker using the GPU service.
    Rdna4,
    /// Direct-to-hardware RDNA4 backend for Capsicum-confined workers.
    Rdna4Direct,
}

impl BackendKind {
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "stub"         => BackendKind::Stub,
            "software"     => BackendKind::Software,
            "moltenvk"     => BackendKind::MoltenVk,
            "tier2"        => BackendKind::Tier2,
            "routing"      => BackendKind::Routing,
            "rdna4"        => BackendKind::Rdna4,
            "rdna4-direct" => BackendKind::Rdna4Direct,
            other => return Err(anyhow!(
                "unknown --backend {other:?}; \
                 valid: stub | software | moltenvk | tier2 | routing | rdna4 | rdna4-direct"
            )),
        })
    }
}

struct Args {
    socket: PathBuf,
    transport: Transport,
    /// Carillon-mode socket QEMU connects to + shm backing file.
    carillon_sock: PathBuf,
    carillon_shm: PathBuf,
    backend: BackendKind,
    /// `true` if `--tier2` was passed; gates the Tier2Registry
    /// attach in `main`.
    tier2: bool,
    /// Override for `LoaderConfig.cache_root`.  `None` means
    /// keep `LoaderConfig::production()`'s value.
    cache_root: Option<PathBuf>,
    /// Override for `LoaderConfig.compile_binary`.  `None` means
    /// keep `LoaderConfig::production()`'s value.
    compile_binary: Option<PathBuf>,
    /// Path to a `spirv-opt` binary.  When set, each shader
    /// upload runs through `spirv-opt --ssa-rewrite
    /// --eliminate-dead-code-aggressive` before validate, so
    /// slangc's `OpVariable Function` lands as proper SSA.
    /// Arc 144.
    spirv_opt_binary: Option<PathBuf>,
    /// `--device-profile NAME`: wrap the chosen backend in the GPU
    /// device-cost model (accounting mode). `None` = no model (today's
    /// zero-overhead path). See docs/spec/gpu-device-model.md.
    device_profile: Option<DeviceProfile>,
    /// `--route perf|balanced|battery`: enable live Tier-2↔Tier-3 routing
    /// observation on the device model (requires `--device-profile`). The
    /// verdict is tallied + logged, not acted on (accounting-safe).
    route: Option<RouteMode>,
    /// `--calibrate`: fit the device model's efficiency scalars online
    /// against the backend's measured GPU time (requires `--device-profile`;
    /// only meaningful with a backend that reports timing, e.g. moltenvk).
    calibrate: bool,
    /// `--trust-tiers` (with `--backend routing`): bring-up shortcut that
    /// certifies every pipeline on creation so surfaces migrate without the
    /// real per-pipeline certification probe. NOT a production gate.
    trust_tiers: bool,
    /// `--auto-certify` (with `--backend routing`): the production gate. The
    /// first frame that uses an uncertified pipeline and copies its target to
    /// a buffer triggers a real differential certification (render on both
    /// tiers, compare). Replaces `--trust-tiers`; mutually exclusive with it.
    auto_certify: bool,
    /// `--cpu-share PERCENT`: the share of one processor this executor
    /// may use, as a bundle's `[resources] cpu` states it; the CPU backend
    /// draws with that many whole processors. A jailed worker reads it
    /// from its own bundle's manifest.
    cpu_share: Option<u32>,
}

/// The CPU share in the manifest of the bundle this program was started
/// from (`<bundle>/bin/<program>`), which in a jail is its root.
fn own_bundle_share() -> Option<u32> {
    let exe = std::env::current_exe().ok()?;
    let manifest = exe.parent()?.parent()?.join("atrium.toml");
    // A manifest is a few kilobytes; one that is not is not read.
    let size = std::fs::metadata(&manifest).ok()?.len();
    if size > 1 << 20 {
        return None;
    }
    aqueduct_gpu_host::share::manifest_share(&std::fs::read_to_string(manifest).ok()?)
}

fn parse_args() -> Result<Args> {
    let mut socket: Option<PathBuf> = None;
    let mut transport = Transport::Socket;
    let mut carillon_sock: Option<PathBuf> = None;
    let mut carillon_shm: Option<PathBuf> = None;
    let mut backend = BackendKind::Stub;
    let mut tier2 = false;
    let mut cache_root: Option<PathBuf> = None;
    let mut compile_binary: Option<PathBuf> = None;
    let mut spirv_opt_binary: Option<PathBuf> = None;
    let mut device_profile: Option<DeviceProfile> = None;
    let mut route: Option<RouteMode> = None;
    let mut calibrate = false;
    let mut trust_tiers = false;
    let mut auto_certify = false;
    let mut cpu_share: Option<u32> = None;
    let mut iter: Box<dyn Iterator<Item = String>> = Box::new(std::env::args().skip(1));
    // Installed as `aqueduct-gpu-worker` (the per-app jail's entry,
    // which portcullisd starts with no arguments): a Tier-2 worker on
    // fd 0, its shader cache in the jail's own tmpfs, the compiler
    // beside it.
    if worker_named("aqueduct-gpu-rdna4-worker") {
        transport = Transport::Stdin;
        backend = BackendKind::Rdna4;
    } else if worker_named(DIRECT_WORKER) {
        // The jail's entry for a worker that drives the GPU itself: the
        // broker minted its device descriptor and portcullisd put it at
        // fd 3. The jail has no GPU node to fall back on, so say so here
        // rather than fail later on a path that is not there.
        if !is_device(3) {
            anyhow::bail!("{DIRECT_WORKER}: fd 3 is not a device; the broker must pass a minted GPU descriptor \
                           (AQUEDUCT_GPU_WORKER_DEVICE=minted)");
        }
        std::env::set_var("ATRIUM_GPU_DEVICE_FD", "3");
        // Jailed workers must never fall back to /tmp or any path-based cache,
        // and accept their cache dirfd exclusively at fd 4 from portcullisd.
        aqueduct_gpu_host::broker::disable_rdna4_isa_cache_path_fallback();
        #[cfg(unix)]
        adopt_worker_cache_dirfd();
        std::env::remove_var("ATRIUM_RDNA4_ISA_CACHE_FD");
        transport = Transport::Stdin;
        backend = BackendKind::Rdna4Direct;
    } else if worker_named("aqueduct-gpu-worker") {
        let compiler = std::env::current_exe().ok()
            .map(|e| e.with_file_name("atrium-spv-compile"))
            .unwrap_or_else(|| PathBuf::from("/bin/atrium-spv-compile"));
        let defaults = vec![
            "--transport".into(), "stdin".into(),
            "--backend".into(), "tier2".into(), "--tier2".into(),
            // No disk cache: the jail has no writable filesystem, and
            // compiled code stays per app, in memory.
            "--cache-root".into(), "".into(),
            "--compile-binary".into(), compiler.to_string_lossy().into_owned(),
        ];
        iter = Box::new(defaults.into_iter().chain(std::env::args().skip(1)));
    }
    while let Some(a) = iter.next() {
        match a.as_str() {
            "--socket" => {
                socket = Some(PathBuf::from(
                    iter.next().ok_or_else(|| anyhow!("--socket needs an argument"))?
                ));
            }
            // The broker's own settings, read by `worker_device` / `shader_cache_dir`.
            "--worker-device" => {
                iter.next().ok_or_else(|| anyhow!("--worker-device needs an argument"))?;
            }
            "--shader-cache-dir" => {
                iter.next().ok_or_else(|| anyhow!("--shader-cache-dir needs an argument"))?;
            }
            "--transport" => {
                let v = iter.next().ok_or_else(|| anyhow!("--transport needs an argument"))?;
                transport = match v.as_str() {
                    "socket"   => Transport::Socket,
                    "carillon" => Transport::Carillon,
                    "broker"   => Transport::Broker,
                    "stdin"    => Transport::Stdin,
                    other => return Err(anyhow!(
                        "unknown --transport {other:?}; valid: socket | carillon | broker | stdin")),
                };
            }
            "--carillon-sock" => {
                carillon_sock = Some(PathBuf::from(
                    iter.next().ok_or_else(|| anyhow!("--carillon-sock needs an argument"))?
                ));
            }
            "--carillon-shm" => {
                carillon_shm = Some(PathBuf::from(
                    iter.next().ok_or_else(|| anyhow!("--carillon-shm needs an argument"))?
                ));
            }
            "--backend" => {
                let v = iter.next().ok_or_else(|| anyhow!("--backend needs an argument"))?;
                backend = BackendKind::from_str(&v)?;
            }
            "--cpu-share" => {
                let v = iter.next().ok_or_else(|| anyhow::anyhow!("--cpu-share needs a percentage"))?;
                cpu_share = Some(v.parse().map_err(|_| anyhow::anyhow!("--cpu-share {v}: not a percentage"))?);
            }
            "--tier2" => {
                tier2 = true;
            }
            "--cache-root" => {
                cache_root = Some(PathBuf::from(
                    iter.next().ok_or_else(|| anyhow!("--cache-root needs an argument"))?
                ));
            }
            "--compile-binary" => {
                compile_binary = Some(PathBuf::from(
                    iter.next().ok_or_else(|| anyhow!("--compile-binary needs an argument"))?
                ));
            }
            "--spirv-opt-binary" => {
                spirv_opt_binary = Some(PathBuf::from(
                    iter.next().ok_or_else(|| anyhow!("--spirv-opt-binary needs an argument"))?
                ));
            }
            "--device-profile" => {
                let v = iter.next()
                    .ok_or_else(|| anyhow!("--device-profile needs an argument"))?;
                if v == "auto" {
                    device_profile = None;
                } else {
                    device_profile = Some(DeviceProfile::from_name(&v).ok_or_else(|| anyhow!(
                        "unknown --device-profile {v:?}; valid: auto | passthrough | \
                         uma-apple-m4-max | discrete-rdna3-pcie4x16"))?);
                }
            }
            "--route" => {
                let v = iter.next().ok_or_else(|| anyhow!("--route needs an argument"))?;
                route = match v.as_str() {
                    "auto"     => None,
                    "perf"     => Some(RouteMode::Perf),
                    "balanced" => Some(RouteMode::Balanced),
                    "battery"  => Some(RouteMode::Battery),
                    other => return Err(anyhow!(
                        "unknown --route {other:?}; valid: auto | perf | balanced | battery")),
                };
            }
            "--calibrate" => {
                calibrate = true;
            }
            "--trust-tiers" => {
                trust_tiers = true;
            }
            "--auto-certify" => {
                auto_certify = true;
            }
            "--help" | "-h" => {
                println!("usage: aqueduct-gpu-host [--socket PATH] \
                    [--transport socket|carillon|broker|stdin] \
                    [--carillon-sock PATH] [--carillon-shm PATH] \
                    [--backend stub|software|moltenvk|tier2|routing|rdna4|rdna4-direct] \
                    [--tier2] [--cache-root PATH] [--compile-binary PATH] \
                    [--spirv-opt-binary PATH] \
                    [--device-profile auto|passthrough|uma-apple-m4-max|discrete-rdna3-pcie4x16] \
                    [--route auto|perf|balanced|battery] [--calibrate] \
                    [--trust-tiers | --auto-certify]");
                std::process::exit(0);
            }
            other => return Err(anyhow!("unknown arg {other:?}; try --help")),
        }
    }
    if !tier2 && (cache_root.is_some() || compile_binary.is_some()) {
        return Err(anyhow!(
            "--cache-root / --compile-binary require --tier2"
        ));
    }
    if route.is_some() && device_profile.is_none() && backend != BackendKind::Routing {
        return Err(anyhow!(
            "--route requires --device-profile (routing scores against the \
             device model's Tier-3 cost)"
        ));
    }
    if calibrate && device_profile.is_none() {
        return Err(anyhow!(
            "--calibrate requires --device-profile (calibration fits the \
             device model against measured GPU time)"
        ));
    }
    if backend == BackendKind::Rdna4 &&
        (transport != Transport::Stdin || tier2 || device_profile.is_some()) {
        anyhow::bail!("rdna4 requires one stdin worker, without a Tier-2 registry or cost model");
    }
    if backend == BackendKind::Rdna4Direct
        && (!matches!(transport, Transport::Broker | Transport::Stdin)
            || tier2
            || device_profile.is_some())
    {
        anyhow::bail!(
            "rdna4-direct requires broker or stdin worker transport, without --tier2 or --device-profile"
        );
    }
    if backend == BackendKind::Tier2 && !tier2 {
        return Err(anyhow!(
            "--backend tier2 requires --tier2 (the matching \
             Tier2Registry must be attached to the listener so \
             SPIR-V uploads have somewhere to compile through)"
        ));
    }
    if backend == BackendKind::Routing && !tier2 {
        return Err(anyhow!(
            "--backend routing requires --tier2 (the Tier-2 side is a \
             Tier2Backend, which needs the matching Tier2Registry)"
        ));
    }
    if trust_tiers && auto_certify {
        return Err(anyhow!(
            "--trust-tiers and --auto-certify are mutually exclusive: the \
             first blindly trusts every pipeline, the second proves each one \
             by a real differential. Pick the gate you want."
        ));
    }
    if (trust_tiers || auto_certify) && backend != BackendKind::Routing {
        return Err(anyhow!(
            "--trust-tiers / --auto-certify only apply to --backend routing"
        ));
    }
    Ok(Args {
        socket: socket.unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET)),
        transport,
        carillon_sock: carillon_sock.unwrap_or_else(|| PathBuf::from(DEFAULT_CARILLON_SOCK)),
        carillon_shm: carillon_shm.unwrap_or_else(|| PathBuf::from(DEFAULT_CARILLON_SHM)),
        backend,
        tier2,
        cache_root,
        compile_binary,
        spirv_opt_binary,
        device_profile,
        route,
        calibrate,
        trust_tiers,
        auto_certify,
        cpu_share,
    })
}

/// The entry name of a jailed worker that drives the GPU directly.
const DIRECT_WORKER: &str = "aqueduct-gpu-direct-worker";

/// Whether `fd` is open on a character device.
fn is_device(fd: std::os::fd::RawFd) -> bool {
    use std::os::unix::fs::FileTypeExt;
    // SAFETY: the descriptor is only borrowed for one fstat; a closed
    // number makes `try_clone_to_owned` fail.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    borrowed.try_clone_to_owned().ok()
        .and_then(|owned| std::fs::File::from(owned).metadata().ok())
        .is_some_and(|m| m.file_type().is_char_device())
}

/// Adopt the broker-supplied persistent shader cache `dirfd` at fd 4
/// before Capsicum entry, failing closed to memory-only on missing or invalid fds.
#[cfg(unix)]
fn adopt_worker_cache_dirfd() {
    use std::os::fd::FromRawFd;
    const WORKER_CACHE_FD: std::os::fd::RawFd = 4;
    static CALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if CALLED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }

    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` safely probes whether fd 4 is open without modifying it.
    if unsafe { libc::fstat(WORKER_CACHE_FD, st.as_mut_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EBADF) {
            log::info!(
                "{DIRECT_WORKER}: no shader cache dirfd at fd {WORKER_CACHE_FD}; running memory-only"
            );
        } else {
            log::warn!(
                "{DIRECT_WORKER}: shader cache fd {WORKER_CACHE_FD} probe failed ({err}); running memory-only"
            );
        }
        return;
    }

    // SAFETY: One-shot single-threaded `DIRECT_WORKER` startup call in `parse_args()`
    // before `share::settle()` or any Rust object owns any fd >= 3 (`env_logger::init()`
    // opens 0 fds and `is_device(3)` drops its cloned fd before returning). `fstat`
    // confirmed fd 4 is open and distinct from stdio (0..=2) and the GPU device (3),
    // so this `OwnedFd` is the unique owner of inherited fd 4.
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(WORKER_CACHE_FD) };
    match aqueduct_gpu_host::broker::adopt_rdna4_isa_cache_owned_dirfd(owned) {
        Ok(()) => log::info!(
            "{DIRECT_WORKER}: adopted persistent shader cache dirfd at fd {WORKER_CACHE_FD}"
        ),
        Err(e) => {
            log::warn!(
                "{DIRECT_WORKER}: ignoring invalid shader cache fd {WORKER_CACHE_FD} ({e}); running memory-only"
            );
        }
    }
}

fn worker_named(name: &str) -> bool {
    std::env::args().next().map(|a| {
        std::path::Path::new(&a).file_name().map(|f| f == name).unwrap_or(false)
    }).unwrap_or(false)
}

/// The broker's own arguments with the transport switched to `stdin`:
/// what an unconfined worker runs with.
fn worker_args() -> Vec<String> {
    let mut out = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--transport" { it.next(); continue; }
        if a == "--socket" { it.next(); continue; }
        if a == "--worker-device" { it.next(); continue; }
        if a == "--shader-cache-dir" { it.next(); continue; }
        out.push(a);
    }
    out.push("--transport".into());
    out.push("stdin".into());
    out
}

/// `--worker-device minted|cpu`: the broker's choice of what its workers
/// draw with, where a service file states it (a service's environment
/// takes only a few keys). It goes before `AQUEDUCT_GPU_WORKER_DEVICE`.
fn worker_device() -> Option<String> {
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--worker-device" {
            return it.next();
        }
    }
    None
}

/// `--shader-cache-dir PATH`: broker-side persistent shader cache root directory.
/// Defaults to [`aqueduct_gpu_host::broker::DEFAULT_SHADER_CACHE_DIR`]; an empty
/// string disables persistent disk caching.
fn shader_cache_dir() -> Option<PathBuf> {
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--shader-cache-dir" {
            return it
                .next()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
        }
    }
    Some(PathBuf::from(
        aqueduct_gpu_host::broker::DEFAULT_SHADER_CACHE_DIR,
    ))
}

/// Build the [`Tier2Registry`] from a base [`LoaderConfig::production`]
/// with any CLI overrides applied.  Ensures the cache directory exists
/// (the loader requires it on first compile) and reports the chosen
/// paths through `log::info!` for operational visibility.
fn make_tier2_registry(
    cache_root: Option<PathBuf>,
    compile_binary: Option<PathBuf>,
) -> Result<Arc<Tier2Registry>> {
    let mut cfg = LoaderConfig::production();
    if let Some(p) = cache_root { cfg.cache_root = p; }
    if let Some(p) = compile_binary { cfg.compile_binary = p; }
    if cfg.cache_root.as_os_str().is_empty() {
        log::info!("tier-2: no disk cache (compiled shaders stay in memory)");
    } else {
        std::fs::create_dir_all(&cfg.cache_root)
            .with_context(|| format!(
                "tier-2 cache-root {} not creatable",
                cfg.cache_root.display(),
            ))?;
    }
    if !cfg.compile_binary.exists() {
        // Not fatal at startup -- the binary might be installed
        // after the daemon launches, and tier-2 compile failure
        // is non-fatal at the wire level (the SPIR-V upload still
        // succeeds with tier2_id=None).  But warn loudly so the
        // operator sees the mis-configuration.
        log::warn!(
            "tier-2 compile-binary {} does not exist at startup; \
             every SPIR-V upload will fall through with \
             tier2_id=None until it appears",
            cfg.compile_binary.display(),
        );
    }
    log::info!(
        "tier-2 registry attached: cache-root={}, compile-binary={}",
        cfg.cache_root.display(), cfg.compile_binary.display(),
    );
    Ok(Arc::new(Tier2Registry::new(cfg)))
}

#[allow(clippy::too_many_arguments)]
fn make_backend(
    kind: BackendKind,
    tier2_registry: Option<&Arc<Tier2Registry>>,
    device_profile: Option<DeviceProfile>,
    route: Option<RouteMode>,
    calibrate: bool,
    trust_tiers: bool,
    auto_certify: bool,
) -> Result<Arc<dyn Backend>> {
    // Wrap a concrete backend in the device-cost model when --device-profile
    // is set, then erase to the trait object. CostModelBackend<B> is a
    // transparent forwarder, so the wrapped backend behaves identically
    // (accounting mode) while charging modeled cost per op. With --route it
    // also scores each frame Tier-2 vs Tier-3 (observational tally).
    fn finish<B: Backend + 'static>(
        b: B, profile: &Option<DeviceProfile>, route: Option<RouteMode>, calibrate: bool,
    ) -> Arc<dyn Backend> {
        match profile {
            Some(p) => {
                log::info!("device-model wrapping backend with profile '{}'", p.name);
                let mut cm = CostModelBackend::new(b, p.clone());
                if let Some(mode) = route {
                    log::info!("live routing enabled (mode {mode:?})");
                    cm = cm.with_routing(
                        detect_cpu_profile(), GpuPowerModel::discrete_rdna3(), mode);
                }
                if calibrate {
                    log::info!("online calibration enabled (fitting vs measured GPU time)");
                    cm = cm.with_calibration(CalibrationProfile::prior());
                }
                Arc::new(cm)
            }
            None => Arc::new(b),
        }
    }
    match kind {
        #[cfg(target_os = "freebsd")]
        BackendKind::Rdna4 => Ok(Arc::new(
            aqueduct_gpu_host::tier3_rdna4::Rdna4Backend::open().map_err(anyhow::Error::msg)?
        )),
        #[cfg(not(target_os = "freebsd"))]
        BackendKind::Rdna4 => anyhow::bail!("native RDNA4 execution requires the FreeBSD GPU service"),
        #[cfg(target_os = "freebsd")]
        BackendKind::Rdna4Direct => Ok(Arc::new(
            aqueduct_gpu_host::tier3_rdna4::Rdna4DirectBackend::open_from_env()
                .map_err(anyhow::Error::msg)?
        )),
        #[cfg(not(target_os = "freebsd"))]
        BackendKind::Rdna4Direct => anyhow::bail!("direct RDNA4 execution requires FreeBSD"),
        BackendKind::Stub     => Ok(finish(StubBackend::new(), &device_profile, route, calibrate)),
        BackendKind::Software => Ok(finish(SoftwareBackend::new(), &device_profile, route, calibrate)),
        BackendKind::MoltenVk => match MoltenVkBackend::new() {
            Ok(b) => {
                log::info!("MoltenVK backend: {}", b.device_summary());
                Ok(finish(b, &device_profile, route, calibrate))
            }
            Err(MoltenVkError::LoaderUnavailable(e)) => {
                log::warn!("MoltenVK loader unavailable: {e}; falling back to SoftwareBackend");
                Ok(finish(SoftwareBackend::new(), &device_profile, route, calibrate))
            }
            Err(e) => Err(anyhow!("MoltenVK init failed: {e}")),
        },
        BackendKind::Tier2 => {
            // The CLI parser already enforced --tier2 when this
            // arm is reached, so the registry is present.
            let reg = tier2_registry
                .ok_or_else(|| anyhow!(
                    "internal: BackendKind::Tier2 reached make_backend \
                     without a registry -- parse_args should have rejected"
                ))?
                .clone();
            log::info!("tier-2 backend selected; draws against \
                tier2_id-bearing pipelines will dispatch through \
                atrium-spv-runtime");
            Ok(finish(Tier2Backend::new(reg), &device_profile, route, calibrate))
        }
        BackendKind::Routing => {
            // The energy router acting: Tier-2 = Tier2Backend, Tier-3 = native
            // RDNA4 on FreeBSD (when present) or MoltenVK on macOS (Software
            // fallback when neither hardware GPU backend is available). The
            // device model lives *inside* RoutingBackend (its FrameRouter).
            let reg = tier2_registry
                .ok_or_else(|| anyhow!("internal: Routing reached make_backend without a registry"))?
                .clone();
            let t2: Arc<dyn Backend> = Arc::new(Tier2Backend::new(reg));
            let t3: Arc<dyn Backend> = {
                #[cfg(target_os = "freebsd")]
                {
                    if std::env::var_os("ATRIUM_RDNA4_DIRECT").is_some()
                        || std::env::var_os("ATRIUM_GPU_DEVICE_FD").is_some()
                    {
                        match aqueduct_gpu_host::tier3_rdna4::Rdna4DirectBackend::open_from_env() {
                            Ok(b) => {
                                log::info!("routing Tier-3: native Rdna4DirectBackend");
                                Arc::new(b)
                            }
                            Err(e) => {
                                log::warn!(
                                    "routing Tier-3: Rdna4DirectBackend unavailable ({e}); using SoftwareBackend"
                                );
                                Arc::new(SoftwareBackend::new())
                            }
                        }
                    } else {
                        match aqueduct_gpu_host::tier3_rdna4::Rdna4Backend::open() {
                            Ok(b) => {
                                log::info!("routing Tier-3: native Rdna4Backend");
                                Arc::new(b)
                            }
                            Err(e) => {
                                log::warn!(
                                    "routing Tier-3: Rdna4Backend unavailable ({e}); using SoftwareBackend"
                                );
                                Arc::new(SoftwareBackend::new())
                            }
                        }
                    }
                }
                #[cfg(not(target_os = "freebsd"))]
                {
                    match MoltenVkBackend::new() {
                        Ok(b) => {
                            log::info!("routing Tier-3: MoltenVK ({})", b.device_summary());
                            Arc::new(b)
                        }
                        Err(MoltenVkError::LoaderUnavailable(e)) => {
                            log::warn!(
                                "routing Tier-3: MoltenVK unavailable ({e}); using SoftwareBackend"
                            );
                            Arc::new(SoftwareBackend::new())
                        }
                        Err(e) => return Err(anyhow!("MoltenVK init failed: {e}")),
                    }
                }
            };
            let cpu = detect_cpu_profile();
            let (auto_profile, auto_power) = detect_device_profile(t3.identity());
            let has_explicit_profile = device_profile.is_some();
            let profile = device_profile.unwrap_or(auto_profile);
            let power = if has_explicit_profile {
                gpu_power_model_from_probe(&profile, GpuTelemetryCaps::default())
            } else {
                auto_power
            };
            let surface = Arc::new(SysctlEnergySurface::system());
            let (mode, dynamic_surface) = match route {
                Some(explicit) => (explicit, None),
                None => (
                    surface
                        .sample()
                        .map(|s| s.mode)
                        .unwrap_or(RouteMode::Balanced),
                    Some(surface),
                ),
            };
            let gate = if trust_tiers { "trust-tiers (bring-up)" }
                else if auto_certify { "auto-certify (real differential)" }
                else { "none (pipelines stay pinned until certified)" };
            log::info!(
                "routing backend: cpu='{}' profile='{}', mode={mode:?} (dynamic_surface={}), gate={gate}",
                cpu.name, profile.name, dynamic_surface.is_some());
            let mut rb = RoutingBackend::new(t2, t3, profile, cpu, power, mode);
            if let Some(surf) = dynamic_surface {
                rb = rb.with_energy_surface(surf);
            }
            let rb = if trust_tiers { rb.with_trusted_tiers() }
                else if auto_certify { rb.with_auto_certify() }
                else { rb };
            Ok(Arc::new(rb))
        }
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .init();

    // `--drawing [SOCKET]`: what the running broker's workers draw with,
    // as it wrote it beside its socket.
    let mut asked = std::env::args().skip(1);
    if asked.next().as_deref() == Some("--drawing") {
        let socket = asked.next().unwrap_or_else(|| "/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock".into());
        let file = std::path::Path::new(&socket)
            .parent()
            .map(|dir| dir.join(aqueduct_gpu_host::broker::DRAWING_FILE))
            .ok_or_else(|| anyhow::anyhow!("{socket}: no directory"))?;
        let said = std::fs::read_to_string(&file)
            .map_err(|e| anyhow::anyhow!("no GPU broker has said what it draws with ({}: {e})", file.display()))?;
        print!("{said}");
        return Ok(());
    }

    let args = parse_args()?;
    // The broker builds no backend and parses no client data.
    if args.transport == Transport::Broker {
        let launch = aqueduct_gpu_host::broker::WorkerLaunch::from_settings_with_cache(
            worker_args(),
            worker_device(),
            shader_cache_dir(),
        )?;
        return aqueduct_gpu_host::broker::run(&args.socket, launch);
    }
    log::info!(
        "aqueduct-gpu-host starting (backend: {:?}, tier2: {})",
        args.backend, args.tier2,
    );
    let share = args.cpu_share.or_else(|| {
        (worker_named("aqueduct-gpu-worker") || worker_named("aqueduct-gpu-rdna4-worker"))
            .then(own_bundle_share)
            .flatten()
    });
    let threads = aqueduct_gpu_host::share::settle(share);
    match share {
        Some(percent) => log::info!("cpu share {percent}%: drawing with {threads} thread(s)"),
        None => log::info!("no cpu share stated: drawing with {threads} thread(s)"),
    }

    // Build the registry up front (when --tier2): both the
    // listener and the Tier2Backend point at the same Arc, so
    // SPIR-V uploads land in the same compiled-shader pool the
    // dispatch path reads from.
    let registry: Option<Arc<Tier2Registry>> = if args.tier2 {
        Some(make_tier2_registry(args.cache_root, args.compile_binary)?)
    } else {
        None
    };

    let backend = make_backend(
        args.backend, registry.as_ref(), args.device_profile.clone(), args.route,
        args.calibrate, args.trust_tiers, args.auto_certify)?;

    // Carillon (FreeBSD-VM) transport: stand up the ivshmem-doorbell
    // endpoint instead of the Unix-socket listener.
    if args.transport == Transport::Carillon {
        #[cfg(unix)]
        {
            return run_carillon(
                &args.carillon_sock,
                &args.carillon_shm,
                args.backend,
                backend,
                registry.clone(),
            );
        }
        #[cfg(not(unix))]
        {
            return Err(anyhow!("--transport carillon requires a unix host"));
        }
    }

    if args.transport == Transport::Stdin {
        return serve_stdin(args.backend, backend, registry, args.spirv_opt_binary);
    }

    // Every session gets a backend of its own: clients number their ids
    // alike, so a shared one would let them name each other's objects.
    // The one built above proved the backend can be made; it serves the
    // first session.
    let first = std::sync::Mutex::new(Some(backend));
    let (kind, reg, profile) = (args.backend, registry.clone(), args.device_profile.clone());
    let (route, calibrate, trust, certify) =
        (args.route, args.calibrate, args.trust_tiers, args.auto_certify);
    let factory: aqueduct_gpu_host::BackendFactory = Arc::new(move || {
        if let Some(b) = first.lock().map_err(|_| "backend lock poisoned".to_string())?.take() {
            return Ok(b);
        }
        make_backend(kind, reg.as_ref(), profile.clone(), route, calibrate, trust, certify)
            .map_err(|e| format!("{e:#}"))
    });
    let mut listener = Listener::bind_per_session(&args.socket, factory)?;
    if let Some(reg) = registry {
        listener = listener.with_tier2_registry(reg);
    }
    if let Some(p) = args.spirv_opt_binary {
        if !p.exists() {
            log::warn!(
                "--spirv-opt-binary {} does not exist at startup; \
                 SSA-rewrite will be skipped (slangc shaders with \
                 OpVariable Function will fail compile until the \
                 binary appears)",
                p.display(),
            );
        } else {
            log::info!("spirv-opt SSA-rewrite enabled: {}", p.display());
        }
        listener = listener.with_spirv_opt_binary(p);
    }
    listener.accept_loop()?;
    Ok(())
}

/// Worker mode: one session on fd 0, which must be the client's socket.
fn serve_stdin(
    backend_kind: BackendKind,
    backend: Arc<dyn Backend>,
    registry: Option<Arc<Tier2Registry>>,
    spirv_opt: Option<PathBuf>,
) -> Result<()> {
    use std::os::fd::FromRawFd;
    use std::os::unix::net::UnixStream;
    // SAFETY: fd 0 is ours for the life of the process; it is the
    // client socket the broker handed over (a non-socket fails the
    // first read and the session ends).
    let stream = unsafe { UnixStream::from_raw_fd(0) };
    let conn = aqueduct::Connection::wrap(stream).context("wrap stdin")?;
    let mut sess = aqueduct_gpu_host::Session::new(conn, backend);
    if let Some(r) = registry { sess.set_tier2_registry(r); }
    if let Some(b) = spirv_opt { sess.set_spirv_opt_binary(b); }
    log::info!("worker: serving one session on stdin");
    match sess.run() {
        Ok(()) => log::info!("worker: session ended cleanly"),
        Err(e) => log::warn!("worker: session ended with error: {e}"),
    }
    if backend_kind == BackendKind::Rdna4Direct {
        let s = aqueduct_gpu_host::broker::rdna4_isa_cache_stats();
        log::info!(
            "isa-cache: hits_mem={} hits_disk={} misses={} compiles={} rejects={} stores={}",
            s.mem_hits, s.disk_hits, s.misses, s.compiles, s.rejects, s.stores,
        );
    }
    Ok(())
}

/// Carillon transport (bridge mode): create the `IvshmemServer`, wait for
/// QEMU to connect (run-vm.sh --carillon), then bridge the shared-memory
/// byte FIFOs to a real `Session` over a socketpair — so the guest drives
/// the **full aqueduct-gpu wire** (handshake, resource creation, frame
/// submit, readback) against the selected backend, exactly as a socket
/// client would. The daemon runs until killed.
///
/// Verified host-side by `tests/carillon_wire.rs` (a real frame to Metal
/// through the same byte FIFOs + bridge). The VM session additionally
/// exercises the QEMU `send_init` handshake + MSI-X doorbell delivery.
#[cfg(unix)]
fn run_carillon(
    sock: &std::path::Path,
    shm: &std::path::Path,
    backend_kind: BackendKind,
    backend: Arc<dyn Backend>,
    registry: Option<Arc<Tier2Registry>>,
) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;

    use aqueduct::Connection;
    use aqueduct_gpu_host::carillon::{
        layout, pump_fd_to_stream_with, pump_stream_to_fd_with, Doorbell, Waiter,
    };
    use aqueduct_gpu_host::{IvshmemServer, Session};

    let mut server = IvshmemServer::new(sock, shm, layout::TOTAL_SIZE)
        .with_context(|| format!("carillon: IvshmemServer on {}", sock.display()))?;
    log::info!(
        "carillon: IvshmemServer on {} (shm {}); launch scripts/run-vm.sh \
         --carillon and waiting for QEMU…",
        sock.display(),
        shm.display(),
    );

    while !server.try_accept()? {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    log::info!(
        "carillon: QEMU connected; bridging the full wire to a Session on \
         the {:?} backend",
        backend_kind
    );

    // A real Session on one socketpair end; the bridge pumps shuttle bytes
    // between the shared-memory FIFOs and the other end.
    let (sess_sock, bridge_sock) = UnixStream::pair()?;
    let bridge_fd = bridge_sock.as_raw_fd();
    let shutdown = Doorbell::new()?;

    std::thread::scope(|s| {
        // Session: reads requests from sess_sock, writes responses back.
        let be = backend.clone();
        let reg = registry.clone();
        s.spawn(move || {
            match Connection::wrap(sess_sock) {
                Ok(conn) => {
                    let mut sess = Session::new(conn, be);
                    if let Some(r) = reg {
                        sess.set_tier2_registry(r); // so Tier-2 (routing home) can render
                    }
                    let _ = sess.run();
                }
                Err(e) => log::error!("carillon: Connection::wrap: {e}"),
            }
        });
        // g2h FIFO (guest requests) → Session socket. Wakes on the
        // guest→host doorbell (server_read_fd); exits on shutdown.
        s.spawn(|| {
            let waiter = match Waiter::new(server.doorbell_read_fd(), shutdown.read_fd()) {
                Ok(w) => w,
                Err(e) => { log::error!("carillon: waiter: {e}"); return; }
            };
            pump_stream_to_fd_with(
                bridge_fd, server.region(), layout::STREAM_G2H_OFFSET,
                layout::C_STREAM_G2H_HEAD, layout::C_STREAM_G2H_TAIL,
                || match waiter.wait() {
                    Ok(w) => !w.shutdown,
                    Err(_) => false,
                },
            );
        });
        // Session socket → h2g FIFO (responses); ring the guest (MSI-X).
        s.spawn(|| {
            pump_fd_to_stream_with(
                bridge_fd, server.region(), layout::STREAM_H2G_OFFSET,
                layout::C_STREAM_H2G_HEAD, layout::C_STREAM_H2G_TAIL,
                || server.notify_peer(),
            );
        });
    });
    Ok(())
}
