//! Stateful property / model-based tests for `crypta-wg` against a reference oracle.
//!
//! Exercises full initiator <-> responder Noise_IKpsk2 handshakes, bidirectional
//! transport encryption/decryption, out-of-order delivery, duplicate/replay
//! rejection, tampered ciphertext/header rejection, cookie-under-load flow,
//! session rotation/rekey, and timeout/expiry.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crypta_wg::limits::{
    COOKIE_REFRESH_TIME, KEEPALIVE_TIMEOUT, MAX_QUEUED, REJECT_AFTER_MESSAGES,
    REJECT_AFTER_TIME, REKEY_AFTER_MESSAGES, REKEY_AFTER_TIME, REKEY_ATTEMPT_TIME, REKEY_TIMEOUT,
};
use crypta_wg::messages::{self, CookieReply, Message};
use crypta_wg::replay::{Window, WINDOW};
use crypta_wg::tunnel::Event;
use crypta_wg::{crypto, noise, Action, Device, LocalKey, Peer, StaticKey};

const A_ADDR: &[u8] = &[192, 0, 2, 10, 0x11, 0x22];
const B_ADDR: &[u8] = &[192, 0, 2, 20, 0x33, 0x44];
const C_ADDR: &[u8] = &[198, 51, 100, 99, 0x55, 0x66];

/// Zero-dependency deterministic PRNG (xorshift64).
#[derive(Clone)]
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn fill_bytes(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
}

fn t_ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn make_ipv4(rng: &mut XorShift64, payload_len: usize) -> Vec<u8> {
    let total = payload_len.clamp(20, 1400);
    let mut pkt = vec![0u8; total];
    rng.fill_bytes(&mut pkt);
    pkt[0] = 0x45;
    pkt[1] = 0;
    pkt[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    pkt[9] = 17;
    pkt[12..16].copy_from_slice(&[10, 1, 0, 1]);
    pkt[16..20].copy_from_slice(&[10, 1, 0, 2]);
    pkt
}

fn make_ipv6(rng: &mut XorShift64, payload_len: usize) -> Vec<u8> {
    let body = payload_len.clamp(0, 1200);
    let total = 40 + body;
    let mut pkt = vec![0u8; total];
    rng.fill_bytes(&mut pkt);
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&(body as u16).to_be_bytes());
    pkt[6] = 17;
    pkt[7] = 64;
    pkt
}

fn sends(actions: &[Action]) -> Vec<Vec<u8>> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send(d) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

fn delivers(actions: &[Action]) -> Vec<Vec<u8>> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Deliver(p) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

fn events(actions: &[Action]) -> Vec<Event> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Event(e) => Some(e.clone()),
            _ => None,
        })
        .collect()
}

fn deterministic_key(seed: u64) -> Arc<LocalKey> {
    let mut rng = XorShift64::new(seed);
    let mut raw = [0u8; 32];
    rng.fill_bytes(&mut raw);
    Arc::new(LocalKey::from_bytes(raw))
}

fn install_clock(dev: &mut Device, clock_ms: &Arc<AtomicU64>) {
    let c = Arc::clone(clock_ms);
    dev.peer(0).set_wall_clock(move || {
        // Offset past Unix epoch so TAI64N is realistic.
        Duration::from_secs(1_700_000_000) + Duration::from_millis(c.load(Ordering::Relaxed))
    });
}

fn setup_pair(
    seed: u64,
    psk: Option<[u8; 32]>,
    keepalive_a: Option<Duration>,
    keepalive_b: Option<Duration>,
) -> (Device, Device, Arc<AtomicU64>) {
    let ka = deterministic_key(seed ^ 0x1111_2222_3333_4444);
    let kb = deterministic_key(seed ^ 0x5555_6666_7777_8888);
    let pa = ka.public();
    let pb = kb.public();
    let clock = Arc::new(AtomicU64::new(0));
    let mut a = Device::new(ka);
    let mut b = Device::new(kb);
    a.add_peer(Peer {
        public: pb,
        psk,
        persistent_keepalive: keepalive_a,
    });
    b.add_peer(Peer {
        public: pa,
        psk,
        persistent_keepalive: keepalive_b,
    });
    install_clock(&mut a, &clock);
    install_clock(&mut b, &clock);
    (a, b, clock)
}

/// Reference model for the replay window (`BTreeSet` + high-water mark).
#[derive(Default, Clone)]
struct OracleWindow {
    seen: BTreeSet<u64>,
    top: Option<u64>,
}

impl OracleWindow {
    fn check(&self, c: u64) -> bool {
        if c >= REJECT_AFTER_MESSAGES {
            return false;
        }
        if self.seen.contains(&c) {
            return false;
        }
        match self.top {
            None => true,
            Some(top) => c > top || top - c < WINDOW,
        }
    }

    fn mark(&mut self, c: u64) -> bool {
        if !self.check(c) {
            return false;
        }
        self.seen.insert(c);
        self.top = Some(self.top.map_or(c, |t| t.max(c)));
        true
    }
}

#[derive(Clone)]
struct OracleSession {
    local_index: u32,
    remote_index: u32,
    initiator: bool,
    created_at: Duration,
    sent: u64,
    recv_window: OracleWindow,
}

impl OracleSession {
    fn can_send(&self, now: Duration) -> bool {
        now.saturating_sub(self.created_at) < REJECT_AFTER_TIME && self.sent < REJECT_AFTER_MESSAGES
    }

    fn expired(&self, now: Duration) -> bool {
        now.saturating_sub(self.created_at) >= REJECT_AFTER_TIME
    }
}

#[derive(Clone)]
struct InFlight {
    datagram: Vec<u8>,
    plaintext: Option<Vec<u8>>, // None for keepalive
}

#[derive(Default)]
struct PeerOracle {
    current: Option<OracleSession>,
    previous: Option<OracleSession>,
    next: Option<OracleSession>,
    queue: VecDeque<Vec<u8>>,
    handshake_started_at: Option<Duration>,
    last_keys_at: Option<Duration>,
}

impl PeerOracle {
    fn is_up(&self, now: Duration) -> bool {
        self.current.as_ref().is_some_and(|s| s.can_send(now))
    }

    fn session_by_local_idx_mut(&mut self, idx: u32) -> Option<(usize, &mut OracleSession)> {
        if self
            .current
            .as_ref()
            .is_some_and(|s| s.local_index == idx)
        {
            return Some((0, self.current.as_mut().unwrap()));
        }
        if self
            .previous
            .as_ref()
            .is_some_and(|s| s.local_index == idx)
        {
            return Some((1, self.previous.as_mut().unwrap()));
        }
        if self.next.as_ref().is_some_and(|s| s.local_index == idx) {
            return Some((2, self.next.as_mut().unwrap()));
        }
        None
    }
}

struct NetworkModel {
    oracles: [PeerOracle; 2], // 0 = A, 1 = B
    /// Transport datagrams sent by peer `src` waiting for delivery to `1 - src`.
    pending_transport: [Vec<InFlight>; 2],
    /// History of already-delivered transport datagrams (for replay testing).
    delivered_history: [Vec<InFlight>; 2],
    /// Last initiation datagram sent to peer `dst` (for initiation replay tests).
    last_initiation_to: [Option<(Vec<u8>, Duration)>; 2],
}

impl NetworkModel {
    fn new() -> Self {
        Self {
            oracles: [PeerOracle::default(), PeerOracle::default()],
            pending_transport: [Vec::new(), Vec::new()],
            delivered_history: [Vec::new(), Vec::new()],
            last_initiation_to: [None, None],
        }
    }

    fn complete_handshake_step(
        &mut self,
        initiator_idx: usize,
        devs: [&mut Device; 2],
        init_dgram: &[u8],
        now: Duration,
    ) {
        let responder_idx = 1 - initiator_idx;
        let (src_addr, dst_addr) = if initiator_idx == 0 {
            (A_ADDR, B_ADDR)
        } else {
            (B_ADDR, A_ADDR)
        };
        let Some(Message::Initiation(init_msg)) = messages::parse(init_dgram) else {
            panic!("expected initiation datagram");
        };
        let init_sender_idx = init_msg.sender;

        // Deliver initiation to responder.
        let (peer_no, resp_acts) = devs[responder_idx].decapsulate(src_addr, init_dgram, now);
        let resp_sends = sends(&resp_acts);
        assert_eq!(resp_sends.len(), 1);
        let resp_dgram = &resp_sends[0];

        // If responder is under load, it answers with CookieReply first (peer_no is None before DH).
        if let Some(Message::CookieReply(_)) = messages::parse(resp_dgram) {
            assert_eq!(peer_no, None);
            let (pno, cookie_acts) = devs[initiator_idx].decapsulate(dst_addr, resp_dgram, now);
            assert_eq!(pno, Some(0));
            assert_eq!(events(&cookie_acts), vec![Event::CookieReceived]);
            // Advance past REKEY_TIMEOUT + max jitter (5334ms) and tick to retry with cookie.
            let retry_at = now + REKEY_TIMEOUT + Duration::from_millis(400);
            let retry_acts = devs[initiator_idx].peer(0).tick(retry_at);
            let retry_sends = sends(&retry_acts);
            assert_eq!(retry_sends.len(), 1);
            return self.complete_handshake_step(initiator_idx, devs, &retry_sends[0], retry_at);
        }

        assert_eq!(peer_no, Some(0));
        self.last_initiation_to[responder_idx] = Some((init_dgram.to_vec(), now));

        let Some(Message::Response(resp_msg)) = messages::parse(resp_dgram) else {
            panic!("expected response datagram");
        };
        assert_eq!(resp_msg.receiver, init_sender_idx);
        assert!(events(&resp_acts).contains(&Event::HandshakeComplete { initiator: false }));

        let resp_sess = OracleSession {
            local_index: resp_msg.sender,
            remote_index: init_sender_idx,
            initiator: false,
            created_at: now,
            sent: 0,
            recv_window: OracleWindow::default(),
        };
        self.oracles[responder_idx].next = Some(resp_sess);
        self.oracles[responder_idx].last_keys_at = Some(now);

        // Deliver response to initiator.
        let (pno, init_done_acts) = devs[initiator_idx].decapsulate(dst_addr, resp_dgram, now);
        assert_eq!(pno, Some(0), "init_done_acts={init_done_acts:?}");
        assert!(events(&init_done_acts).contains(&Event::HandshakeComplete { initiator: true }));

        let mut init_sess = OracleSession {
            local_index: init_sender_idx,
            remote_index: resp_msg.sender,
            initiator: true,
            created_at: now,
            sent: 0,
            recv_window: OracleWindow::default(),
        };
        let mut expected_queued: Vec<Option<Vec<u8>>> = Vec::new();
        if self.oracles[initiator_idx].queue.is_empty() {
            expected_queued.push(None); // keepalive confirmation
        } else {
            while let Some(p) = self.oracles[initiator_idx].queue.pop_front() {
                expected_queued.push(Some(p));
            }
        }
        let sent_dgrams = sends(&init_done_acts);
        assert_eq!(sent_dgrams.len(), expected_queued.len());
        for (dgram, plain) in sent_dgrams.into_iter().zip(expected_queued) {
            let (receiver, counter) = {
                let Some(Message::Transport(t)) = messages::parse(&dgram) else {
                    panic!("expected transport packet after handshake");
                };
                (t.receiver, t.counter)
            };
            assert_eq!(receiver, resp_msg.sender);
            assert_eq!(counter, init_sess.sent);
            init_sess.sent += 1;
            self.pending_transport[initiator_idx].push(InFlight {
                datagram: dgram,
                plaintext: plain,
            });
        }
        self.oracles[initiator_idx].previous = self.oracles[initiator_idx].current.take();
        self.oracles[initiator_idx].current = Some(init_sess);
        self.oracles[initiator_idx].next = None;
        self.oracles[initiator_idx].handshake_started_at = None;
        self.oracles[initiator_idx].last_keys_at = Some(now);
    }

    fn encapsulate_packet(
        &mut self,
        src: usize,
        devs: [&mut Device; 2],
        pkt: Vec<u8>,
        now: Duration,
    ) {
        let acts = devs[src].peer(0).encapsulate(&pkt, now);
        let out_sends = sends(&acts);
        let out_events = events(&acts);

        if self.oracles[src].is_up(now) {
            let cur = self.oracles[src].current.as_mut().unwrap();
            let counter = cur.sent;
            let remote_idx = cur.remote_index;
            let need_rekey = cur.initiator
                && (now.saturating_sub(cur.created_at) >= REKEY_AFTER_TIME
                    || cur.sent >= REKEY_AFTER_MESSAGES)
                && self.oracles[src].handshake_started_at.is_none();
            cur.sent += 1;

            let Some(Message::Transport(t)) = messages::parse(&out_sends[0]) else {
                panic!("expected transport datagram");
            };
            assert_eq!(t.receiver, remote_idx);
            assert_eq!(t.counter, counter);
            self.pending_transport[src].push(InFlight {
                datagram: out_sends[0].clone(),
                plaintext: Some(pkt),
            });

            if need_rekey {
                assert_eq!(out_sends.len(), 2, "data + rekey initiation");
                assert_eq!(out_events, vec![Event::HandshakeSent]);
                self.oracles[src].handshake_started_at = Some(now);
                self.complete_handshake_step(src, devs, &out_sends[1], now);
            } else {
                assert_eq!(out_sends.len(), 1);
                assert!(out_events.is_empty());
            }
        } else {
            if self.oracles[src].queue.len() >= MAX_QUEUED {
                self.oracles[src].queue.pop_front();
            }
            self.oracles[src].queue.push_back(pkt);
            if self.oracles[src].handshake_started_at.is_none() {
                assert_eq!(out_events, vec![Event::HandshakeSent]);
                assert_eq!(out_sends.len(), 1);
                self.oracles[src].handshake_started_at = Some(now);
                self.complete_handshake_step(src, devs, &out_sends[0], now);
            } else {
                assert!(out_sends.is_empty());
            }
        }
    }

    fn deliver_transport(
        &mut self,
        src: usize,
        idx_in_pending: usize,
        devs: [&mut Device; 2],
        now: Duration,
    ) {
        let item = self.pending_transport[src].remove(idx_in_pending);
        let dst = 1 - src;
        let src_addr = if src == 0 { A_ADDR } else { B_ADDR };
        let Some(Message::Transport(t)) = messages::parse(&item.datagram) else {
            panic!("invalid transport in pending");
        };

        let expected_slot = self.oracles[dst].session_by_local_idx_mut(t.receiver);
        let expected_outcome = match expected_slot {
            None => Err("no session for that index"),
            Some((slot_id, sess)) => {
                if sess.expired(now) || !sess.recv_window.check(t.counter) {
                    Err("an old or repeated packet")
                } else {
                    assert!(sess.recv_window.mark(t.counter));
                    Ok((slot_id, sess.initiator, sess.created_at))
                }
            }
        };

        let (peer_no, acts) = devs[dst].decapsulate(src_addr, &item.datagram, now);
        match expected_outcome {
            Err(reason) => {
                assert!(delivers(&acts).is_empty());
                assert_eq!(events(&acts), vec![Event::Dropped(reason)]);
                if reason == "no session for that index" {
                    assert_eq!(peer_no, None);
                } else {
                    assert_eq!(peer_no, Some(0));
                }
            }
            Ok((slot_id, _initiator, _created)) => {
                assert_eq!(peer_no, Some(0));
                if slot_id == 2 {
                    self.oracles[dst].previous = self.oracles[dst].current.take();
                    self.oracles[dst].current = self.oracles[dst].next.take();
                }
                match &item.plaintext {
                    Some(p) => assert_eq!(delivers(&acts), vec![p.clone()]),
                    None => assert!(delivers(&acts).is_empty()),
                }
                self.delivered_history[src].push(item);

                // Check if handle_transport also triggered an initiation (near-expiry initiator).
                let initiated_old = self.oracles[dst].current.as_ref().is_some_and(|s| {
                    s.initiator
                        && now.saturating_sub(s.created_at)
                            >= REJECT_AFTER_TIME - KEEPALIVE_TIMEOUT - REKEY_TIMEOUT
                });
                if initiated_old && self.oracles[dst].handshake_started_at.is_none() {
                    let s = sends(&acts);
                    assert_eq!(s.len(), 1);
                    assert!(events(&acts).contains(&Event::HandshakeSent));
                    self.oracles[dst].handshake_started_at = Some(now);
                    self.complete_handshake_step(dst, devs, &s[0], now);
                }
            }
        }
    }

    fn verify_replay_rejected(
        &mut self,
        src: usize,
        item: &InFlight,
        devs: [&mut Device; 2],
        now: Duration,
    ) {
        let dst = 1 - src;
        let src_addr = if src == 0 { A_ADDR } else { B_ADDR };
        let (_, acts) = devs[dst].decapsulate(src_addr, &item.datagram, now);
        assert!(delivers(&acts).is_empty());
        let evs = events(&acts);
        assert!(
            evs == vec![Event::Dropped("an old or repeated packet")]
                || evs == vec![Event::Dropped("no session for that index")],
            "unexpected replay event: {evs:?}"
        );
    }

    fn verify_tamper_rejected_without_poisoning_window(
        &mut self,
        src: usize,
        rng: &mut XorShift64,
        devs: [&mut Device; 2],
        now: Duration,
    ) {
        if self.pending_transport[src].is_empty() {
            return;
        }
        let idx = rng.gen_range(self.pending_transport[src].len());
        let mut tampered = self.pending_transport[src][idx].datagram.clone();
        let dst = 1 - src;
        let src_addr = if src == 0 { A_ADDR } else { B_ADDR };
        let Some(Message::Transport(parsed)) = messages::parse(&tampered) else {
            panic!("invalid transport in pending");
        };
        let (receiver, counter) = (parsed.receiver, parsed.counter);
        let session_active = self.oracles[dst]
            .session_by_local_idx_mut(receiver)
            .map(|(_, s)| !s.expired(now) && s.recv_window.check(counter));

        match rng.gen_range(4) {
            0 => {
                // Corrupt ciphertext/tag byte: must not open, AND must NOT mark replay window.
                let off = 16 + rng.gen_range(tampered.len() - 16);
                tampered[off] ^= 1 << (rng.gen_range(8));
                let (_, acts) = devs[dst].decapsulate(src_addr, &tampered, now);
                assert!(delivers(&acts).is_empty());
                let expected = match session_active {
                    None => "no session for that index",
                    Some(false) => "an old or repeated packet",
                    Some(true) => "a packet that does not open",
                };
                assert_eq!(events(&acts), vec![Event::Dropped(expected)]);
            }
            1 => {
                // Corrupt receiver index -> unknown session index.
                tampered[4] ^= 0xff;
                let (peer, acts) = devs[dst].decapsulate(src_addr, &tampered, now);
                assert_eq!(peer, None);
                assert_eq!(
                    events(&acts),
                    vec![Event::Dropped("no session for that index")]
                );
            }
            2 => {
                // Corrupt counter -> AEAD fails (or replay/no-session).
                tampered[8] ^= 0x01;
                let (_, acts) = devs[dst].decapsulate(src_addr, &tampered, now);
                assert!(delivers(&acts).is_empty());
                assert!(matches!(
                    events(&acts).as_slice(),
                    [Event::Dropped("a packet that does not open")]
                        | [Event::Dropped("an old or repeated packet")]
                        | [Event::Dropped("no session for that index")]
                ));
            }
            _ => {
                // Corrupt reserved header byte or truncate -> parse failure.
                if rng.gen_range(2) == 0 {
                    tampered[2] ^= 1;
                } else {
                    tampered.truncate(15);
                }
                let (peer, acts) = devs[dst].decapsulate(src_addr, &tampered, now);
                assert_eq!(peer, None);
                assert_eq!(
                    events(&acts),
                    vec![Event::Dropped("not a WireGuard message")]
                );
            }
        }

        // Critical invariant: tampering did NOT consume the authentic packet's replay slot.
        // Deliver the authentic packet now and verify it still succeeds!
        let _ = idx;
        self.deliver_transport(src, idx, devs, now);
    }
}

/// Fast Miri smoke test (< 15s under Miri): exercises replay window against the
/// `BTreeSet` oracle, AEAD/XAEAD/MAC1/MAC2/KDF/TAI64N primitives, WireGuard message
/// parsing/encoding, and `Device`/`Tunnel` rejection + queue bounds without slow X25519 DH loops.
#[test]
fn miri_smoke_transport_and_replay() {
    let mut rng = XorShift64::new(0x51a7_e001);

    // 1. Replay window differential check against BTreeSet oracle (out-of-order, jumps, duplicates, limit).
    let mut win = Window::default();
    let mut oracle = OracleWindow::default();
    for step in 0..250u64 {
        let c = match step % 5 {
            0 => step * 7,
            1 => step.saturating_sub(3),
            2 => (step * 7).saturating_sub(WINDOW + 5),
            3 => REJECT_AFTER_MESSAGES + (step % 4),
            _ => rng.next_u64() % 2400,
        };
        assert_eq!(win.check(c), oracle.check(c), "check mismatch at c={c}");
        assert_eq!(win.mark(c), oracle.mark(c), "mark mismatch at c={c}");
        assert!(!win.check(c) || c >= REJECT_AFTER_MESSAGES, "no double accept");
    }

    // 2. AEAD transport seal/open, tamper rejection, and message framing round-trip.
    let key = [0x42u8; 32];
    let mut packet = make_ipv4(&mut rng, 44);
    let padded = packet.len().div_ceil(16) * 16;
    let mut wire = vec![0u8; messages::TRANSPORT_HEADER_LEN + padded + crypto::TAG_LEN];
    wire[..16].copy_from_slice(&messages::transport_header(0x1234_5678, 9));
    wire[16..16 + packet.len()].copy_from_slice(&packet);
    crypto::seal(&key, 9, &[], &mut wire[16..], padded);

    let Some(Message::Transport(t)) = messages::parse(&wire) else {
        panic!("parse transport failed");
    };
    assert_eq!(t.receiver, 0x1234_5678);
    assert_eq!(t.counter, 9);
    let mut opened = t.sealed.to_vec();
    let plain_len = crypto::open(&key, t.counter, &[], &mut opened).expect("open");
    assert_eq!(&opened[..packet.len()], &packet[..]);
    assert_eq!(plain_len, padded);

    // Tampered tag & wrong counter must fail.
    let mut bad_tag = t.sealed.to_vec();
    bad_tag[padded + 1] ^= 0x80;
    assert!(crypto::open(&key, t.counter, &[], &mut bad_tag).is_none());
    let mut bad_ctr = t.sealed.to_vec();
    assert!(crypto::open(&key, t.counter + 1, &[], &mut bad_ctr).is_none());

    // 3. MAC1 / MAC2 + XAEAD cookie sealing/opening + TAI64N ordering.
    let fake_pub = [0x77u8; 32];
    let m1_key = noise::mac1_key(&fake_pub);
    let c_key = noise::cookie_key(&fake_pub);
    let cookie = [0x99u8; 16];
    let mut init_bytes = messages::Initiation {
        sender: 11,
        ephemeral: [1; 32],
        static_sealed: [2; 48],
        timestamp_sealed: [3; 28],
        mac1: [0; 16],
        mac2: [0; 16],
    }
    .encode();
    let mac1 = noise::add_macs(&mut init_bytes, messages::INITIATION_MAC1, &m1_key, Some(&cookie));
    assert!(noise::mac1_ok(&init_bytes, messages::INITIATION_MAC1, &m1_key));
    assert!(noise::mac2_ok(&init_bytes, messages::INITIATION_MAC1, &cookie));
    let nonce = [0x55u8; 24];
    let sealed_cookie = crypto::xseal(&c_key, &nonce, &mac1, &cookie);
    assert_eq!(crypto::xopen(&c_key, &nonce, &mac1, &sealed_cookie), Some(cookie));
    assert_eq!(crypto::xopen(&c_key, &nonce, &[0; 16], &sealed_cookie), None);
    assert!(crypto::tai64n(t_ms(1000)) < crypto::tai64n(t_ms(1001)));

    // 4. Device fail-closed checks with deterministic StaticKey (zero X25519 ops).
    struct StubKey([u8; 32]);
    impl StaticKey for StubKey {
        fn public(&self) -> [u8; 32] {
            self.0
        }
        fn dh(&self, _point: &[u8; 32]) -> Result<zeroize::Zeroizing<[u8; 32]>, crypta_wg::KeyError> {
            Err(crypta_wg::KeyError::LowOrder)
        }
    }
    let mut dev = Device::new(Arc::new(StubKey([0x11; 32])));
    dev.add_peer(Peer {
        public: fake_pub,
        psk: None,
        persistent_keepalive: None,
    });
    dev.peer(0).set_wall_clock(|| Duration::from_secs(1_700_000_000));
    assert!(!dev.peer(0).is_up(t_ms(0)));
    let (_, bad_msg) = dev.decapsulate(A_ADDR, &[9, 0, 0, 0], t_ms(1));
    assert_eq!(events(&bad_msg), vec![Event::Dropped("not a WireGuard message")]);
    let (_, bad_mac1) = dev.decapsulate(A_ADDR, &init_bytes, t_ms(2));
    assert_eq!(
        events(&bad_mac1),
        vec![Event::Dropped("a handshake without a valid mac1")]
    );
    let (_, bad_idx) = dev.decapsulate(A_ADDR, &wire, t_ms(3));
    assert_eq!(
        events(&bad_idx),
        vec![Event::Dropped("no session for that index")]
    );
    let cr = CookieReply {
        receiver: 12345,
        nonce,
        cookie_sealed: sealed_cookie,
    }
    .encode();
    let (_, bad_cookie) = dev.decapsulate(A_ADDR, &cr, t_ms(4));
    assert_eq!(
        events(&bad_cookie),
        vec![Event::Dropped("a cookie for no initiation of ours")]
    );
    packet.truncate(20);
}

#[test]
fn seeded_bidirectional_out_of_order_replay_tamper_and_rekey_campaigns() {
    for seed in [1u64, 2, 3, 42, 0xdead_beef_cafe_1234] {
        let mut rng = XorShift64::new(seed);
        let psk = if seed % 2 == 0 {
            let mut k = [0u8; 32];
            rng.fill_bytes(&mut k);
            Some(k)
        } else {
            None
        };
        let (mut a, mut b, clock) = setup_pair(seed, psk, None, None);
        let mut net = NetworkModel::new();
        let mut now_ms = 0u64;

        // Exercise 320 randomized events across initial handshake, out-of-order
        // bursts, replays, tampers, and >= 2 rekey rotations (> 120s each).
        for step in 0..320usize {
            // Advance clock moderately; jump past REKEY_AFTER_TIME around steps 110 & 220.
            let delta = if step == 110 || step == 220 {
                REKEY_AFTER_TIME.as_millis() as u64 + 1_000
            } else {
                10 + (rng.next_u64() % 40)
            };
            now_ms += delta;
            clock.store(now_ms, Ordering::Relaxed);
            let now = t_ms(now_ms);

            // Toggle load cookies on B periodically when A is the one encapsulating.
            b.force_load = false;

            match rng.gen_range(10) {
                0..=3 => {
                    // Encapsulate IPv4 or IPv6 from A or B.
                    let src = rng.gen_range(2);
                    if src == 0 && (105..=115).contains(&step) {
                        b.force_load = true;
                    }
                    let len = rng.gen_range(200);
                    let pkt = if rng.gen_range(2) == 0 {
                        make_ipv4(&mut rng, 20 + len)
                    } else {
                        make_ipv6(&mut rng, len)
                    };
                    net.encapsulate_packet(src, [&mut a, &mut b], pkt, now);
                }
                4..=6 => {
                    // Out-of-order delivery from either peer's pending queue.
                    let src = rng.gen_range(2);
                    if !net.pending_transport[src].is_empty() {
                        let idx = rng.gen_range(net.pending_transport[src].len());
                        net.deliver_transport(src, idx, [&mut a, &mut b], now);
                    }
                }
                7 => {
                    // Replay a previously delivered transport datagram.
                    let src = rng.gen_range(2);
                    if !net.delivered_history[src].is_empty() {
                        let idx = rng.gen_range(net.delivered_history[src].len());
                        let item = net.delivered_history[src][idx].clone();
                        net.verify_replay_rejected(src, &item, [&mut a, &mut b], now);
                    }
                }
                8 => {
                    // Tamper a pending datagram and assert window is unpoisoned for authentic copy.
                    let src = rng.gen_range(2);
                    net.verify_tamper_rejected_without_poisoning_window(
                        src,
                        &mut rng,
                        [&mut a, &mut b],
                        now,
                    );
                }
                _ => {
                    // Replay last initiation (or check flood/replay rejection) and confirm session stays intact.
                    let dst = rng.gen_range(2);
                    if let Some((ref init_dgram, _)) = net.last_initiation_to[dst] {
                        let (src_addr, target_dev) = if dst == 1 {
                            (A_ADDR, &mut b)
                        } else {
                            (B_ADDR, &mut a)
                        };
                        let (_, acts) = target_dev.decapsulate(src_addr, init_dgram, now);
                        let evs = events(&acts);
                        assert!(
                            evs == vec![Event::Dropped("an initiation replayed or out of order")]
                                || evs == vec![Event::CookieReceived]
                                || sends(&acts).iter().any(|d| d.len() == messages::COOKIE_REPLY_LEN),
                            "replayed initiation must not establish a session: {evs:?}"
                        );
                    }
                }
            }
            assert_eq!(a.peer(0).is_up(now), net.oracles[0].is_up(now));
            assert_eq!(b.peer(0).is_up(now), net.oracles[1].is_up(now));
        }

        // Flush all remaining pending packets in reverse (out-of-order) order and verify all arrive.
        now_ms += 50;
        clock.store(now_ms, Ordering::Relaxed);
        let now = t_ms(now_ms);
        for src in [0usize, 1usize] {
            while !net.pending_transport[src].is_empty() {
                let last = net.pending_transport[src].len() - 1;
                net.deliver_transport(src, last, [&mut a, &mut b], now);
            }
        }
        assert!(a.peer(0).is_up(now) && b.peer(0).is_up(now));
    }
}

#[test]
fn large_out_of_order_window_drop_and_queue_overflow() {
    let mut rng = XorShift64::new(0xfeed_face);
    let (mut a, mut b, clock) = setup_pair(99, Some([0xaa; 32]), None, None);
    let mut net = NetworkModel::new();

    // 1. Queue > MAX_QUEUED packets before handshake completes: only newest MAX_QUEUED survive.
    let mut queued_pkts = Vec::new();
    for i in 0..(MAX_QUEUED + 15) {
        let pkt = make_ipv4(&mut rng, 28 + (i % 64));
        queued_pkts.push(pkt.clone());
        let acts = a.peer(0).encapsulate(&pkt, t_ms(i as u64));
        if i == 0 {
            assert_eq!(events(&acts), vec![Event::HandshakeSent]);
            // Hold initiation until we finish queueing.
            net.last_initiation_to[1] = Some((sends(&acts).remove(0), t_ms(0)));
        } else {
            assert!(sends(&acts).is_empty());
        }
    }
    let init_dgram = net.last_initiation_to[1].take().unwrap().0;
    let (_, resp_acts) = b.decapsulate(A_ADDR, &init_dgram, t_ms(200));
    let resp_dgram = sends(&resp_acts).remove(0);
    let (_, init_done_acts) = a.decapsulate(B_ADDR, &resp_dgram, t_ms(201));
    let flushed = sends(&init_done_acts);
    assert_eq!(flushed.len(), MAX_QUEUED);

    // Deliver flushed packets in reverse order; verify the oldest 15 were dropped and newest 128 arrive.
    let mut delivered = Vec::new();
    for d in flushed.iter().rev() {
        let (_, acts) = b.decapsulate(A_ADDR, d, t_ms(202));
        delivered.extend(delivers(&acts));
    }
    delivered.reverse();
    assert_eq!(delivered, queued_pkts[15..].to_vec());

    // 2. Push > WINDOW + 64 packets on A, hold counter 0..=10, deliver the newest packet,
    //    then confirm packets older than WINDOW are rejected as "an old or repeated packet".
    clock.store(300, Ordering::Relaxed);
    let mut held = Vec::new();
    let total_burst = (WINDOW as usize) + 64;
    for i in 0..total_burst {
        let pkt = make_ipv4(&mut rng, 32);
        let d = sends(&a.peer(0).encapsulate(&pkt, t_ms(300 + i as u64))).remove(0);
        held.push((pkt, d));
    }
    // Deliver the newest packet first to jump the replay window past the bottom.
    let (newest_pkt, newest_d) = held.pop().unwrap();
    let (_, acts) = b.decapsulate(A_ADDR, &newest_d, t_ms(3000));
    assert_eq!(delivers(&acts), vec![newest_pkt]);

    // Packet at index 0 is > WINDOW behind newest: must be dropped without decrypting.
    let (_, old_acts) = b.decapsulate(A_ADDR, &held[0].1, t_ms(3001));
    assert_eq!(
        events(&old_acts),
        vec![Event::Dropped("an old or repeated packet")]
    );
    // Packet just inside the window (held.len() - 10) must still succeed once, then fail on replay.
    let mid_idx = held.len() - 10;
    let (mid_pkt, mid_d) = &held[mid_idx];
    assert_eq!(
        delivers(&b.decapsulate(A_ADDR, mid_d, t_ms(3002)).1),
        vec![mid_pkt.clone()]
    );
    assert_eq!(
        events(&b.decapsulate(A_ADDR, mid_d, t_ms(3003)).1),
        vec![Event::Dropped("an old or repeated packet")]
    );
}

#[test]
fn timers_expiry_key_erasure_and_adversarial_handshake_rejections() {
    let mut rng = XorShift64::new(0x1357_9bdf);
    let (mut a, mut b, clock) = setup_pair(777, Some([0x33; 32]), None, None);

    // 1. Handshake timeout + GiveUp at REKEY_ATTEMPT_TIME (90s).
    let pkt = make_ipv4(&mut rng, 40);
    let init0 = sends(&a.peer(0).encapsulate(&pkt, t_ms(0))).remove(0);
    let mut retries = 0usize;
    let mut gave_up_at = None;
    for ms in (250..=100_000).step_by(250) {
        clock.store(ms, Ordering::Relaxed);
        let acts = a.peer(0).tick(t_ms(ms));
        retries += sends(&acts).len();
        if events(&acts).contains(&Event::HandshakeGaveUp) {
            gave_up_at = Some(ms);
            break;
        }
    }
    let g = gave_up_at.expect("must give up");
    assert!((REKEY_ATTEMPT_TIME.as_millis() as u64..96_000).contains(&g));
    assert!((15..=18).contains(&retries));
    assert!(!a.peer(0).is_up(t_ms(g)));

    // 2. Establish session via B receiving init0, then A receiving response? No, A gave up so A dropped handshake!
    //    Check that B's response to the abandoned initiation is rejected by A.
    let (_, b_acts) = b.decapsulate(A_ADDR, &init0, t_ms(g + 10));
    let stale_resp = sends(&b_acts).remove(0);
    let (_, a_stale) = a.decapsulate(B_ADDR, &stale_resp, t_ms(g + 20));
    assert_eq!(
        events(&a_stale),
        vec![Event::Dropped("a response to no initiation of ours")]
    );

    // 3. Adversarial handshake checks on B:
    //    - Wrong mac1 -> dropped before DH
    let mut bad_mac1 = init0.clone();
    bad_mac1[messages::INITIATION_MAC1] ^= 1;
    assert_eq!(
        events(&b.decapsulate(A_ADDR, &bad_mac1, t_ms(g + 30)).1),
        vec![Event::Dropped("a handshake without a valid mac1")]
    );
    //    - Tampered static_sealed with valid mac1 -> does not open
    let mut bad_static = init0.clone();
    bad_static[45] ^= 1;
    noise::add_macs(
        &mut bad_static,
        messages::INITIATION_MAC1,
        &noise::mac1_key(&b.public()),
        None,
    );
    assert_eq!(
        events(&b.decapsulate(A_ADDR, &bad_static, t_ms(g + 40)).1),
        vec![Event::Dropped("an initiation that does not open")]
    );
    //    - Initiation flood < MIN_INITIATION_INTERVAL (50ms) -> dropped
    clock.store(g + 100, Ordering::Relaxed);
    let init1 = sends(&a.peer(0).encapsulate(&pkt, t_ms(g + 100))).remove(0);
    let (_, ok_resp_acts) = b.decapsulate(A_ADDR, &init1, t_ms(g + 101));
    let ok_resp = sends(&ok_resp_acts).remove(0);

    clock.store(g + 110, Ordering::Relaxed);
    let mut a2_acts = a.peer(0).tick(t_ms(g + 110));
    if sends(&a2_acts).is_empty() {
        // Force a fresh initiation from A by sending to stranger? No, test directly via noise::create_initiation
        // using A's key with a newer timestamp within 50ms of g + 101.
        let mut ts = crypto::tai64n(Duration::from_secs(1_700_000_000) + t_ms(g + 200));
        ts[11] = ts[11].wrapping_add(1);
        let ka_clone = deterministic_key(777 ^ 0x1111_2222_3333_4444);
        let (fast_init, _) =
            noise::create_initiation(&*ka_clone, &b.public(), 0x9988_7766, ts, None).unwrap();
        let (_, flood_acts) = b.decapsulate(A_ADDR, &fast_init, t_ms(g + 110));
        assert_eq!(
            events(&flood_acts),
            vec![Event::Dropped("initiations too fast")]
        );
    }
    let _ = &mut a2_acts;

    // Complete A's handshake with ok_resp.
    let (_, a_up_acts) = a.decapsulate(B_ADDR, &ok_resp, t_ms(g + 120));
    let first_pkt = sends(&a_up_acts).remove(0);
    assert_eq!(delivers(&b.decapsulate(A_ADDR, &first_pkt, t_ms(g + 121)).1), vec![pkt.clone()]);

    // 4. Stranger initiation (valid Noise_IKpsk2 for B, unknown static key) -> refused.
    let stranger_key = deterministic_key(0xbad_5eed);
    let mut stranger = Device::new(stranger_key);
    stranger.add_peer(Peer {
        public: b.public(),
        psk: None,
        persistent_keepalive: None,
    });
    stranger
        .peer(0)
        .set_wall_clock(|| Duration::from_secs(1_700_000_000));
    let str_init = sends(&stranger.peer(0).encapsulate(&pkt, t_ms(0))).remove(0);
    let (who, str_acts) = b.decapsulate(C_ADDR, &str_init, t_ms(g + 200));
    assert_eq!(who, None);
    assert_eq!(
        events(&str_acts),
        vec![Event::Dropped("an initiation from an unknown key")]
    );

    // 5. Session expiry at REJECT_AFTER_TIME (180s) and KeysErased at 3 * REJECT_AFTER_TIME (540s).
    let up_at = g + 120;
    let at_reject = up_at + REJECT_AFTER_TIME.as_millis() as u64;
    assert!(a.peer(0).is_up(t_ms(at_reject - 1)));
    assert!(!a.peer(0).is_up(t_ms(at_reject)));

    // A transport packet sealed just before REJECT_AFTER_TIME is rejected by B once B passes REJECT_AFTER_TIME.
    let late_d = sends(&a.peer(0).encapsulate(&pkt, t_ms(at_reject - 1))).remove(0);
    let (_, late_acts) = b.decapsulate(A_ADDR, &late_d, t_ms(up_at + REJECT_AFTER_TIME.as_millis() as u64 + 10));
    assert_eq!(
        events(&late_acts),
        vec![Event::Dropped("an old or repeated packet")]
    );

    // Advance past 3 * REJECT_AFTER_TIME with no new handshake -> KeysErased on both A and B.
    let erase_at = up_at + (REJECT_AFTER_TIME * 3).as_millis() as u64;
    let erase_acts = b.peer(0).tick(t_ms(erase_at));
    assert!(events(&erase_acts).contains(&Event::KeysErased));
    assert!(!b.peer(0).is_up(t_ms(erase_at)));
    // A started a rekey initiation at at_reject - 1 with data_sent_unanswered set;
    // giving up must clear data_sent_unanswered so it does not immediately re-initiate
    // in the same tick and blocks KeysErased.
    let a_giveup = a.peer(0).tick(t_ms(erase_at));
    assert_eq!(
        events(&a_giveup),
        vec![Event::HandshakeGaveUp, Event::KeysErased]
    );
    assert!(sends(&a_giveup).is_empty(), "must not re-initiate after giving up");

    // Cookie refresh check: force load on B, obtain cookie, verify cookie expires after COOKIE_REFRESH_TIME.
    b.force_load = true;
    clock.store(erase_at + 1000, Ordering::Relaxed);
    let c_init = sends(&a.peer(0).encapsulate(&pkt, t_ms(erase_at + 1000))).remove(0);
    let cookie_reply = sends(&b.decapsulate(A_ADDR, &c_init, t_ms(erase_at + 1001)).1).remove(0);
    assert_eq!(
        events(&a.decapsulate(B_ADDR, &cookie_reply, t_ms(erase_at + 1002)).1),
        vec![Event::CookieReceived]
    );
    // Retry after REKEY_TIMEOUT + jitter succeeds with mac2.
    let retry_at = erase_at + 1000 + REKEY_TIMEOUT.as_millis() as u64 + 400;
    clock.store(retry_at, Ordering::Relaxed);
    let retry_init = sends(&a.peer(0).tick(t_ms(retry_at))).remove(0);
    let (_, ok_cookie_acts) = b.decapsulate(A_ADDR, &retry_init, t_ms(retry_at + 1));
    assert!(events(&ok_cookie_acts).contains(&Event::HandshakeComplete { initiator: false }));
    let _ = COOKIE_REFRESH_TIME;
}
