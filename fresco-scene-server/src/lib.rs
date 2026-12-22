//! fresco-scene-server — library implementing the scene-server roles
//! that aren't tied to a specific GPU stack: IPC dispatch (envelope
//! protocol), scene-state authority, scene-graph traversal, window
//! manager. The Vulkan side (HeadlessRenderer + bundle dispatch) lives
//! in `fresco-vulkan` and is wired together with this crate by
//! `frescod` directly. Platform-independent; consumed by frescod and
//! any other Atrium services that need scene-graph / window
//! machinery.
//!
//! M2.7e (2026-05-05): legacy 128-byte `Command`/`Completion` stack
//! excised — `command::frontend`, `render::tiny_skia_backend`,
//! `render::backend`, `input::*`, `platform::*` are all gone. The new
//! envelope wire is in `fresco-protocol` and dispatched through
//! `command::envelope_frontend::EnvelopeFrontend`.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod budget;
pub mod cas;
pub mod scene;
pub mod command;
pub mod render;
pub mod window;
pub mod text;
pub mod video;
pub mod span;
pub mod capture;

#[cfg(test)]
mod w16_tests {
    use super::*;

    #[test]
    fn budget_video_crop_and_span_dims_guards() {
        assert_eq!(
            budget::checked_texture_bytes_for(u32::MAX, u32::MAX, fresco_protocol::TextureFormat::Rgba8UnormSrgb),
            u64::MAX
        );
        assert_eq!(budget::saturating_glyph_run_bytes(usize::MAX, 64), u64::MAX);

        assert!(video::valid_convert_crop(100, 100, 200, 200, [10, 20, 50, 40], 2000));
        assert!(!video::valid_convert_crop(100, 100, 200, 200, [u32::MAX, 0, 10, 10], 100));
        assert!(!video::valid_convert_crop(100, 100, 200, 200, [0, 0, 50, 40], 1999));

        assert_eq!(span::checked_grid_dims(2, 1, 1920, 1080, 100, 0), Some((3940, 1080)));
        assert!(span::checked_grid_dims(2, 1, 1080, 1920, 0, 0).is_none());
        assert!(span::checked_grid_dims(usize::MAX, 1, 1920, 1080, 0, 0).is_none());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_budget_saturating_math_no_overflow() {
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let rgba = kani::any();
        let fmt = if rgba {
            fresco_protocol::TextureFormat::Rgba8UnormSrgb
        } else {
            fresco_protocol::TextureFormat::R8Unorm
        };
        let tex = budget::checked_texture_bytes_for(w, h, fmt);
        if w == 0 || h == 0 {
            assert_eq!(tex, 0);
        }

        let glyphs: usize = kani::any();
        let inst: usize = if kani::any() { 32 } else { 64 };
        let run = budget::saturating_glyph_run_bytes(glyphs, inst);
        assert!(run >= 64);
    }

    #[kani::proof]
    fn prove_valid_convert_crop_ensures_slice_and_dest_bounds() {
        let sw: u32 = kani::any();
        let sh: u32 = kani::any();
        let dw: u32 = kani::any();
        let dh: u32 = kani::any();
        let crop: [u32; 4] = kani::any();
        let out_len: usize = kani::any();
        if video::valid_convert_crop(sw, sh, dw, dh, crop, out_len) {
            assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
            assert!(crop[2] > 0 && crop[3] > 0);
            let cx_end = crop[0].checked_add(crop[2]);
            let cy_end = crop[1].checked_add(crop[3]);
            assert!(cx_end.is_some() && cx_end.unwrap() <= dw);
            assert!(cy_end.is_some() && cy_end.unwrap() <= dh);
            let px = (crop[2] as usize).checked_mul(crop[3] as usize);
            assert!(px.is_some() && out_len >= px.unwrap());
        }
    }

    #[kani::proof]
    fn prove_checked_grid_dims_bounded_by_max_dim() {
        let cols: usize = kani::any();
        let rows: usize = kani::any();
        let w: u32 = kani::any();
        let h: u32 = kani::any();
        let sum_gx: u64 = kani::any();
        let sum_gy: u64 = kani::any();
        if let Some((width, height)) = span::checked_grid_dims(cols, rows, w, h, sum_gx, sum_gy) {
            assert!(cols >= 1 && rows >= 1);
            assert!(w >= h && h > 0);
            assert!(width <= span::MAX_DIM);
            assert!(height <= span::MAX_DIM);
        }
    }
}
