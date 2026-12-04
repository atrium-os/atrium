//! Pure policy, output synthesis, and dirty-rect presentation helpers for
//! `BootFb` scanout. Platform-independent so unit tests execute on any host
//! as well as on FreeBSD.

use atrium_bootfb::{blit_damage_to_slice, PixelLayout};
use fresco_protocol::{auto_scale, output_scale, WmOutput, WmRect, OUTPUT_SCALE_MAX, OUTPUT_SCALE_MIN};

/// Default display device path checked during automatic scanout selection.
pub const DEFAULT_DISPLAY_DEV: &str = "/dev/atrium-display0";
/// Default boot framebuffer cdev path.
pub const DEFAULT_BOOTFB_DEV: &str = "/dev/atrium-bootfb0";
/// Synthetic output identity for the BootFb scanout ("BOOTFB\0\0").
pub const BOOTFB_OUTPUT_ID: u64 = 0x424F_4F54_4642_0000;

/// Minimum and maximum pacing rates (Hz) for BootFb scanout.
pub const BOOTFB_MIN_HZ: u32 = 30;
pub const BOOTFB_MAX_HZ: u32 = 60;
pub const BOOTFB_DEFAULT_HZ: u32 = 60;

/// Active scanout backend choice for non-headless startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanoutMode {
    /// Native GPU + Display scanout (`/dev/atrium-gpu0` + `/dev/atrium-display0`).
    Display,
    /// Firmware boot framebuffer scanout (`/dev/atrium-bootfb0`).
    BootFb,
}

/// Pure scanout selection policy:
/// - `FRESCOD_SCANOUT=bootfb` forces BootFb.
/// - `FRESCOD_SCANOUT=display` (or `gpu` / `native`) forces Display.
/// - `FRESCOD_SCANOUT=auto` or unset uses Display when `/dev/atrium-display0`
///   exists, and falls back to BootFb when it is absent and `/dev/atrium-bootfb0`
///   exists.
pub fn select_scanout(
    env_val: Option<&str>,
    display_exists: bool,
    bootfb_exists: bool,
) -> Result<ScanoutMode, String> {
    match env_val.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("bootfb") => Ok(ScanoutMode::BootFb),
        Some(v)
            if v.eq_ignore_ascii_case("display")
                || v.eq_ignore_ascii_case("gpu")
                || v.eq_ignore_ascii_case("native") =>
        {
            Ok(ScanoutMode::Display)
        }
        None | Some("") => Ok(if display_exists {
            ScanoutMode::Display
        } else if bootfb_exists {
            ScanoutMode::BootFb
        } else {
            ScanoutMode::Display
        }),
        Some(v) if v.eq_ignore_ascii_case("auto") => Ok(if display_exists {
            ScanoutMode::Display
        } else if bootfb_exists {
            ScanoutMode::BootFb
        } else {
            ScanoutMode::Display
        }),
        Some(other) => Err(format!(
            "FRESCOD_SCANOUT={other}: want auto, display, or bootfb"
        )),
    }
}

/// Parse `FRESCOD_SCALE` into thousandths (`OUTPUT_SCALE_MIN..=OUTPUT_SCALE_MAX`).
/// Accepts either a floating-point factor (e.g. `1.5`, `2`, `2.0`) or integer
/// milli-scale (`500..=4000`, e.g. `1500`).
pub fn parse_scale_milli(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let val = s.parse::<f64>().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let milli = if val >= 100.0 {
        val.round()
    } else {
        (val * 1000.0).round()
    };
    if !milli.is_finite() || milli <= 0.0 {
        return None;
    }
    let clamped = milli.clamp(f64::from(OUTPUT_SCALE_MIN), f64::from(OUTPUT_SCALE_MAX)) as u32;
    Some(clamped)
}

/// Resolve BootFb frame-pacing rate in Hz (`30..=60`, default `60`).
pub fn bootfb_hz(env_val: Option<&str>) -> u32 {
    env_val
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map(|hz| hz.clamp(BOOTFB_MIN_HZ, BOOTFB_MAX_HZ))
        .unwrap_or(BOOTFB_DEFAULT_HZ)
}

/// Synthesize the single desktop [`WmOutput`] representing a BootFb scanout.
pub fn bootfb_output(
    width: u32,
    height: u32,
    refresh_mhz: u32,
    scale_override: Option<&str>,
    ui_size_override: Option<u32>,
) -> WmOutput {
    let auto = auto_scale(None, width, height);
    let base_auto = scale_override.and_then(parse_scale_milli).unwrap_or(auto);
    let ui_size = ui_size_override.unwrap_or(1000);
    let scale_milli = output_scale(base_auto, ui_size);
    WmOutput {
        output: 0,
        identity: BOOTFB_OUTPUT_ID,
        rect: WmRect {
            x: 0,
            y: 0,
            w: i32::try_from(width).unwrap_or(i32::MAX),
            h: i32::try_from(height).unwrap_or(i32::MAX),
        },
        refresh_mhz,
        present: true,
        scale_milli,
        auto_scale_milli: base_auto,
        ui_size_milli: ui_size,
        ui_size_set: ui_size_override.is_some()
            || scale_override.and_then(parse_scale_milli).is_some(),
        internal: true,
        mirror_of: 0,
        width_mm: 0,
        height_mm: 0,
        flapping: false,
    }
}

/// Determine which rectangle `[x0, y0, x1, y1)` needs to be blitted into the
/// boot framebuffer on this frame:
/// - Always the full `(0, 0, width, height)` on the very first present (to
///   clear console text / splash artwork).
/// - Otherwise only the clamped non-empty `damage` rect (`None` skips WC writes
///   when `damage` is empty).
pub fn compute_blit_rect(
    presented_first: bool,
    damage: Option<[u32; 4]>,
    width: u32,
    height: u32,
) -> Option<[u32; 4]> {
    if width == 0 || height == 0 {
        return None;
    }
    if !presented_first {
        return Some([0, 0, width, height]);
    }
    match damage {
        None => Some([0, 0, width, height]),
        Some([x0, y0, x1, y1]) => {
            let x0 = x0.min(width);
            let y0 = y0.min(height);
            let x1 = x1.min(width);
            let y1 = y1.min(height);
            (x1 > x0 && y1 > y0).then_some([x0, y0, x1, y1])
        }
    }
}

/// Present a rendered BGRA32 frame into a destination slice using the dirty-rect
/// policy from [`compute_blit_rect`]. Returns the number of pixels written.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn present_damage_to_slice(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_stride: u32,
    layout: PixelLayout,
    src_bgra: &[u32],
    src_w: u32,
    src_h: u32,
    presented_first: &mut bool,
    damage: Option<[u32; 4]>,
) -> usize {
    let Some(rect) = compute_blit_rect(*presented_first, damage, dst_w, dst_h) else {
        return 0;
    };
    let written = blit_damage_to_slice(
        dst, dst_w, dst_h, dst_stride, layout, src_bgra, src_w, src_h, rect,
    );
    *presented_first = true;
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px_bgra(r: u8, g: u8, b: u8, a: u8) -> u32 {
        u32::from_le_bytes([b, g, r, a])
    }

    #[test]
    fn scanout_selection_explicit_and_fallback() {
        assert_eq!(select_scanout(Some("bootfb"), true, true), Ok(ScanoutMode::BootFb));
        assert_eq!(select_scanout(Some("BOOTFB"), true, false), Ok(ScanoutMode::BootFb));

        assert_eq!(select_scanout(Some("display"), false, true), Ok(ScanoutMode::Display));
        assert_eq!(select_scanout(Some("gpu"), false, true), Ok(ScanoutMode::Display));

        assert_eq!(select_scanout(None, true, true), Ok(ScanoutMode::Display));
        assert_eq!(select_scanout(None, false, true), Ok(ScanoutMode::BootFb));
        assert_eq!(select_scanout(Some("auto"), false, true), Ok(ScanoutMode::BootFb));
        assert_eq!(select_scanout(None, false, false), Ok(ScanoutMode::Display));

        assert!(select_scanout(Some("vesa"), false, true).is_err());
    }

    #[test]
    fn scale_auto_and_override_parsing() {
        let out_4k = bootfb_output(3840, 2160, 60_000, None, None);
        assert_eq!(out_4k.scale_milli, 2000);
        assert_eq!(out_4k.rect.w, 3840);
        assert_eq!(out_4k.rect.h, 2160);
        assert!(!out_4k.ui_size_set);

        let out_1440p = bootfb_output(2560, 1440, 60_000, None, None);
        assert_eq!(out_1440p.scale_milli, 1375);

        let out_1080p = bootfb_output(1920, 1080, 60_000, None, None);
        assert_eq!(out_1080p.scale_milli, 1000);

        assert_eq!(parse_scale_milli("1.5"), Some(1500));
        assert_eq!(parse_scale_milli("2"), Some(2000));
        assert_eq!(parse_scale_milli("1250"), Some(1250));
        assert_eq!(parse_scale_milli("0.25"), Some(OUTPUT_SCALE_MIN));
        assert_eq!(parse_scale_milli("8.0"), Some(OUTPUT_SCALE_MAX));
        assert_eq!(parse_scale_milli("0"), None);
        assert_eq!(parse_scale_milli("-1"), None);
        assert_eq!(parse_scale_milli("abc"), None);

        let out_override = bootfb_output(1920, 1080, 60_000, Some("1.5"), None);
        assert_eq!(out_override.scale_milli, 1500);
        assert!(out_override.ui_size_set);
    }

    #[test]
    fn pacing_hz_clamped_to_30_60() {
        assert_eq!(bootfb_hz(None), 60);
        assert_eq!(bootfb_hz(Some("30")), 30);
        assert_eq!(bootfb_hz(Some("45")), 45);
        assert_eq!(bootfb_hz(Some("10")), 30);
        assert_eq!(bootfb_hz(Some("144")), 60);
        assert_eq!(bootfb_hz(Some("bad")), 60);
    }

    #[test]
    fn damage_rect_first_present_and_subsequent_blits() {
        assert_eq!(compute_blit_rect(false, Some([0, 0, 0, 0]), 800, 600), Some([0, 0, 800, 600]));
        assert_eq!(compute_blit_rect(false, Some([10, 10, 20, 20]), 800, 600), Some([0, 0, 800, 600]));

        assert_eq!(compute_blit_rect(true, Some([0, 0, 0, 0]), 800, 600), None);
        assert_eq!(compute_blit_rect(true, Some([10, 20, 100, 200]), 800, 600), Some([10, 20, 100, 200]));
        assert_eq!(compute_blit_rect(true, Some([700, 500, 999, 999]), 800, 600), Some([700, 500, 800, 600]));
        assert_eq!(compute_blit_rect(true, None, 800, 600), Some([0, 0, 800, 600]));
    }

    #[test]
    fn present_damage_updates_only_dirty_pixels_across_formats() {
        let mut frame = vec![px_bgra(0x10, 0x20, 0x30, 0xFF); 8];
        let mut dst_rgb24 = vec![0x99u8; 2 * 16]; // stride 16 (> 4*3=12)
        let mut first = false;

        let n1 = present_damage_to_slice(
            &mut dst_rgb24, 4, 2, 16, PixelLayout::Rgb24, &frame, 4, 2, &mut first, Some([0, 0, 0, 0]),
        );
        assert_eq!(n1, 8);
        assert!(first);
        assert_eq!(&dst_rgb24[0..3], &[0x10, 0x20, 0x30]);
        assert_eq!(&dst_rgb24[12..16], &[0x99; 4]);

        frame[4 + 2] = px_bgra(0xAA, 0xBB, 0xCC, 0xFF);
        frame[0] = px_bgra(0xFF, 0x00, 0x00, 0xFF);
        let n2 = present_damage_to_slice(
            &mut dst_rgb24, 4, 2, 16, PixelLayout::Rgb24, &frame, 4, 2, &mut first, Some([2, 1, 3, 2]),
        );
        assert_eq!(n2, 1);
        assert_eq!(&dst_rgb24[0..3], &[0x10, 0x20, 0x30]);
        assert_eq!(&dst_rgb24[16 + 6..16 + 9], &[0xAA, 0xBB, 0xCC]);

        let n3 = present_damage_to_slice(
            &mut dst_rgb24, 4, 2, 16, PixelLayout::Rgb24, &frame, 4, 2, &mut first, Some([0, 0, 0, 0]),
        );
        assert_eq!(n3, 0);

        let mut dst_565 = vec![0u8; 2 * 8];
        let mut first_565 = false;
        let src_565 = [
            px_bgra(0xFF, 0x00, 0x00, 0xFF),
            px_bgra(0x00, 0xFF, 0x00, 0xFF),
            px_bgra(0x00, 0x00, 0xFF, 0xFF),
            px_bgra(0xFF, 0xFF, 0xFF, 0xFF),
        ];
        let n4 = present_damage_to_slice(
            &mut dst_565, 2, 2, 8, PixelLayout::Rgb565, &src_565, 2, 2, &mut first_565, None,
        );
        assert_eq!(n4, 4);
        assert_eq!(u16::from_le_bytes([dst_565[0], dst_565[1]]), 0xF800);
        assert_eq!(u16::from_le_bytes([dst_565[2], dst_565[3]]), 0x07E0);
        assert_eq!(u16::from_le_bytes([dst_565[8], dst_565[9]]), 0x001F);
        assert_eq!(u16::from_le_bytes([dst_565[10], dst_565[11]]), 0xFFFF);
    }
}
