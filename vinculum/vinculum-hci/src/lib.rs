//! Vinculum's transport (docs/spec/bluetooth.md §5): the one process that
//! touches the controller. It frames H4 in both directions, drops anything
//! malformed, and passes the host's commands only if [`allow::allowed`]
//! says so, so that even a compromised host cannot send vendor commands that
//! write controller memory (§5.3).
#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod allow;
pub mod relay;
pub mod report;
pub mod rtl;
pub mod usb;

#[cfg(kani)]
mod verification {
    use crate::allow::{policy_precheck, DENY, OGF_VENDOR, VENDOR_ALLOWED};
    use crate::rtl::{parse_fw_type_pure, FwType};
    use crate::usb::{parse_select_bytes, pick_endpoints, Endpoint};

    #[kani::proof]
    fn prove_allow_policy_fail_closed() {
        let opcode: u16 = kani::any();
        let manufacturer: Option<u16> = kani::any();
        let decision = policy_precheck(opcode, manufacturer);
        let ogf = opcode >> 10;
        if DENY.contains(&opcode) {
            assert_eq!(decision, Some(false));
        }
        if ogf == OGF_VENDOR {
            match decision {
                Some(true) => {
                    let m = manufacturer.unwrap();
                    assert!(VENDOR_ALLOWED.contains(&(m, opcode)));
                }
                Some(false) => {}
                None => panic!("vendor OGF must never fall through to standard grammar"),
            }
        } else if !(0x01..=0x08).contains(&ogf) {
            assert_eq!(decision, Some(false));
        }
    }

    #[kani::proof]
    fn prove_usb_pick_endpoints_invariants() {
        let eps = [
            Endpoint {
                address: kani::any(),
                attributes: kani::any(),
                max_packet: kani::any(),
            },
            Endpoint {
                address: kani::any(),
                attributes: kani::any(),
                max_packet: kani::any(),
            },
            Endpoint {
                address: kani::any(),
                attributes: kani::any(),
                max_packet: kani::any(),
            },
        ];
        if let Some(sel) = pick_endpoints(&eps) {
            assert!(sel.events.packet_size() > 0 && sel.events.packet_size() <= 0x07FF);
            assert!(sel.acl_in.packet_size() > 0 && sel.acl_in.packet_size() <= 0x07FF);
            assert!(sel.acl_out.packet_size() > 0 && sel.acl_out.packet_size() <= 0x07FF);
            assert_eq!(sel.events.address & 0x80, 0x80);
            assert_eq!(sel.acl_in.address & 0x80, 0x80);
            assert_eq!(sel.acl_out.address & 0x80, 0);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_usb_parse_select_bytes_total() {
        let len: usize = kani::any();
        kani::assume(len <= 12);
        let buf: [u8; 12] = kani::any();
        let res = parse_select_bytes(&buf[..len]);
        if len != 0 && len != 9 {
            assert!(res.is_none());
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_rtl_fw_type_pure_total() {
        let len: usize = kani::any();
        kani::assume(len <= 32);
        let buf: [u8; 32] = kani::any();
        if let Ok((kind, lmp)) = parse_fw_type_pure(&buf[..len]) {
            match kind {
                FwType::V1 => {
                    assert!(len >= 14 + 8);
                }
                FwType::V2 => {
                    assert!(len >= 20 + 8);
                }
            }
            assert!(lmp != 0);
        }
    }
}
