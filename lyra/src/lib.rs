//! Lyra — Atrium's audio subsystem (the kernel-scheduled deadline graph).
//!
//! See `docs/spec/atrium-lyra-architecture.md`. This crate is lyrad, the audio
//! graph **engine** (mechanism): it builds a processing graph, admits each node
//! into the kernel deadline lane, and runs the graph in topological-deadline
//! order. The graph algorithm is a production transcription of the deterministic
//! model proven in the gpusim engine (`engine/src/lyra*.rs`, phases L0–L1).
//!
//! - [`graph`] — admission + topological-deadline assignment (host-portable).
//! - [`lane`] — the `/dev/laminar` deadline-broker shim (the lane wiring).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod graph;
pub mod lane;
pub mod oss;
// The data-plane ring and fd-passing live in lyra-protocol (shared with apps +
// choragusd); re-export so `lyra::ring` / `lyra::fdpass` keep working in-tree.
pub use lyra_protocol::{fdpass, ring};
pub mod passthrough;
pub mod channels;
pub mod spatial;
pub mod convolve;
pub mod fft;
pub mod biquad;
pub mod gain;
pub mod resampler;
pub mod binaural;
pub mod reverb;
pub mod node_abi;
pub mod server;

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn graph_channel_convert_and_gain_bounds() {
        assert_eq!(graph::checked_available_budget(2667, 750), Some(2000));
        assert_eq!(graph::checked_available_budget(u64::MAX, 2000), Some(u64::MAX));
        assert_eq!(graph::checked_budget_step(10, 5, 15), Some(15));
        assert_eq!(graph::checked_budget_step(10, 6, 15), None);
        assert_eq!(graph::checked_budget_step(u64::MAX, 1, u64::MAX), None);

        assert_eq!(channels::checked_convert_len(8, 0, 2), None);
        assert_eq!(channels::checked_convert_len(8, 2, 0), None);
        assert_eq!(channels::checked_convert_len(8, 2, 4), Some((4, 16)));
        assert!(channels::convert(&[1.0, 2.0], &channels::ChannelMap(vec![]), &channels::ChannelMap::mono()).is_empty());

        let c_nan = gain::safe_ramp_coeff(f32::NAN, 5.0);
        assert!(c_nan.is_finite() && c_nan == 1.0);
        let c_ok = gain::safe_ramp_coeff(48_000.0, 10.0);
        assert!(c_ok.is_finite() && c_ok > 0.0 && c_ok <= 1.0);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_graph_checked_budget_step_within_available() {
        let acc: u64 = kani::any();
        let q: u64 = kani::any();
        let avail: u64 = kani::any();
        match graph::checked_budget_step(acc, q, avail) {
            Some(next) => {
                assert_eq!(next, acc + q);
                assert!(next <= avail);
            }
            None => {
                assert!(acc.checked_add(q).is_none_or(|n| n > avail));
            }
        }
    }

    #[kani::proof]
    fn prove_channels_checked_convert_len_nonzero_and_overflow_safe() {
        let input_len: usize = kani::any();
        let ci: usize = kani::any();
        let co: usize = kani::any();
        kani::assume(ci <= 16 && co <= 16);
        kani::assume(input_len <= (1usize << 20) || input_len == usize::MAX);
        if let Some((frames, out)) = channels::checked_convert_len(input_len, ci, co) {
            assert!(ci > 0 && co > 0);
            assert_eq!(frames, input_len / ci);
            assert_eq!(out, frames * co);
        } else {
            assert!(ci == 0 || co == 0 || (input_len / ci).checked_mul(co).is_none());
        }
        assert_eq!(channels::checked_convert_len(usize::MAX, 2, 4), None);
    }

    #[kani::proof]
    fn prove_gain_safe_ramp_coeff_finite_unit_interval() {
        let fs: f32 = kani::any();
        let ramp_ms: f32 = kani::any();
        let c = gain::safe_ramp_coeff(fs, ramp_ms);
        assert!(c.is_finite() && c > 0.0 && c <= 1.0);
    }
}
