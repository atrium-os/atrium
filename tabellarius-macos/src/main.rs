//! `tabellarius-macos` — push-delivery daemon for Insula
//! apps on macOS.
//!
//! Listens on a unix socket, serves CLASS_TABELLARIUS
//! ops (see `aqueduct/src/classes.rs` and
//! `docs/spec/tabellarius.md` §9.1).
//!
//! v0 scope:
//! - SUBSCRIBE  — mint a per-purpose keypair, persist it,
//!                return key_id + pubkey.
//! - UNSUBSCRIBE — remove a subscription by key_id.
//! - LIST        — enumerate active subscriptions.
//!
//! Out of scope for v0: actual relay connection,
//! wake-on-push delivery to triggered-bg apps,
//! per-app rate limiting. These are Phase B work (see
//! `docs/spec/tabellarius.md` §11.2).
//!
//! # Configuration
//!
//! - `INSULA_TABELLARIUSD_SOCKET` — listen path. Default:
//!   `$XDG_RUNTIME_DIR/tabellarius-macos.sock` or
//!   `$TMPDIR/tabellarius-macos.sock` or
//!   `/tmp/tabellarius-macos.sock`.
//! - `INSULA_TABELLARIUSD_STORE` — substore dir. Default:
//!   under `$XDG_RUNTIME_DIR/tabellarius-macos/subs/`.

#![deny(clippy::undocumented_unsafe_blocks)]

mod peer;
mod relay_client;
mod substore;

use aqueduct::classes::CLASS_TABELLARIUS;
use aqueduct::envelope::flag;
use aqueduct::Connection;
use relay_client::{resolve_relay_addr, resolve_wake_cmd, PushQueue, RelayClient};
use std::collections::VecDeque;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use substore::{resolve_substore_path, SubStore};

const OP_SUBSCRIBE_REQUEST: u16 = 0;
const OP_UNSUBSCRIBE_REQUEST: u16 = 1;
const OP_LIST_REQUEST: u16 = 2;
const OP_GET_PUSH_REQUEST: u16 = 3;

type SharedStore = Arc<Mutex<SubStore>>;

/// Shared daemon state threaded into each connection
/// handler.
#[derive(Clone)]
struct Ctx {
    store: SharedStore,
    /// Set when `$INSULA_TABELLARIUSD_RELAY` is
    /// configured; `None` means relay delivery is off.
    relay: Option<Arc<RelayClient>>,
    /// Pushes received from the relay, waiting for an
    /// app to drain them via GET_PUSH.
    queue: PushQueue,
    /// `$INSULA_INSTALL_ROOT`, when set — enables
    /// kernel-attested peer identification on subscribe.
    install_root: Option<std::path::PathBuf>,
}

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let socket_path = resolve_socket_path();
    let _ = std::fs::remove_file(&socket_path);
    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let listener = match UnixListener::bind(&socket_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tabellarius-macos: bind {}: {}", socket_path.display(), e);
            return ExitCode::FAILURE;
        }
    };

    let store_dir = resolve_substore_path();
    let store = match SubStore::open(store_dir.clone()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "tabellarius-macos: cannot open substore at {}: {}",
                store_dir.display(), e
            );
            return ExitCode::FAILURE;
        }
    };
    eprintln!(
        "tabellarius-macos: listening on {} (substore at {})",
        socket_path.display(),
        store_dir.display()
    );

    let store: SharedStore = Arc::new(Mutex::new(store));
    let queue: PushQueue = Arc::new(Mutex::new(VecDeque::new()));

    // Relay client — only when an address is configured.
    let relay: Option<Arc<RelayClient>> = match resolve_relay_addr() {
        Some(addr) => {
            // Announce every pubkey we already hold.
            let initial_keys: Vec<[u8; 32]> = {
                let s = store.lock().unwrap();
                s.iter().map(|sub| sub.pubkey_bytes()).collect()
            };
            match RelayClient::connect(
                &addr, initial_keys, store.clone(), queue.clone(),
                resolve_wake_cmd(),
            ) {
                Ok(rc) => {
                    eprintln!("tabellarius-macos: connected to relay {}", addr);
                    Some(Arc::new(rc))
                }
                Err(e) => {
                    eprintln!(
                        "tabellarius-macos: WARNING — relay {} unreachable: {} \
                         (subscribe/list still work; no push delivery)",
                        addr, e
                    );
                    None
                }
            }
        }
        None => None,
    };

    let ctx = Ctx {
        store, relay, queue,
        install_root: peer::resolve_install_root(),
    };

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tabellarius-macos: accept: {}", e);
                continue;
            }
        };
        let ctx = ctx.clone();
        thread::spawn(move || handle_connection(stream, ctx));
    }
    ExitCode::SUCCESS
}

fn handle_connection(stream: UnixStream, ctx: Ctx) {
    let store = &ctx.store;

    // Kernel-attested peer identification, done once
    // per connection before the stream is consumed by
    // the Aqueduct wrapper. `None` when the peer isn't
    // an installed app (e.g. the `insula` CLI) or the
    // install root is unset.
    let attested_app_id =
        peer::attest_app_id(&stream, ctx.install_root.as_deref());

    let mut conn = match Connection::wrap(stream) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tabellarius-macos: wrap: {}", e);
            return;
        }
    };

    loop {
        let msg = match conn.recv_message() {
            Ok(m) => m,
            Err(_) => return,
        };
        if msg.opcode_class != CLASS_TABELLARIUS {
            continue;
        }

        match msg.op {
            OP_SUBSCRIBE_REQUEST => {
                // Payload: [u8 app_id_len | app_id | purpose].
                // app_id_len = 0 when the caller isn't a
                // sandboxed app (e.g. the `insula` CLI).
                let Some((app_bytes, purpose_bytes)) = parse_subscribe_payload(&msg.payload) else {
                    continue;
                };
                let reported_app_id: Option<String> = match app_bytes {
                    Some(b) => match std::str::from_utf8(b) {
                        Ok(s) => Some(s.to_string()),
                        Err(_) => continue,
                    },
                    None => None,
                };
                let purpose = match std::str::from_utf8(purpose_bytes) {
                    Ok(s) => s.to_string(),
                    Err(_) => continue,
                };

                // Kernel-attested identity wins over the
                // app's self-reported one — an app that
                // lies in its SUBSCRIBE payload is
                // overruled by what proc_pidpath says.
                // Fall back to the reported id only when
                // attestation produced nothing (peer not
                // an installed app, install root unset).
                if let (Some(att), Some(rep)) =
                    (&attested_app_id, &reported_app_id)
                {
                    if att != rep {
                        eprintln!(
                            "tabellarius-macos: subscribe app-id mismatch — \
                             reported {:?}, kernel-attested {:?}; using attested",
                            rep, att
                        );
                    }
                }
                let app_id: Option<String> = attested_app_id
                    .clone()
                    .or_else(|| reported_app_id.clone());
                let (key_id, pubkey) = {
                    let mut s = store.lock().unwrap();
                    match s.mint(&purpose, app_id.as_deref()) {
                        Ok(sub) => (sub.key_id.clone(), sub.pubkey_bytes()),
                        Err(e) => {
                            eprintln!("tabellarius-macos: mint: {}", e);
                            continue;
                        }
                    }
                };

                // Announce the new pubkey to the relay
                // so pushes for it start flowing.
                if let Some(relay) = &ctx.relay {
                    if let Err(e) = relay.announce(vec![pubkey]) {
                        eprintln!(
                            "tabellarius-macos: relay announce failed: {}", e
                        );
                    }
                }

                // Wire: [u8 key_id_len | key_id UTF-8 | 32B pubkey]
                let Ok(key_id_len) = u8::try_from(key_id.len()) else {
                    continue;
                };
                let mut out = Vec::with_capacity(1 + key_id.len() + 32);
                out.push(key_id_len);
                out.extend_from_slice(key_id.as_bytes());
                out.extend_from_slice(&pubkey);
                let _ = conn.send_message(
                    CLASS_TABELLARIUS,
                    OP_SUBSCRIBE_REQUEST,
                    flag::IS_RESPONSE,
                    &out,
                );
            }
            OP_UNSUBSCRIBE_REQUEST => {
                if !validate_token_bytes(&msg.payload) {
                    continue;
                }
                let key_id = match std::str::from_utf8(&msg.payload) {
                    Ok(s) => s.to_string(),
                    Err(_) => continue,
                };
                // Capture the pubkey before removal so
                // we can retract it from the relay.
                let (removed, pubkey) = {
                    let mut s = store.lock().unwrap();
                    let pk = s.iter()
                        .find(|sub| sub.key_id == key_id)
                        .map(|sub| sub.pubkey_bytes());
                    (s.remove(&key_id), pk)
                };
                if removed {
                    if let (Some(relay), Some(pk)) = (&ctx.relay, pubkey) {
                        if let Err(e) = relay.retract(pk) {
                            eprintln!(
                                "tabellarius-macos: relay retract failed: {}", e
                            );
                        }
                    }
                }
                let status: u8 = if removed { 0 } else { 1 };
                let _ = conn.send_message(
                    CLASS_TABELLARIUS,
                    OP_UNSUBSCRIBE_REQUEST,
                    flag::IS_RESPONSE,
                    &[status],
                );
            }
            OP_LIST_REQUEST => {
                let entries: Vec<(String, [u8; 32])> = {
                    let s = store.lock().unwrap();
                    s.iter()
                        .map(|sub| (sub.key_id.clone(), sub.pubkey_bytes()))
                        .collect()
                };
                // Wire: [u16 n LE | for each: u8 id_len | id | 32B pk]
                let count = entries.len().min(u16::MAX as usize);
                let Some(cap) = checked_list_wire_cap(count) else {
                    continue;
                };
                let mut out = Vec::with_capacity(cap);
                let n: u16 = count as u16;
                out.extend_from_slice(&n.to_le_bytes());
                for (id, pk) in entries.iter().take(count) {
                    let Ok(id_len) = u8::try_from(id.len()) else {
                        continue;
                    };
                    out.push(id_len);
                    out.extend_from_slice(id.as_bytes());
                    out.extend_from_slice(pk);
                }
                let _ = conn.send_message(
                    CLASS_TABELLARIUS,
                    OP_LIST_REQUEST,
                    flag::IS_RESPONSE,
                    &out,
                );
            }
            OP_GET_PUSH_REQUEST => {
                // Pop the oldest queued push, if any.
                let next = ctx.queue.lock().unwrap().pop_front();
                let out: Vec<u8> = match next {
                    Some(push) => {
                        let Ok(id_len) = u8::try_from(push.key_id.len()) else {
                            continue;
                        };
                        let Some(cap) = checked_push_wire_cap(push.key_id.len(), push.blob.len()) else {
                            continue;
                        };
                        // [0 | u8 id_len | key_id | u64 ts LE | blob]
                        let mut v = Vec::with_capacity(cap);
                        v.push(0u8); // status: a push follows
                        v.push(id_len);
                        v.extend_from_slice(push.key_id.as_bytes());
                        v.extend_from_slice(&push.ts.to_le_bytes());
                        v.extend_from_slice(&push.blob);
                        v
                    }
                    None => vec![1u8], // status: queue empty
                };
                let _ = conn.send_message(
                    CLASS_TABELLARIUS,
                    OP_GET_PUSH_REQUEST,
                    flag::IS_RESPONSE,
                    &out,
                );
            }
            _ => {}
        }
    }
}

fn resolve_socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("INSULA_TABELLARIUSD_SOCKET") {
        return PathBuf::from(p);
    }
    let base = std::env::var("XDG_RUNTIME_DIR")
        .or_else(|_| std::env::var("TMPDIR"))
        .unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(base).join("tabellarius-macos.sock")
}

fn print_usage() {
    eprintln!(
        "Usage: tabellarius-macos [--help]

Listens on a unix socket and serves CLASS_TABELLARIUS ops:
  op 0 SUBSCRIBE_REQUEST   : payload = purpose UTF-8
                             response = [u8 id_len|id|32B pk]
  op 1 UNSUBSCRIBE_REQUEST : payload = key_id UTF-8
                             response = 1B status (0=ok, 1=unknown)
  op 2 LIST_REQUEST        : payload = (empty)
                             response = [u16 n|for each: u8 id_len|id|32B pk]
  op 3 GET_PUSH_REQUEST    : payload = (empty)
                             response = 1B status (0=push follows, 1=empty)

Environment:
  INSULA_TABELLARIUSD_SOCKET  listen path (default:
                              $XDG_RUNTIME_DIR/tabellarius-macos.sock)
  INSULA_TABELLARIUSD_STORE   substore dir (default:
                              $XDG_RUNTIME_DIR/tabellarius-macos/subs/)
  INSULA_TABELLARIUSD_RELAY   relay address (host:port). When set,
                              the daemon connects, announces every
                              subscription pubkey, and queues inbound
                              pushes for GET_PUSH. Unset = no relay.
  INSULA_TABELLARIUSD_WAKE_CMD  wake-on-push hook. When set, every
                              push that lands for a subscription with
                              a known owning app runs
                              `<cmd> <app_id> <key_id>` (production:
                              launch the app's [background.triggered]
                              entry). Unset = no wake.

Substore is XChaCha20-Poly1305-encrypted at rest under a per-
installation master key; subscriptions survive daemon restart."
    );
}

fn bytes_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0usize;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

fn contains_dot_dot(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'.' && bytes[i + 1] == b'.' {
            return true;
        }
        i += 1;
    }
    false
}

fn validate_token_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 255 {
        return false;
    }
    if bytes_equal(bytes, b"master") || contains_dot_dot(bytes) {
        return false;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == 0x7f || b == b'\\' {
            return false;
        }
        i += 1;
    }
    true
}

fn parse_subscribe_payload(payload: &[u8]) -> Option<(Option<&[u8]>, &[u8])> {
    if payload.is_empty() {
        return None;
    }
    let alen = payload[0] as usize;
    let end = 1usize.checked_add(alen)?;
    let app_bytes = payload.get(1..end)?;
    let purpose = &payload[end..];
    if alen > 0 && !validate_token_bytes(app_bytes) {
        return None;
    }
    if !validate_token_bytes(purpose) {
        return None;
    }
    let app = if alen > 0 { Some(app_bytes) } else { None };
    Some((app, purpose))
}

fn checked_list_wire_cap(count: usize) -> Option<usize> {
    if count > u16::MAX as usize {
        return None;
    }
    count.checked_mul(49)?.checked_add(2)
}

fn checked_push_wire_cap(id_len: usize, blob_len: usize) -> Option<usize> {
    if id_len > 255 {
        return None;
    }
    10usize.checked_add(id_len)?.checked_add(blob_len)
}

#[cfg(test)]
mod w25_tests {
    use super::*;

    #[test]
    fn validate_token_bytes_rejects_reserved_traversal_and_control() {
        assert!(!validate_token_bytes(b""));
        assert!(!validate_token_bytes(b"master"));
        assert!(!validate_token_bytes(b"a..b"));
        assert!(!validate_token_bytes(b"bad\0id"));
        assert!(!validate_token_bytes(b"a\\b"));
        assert!(!validate_token_bytes(&[b'a'; 256]));
        assert!(validate_token_bytes(b"com.example.mail"));
    }

    #[test]
    fn parse_subscribe_payload_validates_bounds_and_tokens() {
        assert_eq!(parse_subscribe_payload(&[]), None);
        assert_eq!(parse_subscribe_payload(&[5, b'a', b'b']), None);
        assert_eq!(parse_subscribe_payload(&[0]), None);
        assert_eq!(
            parse_subscribe_payload(&[0, b'p', b'u', b's', b'h']),
            Some((None, &b"push"[..]))
        );
        assert_eq!(
            parse_subscribe_payload(&[3, b'a', b'p', b'p', b'm', b'a', b'i', b'l']),
            Some((Some(&b"app"[..]), &b"mail"[..]))
        );
        assert_eq!(
            parse_subscribe_payload(&[6, b'm', b'a', b's', b't', b'e', b'r', b'x']),
            None
        );
    }

    #[test]
    fn checked_wire_caps_guard_overflow() {
        assert_eq!(checked_list_wire_cap(0), Some(2));
        assert_eq!(checked_list_wire_cap(u16::MAX as usize), Some(2 + 49 * (u16::MAX as usize)));
        assert_eq!(checked_list_wire_cap((u16::MAX as usize) + 1), None);
        assert_eq!(checked_push_wire_cap(16, 100), Some(126));
        assert_eq!(checked_push_wire_cap(256, 0), None);
        assert_eq!(checked_push_wire_cap(10, usize::MAX), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn tabellarius_validate_token_bytes_rejects_reserved_and_ctrl() {
        let raw: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        let slice = &raw[..len];
        if validate_token_bytes(slice) {
            assert!(!slice.is_empty() && slice.len() <= 255);
            assert!(!bytes_equal(slice, b"master"));
            let mut i = 0usize;
            while i < len {
                assert!(slice[i] >= 0x20 && slice[i] != 0x7f && slice[i] != b'\\');
                i += 1;
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn tabellarius_parse_subscribe_payload_never_panics() {
        let raw: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= raw.len());
        if let Some((app, purpose)) = parse_subscribe_payload(&raw[..len]) {
            assert!(!purpose.is_empty());
            match app {
                Some(a) => assert!(1 + a.len() + purpose.len() == len),
                None => assert!(1 + purpose.len() == len),
            }
        }
    }

    #[kani::proof]
    fn tabellarius_checked_wire_caps_overflow_safe() {
        let count: usize = kani::any();
        if let Some(cap) = checked_list_wire_cap(count) {
            assert!(count <= u16::MAX as usize);
            assert!(cap >= 2);
        }
        let id_len: usize = kani::any();
        let blob_len: usize = kani::any();
        if let Some(cap) = checked_push_wire_cap(id_len, blob_len) {
            assert!(id_len <= 255);
            assert!(cap >= 10 && cap >= blob_len);
        }
    }
}
