//! Bounded AVRCP 1.6 target over AVCTP 1.4 single-packet signalling (PSM 0x0017).
//!
//! Only single-packet AVCTP commands targeting AVRCP (`0x110E`) are accepted;
//! fragmented, unsolicited-response, truncated, trailing-byte, or oversized
//! PDUs are rejected so a hostile peer cannot allocate unbounded memory or
//! inject forged media actions.
use pdl_runtime::Packet;
use std::io::{self, ErrorKind};

#[allow(warnings, clippy::all)]
mod pdl {
    include!(concat!(env!("OUT_DIR"), "/avrcp.rs"));
}

/// L2CAP PSM for AVCTP control signalling (AVRCP).
pub const AVCTP_PSM: u16 = 0x0017;
/// Bluetooth Service Class UUID / AVCTP Profile Identifier for AVRCP.
pub const AVRCP_PID: u16 = 0x110E;
/// Maximum AVCTP SDU accepted on basic-mode L2CAP.
pub const MAX_AVCTP_SDU: usize = crate::MAX_SDU;
/// Maximum AV/C command frame size per IEEE 1394 AV/C 4.0 / AVRCP 1.6.
const MAX_AVC_FRAME: usize = 512;

const MAX_BAD_PDUS: u8 = 8;
const MAX_POLL_PACKETS: usize = 8;

const CTYPE_CONTROL: u8 = 0x0;
const CTYPE_STATUS: u8 = 0x1;
const CTYPE_GENERAL_INQUIRY: u8 = 0x4;
const CTYPE_NOT_IMPLEMENTED: u8 = 0x8;
const CTYPE_ACCEPTED: u8 = 0x9;
const CTYPE_REJECTED: u8 = 0xA;
const CTYPE_STABLE: u8 = 0xC;

const SUBUNIT_PANEL: u8 = 0x09;
const SUBUNIT_UNIT: u8 = 0x1F;

const OP_UNIT_INFO: u8 = 0x30;
const OP_SUBUNIT_INFO: u8 = 0x31;
const OP_PASS_THROUGH: u8 = 0x7C;

const PT_PLAY: u8 = 0x44;
const PT_STOP: u8 = 0x45;
const PT_PAUSE: u8 = 0x46;
const PT_FORWARD: u8 = 0x4B;
const PT_BACKWARD: u8 = 0x4C;

/// Media-control actions produced by AVRCP pass-through button presses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

/// The AVCTP response PDU to return to the peer, plus an optional media action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub pdu: Vec<u8>,
    pub action: Option<Action>,
}

/// Non-blocking AVCTP control channel (L2CAP PSM 0x0017) owned by the host.
pub trait AvctpChannel {
    fn try_recv_avctp(&mut self, buf: &mut [u8; MAX_AVCTP_SDU]) -> io::Result<Option<usize>>;
    fn send_avctp(&mut self, packet: &[u8]) -> io::Result<()>;
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

fn encode_avctp(label: u8, ipid: u8, pid: [u8; 2], payload: Vec<u8>) -> io::Result<Vec<u8>> {
    let pkt = pdl::AvctpSingle {
        ipid,
        cr: 1,
        packet_type: 0,
        label,
        pid_msb: pid[0],
        pid_lsb: pid[1],
        payload,
    };
    let out = pkt.encode_to_vec().map_err(|_| invalid("AVCTP encode failed"))?;
    if out.len() > MAX_AVCTP_SDU {
        return Err(invalid("oversized AVCTP response"));
    }
    Ok(out)
}

fn encode_avc_response(
    label: u8,
    ctype: u8,
    subunit_type: u8,
    subunit_id: u8,
    opcode: u8,
    operands: Vec<u8>,
) -> io::Result<Vec<u8>> {
    let avc = pdl::AvcHeader {
        ctype,
        cts: 0,
        subunit_id,
        subunit_type,
        opcode,
        operands,
    };
    let body = avc.encode_to_vec().map_err(|_| invalid("AV/C encode failed"))?;
    encode_avctp(label, 0, AVRCP_PID.to_be_bytes(), body)
}

/// Sans-I/O AVRCP target state machine for pass-through playback controls.
#[derive(Debug, Default)]
pub struct Target {
    bad_pdus: u8,
}

impl Target {
    pub fn new() -> Self {
        Self::default()
    }

    fn note_bad(&mut self) -> io::Result<()> {
        self.bad_pdus = self.bad_pdus.saturating_add(1);
        if self.bad_pdus >= MAX_BAD_PDUS {
            return Err(invalid("too many invalid AVCTP/AVRCP commands"));
        }
        Ok(())
    }

    /// Parse and validate one incoming AVCTP/AVRCP command PDU.
    ///
    /// Press events (`state_flag == 0`) for supported pass-through operations
    /// emit `Some(Action)` and reply `ACCEPTED`; release events (`state_flag == 1`)
    /// reply `ACCEPTED` with `action: None` so each click fires once.
    pub fn handle(&mut self, pdu: &[u8]) -> io::Result<Response> {
        if pdu.is_empty() || pdu.len() > MAX_AVCTP_SDU {
            return Err(invalid("empty or oversized AVCTP PDU"));
        }
        let pkt = pdl::AvctpSingle::decode_full(pdu)
            .map_err(|_| invalid("malformed AVCTP header"))?;
        if pkt.packet_type != 0 {
            return Err(invalid("fragmented AVCTP packet unsupported"));
        }
        if pkt.cr != 0 {
            return Err(invalid("unexpected AVCTP response"));
        }
        if pkt.ipid != 0 {
            return Err(invalid("invalid IPID in AVCTP command"));
        }
        let pid = u16::from_be_bytes([pkt.pid_msb, pkt.pid_lsb]);
        if pid != AVRCP_PID {
            self.note_bad()?;
            let resp = encode_avctp(pkt.label, 1, [pkt.pid_msb, pkt.pid_lsb], Vec::new())?;
            return Ok(Response {
                pdu: resp,
                action: None,
            });
        }

        if pkt.payload.len() > MAX_AVC_FRAME {
            return Err(invalid("oversized AV/C frame"));
        }
        let avc = pdl::AvcHeader::decode_full(&pkt.payload)
            .map_err(|_| invalid("truncated AV/C frame"))?;
        if avc.cts != 0 || avc.ctype > CTYPE_GENERAL_INQUIRY {
            return Err(invalid("invalid AV/C command type"));
        }

        match (avc.ctype, avc.subunit_type, avc.subunit_id, avc.opcode) {
            (CTYPE_CONTROL, SUBUNIT_PANEL, 0, OP_PASS_THROUGH) => {
                let pt = pdl::PassThrough::decode_full(&avc.operands)
                    .map_err(|_| invalid("malformed AVRCP pass-through operands"))?;
                let mapped = match pt.operation_id {
                    PT_PLAY => Some(Action::Play),
                    PT_PAUSE => Some(Action::Pause),
                    PT_STOP => Some(Action::Stop),
                    PT_FORWARD => Some(Action::Next),
                    PT_BACKWARD => Some(Action::Previous),
                    _ => None,
                };
                match mapped {
                    Some(_) if !pt.data.is_empty() => {
                        self.note_bad()?;
                        let resp = encode_avc_response(
                            pkt.label,
                            CTYPE_REJECTED,
                            avc.subunit_type,
                            avc.subunit_id,
                            avc.opcode,
                            avc.operands,
                        )?;
                        Ok(Response {
                            pdu: resp,
                            action: None,
                        })
                    }
                    Some(act) => {
                        let resp = encode_avc_response(
                            pkt.label,
                            CTYPE_ACCEPTED,
                            avc.subunit_type,
                            avc.subunit_id,
                            avc.opcode,
                            avc.operands,
                        )?;
                        // Emit once on press (state_flag == 0); acknowledge release without duplicating.
                        let action = if pt.state_flag == 0 { Some(act) } else { None };
                        Ok(Response { pdu: resp, action })
                    }
                    None => {
                        let resp = encode_avc_response(
                            pkt.label,
                            CTYPE_NOT_IMPLEMENTED,
                            avc.subunit_type,
                            avc.subunit_id,
                            avc.opcode,
                            avc.operands,
                        )?;
                        Ok(Response {
                            pdu: resp,
                            action: None,
                        })
                    }
                }
            }
            (CTYPE_STATUS, SUBUNIT_UNIT, 7, OP_UNIT_INFO) if avc.operands.len() == 5 => {
                let resp = encode_avc_response(
                    pkt.label,
                    CTYPE_STABLE,
                    SUBUNIT_UNIT,
                    7,
                    OP_UNIT_INFO,
                    vec![0x07, SUBUNIT_PANEL << 3, 0x00, 0x19, 0x58],
                )?;
                Ok(Response {
                    pdu: resp,
                    action: None,
                })
            }
            (CTYPE_STATUS, SUBUNIT_UNIT, 7, OP_SUBUNIT_INFO) => {
                let &[first, _, _, _, _] = avc.operands.as_slice() else {
                    let resp = encode_avc_response(
                        pkt.label,
                        CTYPE_NOT_IMPLEMENTED,
                        avc.subunit_type,
                        avc.subunit_id,
                        avc.opcode,
                        avc.operands,
                    )?;
                    return Ok(Response {
                        pdu: resp,
                        action: None,
                    });
                };
                let page = first & 0x70;
                let entry = if page == 0 { SUBUNIT_PANEL << 3 } else { 0xFF };
                let resp = encode_avc_response(
                    pkt.label,
                    CTYPE_STABLE,
                    SUBUNIT_UNIT,
                    7,
                    OP_SUBUNIT_INFO,
                    vec![page | 0x07, entry, 0xFF, 0xFF, 0xFF],
                )?;
                Ok(Response {
                    pdu: resp,
                    action: None,
                })
            }
            _ => {
                let resp = encode_avc_response(
                    pkt.label,
                    CTYPE_NOT_IMPLEMENTED,
                    avc.subunit_type,
                    avc.subunit_id,
                    avc.opcode,
                    avc.operands,
                )?;
                Ok(Response {
                    pdu: resp,
                    action: None,
                })
            }
        }
    }

    /// Drain up to `MAX_POLL_PACKETS` pending AVCTP commands, reply to each,
    /// and return any emitted media actions in arrival order.
    pub fn poll(&mut self, channel: &mut impl AvctpChannel) -> io::Result<Vec<Action>> {
        let mut actions = Vec::new();
        let mut buf = [0u8; MAX_AVCTP_SDU];
        for _ in 0..MAX_POLL_PACKETS {
            let Some(len) = channel.try_recv_avctp(&mut buf)? else {
                break;
            };
            let bytes = buf
                .get(..len)
                .ok_or_else(|| invalid("oversized AVCTP SDU"))?;
            let response = self.handle(bytes)?;
            channel.send_avctp(&response.pdu)?;
            if let Some(action) = response.action {
                actions.push(action);
            }
        }
        Ok(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass_through(label: u8, op_id: u8, released: bool, data: &[u8]) -> Vec<u8> {
        let mut pdu = vec![
            label << 4,
            0x11,
            0x0E,
            CTYPE_CONTROL,
            SUBUNIT_PANEL << 3,
            OP_PASS_THROUGH,
            op_id | if released { 0x80 } else { 0x00 },
            data.len() as u8,
        ];
        pdu.extend_from_slice(data);
        pdu
    }

    #[test]
    fn play_pause_and_transport_keys_fire_on_press_only() {
        let mut target = Target::new();
        for (i, (op, expected)) in [
            (PT_PLAY, Action::Play),
            (PT_PAUSE, Action::Pause),
            (PT_STOP, Action::Stop),
            (PT_FORWARD, Action::Next),
            (PT_BACKWARD, Action::Previous),
        ]
        .into_iter()
        .enumerate()
        {
            let label = (i as u8) & 0x0F;
            let press = pass_through(label, op, false, &[]);
            let r = target.handle(&press).unwrap();
            assert_eq!(r.action, Some(expected));
            assert_eq!(
                r.pdu,
                vec![(label << 4) | 2, 0x11, 0x0E, CTYPE_ACCEPTED, 0x48, 0x7C, op, 0]
            );

            let rel_label = (label + 1) & 0x0F;
            let release = pass_through(rel_label, op, true, &[]);
            let r = target.handle(&release).unwrap();
            assert_eq!(r.action, None);
            assert_eq!(
                r.pdu,
                vec![
                    (rel_label << 4) | 2,
                    0x11,
                    0x0E,
                    CTYPE_ACCEPTED,
                    0x48,
                    0x7C,
                    op | 0x80,
                    0
                ]
            );
        }
    }

    #[test]
    fn unsupported_operations_and_wrong_pid_and_unit_info_respond_per_spec() {
        let mut target = Target::new();

        // Unsupported pass-through op (Volume Up = 0x41) -> NOT IMPLEMENTED.
        let vol_up = pass_through(3, 0x41, false, &[]);
        let r = target.handle(&vol_up).unwrap();
        assert_eq!(r.action, None);
        assert_eq!(r.pdu, vec![0x32, 0x11, 0x0E, CTYPE_NOT_IMPLEMENTED, 0x48, 0x7C, 0x41, 0]);

        // Non-zero operation_data_length on PLAY -> REJECTED.
        let bad_play = pass_through(4, PT_PLAY, false, &[0x01]);
        let r = target.handle(&bad_play).unwrap();
        assert_eq!(r.action, None);
        assert_eq!(r.pdu, vec![0x42, 0x11, 0x0E, CTYPE_REJECTED, 0x48, 0x7C, PT_PLAY, 1, 1]);

        // Wrong AVCTP PID -> IPID = 1, empty payload.
        let wrong_pid = vec![0x50, 0x11, 0x0A, 0x00, 0x48, 0x7C, PT_PLAY, 0x00];
        let r = target.handle(&wrong_pid).unwrap();
        assert_eq!(r.action, None);
        assert_eq!(r.pdu, vec![0x53, 0x11, 0x0A]);

        // UNIT INFO -> STABLE with PANEL subunit + BT SIG company ID.
        let unit_info = vec![0x60, 0x11, 0x0E, CTYPE_STATUS, 0xFF, OP_UNIT_INFO, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let r = target.handle(&unit_info).unwrap();
        assert_eq!(r.action, None);
        assert_eq!(
            r.pdu,
            vec![0x62, 0x11, 0x0E, CTYPE_STABLE, 0xFF, OP_UNIT_INFO, 0x07, 0x48, 0x00, 0x19, 0x58]
        );

        // SUBUNIT INFO page 0 -> STABLE advertising PANEL subunit.
        let subunit_info = vec![0x70, 0x11, 0x0E, CTYPE_STATUS, 0xFF, OP_SUBUNIT_INFO, 0x07, 0xFF, 0xFF, 0xFF, 0xFF];
        let r = target.handle(&subunit_info).unwrap();
        assert_eq!(r.action, None);
        assert_eq!(
            r.pdu,
            vec![0x72, 0x11, 0x0E, CTYPE_STABLE, 0xFF, OP_SUBUNIT_INFO, 0x07, 0x48, 0xFF, 0xFF, 0xFF]
        );
    }

    #[test]
    fn rejects_malformed_fragmented_oversized_and_flooded_pdus() {
        for bad in [
            vec![],                                                          // empty
            vec![0x00; MAX_AVCTP_SDU + 1],                                   // oversized
            vec![0x00, 0x11],                                                // truncated AVCTP
            vec![0x04, 0x11, 0x0E, 0x00, 0x48, 0x7C, PT_PLAY, 0x00],        // fragmented (packet_type=1)
            vec![0x02, 0x11, 0x0E, 0x00, 0x48, 0x7C, PT_PLAY, 0x00],        // C/R=1 (response)
            vec![0x01, 0x11, 0x0E, 0x00, 0x48, 0x7C, PT_PLAY, 0x00],        // IPID=1 on command
            vec![0x00, 0x11, 0x0E, 0x00, 0x48],                              // truncated AV/C
            vec![0x00, 0x11, 0x0E, 0x10, 0x48, 0x7C, PT_PLAY, 0x00],        // non-zero cts
            vec![0x00, 0x11, 0x0E, 0x09, 0x48, 0x7C, PT_PLAY, 0x00],        // response ctype in command
            vec![0x00, 0x11, 0x0E, 0x00, 0x48, 0x7C, PT_PLAY],              // truncated pass-through
            vec![0x00, 0x11, 0x0E, 0x00, 0x48, 0x7C, PT_PLAY, 0x00, 0x99],  // trailing byte
            vec![0x00, 0x11, 0x0E, 0x00, 0x48, 0x7C, PT_PLAY, 0x02, 0x01],  // declared len > actual
        ] {
            let mut target = Target::new();
            assert!(target.handle(&bad).is_err(), "accepted malformed PDU: {bad:02x?}");
        }

        // Repeated bad PDUs hit the bound and disconnect the peer.
        let mut target = Target::new();
        let bad_play = pass_through(1, PT_PLAY, false, &[0xFF]);
        for _ in 0..MAX_BAD_PDUS - 1 {
            assert!(target.handle(&bad_play).is_ok());
        }
        assert!(target.handle(&bad_play).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    struct OneShotAvctp {
        pdu: [u8; 12],
        len: usize,
        delivered: bool,
    }

    impl AvctpChannel for OneShotAvctp {
        fn try_recv_avctp(&mut self, buf: &mut [u8; MAX_AVCTP_SDU]) -> io::Result<Option<usize>> {
            if self.delivered {
                return Ok(None);
            }
            self.delivered = true;
            if self.len <= buf.len() {
                buf[..self.len].copy_from_slice(&self.pdu[..self.len]);
            }
            Ok(Some(self.len))
        }
        fn send_avctp(&mut self, packet: &[u8]) -> io::Result<()> {
            assert!(packet.len() <= MAX_AVCTP_SDU);
            Ok(())
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_avrcp_decode_arbitrary_bytes_no_panic() {
        let buf: [u8; 4] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];

        if let Ok(pkt) = pdl::AvctpSingle::decode_full(slice) {
            assert!(len >= 3);
            assert_eq!(pkt.payload.len(), len - 3);
        }
        let _ = pdl::AvcHeader::decode_full(slice);
        let _ = pdl::PassThrough::decode_full(slice);
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn prove_avrcp_passthrough_press_release_invariants() {
        let mut target = Target::new();
        let label: u8 = kani::any::<u8>() & 0x0F;
        let op_byte: u8 = kani::any();
        let buf = [
            label << 4,
            0x11,
            0x0E,
            CTYPE_CONTROL,
            SUBUNIT_PANEL << 3,
            OP_PASS_THROUGH,
            op_byte,
            0,
        ];

        let resp = target.handle(&buf).expect("valid pass-through PDU must be answered");
        assert!(resp.pdu.len() <= MAX_AVCTP_SDU);
        if op_byte & 0x80 != 0 {
            assert_eq!(resp.action, None);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_avrcp_handle_unit_and_subunit_info_bounds() {
        let mut target = Target::new();
        let label: u8 = kani::any::<u8>() & 0x0F;
        let first_op: u8 = kani::any();
        let buf = [
            label << 4,
            0x11,
            0x0E,
            CTYPE_STATUS,
            (SUBUNIT_UNIT << 3) | 7,
            OP_SUBUNIT_INFO,
            first_op,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
        ];
        let resp = target.handle(&buf).expect("valid SUBUNIT INFO must succeed");
        assert!(resp.pdu.len() <= MAX_AVCTP_SDU);
        assert_eq!(resp.action, None);
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_avrcp_bad_pdu_flood_and_poll_bounds() {
        let bad_count: u8 = kani::any();
        kani::assume(bad_count < MAX_BAD_PDUS);
        let mut target = Target { bad_pdus: bad_count };

        assert!(target.handle(&[]).is_err());
        let oversized = [0u8; MAX_AVCTP_SDU + 1];
        assert!(target.handle(&oversized).is_err());

        let wrong_pid = [0x10, 0x11, 0x0A, 0x00];
        let res = target.handle(&wrong_pid);
        if bad_count + 1 >= MAX_BAD_PDUS {
            assert!(res.is_err());
        } else {
            assert!(res.is_ok());
            assert_eq!(target.bad_pdus, bad_count + 1);
        }

        // Poll rejects out-of-bounds SDU lengths returned by channel without panicking.
        let mut ch = OneShotAvctp {
            pdu: [0; 12],
            len: MAX_AVCTP_SDU + 1,
            delivered: false,
        };
        assert!(target.poll(&mut ch).is_err());
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_avrcp_non_empty_passthrough_rejected() {
        let mut target = Target::new();
        let non_empty_play = [
            0x20,
            0x11,
            0x0E,
            CTYPE_CONTROL,
            SUBUNIT_PANEL << 3,
            OP_PASS_THROUGH,
            PT_PLAY,
            1,
            kani::any(),
        ];
        let resp = target
            .handle(&non_empty_play)
            .expect("first non-empty pass-through returns REJECTED");
        assert_eq!(resp.action, None);
        assert!(resp.pdu.len() <= MAX_AVCTP_SDU);
        assert_eq!(target.bad_pdus, 1);
    }
}
