//! M2.1 — the profile CSS: token.rs (tokenizer), values.rs (the 64 rows), selector.rs, sheet.rs, cascade.rs.
pub mod token;
pub mod values;
pub mod selector;
pub mod sheet;
pub mod cascade;

#[cfg(test)]
mod w14_tests {
    use super::*;

    #[test]
    fn hex_quantize_and_paren_depth_helpers() {
        assert_eq!(
            values::parse_hex_color_bytes(b"1aF"),
            Some(values::Rgba { r: 0x11, g: 0xaa, b: 0xff, a: 255 })
        );
        assert_eq!(
            values::parse_hex_color_bytes(b"12345678"),
            Some(values::Rgba { r: 0x12, g: 0x34, b: 0x56, a: 0x78 })
        );
        assert_eq!(values::parse_hex_color_bytes(b"1234"), None);
        assert_eq!(values::parse_hex_color_bytes(b"12g"), None);

        assert_eq!(values::quantize_u8(f64::NAN), 0);
        assert_eq!(values::quantize_u8(-10.0), 0);
        assert_eq!(values::quantize_u8(300.0), 255);
        assert_eq!(values::quantize_u8(127.5), 128);

        assert_eq!(selector::paren_depth_step(0, false, true), 0);
        assert_eq!(selector::paren_depth_step(usize::MAX, true, false), usize::MAX);
        assert_eq!(selector::paren_depth_step(2, false, true), 1);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_parse_hex_color_bytes_only_3_6_8_hex() {
        let buf: [u8; 9] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= 9);
        let mut all_hex = true;
        for (i, &byte) in buf.iter().enumerate() {
            if i < len {
                all_hex &= byte.is_ascii_hexdigit();
            }
        }
        let slice = &buf[..len];
        match values::parse_hex_color_bytes(slice) {
            Some(rgba) => {
                assert!(len == 3 || len == 6 || len == 8);
                assert!(all_hex);
                if len == 3 || len == 6 {
                    assert_eq!(rgba.a, 255);
                }
            }
            None => {
                assert!(!(len == 3 || len == 6 || len == 8) || !all_hex);
            }
        }
    }

    #[kani::proof]
    fn prove_quantize_u8_total_and_monotonic_endpoints() {
        let v: f64 = kani::any();
        let q = values::quantize_u8(v);
        if !v.is_finite() || v <= 0.0 {
            assert_eq!(q, 0);
        } else if v >= 255.0 {
            assert_eq!(q, 255);
        }
    }

    #[kani::proof]
    fn prove_paren_depth_step_never_underflows_or_wraps() {
        let depth: usize = kani::any();
        let open: bool = kani::any();
        let close: bool = kani::any();
        let next = selector::paren_depth_step(depth, open, close);
        if open {
            assert!(next >= depth);
        } else if close {
            assert!(next <= depth);
        } else {
            assert_eq!(next, depth);
        }
    }
}
