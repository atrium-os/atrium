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
