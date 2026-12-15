//! HiDPI logical point <-> device pixel helpers matching `fresco-client` /
//! `fresco-protocol` (`scale_milli` in thousandths, `1000 = 1.0`).

/// Default 1.0x scale factor in thousandths (`scale_milli`).
pub const DEFAULT_SCALE_MILLI: u32 = 1000;

/// Scale multiplier (`scale_milli / 1000.0`, defaulting to `1.0` when `0`).
#[inline]
pub fn scale_factor(scale_milli: u32) -> f32 {
    if scale_milli == 0 {
        1.0
    } else {
        scale_milli as f32 / 1000.0
    }
}

/// Convert logical points (`f32`) to device pixels (`f32`) at `scale_milli`.
#[inline]
pub fn pt_to_device_px(pt: f32, scale_milli: u32) -> f32 {
    pt * scale_factor(scale_milli)
}

/// Convert logical points (`f32`) to whole device pixels (`u32`, min `1`),
/// matching `fresco_protocol::pt_to_device`.
#[inline]
pub fn pt_to_device_u32(pt: f32, scale_milli: u32) -> u32 {
    let v = (pt * scale_factor(scale_milli)).round();
    if v.is_finite() && v >= 1.0 {
        v.min(u32::MAX as f32) as u32
    } else {
        1
    }
}

/// Convert device pixels (`f32`) back to logical points (`f32`), matching
/// `fresco_protocol::device_to_pt`.
#[inline]
pub fn device_px_to_pt(px: f32, scale_milli: u32) -> f32 {
    if scale_milli == 0 {
        px
    } else {
        px * 1000.0 / scale_milli as f32
    }
}

/// Scale a logical `(x, y)` coordinate into device pixels (matching
/// `fresco_client::Connection::in_device_px`).
#[inline]
pub fn point_in_device_px(x: f32, y: f32, scale_milli: u32) -> (f32, f32) {
    let k = scale_factor(scale_milli);
    (x * k, y * k)
}

/// Convert a device-pixel `(x, y)` coordinate back to logical points.
#[inline]
pub fn point_to_logical(x: f32, y: f32, scale_milli: u32) -> (f32, f32) {
    (device_px_to_pt(x, scale_milli), device_px_to_pt(y, scale_milli))
}

/// Compute integer `(buffer_width, buffer_height)` in device pixels for a
/// logical window size at `scale_milli`.
#[inline]
pub fn size_in_device_px(logical_w: u32, logical_h: u32, scale_milli: u32) -> (u32, u32) {
    (
        pt_to_device_u32(logical_w as f32, scale_milli),
        pt_to_device_u32(logical_h as f32, scale_milli),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidpi_edge_cases_never_panic_or_zero() {
        assert_eq!(pt_to_device_u32(f32::NAN, 1000), 1);
        assert_eq!(pt_to_device_u32(f32::INFINITY, 1000), 1);
        assert_eq!(pt_to_device_u32(-100.0, 2000), 1);
        assert_eq!(pt_to_device_u32(u32::MAX as f32, 1000), u32::MAX);
        assert_eq!(device_px_to_pt(42.0, 0), 42.0);
        assert_eq!(size_in_device_px(0, 0, 0), (1, 1));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_scale_factor_positive_and_default_one() {
        let scale: u32 = kani::any();
        let k = scale_factor(scale);
        assert!(k.is_finite() && k > 0.0);
        if scale == 0 {
            assert_eq!(k, 1.0);
        }
        let back = device_px_to_pt(0.0, scale);
        assert_eq!(back, 0.0);
    }

    #[kani::proof]
    fn prove_pt_to_device_u32_min_one_and_bounds() {
        let pt: f32 = kani::any();
        let scale: u32 = kani::any();
        let px = pt_to_device_u32(pt, scale);
        assert!(px >= 1);

        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let (bw, bh) = size_in_device_px(w, h, scale);
        assert!(bw >= 1 && bh >= 1);
    }
}
