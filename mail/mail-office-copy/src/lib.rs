//! Only this wire format and the pixel-to-PDF writer are linked into Mail.
//! The worker cannot supply PDF objects, annotations, metadata or programs.
#[derive(atrium_message::Message)]
pub enum OfficeFormat {
    Docx,
    Odt,
    Xlsx,
    Ods,
    Pptx,
    Odp,
}
#[derive(atrium_message::Message)]
#[message(version = 2)]
pub struct RenderOffice {
    pub format: OfficeFormat,
}

#[derive(atrium_message::Message)]
pub struct PagePixels {
    #[message(min = 1, max = 48000)]
    pub width_twips: u32,
    #[message(min = 1, max = 48000)]
    pub height_twips: u32,
    #[message(max_len = 33554432)]
    pub samples: Vec<u8>,
}

#[derive(atrium_message::Message)]
#[message(version = 1)]
pub struct OfficeCopy {
    #[message(max_len = 64)]
    pub pages: Vec<PagePixels>,
}

const MAX_PAGES: usize = 64;
const MAX_TWIPS: u32 = 48_000;
const MAX_PAGE_PIXELS: u64 = 8_000_000;
const MAX_TOTAL_PIXELS: u64 = 48_000_000;

fn validate_page_count(count: usize) -> Result<usize, &'static str> {
    if count == 0 || count > MAX_PAGES {
        return Err("invalid page count");
    }
    Ok(count)
}

fn checked_page_rgb_len(
    width_twips: u32,
    height_twips: u32,
    total_pixels: u64,
) -> Result<(u32, u32, u64, usize), &'static str> {
    if width_twips == 0 || width_twips > MAX_TWIPS || height_twips == 0 || height_twips > MAX_TWIPS {
        return Err("page dimensions out of range");
    }
    let pw = width_twips.div_ceil(10);
    let ph = height_twips.div_ceil(10);
    let pixels = u64::from(pw) * u64::from(ph);
    if pixels == 0 || pixels > MAX_PAGE_PIXELS {
        return Err("page image limit");
    }
    let next_total = total_pixels.checked_add(pixels).ok_or("page total overflow")?;
    if next_total > MAX_TOTAL_PIXELS {
        return Err("page image limit");
    }
    let rgb_len = usize::try_from(pixels)
        .ok()
        .and_then(|p| p.checked_mul(3))
        .ok_or("page rgb size overflow")?;
    Ok((pw, ph, next_total, rgb_len))
}

impl OfficeCopy {
    /// Validate every page from the untrusted worker before returning any file.
    pub fn into_pdf(self) -> Result<Vec<u8>, String> {
        validate_page_count(self.pages.len()).map_err(str::to_owned)?;
        let mut pdf = folium_syntax::write::ImagePages::new().map_err(|e| e.to_string())?;
        let mut total = 0u64;
        for page in self.pages {
            let (pw, ph, next_total, len) =
                checked_page_rgb_len(page.width_twips, page.height_twips, total)
                    .map_err(str::to_owned)?;
            total = next_total;
            let rgb = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&page.samples, len)
                .map_err(|_| "invalid page pixels")?;
            if rgb.len() != len {
                return Err("incomplete page pixels".into());
            }
            pdf.page(
                f64::from(page.width_twips) / 20.,
                f64::from(page.height_twips) / 20.,
                pw,
                ph,
                &rgb,
            )
            .map_err(|e| e.to_string())?;
        }
        let bytes = pdf.finish().map_err(|e| e.to_string())?;
        if bytes.len() > 32 << 20 {
            return Err("PDF size limit".into());
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_last_bitmap_refuses_the_entire_result() {
        let page = |rgb: &[u8]| PagePixels {
            width_twips: 10,
            height_twips: 10,
            samples: miniz_oxide::deflate::compress_to_vec_zlib(rgb, 1),
        };
        for last in [&[1, 2][..], &[1, 2, 3, 4][..]] {
            assert!(OfficeCopy {
                pages: vec![page(&[255, 255, 255]), page(last)]
            }
            .into_pdf()
            .is_err());
        }
    }
}

#[cfg(test)]
mod w26_tests {
    use super::*;

    #[test]
    fn validate_page_count_enforces_bounds() {
        assert!(validate_page_count(0).is_err());
        assert_eq!(validate_page_count(1), Ok(1));
        assert_eq!(validate_page_count(MAX_PAGES), Ok(MAX_PAGES));
        assert!(validate_page_count(MAX_PAGES + 1).is_err());
        assert!(OfficeCopy { pages: vec![] }.into_pdf().is_err());
    }

    #[test]
    fn checked_page_rgb_len_enforces_dims_pixels_and_overflow() {
        assert!(checked_page_rgb_len(0, 10, 0).is_err());
        assert!(checked_page_rgb_len(10, 0, 0).is_err());
        assert!(checked_page_rgb_len(MAX_TWIPS + 1, 10, 0).is_err());
        // 48_000 x 48_000 twips -> 4800 x 4800 px = 23_040_000 > MAX_PAGE_PIXELS
        assert!(checked_page_rgb_len(MAX_TWIPS, MAX_TWIPS, 0).is_err());
        assert!(checked_page_rgb_len(10, 10, MAX_TOTAL_PIXELS).is_err());
        assert!(checked_page_rgb_len(10, 10, u64::MAX).is_err());
        assert_eq!(checked_page_rgb_len(10, 10, 5), Ok((1, 1, 6, 3)));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn office_copy_validate_page_count_bounded() {
        let count: usize = kani::any();
        if let Ok(n) = validate_page_count(count) {
            assert!(n >= 1 && n <= MAX_PAGES);
        }
    }

    #[kani::proof]
    fn office_copy_checked_page_rgb_len_overflow_safe() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let total: u64 = kani::any();
        if let Ok((pw, ph, next_total, rgb_len)) = checked_page_rgb_len(w, h, total) {
            assert!(w >= 1 && w <= MAX_TWIPS);
            assert!(h >= 1 && h <= MAX_TWIPS);
            assert!(pw >= 1 && ph >= 1);
            assert!(next_total >= total && next_total <= MAX_TOTAL_PIXELS);
            assert!(rgb_len <= (MAX_PAGE_PIXELS as usize) * 3);
            assert!(rgb_len % 3 == 0);
        }
    }

    #[kani::proof]
    fn office_copy_zero_or_oversized_twips_rejected() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let total: u64 = kani::any();
        kani::assume(w == 0 || h == 0 || w > MAX_TWIPS || h > MAX_TWIPS);
        assert!(checked_page_rgb_len(w, h, total).is_err());
    }
}
