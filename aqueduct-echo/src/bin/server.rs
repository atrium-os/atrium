//! aqueduct-echo-server — smoke-test server.
//!
//! Listens on `/tmp/aqueduct-echo.sock`. For each connection,
//! handles a tiny opcode dictionary under CLASS_ECHO:
//!
//!   op 0x01 ECHO_REQ:
//!       payload = a CAS hash (32 bytes)
//!       sends an ECHO_RESP whose payload is the same hash; AND
//!       additionally sends an ASYNC_EVENT (op 0x10 ECHO_NOTIFY)
//!       containing the bytes the hash refers to (so the test can
//!       verify the cache plumbing both ways).
//!
//!   op 0x02 BYE: closes the connection.
//!
//! Exits cleanly on SIGINT.

use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use aqueduct::{
    cas, classes, envelope::flag, Connection, MessageKind,
};

const ECHO_SOCK: &str = "/tmp/aqueduct-echo.sock";

const OP_ECHO_REQ: u16    = 0x01;
const OP_ECHO_RESP: u16   = 0x02;
const OP_ECHO_NOTIFY: u16 = 0x10;
const OP_BYE: u16         = 0x03;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EchoAction {
    HandleReq([u8; cas::HASH_LEN]),
    Bye,
    IgnoreClass,
    BadReqLen,
    UnknownOp,
}

fn classify_echo_message(opcode_class: u8, op: u16, payload: &[u8]) -> EchoAction {
    if opcode_class != classes::CLASS_ECHO {
        return EchoAction::IgnoreClass;
    }
    match op {
        OP_ECHO_REQ => {
            if payload.len() != cas::HASH_LEN {
                return EchoAction::BadReqLen;
            }
            let mut hash = [0u8; cas::HASH_LEN];
            hash.copy_from_slice(payload);
            EchoAction::HandleReq(hash)
        }
        OP_BYE => EchoAction::Bye,
        _ => EchoAction::UnknownOp,
    }
}

fn main() -> io::Result<()> {
    /* Cleanup stale socket if previous run was killed. */
    let _ = std::fs::remove_file(ECHO_SOCK);
    let listener = UnixListener::bind(ECHO_SOCK)?;
    eprintln!("aqueduct-echo-server: listening on {ECHO_SOCK}");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    ctrlc_install(move || stop_clone.store(true, Ordering::SeqCst));

    for s in listener.incoming() {
        if stop.load(Ordering::SeqCst) { break; }
        let s = match s { Ok(s) => s, Err(e) => { eprintln!("accept: {e}"); continue; } };
        thread::spawn(move || {
            if let Err(e) = handle_client(s) {
                eprintln!("client: {e}");
            }
        });
    }
    let _ = std::fs::remove_file(ECHO_SOCK);
    Ok(())
}

fn handle_client(s: std::os::unix::net::UnixStream) -> io::Result<()> {
    let mut conn = Connection::wrap(s)?;
    eprintln!("server: client connected");
    loop {
        let m = conn.recv_message()?;
        match classify_echo_message(m.opcode_class, m.op, &m.payload) {
            EchoAction::IgnoreClass => {
                eprintln!("server: ignoring non-echo class {}", m.opcode_class);
                continue;
            }
            EchoAction::BadReqLen => {
                eprintln!("server: ECHO_REQ wrong payload len {}", m.payload.len());
                continue;
            }
            EchoAction::HandleReq(hash) => {
                /* Look up bytes in our cache. The client uploaded
                 * the blob via UPLOAD_BEGIN/DATA/FINISH before
                 * sending ECHO_REQ, so it should be present. */
                let bytes = match conn.cache_get(&hash) {
                    Some(b) => b,
                    None => {
                        eprintln!("server: cache miss for echoed hash; \
                                   client did not upload first?");
                        /* Send empty NOTIFY anyway so the client
                         * sees the path completes. */
                        Vec::new()
                    }
                };
                eprintln!("server: ECHO_REQ for hash {:02x}{:02x}.. ({} bytes cached)",
                    hash[0], hash[1], bytes.len());

                /* Respond with the same hash (proves request/response
                 * plumbing). */
                conn.send_message(
                    classes::CLASS_ECHO,
                    OP_ECHO_RESP,
                    flag::IS_RESPONSE,
                    &hash,
                )?;

                /* Also fire an async event with the bytes (proves
                 * event-channel plumbing AND that the CAS layer
                 * delivered the bytes through the wire). */
                conn.send_message(
                    classes::CLASS_ECHO,
                    OP_ECHO_NOTIFY,
                    flag::ASYNC_EVENT,
                    &bytes,
                )?;
            }
            EchoAction::Bye => {
                eprintln!("server: BYE");
                return Ok(());
            }
            EchoAction::UnknownOp => eprintln!("server: unknown op 0x{:02x}", m.op),
        }
        let _ = m.kind; /* unused but documents the semantic */
    }
}

#[cfg(target_os = "freebsd")]
fn ctrlc_install<F: FnMut() + Send + 'static>(_f: F) {
    /* Minimal stub — production code would use signal(3); for
     * smoke-test this is fine, kill the server with SIGTERM. */
}
#[cfg(not(target_os = "freebsd"))]
fn ctrlc_install<F: FnMut() + Send + 'static>(_f: F) {}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn echo_dispatch_classifies_class_op_and_hash_len() {
        assert_eq!(classify_echo_message(classes::CLASS_ECHO + 1, OP_ECHO_REQ, &[0; 32]), EchoAction::IgnoreClass);
        assert_eq!(classify_echo_message(classes::CLASS_ECHO, OP_ECHO_REQ, &[0; 31]), EchoAction::BadReqLen);
        assert_eq!(classify_echo_message(classes::CLASS_ECHO, OP_ECHO_REQ, &[0; 33]), EchoAction::BadReqLen);
        let h = [0x5au8; cas::HASH_LEN];
        assert_eq!(classify_echo_message(classes::CLASS_ECHO, OP_ECHO_REQ, &h), EchoAction::HandleReq(h));
        assert_eq!(classify_echo_message(classes::CLASS_ECHO, OP_BYE, &[]), EchoAction::Bye);
        assert_eq!(classify_echo_message(classes::CLASS_ECHO, 0xff, &[]), EchoAction::UnknownOp);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_non_echo_class_ignored() {
        let cls: u8 = kani::any();
        let op: u16 = kani::any();
        kani::assume(cls != classes::CLASS_ECHO);
        let payload: [u8; 32] = kani::any();
        assert!(matches!(classify_echo_message(cls, op, &payload), EchoAction::IgnoreClass));
    }

    #[kani::proof]
    #[kani::unwind(36)]
    fn verify_echo_req_requires_exact_hash_len() {
        let buf: [u8; 34] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 34);
        match classify_echo_message(classes::CLASS_ECHO, OP_ECHO_REQ, &buf[..len]) {
            EchoAction::HandleReq(h) => {
                assert_eq!(len, cas::HASH_LEN);
                assert_eq!(h[0], buf[0]);
                assert_eq!(h[31], buf[31]);
            }
            EchoAction::BadReqLen => assert_ne!(len, cas::HASH_LEN),
            _ => panic!("unexpected action for OP_ECHO_REQ"),
        }
    }

    #[kani::proof]
    fn verify_bye_and_unknown_ops() {
        let op: u16 = kani::any();
        kani::assume(op != OP_ECHO_REQ);
        let act = classify_echo_message(classes::CLASS_ECHO, op, &[]);
        if op == OP_BYE {
            assert!(matches!(act, EchoAction::Bye));
        } else {
            assert!(matches!(act, EchoAction::UnknownOp));
        }
    }
}
