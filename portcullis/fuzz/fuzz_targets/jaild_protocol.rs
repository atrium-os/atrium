//! Fuzz `jaild::protocol` framing / Request decoding and `jaild::validator::validate_create`.
//! Asserts bounded frame reads, no panics, and key policy invariants on accepted CreateJail requests.
#![no_main]

use std::sync::LazyLock;

use jaild::protocol::{read_frame, Request, MAX_FRAME_BYTES};
use jaild::validator::validate_create;
use jaild_policy::{Policy, SCHEMA_VERSION};
use libfuzzer_sys::fuzz_target;

static POLICY: LazyLock<Policy> = LazyLock::new(|| {
    let raw = include_str!("../../../etc/jaild.policy.toml");
    let mut policy: Policy = toml::from_str(raw).expect("parse shipped jaild.policy.toml");
    policy.sysfil.class_modes = policy.sysfil_class_modes.clone();
    assert_eq!(policy.schema_version, SCHEMA_VERSION);
    if let Some(bj) = &policy.build_jails {
        bj.validate_policy(&policy).expect("valid shipped build_jails policy");
    }
    policy
});

fn check_request(req: Request, policy: &Policy) {
    if let Request::CreateJail(create_req) = req {
        if validate_create(&create_req, policy).is_ok() {
            // Synthetic hostid 0 and all-zero hostuuid must never pass validation.
            assert_ne!(create_req.hostid, Some(0), "hostid 0 must be rejected");
            if let Some(u) = &create_req.hostuuid {
                assert_ne!(
                    u, "00000000-0000-0000-0000-000000000000",
                    "all-zero hostuuid must be rejected"
                );
            }
            assert!(!create_req.name.is_empty(), "jail name must not be empty");
            assert!(
                !create_req.name.contains("..") && !create_req.name.contains('/') && !create_req.name.bytes().any(|b| b == 0),
                "invalid jail name accepted: {:?}",
                create_req.name
            );
            assert!(
                !create_req.path.is_empty() && !create_req.path.bytes().any(|b| b == 0),
                "invalid jail root path accepted: {:?}",
                create_req.path
            );
            if let Some(exec) = &create_req.exec {
                assert!(
                    !exec.path.bytes().any(|b| b == 0),
                    "exec.path contains NUL: {:?}",
                    exec.path
                );
                if let Some(cwd) = &exec.cwd {
                    assert!(
                        cwd.starts_with('/')
                            && cwd.len() <= 1024
                            && !cwd.split('/').any(|c| c == "..")
                            && !cwd.bytes().any(|b| b == 0),
                        "unsafe exec.cwd accepted: {cwd:?}"
                    );
                }
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let policy = &*POLICY;

    // 1. Exercise the length-prefixed wire frame parser.
    let frame_res = read_frame(data);
    if data.len() >= 4 {
        let len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        if len > MAX_FRAME_BYTES {
            assert!(frame_res.is_err(), "oversized frame {len} must be rejected");
        }
    }
    if let Ok(Some(frame)) = frame_res {
        assert!(frame.len() <= MAX_FRAME_BYTES as usize);
        if let Ok(req) = serde_json::from_slice::<Request>(&frame) {
            check_request(req, policy);
        }
    }

    // 2. Also exercise direct JSON decoding of Request without the 4-byte framing prefix.
    if data.len() <= MAX_FRAME_BYTES as usize {
        if let Ok(req) = serde_json::from_slice::<Request>(data) {
            check_request(req, policy);
        }
    }
});
