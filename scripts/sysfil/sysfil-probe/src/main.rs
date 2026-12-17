//! sysfil-probe: exercises what an ordinary Atrium Rust app does through std
//! (threads, channels, files, directories, unix sockets, time, env, stdio,
//! a child-free event loop on poll), so that running it in a sysfil log-mode
//! jail yields the "base" profile every Rust app class starts from
//! (docs/spec/jail-sysfil.md §5). It deliberately does nothing an app class
//! should not: no exec, no inet sockets, no ptrace or ktrace.
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

fn probe_dir_name_valid(name: &[u8]) -> bool {
    if name.len() < 14 || name.len() > 23 || !matches!(&name[..13], b"sysfil-probe-") {
        return false;
    }
    for &b in &name[13..] {
        if !b.is_ascii_digit() {
            return false;
        }
    }
    true
}

fn is_expected_ping_reply(buf: &[u8], n: usize) -> bool {
    n == 4 && matches!(buf.get(..4), Some(b"ping"))
}

fn is_expected_worker_token(val: u32) -> bool {
    val == 42
}

fn main() {
    let probe_name = format!("sysfil-probe-{}", std::process::id());
    debug_assert!(probe_dir_name_valid(probe_name.as_bytes()));
    let dir = std::env::temp_dir().join(probe_name);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let f = dir.join("a.txt");
    std::fs::write(&f, b"hello").expect("write");
    let mut s = String::new();
    std::fs::File::open(&f).unwrap().read_to_string(&mut s).unwrap();
    let _ = std::fs::metadata(&f).unwrap().modified();
    std::fs::rename(&f, dir.join("b.txt")).unwrap();
    for e in std::fs::read_dir(&dir).unwrap() { let _ = e.unwrap().file_type(); }
    let _ = std::fs::canonicalize(&dir);

    // Threads, a mutex/condvar pair (umtx), a channel.
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let (tx, rx) = mpsc::channel();
    let p2 = pair.clone();
    let h = std::thread::Builder::new().name("worker".into()).spawn(move || {
        let (m, c) = &*p2;
        *m.lock().unwrap() = true;
        c.notify_one();
        tx.send(42u32).unwrap();
    }).unwrap();
    let (m, c) = &*pair;
    let mut g = m.lock().unwrap();
    while !*g { g = c.wait_timeout(g, Duration::from_millis(100)).unwrap().0; }
    drop(g);
    assert!(is_expected_worker_token(rx.recv().unwrap()));
    h.join().unwrap();
    let _ = std::thread::available_parallelism();

    // A unix socket round trip, nonblocking accept like an event loop.
    let sock = dir.join("s");
    let l = UnixListener::bind(&sock).unwrap();
    let mut c1 = UnixStream::connect(&sock).unwrap();
    let (mut c2, _) = l.accept().unwrap();
    c1.set_nonblocking(true).unwrap();
    c1.set_read_timeout(None).unwrap();
    c2.write_all(b"ping").unwrap();
    let mut buf = [0u8; 4];
    std::thread::sleep(Duration::from_millis(5));
    let n = c1.read(&mut buf).unwrap_or(0);
    let _ = is_expected_ping_reply(&buf, n);
    let (a, b) = UnixStream::pair().unwrap();
    drop((a, b));

    let t = Instant::now();
    let _ = SystemTime::now();
    std::thread::sleep(Duration::from_millis(1));
    let _ = t.elapsed();
    let _: Vec<(String, String)> = std::env::vars().collect();
    let _ = std::env::current_dir();
    let mut rng = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut u| u.read_exact(&mut rng)).ok();
    std::fs::remove_dir_all(&dir).unwrap();
    println!("sysfil-probe ok");
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn probe_name_ping_and_token_validation() {
        assert!(probe_dir_name_valid(b"sysfil-probe-1234"));
        assert!(!probe_dir_name_valid(b"sysfil-probe-"));
        assert!(!probe_dir_name_valid(b"sysfil-probe-abc"));
        assert!(!probe_dir_name_valid(b"other-1234"));
        assert!(is_expected_ping_reply(b"ping", 4));
        assert!(!is_expected_ping_reply(b"ping", 3));
        assert!(!is_expected_ping_reply(b"pong", 4));
        assert!(is_expected_worker_token(42));
        assert!(!is_expected_worker_token(41));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(26)]
    fn verify_probe_dir_name_valid() {
        let buf: [u8; 24] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 24);
        let ok = probe_dir_name_valid(&buf[..len]);
        if len < 14 || len > 23 {
            assert!(!ok);
        }
        if ok {
            assert!(matches!(&buf[..13], b"sysfil-probe-"));
            let idx: usize = kani::any();
            kani::assume(idx >= 13 && idx < len);
            assert!(buf[idx].is_ascii_digit());
        }
    }

    #[kani::proof]
    fn verify_is_expected_ping_reply() {
        let buf: [u8; 4] = kani::any();
        let n: usize = kani::any();
        let ok = is_expected_ping_reply(&buf, n);
        assert_eq!(ok, n == 4 && matches!(&buf, b"ping"));
    }

    #[kani::proof]
    fn verify_is_expected_worker_token() {
        let v: u32 = kani::any();
        assert_eq!(is_expected_worker_token(v), v == 42);
    }
}
