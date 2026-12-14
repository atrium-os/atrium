//! ★ NUNTIUS (docs/spec/nuntius.md): the system's jailed fetcher, as a
//! client sees it. One instance per client (portcullisd starts it in the
//! fetcher's jail); one Aqueduct channel to it; many concurrent requests,
//! each with an id the client chooses; events in order per request.
//!
//! - [`Request`]: `Open`, `Cancel`, `Budget` (§3.1);
//! - [`Event`]: `Head`, `Data`, `Fd`, `Progress`, `Retrying`, `Done`,
//!   `Error` (§3.2), `Head` always first;
//! - [`wire`]: their encoding on the channel (`CLASS_FETCH`, postcard),
//!   checked on the way in by both ends;
//! - [`Client`]: the client's end; [`server::channel`]: the fetcher's;
//! - [`launch::open`]: a fetcher of the app's own, from portcullisd
//!   (`OpenFetcher`, for an app whose manifest holds `net-fetch`).
//!
//! This crate has no network code, so an app links it without TLS or a
//! resolver. The fetcher (`nuntiusd`, in `navigator-fetch`) uses the same
//! types in-process (`navigator_fetch::nuntius`), so moving a user from the
//! in-process instance to the channel changes the transport, not the
//! interface.

#![deny(clippy::undocumented_unsafe_blocks)]

use serde::{Deserialize, Serialize};

pub mod client;
#[cfg(feature = "launch")]
pub mod launch;
pub mod server;
pub mod sites;
pub use sites::Sites;
pub mod wire;

pub use client::{Client, Events, Requests};

/// Portcullis placed a rights-limited host resolver socket at FD 3.
pub const HOST_DNS_FD_ENV: &str = "ATRIUM_NUNTIUS_HOST_DNS_FD";

/// Most bytes in one `Data` event.
pub const DATA_MAX: usize = 60 * 1024;
/// Caps per instance (§3.5); asked values past them are clamped.
pub const MAX_REQUESTS: usize = 64;
pub const FD_MAX_BYTES: u64 = 1 << 30;
pub const STREAM_TOTAL_MS_MAX: u64 = 10 * 60 * 1000;
pub const CONNECT_MS_MAX: u64 = 30_000;
pub const IDLE_MS_MAX: u64 = 60_000;
pub const ATTEMPTS_MAX: u32 = 8;
pub const BACKOFF_MS_MAX: u64 = 30_000;
/// Longest URL, `Accept` value, header-derived string and reason on the wire.
pub const URL_MAX: usize = 8192;
pub const TEXT_MAX: usize = 512;
/// Largest request body (`Post`): licence and provisioning requests are a few KiB.
pub const BODY_MAX: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    Get,
    Head,
    /// With [`Open::body`]; never retried, never redirected (spec §3.1).
    Post,
    /// A web form's POST (the captive portal sign-in window, atrium-net.md
    /// §8.1): as `Post`, except that a 301, 302 or 303 answer is followed
    /// as a GET without the body, as a browser does after a form (RFC 9110
    /// §15.4). A 307 or 308 is still refused.
    Form,
}

/// What a `Post` sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// A resource's validator, from `Head`: an `ETag` (preferred) or a
/// `Last-Modified`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Validator { ETag(String), LastModified(String) }

impl Validator {
    /// The header value (`If-Range` takes either kind as is).
    pub fn value(&self) -> &str { match self { Validator::ETag(v) | Validator::LastModified(v) => v } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Deliver { Stream, Fd }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits { pub max_bytes: u64, pub connect_ms: u64, pub idle_ms: u64, pub total_ms: u64 }
impl Default for Limits { fn default() -> Self { Limits { max_bytes: u64::MAX, connect_ms: 10_000, idle_ms: 15_000, total_ms: 60_000 } } }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retry { pub max_attempts: u32, pub backoff_ms: u64 }
impl Default for Retry { fn default() -> Self { Retry { max_attempts: 4, backoff_ms: 250 } } }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open {
    pub id: u32,
    pub url: String,
    pub method: Method,
    /// `(first byte, length)`; `None` for the whole resource.
    pub range: Option<(u64, Option<u64>)>,
    pub if_range: Option<Validator>,
    pub deliver: Deliver,
    pub limits: Limits,
    pub retry: Retry,
    /// 0 is highest: a media playhead before a prefetch.
    pub priority: u8,
    pub accept: Option<String>,
    /// `Post` only: what to send.
    pub body: Option<Body>,
}

impl Open {
    pub fn get(id: u32, url: &str) -> Open {
        Open { id, url: url.to_string(), method: Method::Get, range: None, if_range: None, deliver: Deliver::Stream,
               limits: Limits::default(), retry: Retry::default(), priority: 1, accept: None, body: None }
    }

    /// A `POST` of `bytes` (at most [`BODY_MAX`]), the response streamed back. No retries:
    /// a POST is not idempotent.
    pub fn post(id: u32, url: &str, content_type: &str, bytes: Vec<u8>) -> Open {
        Open { method: Method::Post, retry: Retry { max_attempts: 0, backoff_ms: 0 },
               body: Some(Body { content_type: content_type.to_string(), bytes }), ..Open::get(id, url) }
    }

    /// A form's `POST` ([`Method::Form`]): `application/x-www-form-urlencoded`
    /// `bytes`, its 303 followed as a GET.
    pub fn form(id: u32, url: &str, bytes: Vec<u8>) -> Open {
        Open { method: Method::Form, ..Open::post(id, url, "application/x-www-form-urlencoded", bytes) }
    }
}

/// A DNS lookup (nuntius.md §3.6): only the record kinds an app may need
/// beside addresses, which a fetch resolves by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordKind { Txt, Srv, Mx }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lookup { pub id: u32, pub name: String, pub kind: RecordKind }

/// One answer record of the kind asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Record {
    /// A TXT record's strings, joined (as DKIM and DMARC read them).
    Txt(String),
    Srv { priority: u16, weight: u16, port: u16, target: String },
    Mx { preference: u16, host: String },
}

/// Longest name looked up, and most records in one answer.
pub const NAME_MAX: usize = 253;
pub const RECORDS_MAX: usize = 32;
/// Longest TXT record kept (an RSA-4096 DKIM key is about 800 bytes).
pub const TXT_MAX: usize = 4096;

/// A name a lookup may ask for: letters, digits, `-` and `_` in labels of
/// 1–63, at least two of them, no trailing dot.
pub fn name_ok(n: &str) -> bool {
    let mut parts = n.as_bytes().split(|&b| b == b'.');
    n.len() <= NAME_MAX
        && parts.next().is_some_and(|l| !l.is_empty() && l.len() <= 63 && l.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        && parts.clone().next().is_some()
        && parts.all(|l| !l.is_empty() && l.len() <= 63 && l.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

impl Record {
    pub fn valid(&self) -> bool {
        match self {
            Record::Txt(t) => t.len() <= TXT_MAX,
            Record::Srv { target: h, .. } | Record::Mx { host: h, .. } => h.len() <= NAME_MAX && !h.contains(|c: char| c.is_control()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Open(Open),
    Cancel { id: u32 },
    /// More byte credit for `Stream` delivery (added to what is left).
    Budget { bytes: u64 },
    /// Answered by one `Records` (no such name or no records: empty), or
    /// `Error` with `Dns`, `Policy` or `Timeout`.
    Lookup(Lookup),
    /// Same lookup with a remaining lifetime in the answer.
    LookupWithTtl(Lookup),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode { Policy, Dns, Connect, Tls, Http(u16), Timeout, TooBig, Cancelled, Malformed }

#[derive(Debug)]
pub enum Event {
    Head { id: u32, status: u16, final_url: String, redirects: usize, content_type: Option<String>, length: Option<u64>,
           accept_ranges: bool, validator: Option<Validator> },
    /// `offset` is absolute in the resource, so a resumed request continues
    /// the same numbering.
    Data { id: u32, offset: u64, bytes: Vec<u8> },
    /// The read-only descriptor of the file being filled.
    Fd { id: u32, fd: std::os::fd::OwnedFd },
    Progress { id: u32, received: u64 },
    Retrying { id: u32, attempt: u32, reason: String },
    Done { id: u32, bytes: u64 },
    Error { id: u32, code: ErrorCode },
    /// A lookup's answer. `secure`: the resolver validated it with DNSSEC.
    Records { id: u32, records: Vec<Record>, secure: bool, ttl: u32 },
    /// After `Head`: the server's CORS answer to a request that carried an
    /// `Origin` (navigator-islands.md I6.5), for an engine that checks it
    /// itself. `allow_origin` is `*`, `null` or one origin ([`cors_origin`]);
    /// empty, no allowance.
    Cors { id: u32, allow_origin: String, allow_credentials: bool },
}

/// The longest `Access-Control-Allow-Origin` passed on.
pub const CORS_ORIGIN_MAX: usize = 300;

/// An `Access-Control-Allow-Origin` value passed on: `*`, `null`, or
/// `http(s)://host[:port]` in visible ASCII without spaces, commas or a
/// path. Anything else is no allowance at all.
pub fn cors_origin(v: &str) -> bool {
    if v == "*" || v == "null" { return true }
    let Some(rest) = v.strip_prefix("https://").or_else(|| v.strip_prefix("http://")) else { return false };
    v.len() <= CORS_ORIGIN_MAX && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
}

impl Event {
    pub fn id(&self) -> u32 {
        match self { Event::Head { id, .. } | Event::Data { id, .. } | Event::Fd { id, .. } | Event::Progress { id, .. }
                   | Event::Retrying { id, .. } | Event::Done { id, .. } | Event::Error { id, .. } | Event::Records { id, .. }
                   | Event::Cors { id, .. } => *id }
    }
    /// The request's last event.
    pub fn is_last(&self) -> bool { matches!(self, Event::Done { .. } | Event::Error { .. } | Event::Records { .. }) }
}

/// ★ An anonymous file to fill, and a READ-ONLY descriptor of it for the
/// client (nuntius.md §3.3): `memfd_create` (an `SHM_ANON` object that grows on write) with the descriptor
/// narrowed to read, seek and fstat on FreeBSD (allowed in capability
/// mode); `memfd_create` and a read-only reopen on Linux; elsewhere (the
/// macOS dev host) an unlinked temporary file.
pub fn anon_file() -> std::io::Result<(std::fs::File, std::os::fd::OwnedFd)> {
    #[allow(unused_imports)]
    use std::os::fd::{FromRawFd, OwnedFd};
    #[cfg(target_os = "freebsd")]
    // SAFETY: `memfd_create` / `dup` / `cap_rights_limit` operate on descriptors freshly created by this call; `fd` and `ro` are each wrapped in `File`/`OwnedFd` once.
    unsafe {
        // memfd_create is shm_open2(SHM_ANON) with SHM_GROW_ON_WRITE: a
        // plain SHM_ANON object refuses writes past its size, so filling it
        // with write(2) failed at the first byte. Allowed in capability mode.
        let fd = libc::memfd_create(c"nuntius".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 { return Err(std::io::Error::last_os_error()) }
        let ro = libc::dup(fd);
        if ro < 0 { libc::close(fd); return Err(std::io::Error::last_os_error()) }
        let mut rights: libc::cap_rights_t = std::mem::zeroed();
        libc::__cap_rights_init(libc::CAP_RIGHTS_VERSION, &mut rights, libc::CAP_READ, libc::CAP_SEEK, libc::CAP_FSTAT, 0u64);
        if libc::cap_rights_limit(ro, &rights) != 0 { libc::close(fd); libc::close(ro); return Err(std::io::Error::last_os_error()) }
        return Ok((std::fs::File::from_raw_fd(fd), OwnedFd::from_raw_fd(ro)));
    }
    #[cfg(target_os = "linux")]
    // SAFETY: `memfd_create` / `open("/proc/self/fd/...")` create and reopen an owned anonymous memfd; `fd` and `ro` are closed on error or owned once each.
    unsafe {
        let fd = libc::memfd_create(c"nuntius".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 { return Err(std::io::Error::last_os_error()) }
        let path = std::ffi::CString::new(format!("/proc/self/fd/{fd}")).unwrap();
        let ro = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        if ro < 0 { libc::close(fd); return Err(std::io::Error::last_os_error()) }
        return Ok((std::fs::File::from_raw_fd(fd), OwnedFd::from_raw_fd(ro)));
    }
    #[allow(unreachable_code)]
    {
        // ★ A counter, not the clock alone: two threads asking within the
        // clock's resolution got the same name, and `create_new` failed
        // (seen as an intermittent test failure). A name taken by anything
        // else is passed over.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let mut tries = 0;
        let (w, p) = loop {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("nuntius-{}-{n}-{seq}", std::process::id()));
            match std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&p) {
                Ok(w) => break (w, p),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(e),
            }
        };
        let ro = std::fs::File::open(&p)?;
        let _ = std::fs::remove_file(&p);
        Ok((w, OwnedFd::from(ro)))
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_name_ok_bounds() {
        assert!(name_ok("a.b"));
        assert!(!name_ok("a..b"));
        assert!(!name_ok(""));
        assert!(!name_ok("ab"));
        assert!(!name_ok("a.b."));
    }

    #[kani::proof]
    #[kani::unwind(14)]
    fn prove_cors_origin_bounds() {
        let mut buf = *b"https://a:1";
        buf[8] = match kani::any::<u8>() % 4 {
            0 => b'a',
            1 => b'/',
            2 => b' ',
            _ => b',',
        };
        // SAFETY: buf is ASCII (< 0x80).
        let cs = unsafe { std::str::from_utf8_unchecked(&buf) };
        let ok = cors_origin(cs);
        assert_eq!(ok, buf[8] == b'a');
        assert!(cors_origin("*"));
        assert!(cors_origin("null"));
        assert!(!cors_origin("https://"));
        assert!(!cors_origin("ftp://a.b"));
    }
}
