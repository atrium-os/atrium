//! The device list on Aqueduct (`CLASS_DEVICES`, device-assignment.md §6.10).
//!
//! dispensatord gives each device one owner or none (§4). This is how
//! Curia's Devices page sees the result: every device, who has it, and for
//! one nobody has, why.
//!
//! | op | request | reply (`IS_RESPONSE`) |
//! |---|---|---|
//! | `LIST` 0x00 | empty | `u8 status`, then postcard `Vec<Device>` |
//! | `SUBSCRIBE` 0x10 | empty | `u8 status`; then `EV` 0x80 events (`ASYNC_EVENT`), postcard `u64`: the list's generation, sent now and on every change (list again to see it) |
//!
//! Who may ask is the daemon's call ([`server::Host::allowed`]): root, the
//! active session's user and that user's session components. It is checked
//! on every request and change, so a subscriber is dropped when the session
//! changes. Hardware ids identify a machine, so the list never leaves it:
//! no op sends it anywhere, and only Curia's jail is given the socket
//! (capability `device-list`).

#![deny(clippy::undocumented_unsafe_blocks)]

use serde::{Deserialize, Serialize};

pub use aqueduct::classes::CLASS_DEVICES as CLASS;

pub mod op {
    pub const LIST: u16 = 0x00;
    pub const SUBSCRIBE: u16 = 0x10;
    pub const EV: u16 = 0x80;
}

pub mod status {
    pub const OK: u8 = 0;
    pub const MALFORMED: u8 = 1;
    /// Not root, the session's user or one of its components.
    pub const NOT_ALLOWED: u8 = 2;
}

/// One device, as dispensatord sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// What the daemon calls it: the kernel's name (`ukbd0`, `hidraw3`,
    /// `pcm1`), `ugenB.A:I` for a USB interface, the GEOM name for a disk
    /// (`da0s1`), or `parent?location` for a child no kernel driver took.
    pub name: String,
    /// The registry's id: new for every attach, so a reused unit number is
    /// a different device. 0 for disks, which GEOM names.
    pub id: u64,
    /// `usb`, `hid`, `pci`, `acpi`, `geom`, ... (from the parent).
    pub bus: String,
    pub parent: String,
    /// The identifying fields the kernel gave (`vendor=0x046d product=...`),
    /// in its order.
    pub ids: String,
    pub owner: Owner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    /// A jailed driver from rule `rule`; `running`: its jail is up now (a
    /// stick's server also waits for an unlocked session).
    Driver { rule: String, driver: String, running: bool },
    /// Nodes shown in a service's own devfs mount.
    Service { rule: String, service: String, nodes: Vec<String> },
    /// FreeBSD's own driver has it and no rule asks for it: buses, bridges,
    /// keyboards, disks. `note`: why a rule that matches did not take it.
    Kernel { driver: String, note: Option<String> },
    /// Nobody: no driver and no rule, so it is visible to no one (§8
    /// decision 4). `why` says which.
    Nobody { why: String },
}

impl Owner {
    /// One word, for a column.
    pub fn kind(&self) -> &'static str {
        match self {
            Owner::Driver { .. } => "driver",
            Owner::Service { .. } => "service",
            Owner::Kernel { .. } => "kernel",
            Owner::Nobody { .. } => "nobody",
        }
    }
}

/// Zero-allocation wire helpers shared by client, server, and verification.
pub fn is_valid_op(o: u16) -> bool {
    matches!(o, op::LIST | op::SUBSCRIBE | op::EV)
}

pub fn is_valid_status(st: u8) -> bool {
    matches!(st, status::OK | status::MALFORMED | status::NOT_ALLOWED)
}

pub fn next_generation(cur: u64) -> u64 {
    cur.wrapping_add(1)
}

pub fn split_list_reply(payload: &[u8]) -> Result<&[u8], u8> {
    match payload.split_first() {
        Some((&status::OK, rest)) => Ok(rest),
        Some((&st, _)) => Err(st),
        None => Err(status::MALFORMED),
    }
}

pub fn is_response_for(opcode_class: u8, expected_op: u16, actual_op: u16, flags: u16, response_flag: u16) -> bool {
    opcode_class == CLASS && actual_op == expected_op && (flags & response_flag) != 0
}

pub fn is_ev_frame(opcode_class: u8, op: u16) -> bool {
    opcode_class == CLASS && op == op::EV
}

fn enc<T: Serialize>(st: u8, v: &T) -> Vec<u8> {
    let mut p = vec![st];
    p.extend(postcard::to_stdvec(v).unwrap_or_default());
    p
}

pub mod server {
    use std::io;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    use aqueduct::{flag, Connection};

    use super::*;

    /// What the daemon provides.
    pub trait Host: Send + Sync {
        /// May `uid` see the list now?
        fn allowed(&self, uid: u32) -> bool;
    }

    pub struct Shared {
        host: Box<dyn Host>,
        state: Mutex<State>,
    }

    #[derive(Default)]
    struct State {
        devices: Vec<Device>,
        generation: u64,
        subscribers: Vec<(u32, mpsc::Sender<u64>)>,
    }

    impl Shared {
        pub fn new(host: Box<dyn Host>) -> Arc<Self> {
            Arc::new(Self { host, state: Mutex::new(State::default()) })
        }

        /// The list now. Subscribers hear a new generation only if it
        /// changed; a session change drops the ones no longer allowed.
        pub fn update(&self, devices: Vec<Device>) {
            let mut st = self.state.lock().unwrap();
            let changed = st.devices != devices;
            if changed {
                st.devices = devices;
                st.generation = next_generation(st.generation);
            }
            let g = st.generation;
            let host = &self.host;
            st.subscribers.retain(|(uid, tx)| host.allowed(*uid) && (!changed || tx.send(g).is_ok()));
        }

        pub fn list(&self, uid: u32) -> Option<Vec<Device>> {
            self.host.allowed(uid).then(|| self.state.lock().unwrap().devices.clone())
        }

        fn subscribe(&self, uid: u32) -> Option<(u64, mpsc::Receiver<u64>)> {
            if !self.host.allowed(uid) {
                return None;
            }
            let (tx, rx) = mpsc::channel();
            let mut st = self.state.lock().unwrap();
            st.subscribers.push((uid, tx));
            Some((st.generation, rx))
        }
    }

    fn send_ev(conn: &mut Connection, g: u64) -> io::Result<()> {
        let p = postcard::to_stdvec(&g).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        conn.send_message(CLASS, op::EV, flag::ASYNC_EVENT, &p)
    }

    /// Serve one connection; `uid` is the kernel's answer for the peer.
    pub fn serve(mut conn: Connection, uid: u32, shared: Arc<Shared>) -> io::Result<()> {
        loop {
            let m = conn.recv_message()?;
            if m.opcode_class != CLASS {
                continue;
            }
            match m.op {
                op::LIST => {
                    let p = match shared.list(uid) {
                        Some(v) => enc(status::OK, &v),
                        None => vec![status::NOT_ALLOWED],
                    };
                    conn.send_message(CLASS, op::LIST, flag::IS_RESPONSE, &p)?;
                }
                op::SUBSCRIBE => {
                    let Some((now, rx)) = shared.subscribe(uid) else {
                        conn.send_message(CLASS, op::SUBSCRIBE, flag::IS_RESPONSE, &[status::NOT_ALLOWED])?;
                        continue;
                    };
                    conn.send_message(CLASS, op::SUBSCRIBE, flag::IS_RESPONSE, &[status::OK])?;
                    send_ev(&mut conn, now)?;
                    loop {
                        match rx.recv_timeout(Duration::from_secs(30)) {
                            Ok(g) => send_ev(&mut conn, g)?,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            // Dropped: the session changed.
                            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        }
                    }
                }
                o => conn.send_message(CLASS, o, flag::IS_RESPONSE, &[status::MALFORMED])?,
            }
        }
    }
}

pub mod client {
    use std::io;
    use std::path::Path;

    use aqueduct::{flag, Connection};

    use super::*;

    /// A reply takes at most this long: a daemon that hangs is "not
    /// answering", never a caller stuck for good.
    pub const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

    fn call(c: &mut Connection, o: u16) -> io::Result<Vec<u8>> {
        c.set_read_timeout(Some(LIMIT))?;
        c.send_message(CLASS, o, flag::RESPONSE_EXPECTED, &[])?;
        loop {
            let m = c.recv_message()?;
            if is_response_for(m.opcode_class, o, m.op, m.flags, flag::IS_RESPONSE) {
                return Ok(m.payload);
            }
        }
    }

    fn refused(st: u8, msg: &str) -> io::Error {
        let kind = if st == status::NOT_ALLOWED { io::ErrorKind::PermissionDenied } else { io::ErrorKind::Other };
        io::Error::new(kind, format!("{msg} (status {st})"))
    }

    pub fn list(sock: &Path) -> io::Result<Vec<Device>> {
        let mut c = Connection::connect(sock)?;
        let p = call(&mut c, op::LIST)?;
        match split_list_reply(&p) {
            Ok(rest) => postcard::from_bytes(rest).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string())),
            Err(st) if p.is_empty() => {
                let _ = st;
                Err(io::Error::new(io::ErrorKind::InvalidData, "empty reply"))
            }
            Err(st) => Err(refused(st, "list refused")),
        }
    }

    /// Subscribe: the generation now, then a new one on every change, until
    /// the daemon drops the stream (the session changed).
    pub struct Changes(Connection);

    impl Changes {
        pub fn open(sock: &Path) -> io::Result<Self> {
            let mut c = Connection::connect(sock)?;
            match call(&mut c, op::SUBSCRIBE)?.first() {
                Some(&status::OK) => {
                    c.set_read_timeout(None)?;
                    Ok(Self(c))
                }
                Some(&st) => Err(refused(st, "subscribe refused")),
                None => Err(io::Error::new(io::ErrorKind::InvalidData, "empty reply")),
            }
        }

        /// Wait at most `t` for the next generation; `None` when it is quiet.
        pub fn next_within(&mut self, t: std::time::Duration) -> io::Result<Option<u64>> {
            self.0.set_read_timeout(Some(t))?;
            let r = match self.next() {
                Ok(g) => Ok(Some(g)),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
                Err(e) => Err(e),
            };
            self.0.set_read_timeout(None)?;
            r
        }

        /// The next generation (blocking).
        pub fn next(&mut self) -> io::Result<u64> {
            loop {
                let m = self.0.recv_message()?;
                if is_ev_frame(m.opcode_class, m.op) {
                    return postcard::from_bytes(&m.payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    struct H(Arc<AtomicU32>);
    impl server::Host for H {
        fn allowed(&self, uid: u32) -> bool {
            uid == self.0.load(Ordering::SeqCst)
        }
    }

    fn dev(n: &str, owner: Owner) -> Device {
        Device { name: n.into(), id: 7, bus: "usb".into(), parent: "uhub0".into(), ids: "vendor=0x1234 product=0x5678".into(), owner }
    }

    fn my_uid() -> u32 {
        std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).unwrap_or(0)
    }

    /// Over a real socket: list, subscribe, a change, no change, a session
    /// change.
    #[test]
    fn over_a_socket() {
        let dir = std::env::temp_dir().join(format!("atrium-devices-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("devices.sock");
        let me = my_uid();
        let session = Arc::new(AtomicU32::new(me));
        let shared = server::Shared::new(Box::new(H(session.clone())));
        let a = dev("ugen0.2:0", Owner::Driver { rule: "usb-ccid".into(), driver: "ccid".into(), running: true });
        shared.update(vec![a.clone()]);
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let sh = shared.clone();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                let sh = sh.clone();
                std::thread::spawn(move || {
                    let _ = server::serve(aqueduct::Connection::wrap(s).unwrap(), me, sh);
                });
            }
        });
        assert_eq!(client::list(&sock).unwrap(), vec![a.clone()]);
        let mut ch = client::Changes::open(&sock).unwrap();
        assert_eq!(ch.next().unwrap(), 1);
        let b = dev("ugen0.3:0", Owner::Nobody { why: "no driver and no rule".into() });
        shared.update(vec![a.clone()]); // the same: no event
        shared.update(vec![a.clone(), b.clone()]);
        assert_eq!(ch.next().unwrap(), 2, "one event, for the change only");
        assert_eq!(client::list(&sock).unwrap(), vec![a, b]);
        session.store(me.wrapping_add(1), Ordering::SeqCst);
        shared.update(vec![]);
        assert!(ch.next().is_err(), "dropped when the session changes");
        assert_eq!(client::list(&sock).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_helpers_enforce_bounds_and_frames() {
        assert!(is_valid_op(op::LIST) && is_valid_op(op::SUBSCRIBE) && is_valid_op(op::EV));
        assert!(!is_valid_op(0x99));
        assert!(is_valid_status(status::OK) && is_valid_status(status::NOT_ALLOWED));
        assert!(!is_valid_status(9));
        assert_eq!(next_generation(u64::MAX), 0);
        assert_eq!(split_list_reply(&[status::OK, 1, 2]), Ok(&[1, 2][..]));
        assert_eq!(split_list_reply(&[]), Err(status::MALFORMED));
        assert_eq!(split_list_reply(&[status::NOT_ALLOWED, 1]), Err(status::NOT_ALLOWED));
        assert!(is_response_for(CLASS, op::LIST, op::LIST, 0x01, 0x01));
        assert!(!is_response_for(CLASS, op::LIST, op::SUBSCRIBE, 0x01, 0x01));
        assert!(is_ev_frame(CLASS, op::EV));
        assert!(!is_ev_frame(CLASS, op::LIST));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_split_list_reply_total() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let buf: [u8; 8] = kani::any();
        match split_list_reply(&buf[..len]) {
            Ok(rest) => {
                assert!(len >= 1 && buf[0] == status::OK);
                assert_eq!(rest.len(), len - 1);
            }
            Err(st) => {
                if len == 0 {
                    assert_eq!(st, status::MALFORMED);
                } else {
                    assert_eq!(st, buf[0]);
                    assert_ne!(st, status::OK);
                }
            }
        }
    }

    #[kani::proof]
    fn prove_wire_frame_and_generation_predicates() {
        let g: u64 = kani::any();
        assert_eq!(next_generation(g), g.wrapping_add(1));

        let cls: u8 = kani::any();
        let exp: u16 = kani::any();
        let act: u16 = kani::any();
        let flags: u16 = kani::any();
        let resp_flag: u16 = kani::any();
        if is_response_for(cls, exp, act, flags, resp_flag) {
            assert_eq!(cls, CLASS);
            assert_eq!(exp, act);
            assert_ne!(flags & resp_flag, 0);
        }
        if is_ev_frame(cls, act) {
            assert_eq!(cls, CLASS);
            assert_eq!(act, op::EV);
        }
    }
}
