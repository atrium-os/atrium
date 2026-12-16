//! ESP probe and packet pump. The connected UDP socket is created before
//! Capsicum and can only reach the selected gateway's standard ESP port.

use super::*;
use crypta_gp::{esp, gateway};
use std::net::UdpSocket;

const PROBE_DATA: &[u8] = b"monitor\0\0pan ha ";
const INTERVAL: Duration = Duration::from_secs(10);
const DEAD: Duration = Duration::from_secs(30);

pub(super) struct Transport {
    send: esp::Send,
    recv: esp::Receive,
    src: Ipv4Addr,
    dst: Ipv4Addr,
    id: [u8; 2],
    probe: u16,
}

impl Transport {
    pub(super) fn start(
        socket: &UdpSocket,
        keys: gateway::EspConfig,
        src: Ipv4Addr,
        ctl: &mut Ctl,
    ) -> Result<Self, Stop> {
        let mut id = [0; 2];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut id)
            .map_err(|_| Stop::Again("GlobalProtect ESP probe entropy".into()))?;
        let mut transport = Self {
            send: esp::Send::new(keys.transmit),
            recv: esp::Receive::new(keys.receive),
            src,
            dst: keys.probe,
            id,
            probe: 0,
        };
        let mut input = [0; esp::MAX_WIRE + 1];
        for _ in 0..3 {
            transport
                .send_probe(socket)
                .map_err(|_| Stop::Again("GlobalProtect ESP probe send failed".into()))?;
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                ctl.fill(50)?;
                match socket.recv(&mut input) {
                    Ok(n) => {
                        if transport
                            .recv
                            .packet(&input[..n])
                            .is_ok_and(|p| transport.probe_reply(&p))
                        {
                            return Ok(transport);
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        Err(Stop::Again("GlobalProtect ESP probe timed out".into()))
    }

    fn send_probe(&mut self, socket: &UdpSocket) -> Result<(), ()> {
        self.probe = self.probe.wrapping_add(1);
        let mut packet = [0; 20 + 8 + PROBE_DATA.len()];
        let len = packet.len() as u16;
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&len.to_be_bytes());
        packet[8] = 64;
        packet[9] = 1;
        packet[12..16].copy_from_slice(&self.src.octets());
        packet[16..20].copy_from_slice(&self.dst.octets());
        packet[20] = 8;
        packet[24..26].copy_from_slice(&self.id);
        packet[26..28].copy_from_slice(&self.probe.to_be_bytes());
        packet[28..].copy_from_slice(PROBE_DATA);
        let ip_sum = checksum(&packet[..20]);
        let icmp_sum = checksum(&packet[20..]);
        packet[10..12].copy_from_slice(&ip_sum.to_be_bytes());
        packet[22..24].copy_from_slice(&icmp_sum.to_be_bytes());
        self.send_packet(socket, &packet)
    }

    fn probe_reply(&self, packet: &[u8]) -> bool {
        is_valid_probe_reply(packet, self.src.octets(), self.dst.octets(), self.id, self.probe)
    }

    fn send_packet(&mut self, socket: &UdpSocket, packet: &[u8]) -> Result<(), ()> {
        let wire = self.send.packet(packet).map_err(|_| ())?;
        let n = socket.send(&wire).map_err(|_| ())?;
        (n == wire.len()).then_some(()).ok_or(())
    }
}

fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut i = 0;
    while i + 1 < bytes.len() {
        sum += u32::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        i += 2;
    }
    if i < bytes.len() {
        sum += u32::from(u16::from_be_bytes([bytes[i], 0]));
    }
    ones_complement_fold(sum)
}

/// Validates and decodes an IPv4 header byte length (`IHL >= 5 => 20..=60`).
#[inline]
pub(super) const fn ipv4_header_len(first_byte: u8) -> Option<usize> {
    let ihl = (first_byte & 0x0f) as usize;
    if ihl < 5 {
        None
    } else {
        Some(ihl * 4)
    }
}

/// Folds carries of an IP/ICMP 32-bit accumulator into a 16-bit one's-complement checksum.
#[inline]
pub(super) const fn ones_complement_fold(mut sum: u32) -> u16 {
    // At most two folds reduce any u32 into 0..=0xffff.
    sum = (sum & 0xffff) + (sum >> 16);
    sum = (sum & 0xffff) + (sum >> 16);
    !(sum as u16)
}

/// Validates a GlobalProtect ESP monitor echo-reply packet without panicking on short or malformed headers.
pub(super) fn is_valid_probe_reply(
    packet: &[u8],
    expected_src: [u8; 4],
    expected_dst: [u8; 4],
    id: [u8; 2],
    seq: u16,
) -> bool {
    if packet.len() < 20 {
        return false;
    }
    let Some(header) = ipv4_header_len(packet[0]) else {
        return false;
    };
    if packet[9] != 1 || packet[12..16] != expected_dst || packet[16..20] != expected_src {
        return false;
    }
    let Some(icmp) = packet.get(header..) else {
        return false;
    };
    icmp.len() == 8 + PROBE_DATA.len()
        && icmp[..2] == [0, 0]
        && icmp[4..6] == id
        && icmp[6..8] == seq.to_be_bytes()
        && &icmp[8..] == PROBE_DATA
        && checksum(icmp) == 0
}

impl Engine {
    /// Err means the UDP path failed and the next opener should use TLS.
    pub(super) fn gp_pump_esp(
        &mut self,
        mut transport: Transport,
        config: &gateway::Config,
        mut refresh: super::gp::HipRefresh<'_>,
    ) -> Result<Stop, ()> {
        let socket = self.esp.as_ref().ok_or(())?.try_clone().map_err(|_| ())?;
        let mut in_buf = [0; esp::MAX_WIRE + 1];
        let mut out_buf = [0; 4 + crypta_gp::ssl::MAX_PACKET + 1];
        let started = Instant::now();
        let (mut last_rx, mut last_probe, mut last_stats) = (started, started, started);
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: self.ctl.s.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: socket.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.tun.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: all descriptors are live and owned by this engine.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 500) } < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(());
            }
            if fds[0].revents != 0 {
                if let Err(stop) = self.ctl.fill(0) {
                    return Ok(stop);
                }
            }
            if self
                .ctl
                .pending
                .drain(..)
                .any(|m| matches!(m, ToEngine::Rebind))
            {
                return Ok(Stop::Again("the network changed".into()));
            }
            if fds[1].revents != 0 {
                match socket.recv(&mut in_buf) {
                    Ok(n) => match transport.recv.packet(&in_buf[..n]) {
                        Ok(ip) => {
                            last_rx = Instant::now();
                            if !transport.probe_reply(&ip)
                                && ip.len() <= usize::from(config.push.mtu)
                            {
                                let mut frame = Vec::with_capacity(4 + ip.len());
                                frame.extend_from_slice(&AF_INET_HDR);
                                frame.extend_from_slice(&ip);
                                match self.tun.write(&frame) {
                                    Ok(n) if n == frame.len() => self.rx += ip.len() as u64,
                                    _ => self.dropped += 1,
                                }
                            }
                        }
                        Err(_) => self.dropped += 1,
                    },
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return Err(()),
                }
            }
            if fds[2].revents != 0 {
                match self.tun.read(&mut out_buf) {
                    Ok(0) => return Ok(Stop::Told),
                    Ok(n)
                        if n >= 24
                            && n <= 4 + usize::from(config.push.mtu)
                            && out_buf[..4] == AF_INET_HDR
                            && out_buf[16..20] == transport.src.octets() =>
                    {
                        transport.send_packet(&socket, &out_buf[4..n])?;
                        self.tx += (n - 4) as u64;
                    }
                    Ok(_) => self.dropped += 1,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Ok(Stop::Refused(format!("reading the tunnel: {e}"))),
                }
            }
            match refresh.tick(self, config.push.addr) {
                Ok(elapsed) => last_rx += elapsed,
                Err(stop) => return Ok(stop),
            }
            let now = Instant::now();
            if now.duration_since(started) >= config.renew_after {
                return Ok(Stop::Again("renewing the GlobalProtect tunnel".into()));
            }
            if now.duration_since(last_rx) >= DEAD {
                return Err(());
            }
            if now.duration_since(last_probe) >= INTERVAL {
                transport.send_probe(&socket)?;
                last_probe = now;
            }
            if now.duration_since(last_stats) >= STATS_EVERY {
                self.ctl.send(&FromEngine::Stats {
                    rx: self.rx,
                    tx: self.tx,
                    dropped: self.dropped,
                });
                last_stats = now;
            }
        }
    }
}

#[cfg(test)]
mod w22_tests {
    use super::*;

    #[test]
    fn short_and_malformed_probe_replies_fail_closed() {
        assert_eq!(ipv4_header_len(0x40), None);
        assert_eq!(ipv4_header_len(0x44), None);
        assert_eq!(ipv4_header_len(0x45), Some(20));
        assert_eq!(ipv4_header_len(0x4f), Some(60));
        assert_eq!(ones_complement_fold(0), 0xffff);
        assert_eq!(ones_complement_fold(0xffff_ffff), 0);

        let src = [10, 0, 0, 2];
        let dst = [10, 0, 0, 1];
        let id = [0x12, 0x34];
        let seq = 7u16;
        assert!(!is_valid_probe_reply(&[], src, dst, id, seq));
        assert!(!is_valid_probe_reply(&[0x45; 19], src, dst, id, seq));
        let mut bad_ihl = [0u8; 44];
        bad_ihl[0] = 0x41;
        assert!(!is_valid_probe_reply(&bad_ihl, src, dst, id, seq));

        let mut pkt = [0u8; 20 + 8 + PROBE_DATA.len()];
        pkt[0] = 0x45;
        pkt[9] = 1;
        pkt[12..16].copy_from_slice(&dst);
        pkt[16..20].copy_from_slice(&src);
        pkt[24..26].copy_from_slice(&id);
        pkt[26..28].copy_from_slice(&seq.to_be_bytes());
        pkt[28..].copy_from_slice(PROBE_DATA);
        let c = checksum(&pkt[20..]);
        pkt[22..24].copy_from_slice(&c.to_be_bytes());
        assert!(is_valid_probe_reply(&pkt, src, dst, id, seq));
        pkt[28] ^= 1;
        assert!(!is_valid_probe_reply(&pkt, src, dst, id, seq));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_ipv4_header_len() {
        let b: u8 = kani::any();
        match ipv4_header_len(b) {
            None => { assert!((b & 0x0f) < 5); }
            Some(len) => {
                assert!(len >= 20 && len <= 60);
                assert_eq!(len % 4, 0);
            }
        }
    }

    #[kani::proof]
    fn verify_ones_complement_fold() {
        let s: u32 = kani::any();
        let c = ones_complement_fold(s);
        if s == 0 {
            assert_eq!(c, 0xffff);
        }
    }

    #[kani::proof]
    #[kani::unwind(48)]
    fn verify_probe_reply_short_and_bad_ihl_no_panic() {
        let pkt: [u8; 44] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 44);
        let src: [u8; 4] = kani::any();
        let dst: [u8; 4] = kani::any();
        let id: [u8; 2] = kani::any();
        let seq: u16 = kani::any();
        let ok = is_valid_probe_reply(&pkt[..len], src, dst, id, seq);
        if len < 20 || (pkt[0] & 0x0f) < 5 {
            assert!(!ok);
        }
    }
}
