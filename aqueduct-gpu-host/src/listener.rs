//! Unix-domain-socket listener for incoming guest connections.
//!
//! Each accepted connection becomes a [`Session`] running on its
//! own OS thread.
//!
//! Backends key their objects by the client's resource ids, and every
//! client numbers its ids from 1, so two sessions on one backend would
//! name each other's objects (in direct ops, in frames and descriptors,
//! and at teardown). Each session therefore gets a backend of its own:
//! [`Listener::bind_per_session`] builds one per connection, so an id
//! from another session resolves to nothing, and at most
//! [`MAX_LIVE_SESSIONS`] are live at once. [`Listener::bind`] wraps a
//! single backend the caller keeps, for tests that read its storage; it
//! serves one session at a time, and a second connection waits for the
//! first to end (at most [`SHARED_SESSION_WAIT`]) or is refused.
//!
//! All sessions share one executor (and, with Tier-2, run app shader
//! code in this process), so this listener serves only its own user:
//! the socket is mode 0600 and a peer with another uid is refused.
//! Multi-app hosts use the broker (`--transport broker`, one jail per
//! connection; docs/spec/tier2-robust-access.md §4) instead.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use aqueduct::Connection;

use crate::backend::Backend;
use crate::session::Session;
use crate::shader_cache::ShaderCache;
use crate::tier2_registry::Tier2Registry;

/// Builds the backend for one session.
pub type BackendFactory =
    Arc<dyn Fn() -> std::result::Result<Arc<dyn Backend>, String> + Send + Sync>;

/// How long a connection to a [`Listener::bind`] listener waits for the
/// session before it to end.
pub const SHARED_SESSION_WAIT: Duration = Duration::from_secs(5);

/// Most sessions a [`Listener::bind_per_session`] listener keeps live at
/// once. Each builds a whole backend (a GPU one opens the device and its
/// rings), so a connection loop is refused past this.
pub const MAX_LIVE_SESSIONS: usize = 16;

/// Counts a per-session listener's live sessions; released on drop.
struct LiveSession(Arc<std::sync::atomic::AtomicUsize>);

impl LiveSession {
    fn take(live: &Arc<std::sync::atomic::AtomicUsize>) -> Option<Self> {
        use std::sync::atomic::Ordering;
        live.fetch_update(Ordering::AcqRel, Ordering::Acquire,
            |n| (n < MAX_LIVE_SESSIONS).then_some(n + 1)).ok()?;
        Some(Self(Arc::clone(live)))
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Where sessions get their backend.
enum BackendSource {
    /// A fresh backend per session.
    PerSession(BackendFactory),
    /// One backend, held by at most one session at a time (`busy`).
    Shared { backend: Arc<dyn Backend>, busy: Arc<(Mutex<bool>, Condvar)> },
}

/// Releases a shared backend when its session ends, however it ends.
struct SharedTurn(Arc<(Mutex<bool>, Condvar)>);

impl SharedTurn {
    /// Waits until no other session holds the backend, at most `wait`.
    fn take(busy: &Arc<(Mutex<bool>, Condvar)>, wait: Duration) -> Option<Self> {
        let (lock, cv) = &**busy;
        let deadline = Instant::now() + wait;
        let mut held = lock.lock().ok()?;
        while *held {
            let left = deadline.checked_duration_since(Instant::now())?;
            let (next, _) = cv.wait_timeout(held, left).ok()?;
            held = next;
        }
        *held = true;
        Some(Self(Arc::clone(busy)))
    }
}

impl Drop for SharedTurn {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        if let Ok(mut held) = lock.lock() { *held = false; }
        cv.notify_one();
    }
}

/// The host endpoint's accept loop.
pub struct Listener {
    socket_path: PathBuf,
    listener: UnixListener,
    source: BackendSource,
    /// Live sessions of a per-session listener (see [`MAX_LIVE_SESSIONS`]).
    live: Arc<std::sync::atomic::AtomicUsize>,
    /// Process-wide shader cache shared across sessions. `None` means
    /// resolves always miss and uploads aren't cached (legacy
    /// behaviour kept for tests that don't need warm-path).
    shader_cache: Option<Arc<ShaderCache>>,
    /// Process-wide Tier-2 software-shader registry shared across
    /// sessions. `None` means uploads skip the atrium-spv-compile
    /// pipeline. Tier-2 failures are non-fatal at the wire level.
    tier2_registry: Option<Arc<Tier2Registry>>,
    /// Path to the `spirv-opt` binary.  When set, each shader
    /// upload runs through `--ssa-rewrite --eliminate-dead-code-
    /// aggressive` before validate -- promotes `OpVariable
    /// Function` to OpPhi-form SSA so slangc output with
    /// function-local variables (loops, branches) lands cleanly
    /// in the atrium-spv-frontend.  Arc 144.
    spirv_opt_binary: Option<PathBuf>,
}

impl Listener {
    /// Bind a listener at `socket_path` whose sessions each get a backend
    /// from `factory`. A session whose backend can't be built is closed.
    /// Removes any existing socket file at that path (the daemon owns the
    /// path exclusively per its lifetime).
    pub fn bind_per_session(socket_path: impl AsRef<Path>, factory: BackendFactory) -> Result<Self> {
        Self::bind_source(socket_path, BackendSource::PerSession(factory))
    }

    /// Bind a listener at `socket_path` that serves `backend` to one
    /// session at a time (see the module docs). For tests that read the
    /// backend's storage; a daemon uses [`Listener::bind_per_session`].
    pub fn bind(socket_path: impl AsRef<Path>, backend: Arc<dyn Backend>) -> Result<Self> {
        let busy = Arc::new((Mutex::new(false), Condvar::new()));
        Self::bind_source(socket_path, BackendSource::Shared { backend, busy })
    }

    fn bind_source(socket_path: impl AsRef<Path>, source: BackendSource) -> Result<Self> {
        let socket_path = socket_path.as_ref().to_path_buf();
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("bind {}", socket_path.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("chmod {}", socket_path.display()))?;
        }
        log::info!("listening on {} (own uid only)", socket_path.display());
        Ok(Self {
            socket_path, listener, source,
            live: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            shader_cache: None,
            tier2_registry: None,
            spirv_opt_binary: None,
        })
    }

    /// Attach a shader cache for the warm path. Sessions will
    /// consult it during `OP_GPU_SHADER_RESOLVE` and populate it
    /// after successful `OP_GPU_SHADER_UPLOAD` validation. Builder-
    /// style — call once before `accept_loop`.
    pub fn with_shader_cache(mut self, cache: Arc<ShaderCache>) -> Self {
        self.shader_cache = Some(cache);
        self
    }

    /// Attach a Tier-2 software-shader registry. Sessions will
    /// route every successful SPIR-V upload through it for
    /// AOT compilation into a dlopened .so. Builder-style.
    pub fn with_tier2_registry(mut self, reg: Arc<Tier2Registry>) -> Self {
        self.tier2_registry = Some(reg);
        self
    }

    /// Attach the path to a `spirv-opt` binary.  When set,
    /// `Session::handle_shader_upload` runs the SPIR-V through
    /// `spirv-opt --ssa-rewrite --eliminate-dead-code-aggressive`
    /// before the validator -- promotes `OpVariable Function` to
    /// proper SSA so slangc output with loops / branches / any
    /// function-local variable lands in the frontend cleanly.
    /// Builder-style.  Arc 144.
    pub fn with_spirv_opt_binary(mut self, binary: PathBuf) -> Self {
        self.spirv_opt_binary = Some(binary);
        self
    }

    /// The socket path the listener is bound to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accept connections until interrupted. Each accepted
    /// connection becomes a thread running a [`Session::run`] loop.
    /// Returns only on listener error (typically the socket being
    /// closed externally).
    pub fn accept_loop(self) -> Result<()> {
        for incoming in self.listener.incoming() {
            match incoming {
                Ok(stream) => {
                    // SAFETY: geteuid has no failure mode.
                    let me = unsafe { libc::geteuid() };
                    match crate::broker::peer_uid(&stream) {
                        Some(uid) if uid == me => {}
                        other => {
                            log::warn!("REFUSED client uid {other:?}: the shared \
                                        listener serves only uid {me}; use the broker");
                            continue;
                        }
                    }
                    let live = match &self.source {
                        BackendSource::PerSession(_) => match LiveSession::take(&self.live) {
                            Some(l) => Some(l),
                            None => {
                                log::warn!("REFUSED client: {MAX_LIVE_SESSIONS} sessions \
                                            are already live on this listener");
                                continue;
                            }
                        },
                        BackendSource::Shared { .. } => None,
                    };
                    let conn = match Connection::wrap(stream) {
                        Ok(c) => c,
                        Err(e) => {
                            log::warn!("dropped a client: wrap accepted stream: {e}");
                            continue;
                        }
                    };
                    let source = match &self.source {
                        BackendSource::PerSession(f) => BackendSource::PerSession(Arc::clone(f)),
                        BackendSource::Shared { backend, busy } => BackendSource::Shared {
                            backend: Arc::clone(backend), busy: Arc::clone(busy),
                        },
                    };
                    let cache = self.shader_cache.clone();
                    let tier2 = self.tier2_registry.clone();
                    let spirv_opt = self.spirv_opt_binary.clone();
                    log::info!("new client connection");
                    thread::Builder::new()
                        .name("aqueduct-gpu-session".to_string())
                        .spawn(move || {
                            let _live = live;
                            let (backend, _turn) = match source {
                                BackendSource::PerSession(make) => match make() {
                                    Ok(b) => (b, None),
                                    Err(e) => {
                                        log::warn!("REFUSED client: no backend for its session: {e}");
                                        return;
                                    }
                                },
                                BackendSource::Shared { backend, busy } => {
                                    match SharedTurn::take(&busy, SHARED_SESSION_WAIT) {
                                        Some(turn) => (backend, Some(turn)),
                                        None => {
                                            log::warn!("REFUSED client: this listener's one \
                                                        backend is serving another session");
                                            return;
                                        }
                                    }
                                }
                            };
                            let mut sess = Session::new(conn, backend);
                            if let Some(c) = cache { sess.set_shader_cache(c); }
                            if let Some(r) = tier2 { sess.set_tier2_registry(r); }
                            if let Some(b) = spirv_opt { sess.set_spirv_opt_binary(b); }
                            if let Err(e) = sess.run() {
                                log::warn!("session ended with error: {e}");
                            } else {
                                log::info!("session ended cleanly");
                            }
                        })
                        .map(drop)
                        .unwrap_or_else(|e| log::warn!("dropped a client: spawn session thread: {e}"));
                }
                Err(e) => {
                    log::warn!("accept error: {e}");
                    break;
                }
            }
        }
        Ok(())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // Best-effort socket cleanup. We don't fail on missing path.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}
