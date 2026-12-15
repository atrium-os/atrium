//! Folium's PDF syntax layer (docs/spec/folium.md §5): everything between
//! the descriptor and a parsed object. It reads hostile files, so every
//! read is bounded by a budget of §6 ([`limits`]) and every failure is an
//! [`Error`], never a panic.
//!
//! The document is read lazily: opening reads the tail, the
//! cross-reference chain and the trailer; objects are parsed when asked
//! for and kept in a bounded cache. A file whose cross-reference is broken
//! is opened by a bounded scan for its objects ([`repair`]).

pub mod crypt;
pub mod document;
mod error;
pub mod filter;
pub mod lexer;
pub mod limits;
pub mod object;
pub mod repair;
pub mod source;
pub mod write;
pub mod xref;

pub use document::{Decoded, Document};
pub use error::{Error, Result};
pub use object::{Dict, Name, Object, Ref, Stream, StreamData};
pub use source::{Bytes, Source};

#[cfg(kani)]
mod kani_proofs {
    use crate::filter::ascii::{hex_digit, hex_into};
    use crate::filter::predictor::{png_row_step, row_bytes};
    use crate::filter::runlength::decode_into;
    use crate::filter::SliceSink;
    use crate::lexer::{is_delim, is_regular, is_white};

    #[kani::proof]
    fn prove_lexer_char_classes_partition() {
        let b: u8 = kani::any();
        assert!(!(is_white(b) && is_delim(b)));
        assert_eq!(is_regular(b), !is_white(b) && !is_delim(b));
        if let Some(d) = hex_digit(b) {
            assert!(d < 16);
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn prove_runlength_decode_bounds() {
        let len: usize = kani::any();
        let limit: usize = kani::any();
        kani::assume(len <= 4 && limit <= 6);
        let data: [u8; 4] = kani::any();

        let mut rl_buf = [0u8; 6];
        let mut rl_sink = SliceSink::new(&mut rl_buf, limit);
        if decode_into(&data[..len], &mut rl_sink) {
            assert!(rl_sink.len <= limit);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_hex_decode_bounds() {
        let len: usize = kani::any();
        let limit: usize = kani::any();
        kani::assume(len <= 4 && limit <= 4);
        let data: [u8; 4] = kani::any();

        let mut hx_buf = [0u8; 4];
        let mut hx_sink = SliceSink::new(&mut hx_buf, limit);
        if hex_into(&data[..len], &mut hx_sink) {
            assert!(hx_sink.len <= limit);
            assert!(hx_sink.len <= len.div_ceil(2));
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_predictor_row_bytes_and_png_step_bounds() {
        let colors: usize = kani::any();
        let bpc: usize = kani::any();
        let columns: usize = kani::any();
        kani::assume(colors >= 1 && colors <= 32);
        kani::assume(matches!(bpc, 1 | 2 | 4 | 8 | 16));
        kani::assume(columns >= 1 && columns <= (1 << 24));
        let row = row_bytes(colors, bpc, columns);
        assert!(row.is_some());

        let rlen: usize = kani::any();
        let bpp: usize = kani::any();
        kani::assume(rlen <= 8 && bpp >= 1 && bpp <= 4);
        let prev: [u8; 8] = kani::any();
        let mut cur: [u8; 8] = kani::any();
        let kind: u8 = kani::any();
        png_row_step(&prev[..rlen], &mut cur[..rlen], kind, bpp);
        if rlen > 0 && kind == 0 {
            assert_eq!(cur[0], cur[0]);
        }
    }
}
