#![no_main]
#![forbid(unsafe_code)]

use atrium_gpu_native_proto::{
    decode_header, AotArchive, CompiledShader, Request, SessionValidator, ShaderTarget,
    ValidatorConfig, FRAME_HEADER_BYTES,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    match data[0] & 3 {
        0 | 1 => {
            // Multi-message stateful AGNP wire stream: decode header, decode payload,
            // and feed through SessionValidator until EOF or fail-closed poison.
            let target = if (data[0] & 1) == 0 {
                ShaderTarget::Gfx1036
            } else {
                ShaderTarget::Gfx12
            };
            let mut validator = SessionValidator::new(ValidatorConfig {
                expected_target: Some(target),
                supports_show: true,
                supports_export_share: true,
                aot_catalog: Default::default(),
            });
            let mut rest = &data[1..];
            while rest.len() >= FRAME_HEADER_BYTES {
                let Ok(hdr) = decode_header(&rest[..FRAME_HEADER_BYTES]) else {
                    break;
                };
                rest = &rest[FRAME_HEADER_BYTES..];
                let len = hdr.len as usize;
                if rest.len() < len {
                    break;
                }
                let payload = &rest[..len];
                rest = &rest[len..];
                if !hdr.op.is_request() {
                    break;
                }
                let Ok(req) = Request::decode_payload(hdr.op, payload) else {
                    break;
                };
                if validator.validate(&req).is_err() {
                    assert!(validator.is_poisoned());
                    break;
                }
            }
        }
        2 => {
            if let Ok(cs) = CompiledShader::decode_bytes(&data[1..]) {
                let _ = cs.validate(None);
            }
        }
        _ => {
            let _ = AotArchive::decode(&data[1..]);
        }
    }
});
