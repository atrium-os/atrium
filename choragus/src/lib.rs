//! Choragus — Atrium's audio policy / session layer (the "audio window manager").
//! Design: `docs/spec/atrium-lyra-architecture.md` §7 + §9; named in
//! `docs/NAMING.md` (the citizen who arranged the chorus — *Lyra plays; the
//! Choragus arranges who plays*).
//!
//! This is the **production** counterpart of the gpusim `choragus` model: pure,
//! non-RT policy. [`policy`] decides which app → which sink, ducking, per-app
//! volume, hotplug-follow, and exclusive-claim; [`capability`] enforces the
//! §9 privacy capabilities (default-deny; the global mix is never visible
//! without `audio_monitor`). The RT engine (lyrad) is mechanism only — it
//! consumes the mechanism-agnostic [`policy::Change`]s this layer emits (a gain
//! ramp, a re-route applied by the glitch-free reconfiguration), nothing more.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod app;
pub mod capability;
pub mod daemon;
pub mod gamemode;
pub mod grant;
pub mod identity;
pub mod media;
pub mod policy;
pub mod volumes;

#[cfg(test)]
mod w15_tests {
    use crate::gamemode::{
        baseline_target_fill_frames, checked_frame_len, gamemode_target_fill_frames, MAX_FRAME_BYTES,
    };
    use crate::volumes::{clamp, clamp_balance, safe_user_bytes};

    #[test]
    fn volume_clamp_ring_targets_and_framing_bounds() {
        assert_eq!(clamp(f32::NAN), 0.0);
        assert_eq!(clamp(f32::INFINITY), 0.0);
        assert_eq!(clamp(1.5), 1.0);
        assert_eq!(clamp_balance(-2.5), -1.0);
        assert_eq!(clamp_balance(f32::NEG_INFINITY), 0.0);

        assert!(!safe_user_bytes(b"../etc"));
        assert!(!safe_user_bytes(b".hidden"));
        assert!(safe_user_bytes(b"alice_1"));

        assert_eq!(checked_frame_len(0u32.to_le_bytes()), None);
        assert_eq!(
            checked_frame_len(((MAX_FRAME_BYTES as u32) + 1).to_le_bytes()),
            None
        );
        assert_eq!(checked_frame_len(64u32.to_le_bytes()), Some(64));

        let base = baseline_target_fill_frames(48_000, 20, 4096);
        let gm = gamemode_target_fill_frames(48_000, 128, base, 4096);
        assert!(gm >= 1 && gm <= base);
    }
}

#[cfg(kani)]
mod verification {
    use crate::gamemode::{
        baseline_target_fill_frames, checked_frame_len, gamemode_target_fill_frames, MAX_FRAME_BYTES,
    };
    use crate::volumes::{clamp, clamp_balance, safe_user_bytes};

    #[kani::proof]
    fn prove_gamemode_fill_frames_bounded_and_nonzero() {
        let rate: u32 = kani::any();
        let buffer_ms: u32 = kani::any();
        let base_period_frames: u32 = kani::any();
        let ring_frames: u64 = kani::any();
        let base = baseline_target_fill_frames(rate, buffer_ms, ring_frames);
        let ring_cap = ring_frames.max(1);
        assert!(base >= 1 && base <= ring_cap);

        let gm = gamemode_target_fill_frames(rate, base_period_frames, base, ring_frames);
        let cap = base.min(ring_frames).max(1);
        assert!(gm >= 1 && gm <= cap);
    }

    #[kani::proof]
    fn prove_clamp_volume_and_balance_finite_bounded() {
        let v = f32::from_bits(kani::any());
        let cv = clamp(v);
        assert!(cv.is_finite());
        assert!(cv >= 0.0 && cv <= 1.0);

        let b = f32::from_bits(kani::any());
        let cb = clamp_balance(b);
        assert!(cb.is_finite());
        assert!(cb >= -1.0 && cb <= 1.0);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_safe_user_and_frame_len_bounds() {
        let hdr: [u8; 4] = kani::any();
        let raw_len = u32::from_le_bytes(hdr) as usize;
        match checked_frame_len(hdr) {
            Some(len) => {
                assert!(len >= 1 && len <= MAX_FRAME_BYTES && len == raw_len);
            }
            None => {
                assert!(raw_len == 0 || raw_len > MAX_FRAME_BYTES);
            }
        }

        let len: usize = kani::any();
        kani::assume(len <= 16);
        let buf: [u8; 16] = kani::any();
        let slice = &buf[..len];
        if safe_user_bytes(slice) {
            assert!(len > 0);
            assert!(slice[0] != b'.');
            assert!(!slice.contains(&b'/') && !slice.contains(&b'\0'));
        }
    }
}
