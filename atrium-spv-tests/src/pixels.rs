//! Pixel comparison helpers for differential testing.
//!
//! Shaders produce float-valued RGBA outputs. Pixel-exact
//! equality across backends is not always achievable due
//! to legal IEEE-754 reordering by codegen; we provide a
//! tolerance-aware comparator and an "exact" mode for
//! tests that need it.

/// Per-channel tolerance for pixel comparison.
///
/// `Exact` is the strictest mode — every channel must match
/// bit-exactly. Backends that take legal IEEE-754
/// rearrangement liberties (e.g. fused multiply-add vs
/// separate mul+add) may need [`AbsEpsilon`] instead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColorTolerance {
    /// Bit-exact comparison; channels must agree to the
    /// last bit. The strictest mode; use when the shader
    /// is known to be deterministic across backends.
    Exact,
    /// Per-channel absolute epsilon. Any channel may
    /// differ by up to `eps` without failing.
    AbsEpsilon {
        /// Maximum allowed per-channel absolute diff.
        eps: f32,
    },
}

/// A single RGBA pixel value as four f32 channels.
pub type RgbaF32 = [f32; 4];

/// Compare two pixel buffers under a given tolerance.
///
/// Returns `Ok(())` if every pixel is within tolerance,
/// otherwise `Err(PixelMismatch)` describing the first
/// failure.
pub fn compare_buffers(
    a: &[RgbaF32],
    b: &[RgbaF32],
    tolerance: ColorTolerance,
) -> Result<(), PixelMismatch> {
    if a.len() != b.len() {
        return Err(PixelMismatch::LengthDiffers {
            a_len: a.len(),
            b_len: b.len(),
        });
    }
    for (i, (pa, pb)) in a.iter().zip(b.iter()).enumerate() {
        if !pixel_eq(pa, pb, tolerance) {
            return Err(PixelMismatch::Differs {
                index: i,
                a: *pa,
                b: *pb,
                tolerance,
            });
        }
    }
    Ok(())
}

/// Returns `true` iff `eps` is a finite, non-negative comparison tolerance.
pub fn is_valid_epsilon(eps: f32) -> bool {
    eps.is_finite() && eps >= 0.0
}

/// Returns `true` iff both channels are finite, `eps` is valid, and `|a - b| <= eps`.
pub fn channel_within_eps(a: f32, b: f32, eps: f32) -> bool {
    is_valid_epsilon(eps) && a.is_finite() && b.is_finite() && (a - b).abs() <= eps
}

/// Computes `width * height` pixels without overflowing `usize`.
pub fn checked_pixel_buffer_len(width: u32, height: u32) -> Option<usize> {
    (width as usize).checked_mul(height as usize)
}

fn pixel_eq(a: &RgbaF32, b: &RgbaF32, tolerance: ColorTolerance) -> bool {
    match tolerance {
        ColorTolerance::Exact => a == b,
        ColorTolerance::AbsEpsilon { eps } => {
            (0..4).all(|c| channel_within_eps(a[c], b[c], eps))
        }
    }
}

/// A pixel-buffer comparison failure.
#[derive(Debug, Clone)]
pub enum PixelMismatch {
    /// Buffers have different lengths.
    LengthDiffers {
        /// Length of the first buffer.
        a_len: usize,
        /// Length of the second buffer.
        b_len: usize,
    },
    /// A pixel differs beyond tolerance.
    Differs {
        /// Linear pixel index where the disagreement was
        /// first observed.
        index: usize,
        /// First buffer's pixel value.
        a: RgbaF32,
        /// Second buffer's pixel value.
        b: RgbaF32,
        /// Tolerance under which the comparison ran.
        tolerance: ColorTolerance,
    },
}

impl std::fmt::Display for PixelMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PixelMismatch::LengthDiffers { a_len, b_len } => write!(
                f,
                "pixel buffers have different lengths: {a_len} vs {b_len}",
            ),
            PixelMismatch::Differs { index, a, b, tolerance } => write!(
                f,
                "pixel {index} differs under {tolerance:?}: {a:?} vs {b:?}",
            ),
        }
    }
}

impl std::error::Error for PixelMismatch {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_equal() {
        let a = [[1.0, 0.0, 0.0, 1.0]];
        let b = [[1.0, 0.0, 0.0, 1.0]];
        compare_buffers(&a, &b, ColorTolerance::Exact).unwrap();
    }

    #[test]
    fn exact_differs() {
        let a = [[1.0, 0.0, 0.0, 1.0]];
        let b = [[1.0, 0.0001, 0.0, 1.0]];
        assert!(compare_buffers(&a, &b, ColorTolerance::Exact).is_err());
    }

    #[test]
    fn epsilon_within_bound() {
        let a = [[1.0, 0.0, 0.0, 1.0]];
        let b = [[1.0, 0.0001, 0.0, 1.0]];
        compare_buffers(&a, &b, ColorTolerance::AbsEpsilon { eps: 0.001 }).unwrap();
    }

    #[test]
    fn epsilon_outside_bound() {
        let a = [[1.0, 0.0, 0.0, 1.0]];
        let b = [[1.0, 0.01, 0.0, 1.0]];
        assert!(compare_buffers(
            &a, &b,
            ColorTolerance::AbsEpsilon { eps: 0.001 },
        ).is_err());
    }

    #[test]
    fn length_mismatch() {
        let a: &[RgbaF32] = &[[1.0; 4]];
        let b: &[RgbaF32] = &[[1.0; 4], [1.0; 4]];
        let err = compare_buffers(a, b, ColorTolerance::Exact).unwrap_err();
        match err {
            PixelMismatch::LengthDiffers { a_len, b_len } => {
                assert_eq!((a_len, b_len), (1, 2));
            }
            other => panic!("expected LengthDiffers, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod w20_tests {
    use super::*;

    #[test]
    fn epsilon_rejects_non_finite_and_negative_tolerances() {
        let one = [[1.0, 0.0, 0.0, 1.0]];
        assert!(compare_buffers(&one, &one, ColorTolerance::AbsEpsilon { eps: f32::INFINITY }).is_err());
        assert!(compare_buffers(&one, &one, ColorTolerance::AbsEpsilon { eps: f32::NAN }).is_err());
        assert!(compare_buffers(&one, &one, ColorTolerance::AbsEpsilon { eps: -0.1 }).is_err());
        let nan_px = [[f32::NAN, 0.0, 0.0, 1.0]];
        assert!(compare_buffers(&nan_px, &one, ColorTolerance::AbsEpsilon { eps: 1.0 }).is_err());
        assert_eq!(checked_pixel_buffer_len(4096, 4096), Some(16_777_216));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_is_valid_epsilon_finite_non_neg() {
        let eps: f32 = kani::any();
        let ok = is_valid_epsilon(eps);
        assert_eq!(ok, eps.is_finite() && eps >= 0.0);
    }

    #[kani::proof]
    fn verify_channel_within_eps_rejects_non_finite() {
        let a: f32 = kani::any();
        let b: f32 = kani::any();
        let eps: f32 = kani::any();
        if !a.is_finite() || !b.is_finite() || !eps.is_finite() || eps < 0.0 {
            assert!(!channel_within_eps(a, b, eps));
        }
    }

    #[kani::proof]
    fn verify_checked_pixel_buffer_len_no_overflow() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        if let Some(len) = checked_pixel_buffer_len(w, h) {
            if w > 0 && h > 0 {
                assert!(len >= w as usize);
                assert!(len >= h as usize);
            } else {
                assert_eq!(len, 0);
            }
        }
    }
}
