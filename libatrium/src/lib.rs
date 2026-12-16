//! libatrium — the Insula platform library, C ABI surface.
//!
//! Apps (in any language) link against this shared
//! object to talk to the Insula platform. Per
//! `docs/spec/insula.md` §2.3.
//!
//! # v0 surface
//!
//! Three calls — the absolute minimum for a "hello
//! world" Insula app:
//!
//! - [`atrium_init`] — handshake with the platform on
//!   startup. Reports the SDK version the app was built
//!   against; receives back a status (`0` on success).
//! - [`atrium_log`] — log a message at a given severity
//!   level. v0 writes to stderr with a structured
//!   prefix; subsequent slices route via Aqueduct to
//!   the system log service.
//! - [`atrium_exit`] — clean termination with an exit
//!   code. Flushes platform-side state (none yet) and
//!   then `exit`s.
//!
//! Subsequent slices add: `atrium_fresco_*` for window
//! creation, `atrium_storage_*` for the app's Tessera
//! namespace, `atrium_net_connect` for the network
//! broker, `atrium_limen_*` for cross-jail embeds,
//! `atrium_keychain_*` for Vestibulum, ... — each one
//! a thin C-ABI wrapper around an Aqueduct typed
//! message exchange (see `limen.md` §2 layering note).

#![warn(missing_docs)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod inspect;
pub mod plugin;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_uint};
use std::sync::Mutex;

use aqueduct::Connection;
use aqueduct::classes::{CLASS_LOG, CLASS_NET, CLASS_NOTIFY, CLASS_TABELLARIUS, CLASS_VESTIBULUM};
use aqueduct::envelope::{flag, Header};

/// Lazily-initialized platform connection. None until
/// [`atrium_init`] runs; populated to `Some(conn)` if the
/// environment exposes a socket path via
/// `ATRIUM_LOG_SOCKET`; stays `None` otherwise (in which
/// case [`atrium_log`] falls back to stderr).
///
/// Log messages route over [`CLASS_LOG`] (the dedicated
/// log-forwarding opcode class registered in the
/// Aqueduct class registry).
static PLATFORM_CONN: Mutex<Option<Connection>> = Mutex::new(None);

/// Log severity. Matches syslog ordering: lower = more
/// verbose.
pub const ATRIUM_LOG_TRACE: c_uint = 0;
/// Debug-level log.
pub const ATRIUM_LOG_DEBUG: c_uint = 1;
/// Informational log.
pub const ATRIUM_LOG_INFO: c_uint = 2;
/// Warning log.
pub const ATRIUM_LOG_WARN: c_uint = 3;
/// Error log.
pub const ATRIUM_LOG_ERROR: c_uint = 4;

/// Status returned by [`atrium_init`].
pub const ATRIUM_OK: c_int = 0;
/// Status: the platform does not support the requested
/// SDK version.
pub const ATRIUM_ERR_SDK_VERSION: c_int = -1;
/// Status: a required platform service is unreachable.
pub const ATRIUM_ERR_PLATFORM_UNREACHABLE: c_int = -2;

/// Checked FFI byte-slice length against null and `isize::MAX`.
pub(crate) fn checked_slice_bytes(is_null: bool, len: usize) -> Option<usize> {
    if is_null || len > isize::MAX as usize {
        None
    } else {
        Some(len)
    }
}

/// Checked `[u16 len | service | challenge]` allocation length against overflow and `isize::MAX`.
pub(crate) fn checked_keychain_payload_len(svc_len: usize, challenge_len: usize) -> Option<usize> {
    if svc_len > u16::MAX as usize {
        return None;
    }
    let total = 2usize.checked_add(svc_len)?.checked_add(challenge_len)?;
    if total > isize::MAX as usize {
        None
    } else {
        Some(total)
    }
}

/// Checked `AtriumGlyph` slice element count against null (when `n > 0`) and `isize::MAX` byte span.
pub(crate) fn checked_glyph_count(is_null: bool, n_glyphs: usize) -> Option<usize> {
    if is_null && n_glyphs > 0 {
        return None;
    }
    n_glyphs
        .checked_mul(std::mem::size_of::<AtriumGlyph>())
        .filter(|&bytes| bytes <= isize::MAX as usize)
        .map(|_| n_glyphs)
}

/// Initialize the Atrium platform connection.
///
/// Apps call this exactly once, early in `main` (or
/// runtime startup). Arguments report the SDK major /
/// minor version the app was built against; the
/// platform decides whether it can serve that version
/// and returns:
///
/// - [`ATRIUM_OK`] — handshake succeeded; the app may
///   proceed to use other platform calls.
/// - [`ATRIUM_ERR_SDK_VERSION`] — platform is too old
///   for this SDK version. App should exit gracefully.
/// - [`ATRIUM_ERR_PLATFORM_UNREACHABLE`] — the platform
///   library is loaded but cannot reach the Atrium
///   host (e.g. Aqueduct socket missing). Indicates a
///   broken install or a jail without the required
///   capabilities.
///
/// v0 logs the call to stderr and tries to open a
/// connection to the platform log service if
/// `ATRIUM_LOG_SOCKET` is set in the environment. Any
/// connect failure falls back to stderr-only mode and
/// still returns `ATRIUM_OK` — failed-to-connect is a
/// degraded mode, not a hard error (matches the
/// principle that an app should always be able to
/// initialize and log).
#[no_mangle]
pub extern "C" fn atrium_init(
    sdk_major: c_uint,
    sdk_minor: c_uint,
) -> c_int {
    eprintln!(
        "[insula][libatrium] atrium_init(sdk={}.{})",
        sdk_major, sdk_minor
    );

    // Try to open the platform connection. Best-effort:
    // failure here just keeps us in stderr-only mode.
    if let Ok(path) = std::env::var("ATRIUM_LOG_SOCKET") {
        match Connection::connect(&path) {
            Ok(conn) => {
                if let Ok(mut guard) = PLATFORM_CONN.lock() {
                    *guard = Some(conn);
                }
                eprintln!(
                    "[insula][libatrium] connected to platform log at {}",
                    path
                );
            }
            Err(e) => {
                eprintln!(
                    "[insula][libatrium] could not open ATRIUM_LOG_SOCKET={}: {} \
                     (falling back to stderr-only)",
                    path, e
                );
            }
        }
    }

    ATRIUM_OK
}

/// Emit a log message at the given level.
///
/// `msg` is a NUL-terminated UTF-8 string. NULL or
/// invalid UTF-8 produces a structured "invalid log
/// payload" trace rather than crashing.
///
/// v0 writes to stderr with `[insula][LEVEL]` prefix;
/// later slices route via Aqueduct.
///
/// # Safety
///
/// `msg` must be either NULL or a valid pointer to a
/// NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn atrium_log(
    level: c_uint,
    msg: *const c_char,
) {
    let level_str = match level {
        ATRIUM_LOG_TRACE => "TRACE",
        ATRIUM_LOG_DEBUG => "DEBUG",
        ATRIUM_LOG_INFO => "INFO",
        ATRIUM_LOG_WARN => "WARN",
        ATRIUM_LOG_ERROR => "ERROR",
        _ => "?",
    };

    let payload = if msg.is_null() {
        std::borrow::Cow::Borrowed("<null>")
    } else {
        // SAFETY: caller's responsibility per the
        // function's safety doc.
        CStr::from_ptr(msg).to_string_lossy()
    };

    // Always emit to stderr — it's the universal floor
    // and useful for development.
    eprintln!("[insula][{}] {}", level_str, payload);

    // If a platform connection is up, also forward over
    // Aqueduct. Best-effort: a failed send leaves the
    // stderr line as the surviving log.
    //
    // v0 wire payload: [u8 level | utf8 message bytes].
    // This is the smoke-test shape over CLASS_ECHO;
    // the real log service will define a typed schema.
    if let Ok(mut guard) = PLATFORM_CONN.lock() {
        if let Some(conn) = guard.as_mut() {
            let mut payload_bytes = Vec::with_capacity(payload.len() + 1);
            payload_bytes.push(level as u8);
            payload_bytes.extend_from_slice(payload.as_bytes());
            let _ = conn.send_message(
                CLASS_LOG,
                0,                 // op = 0 (log forward; [level_u8 | utf8])
                flag::ASYNC_EVENT, // fire-and-forget; no reply expected
                &payload_bytes,
            );
        }
    }
}

/// Cleanly terminate the Insula app.
///
/// Flushes any platform-side state (none in v0) and
/// then `exit`s the process with the given code.
#[no_mangle]
pub extern "C" fn atrium_exit(code: c_int) -> ! {
    eprintln!("[insula][libatrium] atrium_exit({})", code);
    std::process::exit(code);
}

// =====================================================
// Storage — access to the app's sandbox container.
// =====================================================

/// Returned by [`atrium_storage_open`] on success: the
/// raw OS file descriptor the app uses with standard
/// `read(2)` / `write(2)` / `close(2)`.
pub type AtriumFd = c_int;

/// Open mode: read-only.
pub const ATRIUM_STORAGE_READ: c_uint = 0;
/// Open mode: write-only, truncate existing.
pub const ATRIUM_STORAGE_WRITE: c_uint = 1;
/// Open mode: write-only, append to existing.
pub const ATRIUM_STORAGE_APPEND: c_uint = 2;

/// Open-failure error codes (returned as negative fds).
pub const ATRIUM_ERR_NO_CONTAINER: c_int = -1;
/// The buffer passed to [`atrium_container_path`] was
/// too small for the container path; the function
/// writes nothing in this case and returns this code.
pub const ATRIUM_ERR_BUF_TOO_SMALL: c_int = -2;
/// File I/O failed; libc errno-equivalent.
pub const ATRIUM_ERR_IO: c_int = -3;
/// Invalid mode passed to [`atrium_storage_open`].
pub const ATRIUM_ERR_INVALID_MODE: c_int = -4;
/// `path` argument was NULL or not valid UTF-8 / NUL-
/// terminated.
pub const ATRIUM_ERR_INVALID_PATH: c_int = -5;

/// Write the absolute path of this app's container
/// directory into `buf` (up to `buf_len` bytes
/// including a trailing NUL). Returns:
///
/// - The path length **excluding** the NUL on success.
/// - [`ATRIUM_ERR_NO_CONTAINER`] if no container has
///   been provisioned (i.e. `$ATRIUM_CONTAINER_DIR` is
///   unset — typical when an app is run outside the
///   host adapter).
/// - [`ATRIUM_ERR_BUF_TOO_SMALL`] if `buf` cannot hold
///   the path + NUL.
///
/// # Safety
///
/// `buf` must be valid for writes up to `buf_len`
/// bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_container_path(
    buf: *mut c_char,
    buf_len: usize,
) -> c_int {
    let path = match container_dir() {
        Some(p) => p,
        None => return ATRIUM_ERR_NO_CONTAINER,
    };
    let bytes = path.as_os_str().as_encoded_bytes();
    let needed = bytes.len() + 1; // + NUL
    let Ok(len_c) = c_int::try_from(bytes.len()) else {
        return ATRIUM_ERR_BUF_TOO_SMALL;
    };
    if buf.is_null() || needed > buf_len {
        return ATRIUM_ERR_BUF_TOO_SMALL;
    }
    // SAFETY: caller's contract — buf valid for buf_len
    // writes; we've checked needed <= buf_len above.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr() as *const c_char,
            buf,
            bytes.len(),
        );
        *buf.add(bytes.len()) = 0;
    }
    len_c
}

/// Open a file at `path` (NUL-terminated UTF-8,
/// relative to the app's container directory) with
/// `mode` ∈ {[`ATRIUM_STORAGE_READ`],
/// [`ATRIUM_STORAGE_WRITE`], [`ATRIUM_STORAGE_APPEND`]}.
/// Returns the OS file descriptor on success or a
/// negative error code.
///
/// The app uses the returned fd with normal libc
/// `read(2)` / `write(2)` / `close(2)`.
///
/// # Safety
///
/// `path` must be either NULL or a valid pointer to a
/// NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn atrium_storage_open(
    path: *const c_char,
    mode: c_uint,
) -> c_int {
    if path.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    // SAFETY: `path` is checked non-null above and is NUL-terminated per the function's safety contract.
    let cstr = unsafe { CStr::from_ptr(path) };
    let rel = match cstr.to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };

    let container = match container_dir() {
        Some(p) => p,
        None => return ATRIUM_ERR_NO_CONTAINER,
    };

    // Trivial path-traversal guard: reject leading `/`
    // (would escape via absolute path) and any `..`
    // component. The sandbox would deny the access
    // anyway, but failing fast is friendlier to apps.
    if rel.starts_with('/') {
        return ATRIUM_ERR_INVALID_PATH;
    }
    if rel.split('/').any(|seg| seg == "..") {
        return ATRIUM_ERR_INVALID_PATH;
    }

    let full = container.join(rel);

    let mut opts = std::fs::OpenOptions::new();
    match mode {
        ATRIUM_STORAGE_READ => {
            opts.read(true);
        }
        ATRIUM_STORAGE_WRITE => {
            opts.write(true).create(true).truncate(true);
        }
        ATRIUM_STORAGE_APPEND => {
            opts.write(true).create(true).append(true);
        }
        _ => return ATRIUM_ERR_INVALID_MODE,
    }

    match opts.open(&full) {
        Ok(file) => {
            use std::os::fd::IntoRawFd;
            file.into_raw_fd() as c_int
        }
        Err(_) => ATRIUM_ERR_IO,
    }
}

/// Resolve the container directory from
/// `$ATRIUM_CONTAINER_DIR`. Re-read each call —
/// cheap, and lets tests vary the env per case
/// without process-wide caching.
fn container_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("ATRIUM_CONTAINER_DIR")
        .map(std::path::PathBuf::from)
}

// =====================================================
// Keychain — per-service ed25519 keypairs managed by
// Vestibulum. The private key never crosses this
// boundary; apps obtain only public keys + signatures.
// =====================================================

/// ed25519 public key length.
pub const ATRIUM_KEYCHAIN_PUBKEY_LEN: usize = 32;
/// ed25519 signature length.
pub const ATRIUM_KEYCHAIN_SIG_LEN: usize = 64;

/// Vestibulum daemon is unreachable (env var unset,
/// connect refused, or RPC failure).
pub const ATRIUM_ERR_NO_VESTIBULUM: c_int = -10;
/// Daemon responded but the response was malformed
/// (e.g. wrong byte length).
pub const ATRIUM_ERR_VESTIBULUM_RPC: c_int = -11;

/// Open a fresh connection to the Vestibulum daemon if
/// `$ATRIUM_VESTIBULUM_SOCKET` is set. Each call opens
/// a new connection — keychain ops are infrequent and
/// the overhead is dwarfed by the signature work
/// itself; pooling can come later.
fn vestibulum_connect() -> Option<Connection> {
    let path = std::env::var_os("ATRIUM_VESTIBULUM_SOCKET")?;
    Connection::connect(std::path::Path::new(&path)).ok()
}

/// Send a CLASS_VESTIBULUM request, receive the
/// matching response. Filters out incidental traffic
/// (e.g. async events) and ignores responses to a
/// different op.
fn vestibulum_rpc(
    conn: &mut Connection,
    op: u16,
    request_payload: &[u8],
) -> Option<Vec<u8>> {
    conn.send_message(
        CLASS_VESTIBULUM,
        op,
        flag::RESPONSE_EXPECTED,
        request_payload,
    )
    .ok()?;

    loop {
        let msg = conn.recv_message().ok()?;
        if msg.opcode_class == CLASS_VESTIBULUM
            && msg.op == op
            && (msg.flags & flag::IS_RESPONSE) != 0
        {
            return Some(msg.payload);
        }
        // Otherwise ignore and keep reading.
    }
}

/// Fetch the public key for `service`, minting on the
/// daemon side if no keypair yet exists for the
/// (service, default-persona) pair.
///
/// Writes the 32-byte ed25519 public key into `out`.
/// Returns:
///   - `ATRIUM_KEYCHAIN_PUBKEY_LEN` (32) on success.
///   - [`ATRIUM_ERR_INVALID_PATH`] if `service` is
///     NULL or invalid UTF-8 (the parameter name
///     "path" is a misnomer for this call — kept
///     for the shared error vocabulary).
///   - [`ATRIUM_ERR_BUF_TOO_SMALL`] if `out_len <
///     ATRIUM_KEYCHAIN_PUBKEY_LEN`.
///   - [`ATRIUM_ERR_NO_VESTIBULUM`] if the daemon
///     can't be reached.
///   - [`ATRIUM_ERR_VESTIBULUM_RPC`] if the daemon's
///     response is malformed.
///
/// # Safety
///
/// `service` must be a valid NUL-terminated UTF-8
/// string. `out` must be valid for `out_len` writes.
#[no_mangle]
pub unsafe extern "C" fn atrium_keychain_pubkey(
    service: *const c_char,
    out: *mut u8,
    out_len: usize,
) -> c_int {
    if service.is_null() || out.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let svc_str = match CStr::from_ptr(service).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };
    if out_len < ATRIUM_KEYCHAIN_PUBKEY_LEN {
        return ATRIUM_ERR_BUF_TOO_SMALL;
    }
    let Some(mut conn) = vestibulum_connect() else {
        return ATRIUM_ERR_NO_VESTIBULUM;
    };
    let Some(resp) = vestibulum_rpc(&mut conn, 0, svc_str.as_bytes()) else {
        return ATRIUM_ERR_VESTIBULUM_RPC;
    };
    if resp.len() != ATRIUM_KEYCHAIN_PUBKEY_LEN {
        return ATRIUM_ERR_VESTIBULUM_RPC;
    }
    std::ptr::copy_nonoverlapping(resp.as_ptr(), out, ATRIUM_KEYCHAIN_PUBKEY_LEN);
    ATRIUM_KEYCHAIN_PUBKEY_LEN as c_int
}

// =====================================================
// Notifications — POST to Praeco daemon.
// =====================================================

/// Urgency level for [`atrium_notify_post`].
pub const ATRIUM_NOTIFY_LOW: c_uint = 0;
/// Normal urgency (default for foreground apps).
pub const ATRIUM_NOTIFY_NORMAL: c_uint = 1;
/// High urgency — interrupts even Do-Not-Disturb-ish UX.
pub const ATRIUM_NOTIFY_HIGH: c_uint = 2;

/// Praeco daemon unreachable.
pub const ATRIUM_ERR_NO_PRAECO: c_int = -30;
/// Praeco responded but the response was malformed.
pub const ATRIUM_ERR_PRAECO_RPC: c_int = -31;

/// Post a notification via the Praeco daemon. Returns
/// a positive notification id on success, or a
/// negative error code.
///
/// `title` and `body` are NUL-terminated UTF-8.
/// `urgency` is one of `ATRIUM_NOTIFY_LOW` /
/// `_NORMAL` / `_HIGH`.
///
/// v0 surface — actions / groups / replaces_id from
/// the spec are not exposed yet.
///
/// # Safety
///
/// `title` and `body` must be valid NUL-terminated
/// pointers.
#[no_mangle]
pub unsafe extern "C" fn atrium_notify_post(
    title: *const c_char,
    body: *const c_char,
    urgency: c_uint,
) -> i64 {
    if title.is_null() || body.is_null() {
        return ATRIUM_ERR_INVALID_PATH as i64;
    }
    let title_str = match CStr::from_ptr(title).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH as i64,
    };
    let body_str = match CStr::from_ptr(body).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH as i64,
    };
    if title_str.len() > u16::MAX as usize || body_str.len() > u16::MAX as usize {
        return ATRIUM_ERR_INVALID_PATH as i64;
    }
    let urgency_byte: u8 = match urgency {
        ATRIUM_NOTIFY_LOW => 0,
        ATRIUM_NOTIFY_NORMAL => 1,
        ATRIUM_NOTIFY_HIGH => 2,
        _ => return ATRIUM_ERR_INVALID_MODE as i64,
    };

    let Some(sock_path) = std::env::var_os("ATRIUM_PRAECO_SOCKET") else {
        return ATRIUM_ERR_NO_PRAECO as i64;
    };
    let mut conn =
        match Connection::connect(std::path::Path::new(&sock_path)) {
            Ok(c) => c,
            Err(_) => return ATRIUM_ERR_NO_PRAECO as i64,
        };

    // payload: u8 urgency | u16 title_len | title | u16 body_len | body
    let mut payload = Vec::with_capacity(
        1 + 2 + title_str.len() + 2 + body_str.len()
    );
    payload.push(urgency_byte);
    payload.extend_from_slice(&(title_str.len() as u16).to_le_bytes());
    payload.extend_from_slice(title_str.as_bytes());
    payload.extend_from_slice(&(body_str.len() as u16).to_le_bytes());
    payload.extend_from_slice(body_str.as_bytes());

    if conn.send_message(
        CLASS_NOTIFY,
        0, // OP_POST_NOTIFICATION
        flag::RESPONSE_EXPECTED,
        &payload,
    )
    .is_err()
    {
        return ATRIUM_ERR_PRAECO_RPC as i64;
    }

    // Filter to matching response.
    loop {
        let msg = match conn.recv_message() {
            Ok(m) => m,
            Err(_) => return ATRIUM_ERR_PRAECO_RPC as i64,
        };
        if msg.opcode_class == CLASS_NOTIFY
            && msg.op == 0
            && (msg.flags & flag::IS_RESPONSE) != 0
        {
            // Response: u8 status | u64 id LE
            if msg.payload.len() < 9 {
                return ATRIUM_ERR_PRAECO_RPC as i64;
            }
            let status = msg.payload[0];
            let id = u64::from_le_bytes(msg.payload[1..9].try_into().unwrap());
            if status != 0 {
                return ATRIUM_ERR_PRAECO_RPC as i64;
            }
            return id as i64;
        }
    }
}

// =====================================================
// Network — outbound connections via the broker
// (atrium-netd-macos). The connection returned to the
// app is a unix-domain socket that byte-proxies to the
// underlying TCP; the daemon manages the actual TCP
// socket. The app uses the returned fd with normal
// libc read(2) / write(2) / close(2).
// =====================================================

/// Network protocol: TCP.
pub const ATRIUM_NET_TCP: c_uint = 0;
/// Network protocol: UDP. (v0 broker does not yet
/// implement UDP; the constant is reserved.)
pub const ATRIUM_NET_UDP: c_uint = 1;

/// Errors specific to the network broker.
pub const ATRIUM_ERR_NO_NETD: c_int = -20;
/// Broker rejected the request (denied, protocol
/// unsupported, malformed, etc.). Detail in the broker's log.
pub const ATRIUM_ERR_NETD_DENIED: c_int = -21;
/// DNS resolution failed at the broker.
pub const ATRIUM_ERR_NETD_DNS: c_int = -22;
/// Upstream TCP connect failed at the broker.
pub const ATRIUM_ERR_NETD_CONNECT: c_int = -23;
/// Broker responded but the response was malformed.
pub const ATRIUM_ERR_NETD_RPC: c_int = -24;

/// Open an outbound network connection to `host:port`
/// via the network broker.
///
/// Returns an OS file descriptor on success — the same
/// shape `socket(2)` would return — usable with libc
/// `read(2)` / `write(2)` / `close(2)`. Under the hood
/// the fd is a unix-domain socket that the broker
/// proxies to a real TCP connection; the app never
/// sees the raw TCP socket.
///
/// `proto` is `ATRIUM_NET_TCP` or `ATRIUM_NET_UDP`.
/// v0 broker supports TCP only.
///
/// Returns:
///   - The fd on success.
///   - `ATRIUM_ERR_NO_NETD` if no broker is reachable
///     (`$ATRIUM_NETD_SOCKET` unset or connect refused).
///   - `ATRIUM_ERR_NETD_DENIED` if the broker rejected
///     the request (hostname not allowlisted, etc.).
///   - `ATRIUM_ERR_NETD_DNS` / `_CONNECT` for upstream
///     failures.
///   - `ATRIUM_ERR_INVALID_PATH` if `host` is NULL or
///     not valid UTF-8.
///
/// # Safety
///
/// `host` must be either NULL or a valid NUL-terminated
/// UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn atrium_net_connect(
    host: *const c_char,
    port: u16,
    proto: c_uint,
) -> c_int {
    if host.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let host_str = match CStr::from_ptr(host).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };
    if proto != ATRIUM_NET_TCP && proto != ATRIUM_NET_UDP {
        return ATRIUM_ERR_INVALID_PATH;
    }

    let Some(sock_path) = std::env::var_os("ATRIUM_NETD_SOCKET") else {
        return ATRIUM_ERR_NO_NETD;
    };

    // Open the unix socket connection to the broker.
    // We use std::os::unix::net::UnixStream directly
    // rather than aqueduct::Connection because once
    // CONNECT succeeds the channel switches to byte-
    // proxy mode (no more aqueduct framing). We just
    // hand-roll the envelope encode/decode for the
    // single handshake.
    use std::os::unix::net::UnixStream;
    use std::io::{Read, Write};
    use std::os::fd::IntoRawFd;

    let mut stream =
        match UnixStream::connect(std::path::Path::new(&sock_path)) {
            Ok(s) => s,
            Err(_) => return ATRIUM_ERR_NO_NETD,
        };

    // Build CONNECT_REQUEST payload: [u8 proto |
    // u16 port LE | utf8 host].
    let proto_byte: u8 = if proto == ATRIUM_NET_UDP { 1 } else { 0 };
    let mut payload = Vec::with_capacity(3 + host_str.len());
    payload.push(proto_byte);
    payload.extend_from_slice(&port.to_le_bytes());
    payload.extend_from_slice(host_str.as_bytes());

    let header = Header::new(
        CLASS_NET,
        0, // OP_CONNECT_REQUEST
        flag::RESPONSE_EXPECTED,
        payload.len() as u32,
    );
    if stream.write_all(&header.encode()).is_err() {
        return ATRIUM_ERR_NETD_RPC;
    }
    if stream.write_all(&payload).is_err() {
        return ATRIUM_ERR_NETD_RPC;
    }
    // Don't flush on Mac — write_all already pushes.

    // Read the response envelope.
    let mut hdr_buf = [0u8; aqueduct::HEADER_LEN];
    if stream.read_exact(&mut hdr_buf).is_err() {
        return ATRIUM_ERR_NETD_RPC;
    }
    let resp_hdr = match Header::decode(&hdr_buf) {
        Ok(h) => h,
        Err(_) => return ATRIUM_ERR_NETD_RPC,
    };
    if resp_hdr.length != 1 {
        return ATRIUM_ERR_NETD_RPC;
    }
    let mut status_byte = [0u8; 1];
    if stream.read_exact(&mut status_byte).is_err() {
        return ATRIUM_ERR_NETD_RPC;
    }
    match status_byte[0] {
        0 => {
            // OK — the broker is now byte-proxying.
            // Hand the unix-socket fd to the caller;
            // they use it as their network connection.
            stream.into_raw_fd() as c_int
        }
        2 => ATRIUM_ERR_NETD_DENIED,
        3 => ATRIUM_ERR_NETD_DNS,
        4 => ATRIUM_ERR_NETD_CONNECT,
        _ => ATRIUM_ERR_NETD_DENIED, // 1 / 5 / unknown
    }
}

/// Sign `challenge` (`challenge_len` bytes) under the
/// keypair for `service`. The private key never
/// leaves the Vestibulum daemon — only the resulting
/// signature comes back.
///
/// Writes the 64-byte ed25519 signature into `sig_out`.
/// Returns:
///   - `ATRIUM_KEYCHAIN_SIG_LEN` (64) on success.
///   - error codes as in [`atrium_keychain_pubkey`].
///
/// # Safety
///
/// `service` is a NUL-terminated UTF-8 string.
/// `challenge` is valid for `challenge_len` reads.
/// `sig_out` is valid for `sig_out_len` writes.
#[no_mangle]
pub unsafe extern "C" fn atrium_keychain_sign(
    service: *const c_char,
    challenge: *const u8,
    challenge_len: usize,
    sig_out: *mut u8,
    sig_out_len: usize,
) -> c_int {
    if service.is_null() || sig_out.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let Some(challenge_len) = checked_slice_bytes(challenge.is_null(), challenge_len) else {
        return ATRIUM_ERR_INVALID_PATH;
    };
    let svc_str = match CStr::from_ptr(service).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };
    if sig_out_len < ATRIUM_KEYCHAIN_SIG_LEN {
        return ATRIUM_ERR_BUF_TOO_SMALL;
    }
    let Some(payload_cap) = checked_keychain_payload_len(svc_str.len(), challenge_len) else {
        return ATRIUM_ERR_INVALID_PATH;
    };
    let Some(mut conn) = vestibulum_connect() else {
        return ATRIUM_ERR_NO_VESTIBULUM;
    };

    // Build the SIGN_REQUEST payload: [u16 LE name_len
    // | name | challenge_bytes].
    let challenge_slice = std::slice::from_raw_parts(challenge, challenge_len);
    let mut payload =
        Vec::with_capacity(payload_cap);
    payload.extend_from_slice(&(svc_str.len() as u16).to_le_bytes());
    payload.extend_from_slice(svc_str.as_bytes());
    payload.extend_from_slice(challenge_slice);

    let Some(resp) = vestibulum_rpc(&mut conn, 1, &payload) else {
        return ATRIUM_ERR_VESTIBULUM_RPC;
    };
    if resp.len() != ATRIUM_KEYCHAIN_SIG_LEN {
        return ATRIUM_ERR_VESTIBULUM_RPC;
    }
    std::ptr::copy_nonoverlapping(resp.as_ptr(), sig_out, ATRIUM_KEYCHAIN_SIG_LEN);
    ATRIUM_KEYCHAIN_SIG_LEN as c_int
}

// =====================================================
// Tabellarius — push delivery (subscribe / unsubscribe / list).
// Connects to the tabellarius-macos daemon over Aqueduct
// CLASS_TABELLARIUS. v0 covers the subscribe-side ABI;
// actual relay traffic + wake-on-push delivery are
// daemon-side Phase B work (see tabellarius.md §11.2).
// =====================================================

/// Subscription pubkey length (32 bytes ed25519, same
/// shape vestibulum exposes — Tabellarius's relay layer
/// will convert to X25519 in Phase B).
pub const ATRIUM_TABELLARIUS_PUBKEY_LEN: usize = 32;

/// Maximum supported key_id length in bytes.
pub const ATRIUM_TABELLARIUS_KEY_ID_MAX: usize = 64;

/// Tabellarius daemon unreachable.
pub const ATRIUM_ERR_NO_TABELLARIUS: c_int = -40;
/// Tabellarius responded but the response was malformed.
pub const ATRIUM_ERR_TABELLARIUS_RPC: c_int = -41;
/// Unknown key_id passed to atrium_tabellarius_unsubscribe.
pub const ATRIUM_ERR_TABELLARIUS_UNKNOWN_KEY: c_int = -42;

fn tabellarius_connect() -> Option<Connection> {
    let path = std::env::var_os("ATRIUM_TABELLARIUS_SOCKET")?;
    Connection::connect(std::path::Path::new(&path)).ok()
}

/// Derive the running app's id from `$ATRIUM_CONTAINER_DIR`.
///
/// The host adapter sets that env var to
/// `<install_root>/apps/<app_id>/container` for every
/// sandboxed launch — the app id is the name of the
/// directory two levels up. Returns `None` when the env
/// var is unset (non-sandboxed caller) or the path
/// doesn't have the expected shape.
fn tabellarius_app_id() -> Option<String> {
    let container = std::env::var_os("ATRIUM_CONTAINER_DIR")?;
    let p = std::path::Path::new(&container);
    // .../apps/<app_id>/container  ->  parent = .../apps/<app_id>
    p.parent()?
        .file_name()?
        .to_str()
        .map(|s| s.to_string())
}

fn tabellarius_rpc(conn: &mut Connection, op: u16, payload: &[u8])
    -> Option<Vec<u8>>
{
    conn.send_message(
        CLASS_TABELLARIUS, op,
        flag::RESPONSE_EXPECTED, payload,
    ).ok()?;
    loop {
        let msg = conn.recv_message().ok()?;
        if msg.opcode_class == CLASS_TABELLARIUS
            && msg.op == op
            && (msg.flags & flag::IS_RESPONSE) != 0
        {
            return Some(msg.payload);
        }
    }
}

/// Subscribe to push delivery under the given `purpose`
/// (e.g. `"primary"`, `"secondary"`). Mints a fresh
/// keypair on the daemon side, persists it, returns the
/// caller-visible `key_id` plus the 32-byte pubkey the
/// caller should publish to their own backend so push
/// senders can encrypt for this device.
///
/// Wire shape (per CLASS_TABELLARIUS doc):
///   request:  utf-8 purpose
///   response: [u8 key_id_len | key_id UTF-8 | 32B pubkey]
///
/// On success the function writes:
///   - up to `key_id_cap - 1` bytes of key_id into
///     `key_id_out` followed by a NUL terminator.
///   - exactly `ATRIUM_TABELLARIUS_PUBKEY_LEN` bytes
///     into `pubkey_out` (which must be at least that
///     large).
/// Returns the length of the key_id (not counting the
/// terminator) on success, or a negative error code.
///
/// # Safety
///
/// `purpose` must be NUL-terminated UTF-8. `key_id_out`
/// must be writable for `key_id_cap` bytes; `pubkey_out`
/// for `ATRIUM_TABELLARIUS_PUBKEY_LEN` bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_tabellarius_subscribe(
    purpose: *const c_char,
    key_id_out: *mut c_char,
    key_id_cap: usize,
    pubkey_out: *mut u8,
) -> c_int {
    if purpose.is_null() || key_id_out.is_null() || pubkey_out.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let purpose_s = match CStr::from_ptr(purpose).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };
    if key_id_cap == 0 {
        return ATRIUM_ERR_BUF_TOO_SMALL;
    }

    let Some(mut conn) = tabellarius_connect() else {
        return ATRIUM_ERR_NO_TABELLARIUS;
    };

    // SUBSCRIBE payload: [u8 app_id_len | app_id | purpose].
    // The app id is derived from $ATRIUM_CONTAINER_DIR
    // (`<install_root>/apps/<app_id>/container`), set by
    // the host adapter when it launches a sandboxed app.
    // Lets the daemon's wake-on-push fire the right app's
    // triggered-background entry. An empty app_id (the
    // env var unset — e.g. a non-sandboxed caller) means
    // "no owning app".
    let app_id = tabellarius_app_id().unwrap_or_default();
    let mut payload = Vec::with_capacity(
        1 + app_id.len() + purpose_s.len(),
    );
    payload.push(app_id.len().min(255) as u8);
    payload.extend_from_slice(&app_id.as_bytes()[..app_id.len().min(255)]);
    payload.extend_from_slice(purpose_s.as_bytes());

    let Some(resp) = tabellarius_rpc(&mut conn, 0, &payload) else {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    };
    if resp.is_empty() {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    }
    let id_len = resp[0] as usize;
    if resp.len() != 1 + id_len + ATRIUM_TABELLARIUS_PUBKEY_LEN {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    }
    if id_len + 1 > key_id_cap {
        return ATRIUM_ERR_BUF_TOO_SMALL;
    }
    let id_bytes = &resp[1..1 + id_len];
    let pk_bytes = &resp[1 + id_len..];

    std::ptr::copy_nonoverlapping(id_bytes.as_ptr(), key_id_out as *mut u8, id_len);
    *key_id_out.add(id_len) = 0;
    std::ptr::copy_nonoverlapping(pk_bytes.as_ptr(), pubkey_out, ATRIUM_TABELLARIUS_PUBKEY_LEN);
    id_len as c_int
}

/// Unsubscribe by `key_id`. Returns 0 on success,
/// `ATRIUM_ERR_TABELLARIUS_UNKNOWN_KEY` if no such
/// subscription exists, or a negative I/O error code.
///
/// # Safety
///
/// `key_id` must be NUL-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn atrium_tabellarius_unsubscribe(
    key_id: *const c_char,
) -> c_int {
    if key_id.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let id = match CStr::from_ptr(key_id).to_str() {
        Ok(s) => s,
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };
    let Some(mut conn) = tabellarius_connect() else {
        return ATRIUM_ERR_NO_TABELLARIUS;
    };
    let Some(resp) = tabellarius_rpc(&mut conn, 1, id.as_bytes()) else {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    };
    if resp.len() != 1 {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    }
    if resp[0] == 0 { 0 } else { ATRIUM_ERR_TABELLARIUS_UNKNOWN_KEY }
}

/// Count the number of active subscriptions on this
/// device.
///
/// Listing the actual key_ids + pubkeys is the daemon's
/// `tabellarius list` CLI command; apps usually only
/// care about their own subscriptions, which they keep
/// in their own state. The library surface exposes the
/// count to support "did my subscribe call actually
/// register?" style checks without needing to round-trip
/// the full list across the FFI boundary.
///
/// Returns the count on success or a negative error code.
#[no_mangle]
pub extern "C" fn atrium_tabellarius_count() -> c_int {
    let Some(mut conn) = tabellarius_connect() else {
        return ATRIUM_ERR_NO_TABELLARIUS;
    };
    let Some(resp) = tabellarius_rpc(&mut conn, 2, &[]) else {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    };
    if resp.len() < 2 {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    }
    let n = u16::from_le_bytes([resp[0], resp[1]]);
    n as c_int
}

/// Recommended minimum size for the `ciphertext_out`
/// buffer passed to [`atrium_tabellarius_get_push`].
/// Push blobs above this are unusual; an app that
/// passes a smaller buffer risks a truncated read.
pub const ATRIUM_TABELLARIUS_MAX_PUSH: usize = 65536;

/// Header populated by [`atrium_tabellarius_get_push`].
///
/// `key_id` is the NUL-terminated subscription id the
/// push is addressed to (the same id
/// `atrium_tabellarius_subscribe` returned).
/// `ciphertext_len` is the *true* blob length even when
/// it exceeds the caller's buffer — a caller seeing
/// `ciphertext_len > cap` knows the read was truncated.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AtriumPushHeader {
    pub key_id: [c_char; 64],
    pub timestamp: u64,
    pub ciphertext_len: u32,
}

/// Drain the next queued push for this device.
///
/// Returns:
///   - `1`  — a push was written: `*hdr` is populated
///     and up to `ciphertext_cap` bytes of the blob are
///     copied into `ciphertext_out`.
///   - `0`  — the device's push queue is empty.
///   - [`ATRIUM_ERR_NO_TABELLARIUS`] — daemon unreachable.
///   - [`ATRIUM_ERR_TABELLARIUS_RPC`] — malformed reply.
///   - [`ATRIUM_ERR_INVALID_PATH`] — `hdr` or
///     `ciphertext_out` is NULL.
///
/// Each call pops one push (at-most-once — see
/// `tabellarius.md` §3.2; retry-on-no-ack is future
/// work). Decryption is the app's job: hand
/// `key_id` + the ciphertext to
/// `atrium_keychain_*` / Vestibulum.
///
/// # Safety
///
/// `hdr` must be a writable [`AtriumPushHeader`];
/// `ciphertext_out` must be writable for
/// `ciphertext_cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_tabellarius_get_push(
    hdr: *mut AtriumPushHeader,
    ciphertext_out: *mut u8,
    ciphertext_cap: usize,
) -> c_int {
    if hdr.is_null() || ciphertext_out.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let Some(mut conn) = tabellarius_connect() else {
        return ATRIUM_ERR_NO_TABELLARIUS;
    };
    let Some(resp) = tabellarius_rpc(&mut conn, 3, &[]) else {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    };
    if resp.is_empty() {
        return ATRIUM_ERR_TABELLARIUS_RPC;
    }
    match resp[0] {
        1 => 0, // queue empty
        0 => {
            // [0 | u8 id_len | key_id | u64 ts LE | blob]
            if resp.len() < 2 {
                return ATRIUM_ERR_TABELLARIUS_RPC;
            }
            let id_len = resp[1] as usize;
            if id_len >= 64 || resp.len() < 2 + id_len + 8 {
                return ATRIUM_ERR_TABELLARIUS_RPC;
            }
            let key_id = &resp[2..2 + id_len];
            let ts_off = 2 + id_len;
            let ts = u64::from_le_bytes(
                resp[ts_off..ts_off + 8].try_into().unwrap()
            );
            let blob = &resp[ts_off + 8..];

            let mut header = AtriumPushHeader {
                key_id: [0; 64],
                timestamp: ts,
                ciphertext_len: blob.len() as u32,
            };
            for (i, b) in key_id.iter().enumerate() {
                header.key_id[i] = *b as c_char;
            }
            // key_id is < 64 (checked above), so index
            // id_len is in range and stays 0 = NUL.
            std::ptr::write(hdr, header);

            let n = blob.len().min(ciphertext_cap);
            std::ptr::copy_nonoverlapping(blob.as_ptr(), ciphertext_out, n);
            1
        }
        _ => ATRIUM_ERR_TABELLARIUS_RPC,
    }
}

// =====================================================
// Fresco — window-management (open / destroy a top-level
// window via the scene server). The first Pergola-shaped
// piece: opens the path from Insula apps to a real
// drawable surface. Subsequent slices add scene-graph
// emission for actually painting into the window.
// =====================================================

/// Fresco scene server unreachable.
pub const ATRIUM_ERR_NO_FRESCO: c_int = -50;
/// Fresco responded but the response was malformed.
pub const ATRIUM_ERR_FRESCO_RPC: c_int = -51;

/// Persistent Fresco connection. Held across calls so
/// window event delivery works: the server pushes
/// async events on the connection that created the
/// window. A fresh-per-call connection would never
/// see them.
///
/// Lazy: opens on first use; reset to `None` if any
/// op fails so the next call retries.
static FRESCO_CONN: Mutex<Option<fresco_client::Connection>> = Mutex::new(None);

fn fresco_ensure_open() -> bool {
    let mut g = FRESCO_CONN.lock().unwrap();
    if g.is_some() { return true; }
    // `$ATRIUM_FRESCO_SOCKET`, else where Portcullis puts Fresco in an app's
    // jail (an app it launched, a dev app from Run, has no variable).
    let path = match std::env::var_os("ATRIUM_FRESCO_SOCKET") {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let jailed = std::path::Path::new(fresco_client::JAILED_FRESCO_SOCKET);
            if !jailed.exists() {
                return false;
            }
            jailed.to_path_buf()
        }
    };
    if let Ok(c) = fresco_client::Connection::connect(&path) {
        *g = Some(c);
        true
    } else {
        false
    }
}

/// Make `conn` the window connection (an Artifex plugin's panel uses the
/// frescod connection limend handed it, not a socket path) and run `body`
/// on it.
pub(crate) fn with_adopted_fresco<T>(conn: fresco_client::Connection, body: impl FnOnce(&mut fresco_client::Connection) -> T) -> T {
    let mut g = FRESCO_CONN.lock().unwrap_or_else(|e| e.into_inner());
    body(g.insert(conn))
}

fn fresco_drop() {
    *FRESCO_CONN.lock().unwrap() = None;
}

/// Run `body` with the persistent Fresco connection (a `fresco_client::Connection`
/// — the one canonical scene-graph client). Returns the body's value or the
/// "no fresco socket" sentinel.
fn with_fresco_conn<F>(body: F) -> c_int
where
    F: FnOnce(&mut fresco_client::Connection) -> c_int,
{
    if !fresco_ensure_open() {
        return ATRIUM_ERR_NO_FRESCO;
    }
    let mut g = FRESCO_CONN.lock().unwrap();
    let conn = g.as_mut().unwrap();
    body(conn)
}

/// Open a top-level window via the Fresco scene
/// server.
///
/// Returns the assigned `window_id` on success
/// (positive, never zero), or a negative error code:
///   - [`ATRIUM_ERR_NO_FRESCO`] if `$ATRIUM_FRESCO_SOCKET`
///     isn't set or the connect fails.
///   - [`ATRIUM_ERR_FRESCO_RPC`] if the server
///     response is malformed.
///   - [`ATRIUM_ERR_INVALID_PATH`] if `title` is NULL
///     or non-UTF-8.
///
/// v0 hints: no modal flag, no parent window — both
/// derivable from the manifest in future slices.
///
/// # Safety
///
/// `title` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn atrium_window_open(
    title: *const c_char,
    width: u32,
    height: u32,
) -> c_int {
    if title.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    let title_s = match CStr::from_ptr(title).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => return ATRIUM_ERR_INVALID_PATH,
    };
    with_fresco_conn(|conn| {
        // window_create blocks for the IS_RESPONSE and sets the conn's default
        // window to the new id (so subsequent frame ops route there).
        match conn.window_create(
            width, height, title_s, fresco_protocol::WindowHints::default(),
        ) {
            Ok(id) => id as c_int,
            Err(_) => ATRIUM_ERR_FRESCO_RPC,
        }
    })
}

/// Emit a single-rect frame into `window_id`. The
/// frame consists of `OP_SCENE_FRAME_BEGIN`, one
/// `OP_SCENE_NODE_SET` carrying a `RectParams` under
/// node id 1, and `OP_SCENE_FRAME_END`. All three
/// envelopes go down the same connection so the
/// scene server treats them as a single frame
/// commit.
///
/// Coordinates are screen-pixel space, top-left
/// origin; color is straight RGBA in `[0, 1]`.
///
/// This is the first-pixel API — a convenience for
/// "fill the window with a solid color and present".
/// Richer scene-graph emission (multiple nodes,
/// textures, paths, glyph runs) lands in subsequent
/// slices via a session-style API.
///
/// Returns 0 on success, negative on error.
#[no_mangle]
pub extern "C" fn atrium_window_fill_rect(
    window_id: u32,
    x: f32, y: f32, w: f32, h: f32,
    r: f32, g: f32, b: f32, a: f32,
) -> c_int {
    with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if conn.scene_frame_begin().is_err() { return ATRIUM_ERR_FRESCO_RPC; }
        inspect::begin(conn.window_scale(window_id));
        if conn.scene_node_rect(1, fresco_protocol::RectParams {
            x, y, w, h, r, g, b, a, radius: 0.0,
        }).is_err() { return ATRIUM_ERR_FRESCO_RPC; }
        inspect::record(1, "Rect", [x, y, w, h], || format!("fill {}", inspect::hex(r, g, b, a)));
        if draw_marks(conn).is_err() || conn.scene_frame_end().is_err() { return ATRIUM_ERR_FRESCO_RPC; }
        inspect::end();
        0
    })
}

/// Destroy a previously-opened window. Returns 0 on
/// success, negative on error.
///
/// After this call the `window_id` is invalid;
/// subsequent ops referring to it will fail at the
/// server.
#[no_mangle]
pub extern "C" fn atrium_window_destroy(window_id: u32) -> c_int {
    with_fresco_conn(|conn| {
        if conn.window_destroy(window_id).is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        0
    })
}

// =====================================================
// Multi-node frame builder.
//
// Apps that want more than the single-rect fill use:
//
//   atrium_window_frame_begin(window_id)
//   atrium_window_frame_rect(node_id=1, ...)
//   atrium_window_frame_rect(node_id=2, ...)
//   ...
//   atrium_window_frame_end()
//
// State (the active window_id) lives behind a Mutex so
// concurrent calls from one app don't interleave frame
// boundaries. The single-rect atrium_window_fill_rect
// uses these primitives under the hood, but stays the
// recommended path for "just fill the canvas".
// =====================================================

static FRESCO_FRAME_WINDOW: Mutex<Option<u32>> = Mutex::new(None);

/// Begin building a frame for `window_id`. Subsequent
/// `atrium_window_frame_*` calls go to this window
/// until [`atrium_window_frame_end`] is called.
///
/// Returns 0 on success, negative on error. Calling
/// begin twice without an intervening end returns
/// [`ATRIUM_ERR_FRESCO_RPC`] — the caller must close
/// the prior frame first.
#[no_mangle]
pub extern "C" fn atrium_window_frame_begin(window_id: u32) -> c_int {
    let mut guard = FRESCO_FRAME_WINDOW.lock().unwrap();
    if guard.is_some() {
        return ATRIUM_ERR_FRESCO_RPC;
    }
    let mut scale = 1.0;
    let rc = with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if conn.scene_frame_begin().is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        scale = conn.window_scale(window_id);
        0
    });
    if rc == 0 {
        *guard = Some(window_id);
        inspect::begin(scale);
    }
    rc
}

/// Emit a rectangular node into the in-progress
/// frame. `node_id` selects which scene slot the rect
/// occupies; reusing an id across frames updates the
/// same slot.
///
/// Must be called between [`atrium_window_frame_begin`]
/// and [`atrium_window_frame_end`].
#[no_mangle]
pub extern "C" fn atrium_window_frame_rect(
    node_id: u32,
    x: f32, y: f32, w: f32, h: f32,
    r: f32, g: f32, b: f32, a: f32,
) -> c_int {
    let window_id = match *FRESCO_FRAME_WINDOW.lock().unwrap() {
        Some(w) => w,
        None => return ATRIUM_ERR_FRESCO_RPC,
    };
    with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if conn.scene_node_rect(node_id, fresco_protocol::RectParams {
            x, y, w, h, r, g, b, a, radius: 0.0,
        }).is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        inspect::record(node_id, "Rect", [x, y, w, h], || format!("fill {}", inspect::hex(r, g, b, a)));
        0
    })
}

/// Texture format selector for [`atrium_window_upload_texture`].
pub const ATRIUM_TEX_FORMAT_RGBA8_SRGB: u32 = 0;
/// Texture format selector for [`atrium_window_upload_texture`].
pub const ATRIUM_TEX_FORMAT_R8_UNORM: u32 = 1;

/// Upload texture bytes into the Fresco scene server's
/// CAS + bind them to `slot_id` for the given window.
/// After this call, scene nodes can reference
/// `slot_id` in [`atrium_window_frame_texture`].
///
/// `bytes` is the raw pixel data, `len` bytes long.
/// For `RGBA8_SRGB`, expect `width * height * 4` bytes;
/// for `R8_UNORM`, `width * height`.
///
/// Slot IDs are per-(connection, window); apps pick
/// them, the same convention they use for node_ids.
/// Returns 0 on success, negative on error.
///
/// # Safety
///
/// `bytes` must point to `len` valid bytes.
#[no_mangle]
pub unsafe extern "C" fn atrium_window_upload_texture(
    window_id: u32,
    slot_id: u32,
    bytes: *const u8,
    len: usize,
    width: u32,
    height: u32,
    format: u32,
) -> c_int {
    let Some(len) = checked_slice_bytes(bytes.is_null(), len) else {
        return ATRIUM_ERR_INVALID_PATH;
    };
    let format = match format {
        ATRIUM_TEX_FORMAT_RGBA8_SRGB => {
            fresco_protocol::TextureFormat::Rgba8UnormSrgb
        }
        ATRIUM_TEX_FORMAT_R8_UNORM => {
            fresco_protocol::TextureFormat::R8Unorm
        }
        _ => return ATRIUM_ERR_INVALID_PATH,
    };
    let buf = std::slice::from_raw_parts(bytes, len);
    with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        let hash = match conn.upload_blob(buf) {
            Ok(h) => h,
            Err(_) => return ATRIUM_ERR_FRESCO_RPC,
        };
        if conn.slot_set_texture(slot_id, hash, width, height, format).is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        0
    })
}

/// Emit a texture node into the in-progress frame,
/// referencing a previously-uploaded slot.
///
/// Must be called between [`atrium_window_frame_begin`]
/// and [`atrium_window_frame_end`].
#[no_mangle]
pub extern "C" fn atrium_window_frame_texture(
    node_id: u32,
    slot_id: u32,
    x: f32, y: f32, w: f32, h: f32,
) -> c_int {
    let window_id = match *FRESCO_FRAME_WINDOW.lock().unwrap() {
        Some(w) => w,
        None => return ATRIUM_ERR_FRESCO_RPC,
    };
    with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if conn.scene_node_texture(node_id, fresco_protocol::TextureParams {
            x, y, w, h, slot_id,
        }).is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        inspect::record(node_id, "Texture", [x, y, w, h], || format!("slot {slot_id}"));
        0
    })
}

/// Emit a rotated-quad path node into the in-progress
/// frame. `(cx, cy)` is the rotation pivot; `length` is
/// the size along the rotation axis, `width`
/// perpendicular; `angle` is radians CCW. Color is
/// straight RGBA in `[0, 1]`.
///
/// Must be called between [`atrium_window_frame_begin`]
/// and [`atrium_window_frame_end`].
#[no_mangle]
pub extern "C" fn atrium_window_frame_path(
    node_id: u32,
    cx: f32, cy: f32, length: f32, width: f32, angle: f32,
    r: f32, g: f32, b: f32, a: f32,
) -> c_int {
    let window_id = match *FRESCO_FRAME_WINDOW.lock().unwrap() {
        Some(w) => w,
        None => return ATRIUM_ERR_FRESCO_RPC,
    };
    with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if conn.scene_node_path(node_id, fresco_protocol::PathParams {
            cx, cy, length, width, angle, r, g, b, a,
        }).is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        inspect::record(node_id, "Path", inspect::quad_box(cx, cy, length, width, angle),
            || format!("length {length:.1} width {width:.1} turned {:.0}° {}", angle.to_degrees(), inspect::hex(r, g, b, a)));
        0
    })
}

/// One glyph instance in an
/// [`atrium_window_frame_glyph_run`] call. Mirrors
/// `fresco_protocol::GlyphInstance` 1:1 on the wire.
///
/// `dx` / `dy` are the glyph's pen-position offset from
/// the run origin; `(atlas_u, atlas_v, atlas_w,
/// atlas_h)` is the source rect in atlas pixels;
/// `bearing_x` shifts the glyph right of the pen and
/// `bearing_y` is the baseline-to-top distance.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AtriumGlyph {
    pub dx: f32,
    pub dy: f32,
    pub atlas_u: u32,
    pub atlas_v: u32,
    pub atlas_w: u32,
    pub atlas_h: u32,
    pub bearing_x: f32,
    pub bearing_y: f32,
}

/// Emit a glyph-run node into the in-progress frame.
/// The atlas texture must already be uploaded as
/// `atlas_slot_id` (typically via
/// [`atrium_window_upload_texture`] with
/// `ATRIUM_TEX_FORMAT_R8_UNORM`).
///
/// `glyphs` points to `n_glyphs` consecutive
/// [`AtriumGlyph`] entries; libatrium copies them into
/// the postcard payload.
///
/// Libatrium stays at the wire level here — apps that
/// want full shaping (rustybuzz / swash) compose their
/// own pre-shaped glyph data and call this. Future
/// helper crates can layer shaping on top without
/// changing this surface.
///
/// # Safety
///
/// `glyphs` must point to `n_glyphs` valid
/// [`AtriumGlyph`] entries.
#[no_mangle]
pub unsafe extern "C" fn atrium_window_frame_glyph_run(
    node_id: u32,
    atlas_slot_id: u32, atlas_width: u32, atlas_height: u32,
    x: f32, y: f32,
    r: f32, g: f32, b: f32, a: f32,
    glyphs: *const AtriumGlyph,
    n_glyphs: usize,
) -> c_int {
    let window_id = match *FRESCO_FRAME_WINDOW.lock().unwrap() {
        Some(w) => w,
        None => return ATRIUM_ERR_FRESCO_RPC,
    };
    let Some(n_glyphs) = checked_glyph_count(glyphs.is_null(), n_glyphs) else {
        return ATRIUM_ERR_INVALID_PATH;
    };
    let src = if n_glyphs == 0 {
        &[][..]
    } else {
        std::slice::from_raw_parts(glyphs, n_glyphs)
    };
    let glyph_vec: Vec<fresco_protocol::GlyphInstance> = src.iter().map(|g| {
        fresco_protocol::GlyphInstance {
            dx: g.dx, dy: g.dy,
            atlas_u: g.atlas_u, atlas_v: g.atlas_v,
            atlas_w: g.atlas_w, atlas_h: g.atlas_h,
            bearing_x: g.bearing_x, bearing_y: g.bearing_y,
        }
    }).collect();
    let n = glyph_vec.len();
    let bbox = glyph_vec.iter().fold(None::<[f32; 4]>, |acc, g| {
        let (gx, gy) = (x + g.dx + g.bearing_x, y + g.dy - g.bearing_y);
        let (gx1, gy1) = (gx + g.atlas_w as f32, gy + g.atlas_h as f32);
        Some(match acc {
            None => [gx, gy, gx1, gy1],
            Some([a0, b0, a1, b1]) => [a0.min(gx), b0.min(gy), a1.max(gx1), b1.max(gy1)],
        })
    }).map(|[a0, b0, a1, b1]| [a0, b0, a1 - a0, b1 - b0]).unwrap_or([x, y, 0.0, 0.0]);
    with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if conn.scene_node_glyph_run(node_id, fresco_protocol::GlyphRunParams {
            x, y,
            atlas_slot_id, atlas_width, atlas_height,
            r, g, b, a,
            glyphs: glyph_vec,
        }).is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        inspect::record(node_id, "Glyphs", bbox, || format!("{n} glyphs, atlas slot {atlas_slot_id} {}", inspect::hex(r, g, b, a)));
        0
    })
}

/// Commit the in-progress frame. The server presents
/// the accumulated nodes.
///
/// Returns 0 on success. Calling end without a prior
/// begin returns [`ATRIUM_ERR_FRESCO_RPC`].
#[no_mangle]
pub extern "C" fn atrium_window_frame_end() -> c_int {
    let mut guard = FRESCO_FRAME_WINDOW.lock().unwrap();
    let window_id = match guard.take() {
        Some(w) => w,
        None => return ATRIUM_ERR_FRESCO_RPC,
    };
    let rc = with_fresco_conn(|conn| {
        conn.set_default_window(window_id as u16);
        if draw_marks(conn).is_err() || conn.scene_frame_end().is_err() {
            return ATRIUM_ERR_FRESCO_RPC;
        }
        0
    });
    inspect::end();
    rc
}

/// The inspector's outlines (none unless an IDE asked), over the frame
/// just before it ends: each box as four thin rects.
fn draw_marks(conn: &mut fresco_client::Connection) -> std::io::Result<()> {
    let mut id = inspect::MARK_BASE;
    for ([x, y, w, h], [r, g, b, a], t) in inspect::marks() {
        for (rx, ry, rw, rh) in [(x, y, w, t), (x, y + h - t, w, t), (x, y, t, h), (x + w - t, y, t, h)] {
            conn.scene_node_rect(id, fresco_protocol::RectParams { x: rx, y: ry, w: rw, h: rh, r, g, b, a, radius: 0.0 })?;
            id = id.wrapping_add(1);
        }
    }
    Ok(())
}

/// Window event kinds returned by [`atrium_window_poll_event`].
/// Values match the corresponding `fresco_protocol::control::EV_*`
/// constants so toolkits can compare against either.
pub const ATRIUM_EV_WINDOW_RESIZED: u16 = 0x0580;
pub const ATRIUM_EV_WINDOW_FOCUS_CHANGED: u16 = 0x0581;
pub const ATRIUM_EV_WINDOW_CLOSE_REQUESTED: u16 = 0x0582;

/// Decoded window event populated by
/// [`atrium_window_poll_event`].
///
/// `arg1` / `arg2` carry kind-specific data:
///   - RESIZED:           arg1 = width,   arg2 = height
///   - FOCUS_CHANGED:     arg1 = gained (0 or 1)
///   - CLOSE_REQUESTED:   no args
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AtriumWindowEvent {
    pub kind: u16,
    pub _pad: u16,
    pub window_id: u32,
    pub arg1: u32,
    pub arg2: u32,
}

/// Poll for the next window-related async event from
/// the Fresco scene server. Non-blocking: returns
/// immediately whether or not an event is available.
///
/// Returns:
///   - 1   — event written to `*out`
///   - 0   — no event currently available
///   - [`ATRIUM_ERR_NO_FRESCO`]   — no persistent
///     connection (no window has been opened yet, or
///     the connection was dropped)
///   - [`ATRIUM_ERR_FRESCO_RPC`] — read or decode
///     error from the server
///   - [`ATRIUM_ERR_INVALID_PATH`] — `out` is NULL
///
/// Apps that want to block until an event arrives
/// should poll in a loop with a short sleep, or use
/// the future blocking variant once it lands.
///
/// # Safety
///
/// `out` must be either NULL or a writable pointer to
/// an [`AtriumWindowEvent`].
#[no_mangle]
pub unsafe extern "C" fn atrium_window_poll_event(
    out: *mut AtriumWindowEvent,
) -> c_int {
    if out.is_null() {
        return ATRIUM_ERR_INVALID_PATH;
    }
    inspect::serve();
    let mut g = FRESCO_CONN.lock().unwrap();
    let Some(conn) = g.as_mut() else {
        return ATRIUM_ERR_NO_FRESCO;
    };
    // fresco-client's poll_event is non-blocking and decodes the wire event for
    // us; we just map its typed Event onto the C-ABI AtriumWindowEvent.
    match conn.poll_event() {
        Ok(Some(ev)) => {
            // C clients draw in device pixels: sizes are the buffer's and
            // pointer positions are at the window's scale.
            let ev = conn.in_device_px(ev);
            let aev = match ev {
                fresco_client::Event::Resized { window_id, buffer_width, buffer_height, .. } => AtriumWindowEvent {
                    kind: ATRIUM_EV_WINDOW_RESIZED, _pad: 0,
                    window_id, arg1: buffer_width, arg2: buffer_height,
                },
                fresco_client::Event::FocusChanged { window_id, gained, .. } => AtriumWindowEvent {
                    kind: ATRIUM_EV_WINDOW_FOCUS_CHANGED, _pad: 0,
                    window_id, arg1: if gained { 1 } else { 0 }, arg2: 0,
                },
                fresco_client::Event::CloseRequested { window_id } => AtriumWindowEvent {
                    kind: ATRIUM_EV_WINDOW_CLOSE_REQUESTED, _pad: 0,
                    window_id, arg1: 0, arg2: 0,
                },
                // A press may be the inspector's pick; pointer events are not
                // part of this v0 surface either way.
                fresco_client::Event::PointerButton { x, y, pressed: true, .. } => {
                    inspect::press(x, y);
                    return 0;
                }
                // DPI / key / pointer / unknown aren't part of this v0 window-event
                // surface — drop; the caller polls again.
                _ => return 0,
            };
            std::ptr::write(out, aev);
            1
        }
        Ok(None) => 0,
        Err(_) => ATRIUM_ERR_FRESCO_RPC,
    }
}

/// Drop the persistent Fresco connection. Useful for
/// tests that reuse the libatrium binary across
/// scenarios with different scene-server sockets.
#[no_mangle]
pub extern "C" fn atrium_window_disconnect() {
    fresco_drop();
}

// ---------------------------------------------------------
// Unit tests — pure-functional pieces only; the FFI
// surface is exercised end-to-end by insula-hello.
// ---------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_returns_ok() {
        assert_eq!(atrium_init(1, 0), ATRIUM_OK);
    }

    #[test]
    fn log_handles_null() {
        // Doesn't crash. (No way to capture stderr from
        // within Rust tests cleanly without going to
        // external tooling; the smoke test here is
        // that the call returns.)
        // SAFETY: `atrium_log` explicitly accepts NULL `msg`.
        unsafe {
            atrium_log(ATRIUM_LOG_INFO, std::ptr::null());
        }
    }

    #[test]
    fn null_and_oversized_ffi_buffers_are_rejected() {
        let svc = std::ffi::CString::new("svc").unwrap();
        let challenge = [1u8; 4];
        let mut sig = [0u8; ATRIUM_KEYCHAIN_SIG_LEN];
        // SAFETY: `svc` is NUL-terminated; testing null/oversized rejections before any dereference.
        unsafe {
            assert_eq!(
                atrium_keychain_pubkey(svc.as_ptr(), std::ptr::null_mut(), ATRIUM_KEYCHAIN_PUBKEY_LEN),
                ATRIUM_ERR_INVALID_PATH
            );
            assert_eq!(
                atrium_keychain_sign(
                    svc.as_ptr(),
                    challenge.as_ptr(),
                    challenge.len(),
                    std::ptr::null_mut(),
                    ATRIUM_KEYCHAIN_SIG_LEN,
                ),
                ATRIUM_ERR_INVALID_PATH
            );
            assert_eq!(
                atrium_keychain_sign(
                    svc.as_ptr(),
                    challenge.as_ptr(),
                    usize::MAX,
                    sig.as_mut_ptr(),
                    sig.len(),
                ),
                ATRIUM_ERR_INVALID_PATH
            );
            assert_eq!(
                atrium_window_upload_texture(
                    1,
                    1,
                    challenge.as_ptr(),
                    usize::MAX,
                    1,
                    1,
                    ATRIUM_TEX_FORMAT_RGBA8_SRGB,
                ),
                ATRIUM_ERR_INVALID_PATH
            );
            *FRESCO_FRAME_WINDOW.lock().unwrap() = Some(1);
            let dummy = AtriumGlyph {
                dx: 0.0,
                dy: 0.0,
                atlas_u: 0,
                atlas_v: 0,
                atlas_w: 1,
                atlas_h: 1,
                bearing_x: 0.0,
                bearing_y: 0.0,
            };
            let rc = atrium_window_frame_glyph_run(
                1,
                1,
                64,
                64,
                0.0,
                0.0,
                1.0,
                1.0,
                1.0,
                1.0,
                &dummy,
                usize::MAX,
            );
            *FRESCO_FRAME_WINDOW.lock().unwrap() = None;
            assert_eq!(rc, ATRIUM_ERR_INVALID_PATH);
        }
    }
}

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn ffi_slice_keychain_and_glyph_bounds() {
        assert_eq!(checked_slice_bytes(true, 0), None);
        assert_eq!(checked_slice_bytes(false, isize::MAX as usize), Some(isize::MAX as usize));
        assert_eq!(checked_slice_bytes(false, usize::MAX), None);

        assert_eq!(checked_keychain_payload_len(3, 4), Some(9));
        assert_eq!(checked_keychain_payload_len(u16::MAX as usize + 1, 0), None);
        assert_eq!(checked_keychain_payload_len(u16::MAX as usize, isize::MAX as usize), None);

        assert_eq!(checked_glyph_count(true, 0), Some(0));
        assert_eq!(checked_glyph_count(true, 1), None);
        assert_eq!(checked_glyph_count(false, usize::MAX), None);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_checked_slice_bytes_enforces_null_and_isize_max() {
        let is_null: bool = kani::any();
        let len: usize = kani::any();
        match checked_slice_bytes(is_null, len) {
            Some(n) => {
                assert!(!is_null && n == len && n <= isize::MAX as usize);
            }
            None => {
                assert!(is_null || len > isize::MAX as usize);
            }
        }
    }

    #[kani::proof]
    fn prove_checked_keychain_payload_len_bounded_to_isize_max() {
        let svc: usize = kani::any();
        let ch: usize = kani::any();
        if let Some(total) = checked_keychain_payload_len(svc, ch) {
            assert!(svc <= u16::MAX as usize);
            assert_eq!(total, 2 + svc + ch);
            assert!(total <= isize::MAX as usize);
        }
    }

    #[kani::proof]
    fn prove_checked_glyph_count_null_and_byte_span_safe() {
        let is_null: bool = kani::any();
        let n: usize = kani::any();
        if let Some(cnt) = checked_glyph_count(is_null, n) {
            assert!(!(is_null && cnt > 0));
            let bytes = cnt.checked_mul(std::mem::size_of::<AtriumGlyph>());
            assert!(bytes.is_some_and(|b| b <= isize::MAX as usize));
        }
    }
}
