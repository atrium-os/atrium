//! Verus proof: an untyped object's watermark and its clean memory.
//!
//! An untyped object keeps two numbers in one word of its header
//! (kernel spec §3.4a, `core` spec §4p): the watermark, and how far
//! beyond it the memory is zero. This file is the arithmetic of that
//! word and of the three things that change the numbers, as
//! `Header::set_marks`, `Header::clean` and `Kernel::make` in
//! `columen-core` and `retype_inner_step` in `columen-model` do it.
//!
//! Proved, for every input:
//!   - a pair is stored only if it fits, and what is read back is the
//!     pair that was stored; a word read and stored again is the same
//!     word, so no bit of one number lands in the other;
//!   - every well-formed object's pair fits;
//!   - a step of zeroing, the making of objects and the reset each keep
//!     `watermark <= clean`, clean below where the headers begin, and
//!     clean less than `MOST_AHEAD` beyond the watermark;
//!   - a step that does not finish moves clean up by the whole step;
//!   - objects are made only when clean has reached their end.
//!
//! Not here: that the memory called clean is zero. The lockstep run
//! reads it after every step.
//!
//! Check with:  verus columen/proofs/clean.rs
use vstd::prelude::*;

verus! {

/// 2^41: the watermark's field. An untyped object is at most 2^40.
pub const HANDED_OUT: u64 = 0x200_0000_0000;

/// 2^23: the field of the bytes clean beyond the watermark.
pub const AHEAD: u64 = 0x80_0000;

/// The most one call asks for beyond the watermark: the gap before an
/// aligned object and the objects, each under 2 MiB.
pub const MOST_AHEAD: u64 = 0x40_0000;

pub struct Marks {
    pub watermark: u64,
    pub clean: u64,
}

pub open spec fn fits(m: Marks) -> bool {
    &&& m.watermark <= m.clean
    &&& m.watermark < HANDED_OUT
    &&& m.clean - m.watermark < AHEAD
}

pub open spec fn decoded(word: u64) -> Marks {
    Marks {
        watermark: word & 0x1ff_ffff_ffff,
        clean: ((word & 0x1ff_ffff_ffff) + (word >> 41)) as u64,
    }
}

/// `Header::set_marks`: the word, or nothing if the pair does not fit.
pub fn encode(m: Marks) -> (r: Option<u64>)
    ensures
        r.is_some() == fits(m),
        r.is_some() ==> decoded(r.unwrap()) == m,
        r.is_some() ==> r.unwrap() == m.watermark | (((m.clean - m.watermark) as u64) << 41),
{
    if m.watermark > m.clean {
        return None;
    }
    let ahead = m.clean - m.watermark;
    if m.watermark >= HANDED_OUT || ahead >= AHEAD {
        return None;
    }
    let w = m.watermark;
    let word = w | (ahead << 41);
    assert((w | (ahead << 41)) & 0x1ff_ffff_ffff == w && (w | (ahead << 41)) >> 41 == ahead)
        by (bit_vector)
        requires
            w < 0x200_0000_0000,
            ahead < 0x80_0000,
    ;
    Some(word)
}

/// `Header::watermark` and `Header::clean`.
pub fn decode(word: u64) -> (m: Marks)
    ensures
        m == decoded(word),
        fits(m),
{
    let w = word & 0x1ff_ffff_ffff;
    let ahead = word >> 41;
    assert(word & 0x1ff_ffff_ffff <= 0x1ff_ffff_ffff && word >> 41 <= 0x7f_ffff) by (bit_vector);
    Marks { watermark: w, clean: w + ahead }
}

/// A word read and stored again is the same word.
pub fn round_trip(word: u64) -> (r: Option<u64>)
    ensures
        r == Some(word),
{
    let m = decode(word);
    let r = encode(m);
    assert(((word & 0x1ff_ffff_ffff) | ((word >> 41) << 41)) == word) by (bit_vector);
    assert(word & 0x1ff_ffff_ffff <= 0x1ff_ffff_ffff && word >> 41 <= 0x7f_ffff) by (bit_vector);
    r
}

/// An untyped object: its size, the bytes taken from its end for
/// headers, and its marks.
pub struct Untyped {
    pub size: u64,
    pub headers: u64,
    pub marks: Marks,
}

impl Untyped {
    pub open spec fn wf(self) -> bool {
        &&& self.size <= 0x100_0000_0000
        &&& self.marks.watermark <= self.marks.clean
        &&& self.marks.clean + self.headers <= self.size
        &&& self.marks.clean - self.marks.watermark < MOST_AHEAD
    }
}

/// Whatever is well-formed can be stored.
pub proof fn well_formed_fits(u: Untyped)
    requires
        u.wf(),
    ensures
        fits(u.marks),
{
}

/// What a `Retype` that passed its checks asks of the object: objects
/// that end at `end`, with `headers` taken in all once they are made.
pub open spec fn asked(u: Untyped, end: u64, headers: u64) -> bool {
    &&& u.marks.watermark <= end
    &&& end - u.marks.watermark < MOST_AHEAD
    &&& u.headers <= headers
    &&& end + headers <= u.size
}

/// One step of zeroing, for a request whose end clean has not reached.
/// Returns the object and whether clean has now reached the end.
pub fn zero_step(u: Untyped, end: u64, headers: u64, step: u64) -> (r: (Untyped, bool))
    requires
        u.wf(),
        asked(u, end, headers),
        u.marks.clean < end,
        step > 0,
    ensures
        r.0.wf(),
        asked(r.0, end, headers),
        r.0.size == u.size && r.0.headers == u.headers,
        r.0.marks.watermark == u.marks.watermark,
        // More is clean than before, and never beyond the end.
        u.marks.clean < r.0.marks.clean <= end,
        r.1 == (r.0.marks.clean == end),
        // A step that does not finish is a whole step.
        !r.1 ==> r.0.marks.clean == u.marks.clean + step,
{
    let left = end - u.marks.clean;
    let reach = if step >= left {
        end
    } else {
        u.marks.clean + step
    };
    (
        Untyped { size: u.size, headers: u.headers, marks: Marks { watermark: u.marks.watermark, clean: reach } },
        reach == end,
    )
}

/// The objects made: the watermark at their end, the headers taken,
/// and clean giving way to the headers where it reached that far.
/// `zeroed` is false for a smaller untyped object, which is made
/// without any zeroing.
pub fn commit(u: Untyped, end: u64, headers: u64, zeroed: bool) -> (r: Untyped)
    requires
        u.wf(),
        asked(u, end, headers),
        zeroed ==> u.marks.clean >= end,
    ensures
        r.wf(),
        r.size == u.size && r.headers == headers,
        r.marks.watermark == end,
        // Nothing is called clean that was not: no more than before,
        // unless the watermark itself passed it.
        r.marks.clean <= u.marks.clean || r.marks.clean == end,
{
    let floor = u.size - headers;
    let kept = if u.marks.clean < floor {
        u.marks.clean
    } else {
        floor
    };
    let clean = if kept > end {
        kept
    } else {
        end
    };
    Untyped { size: u.size, headers, marks: Marks { watermark: end, clean } }
}

/// The reset, when the last object made from it is gone.
pub fn reset(u: Untyped) -> (r: Untyped)
    requires
        u.wf(),
    ensures
        r.wf(),
        r.marks.watermark == 0 && r.marks.clean == 0 && r.headers == 0,
{
    Untyped { size: u.size, headers: 0, marks: Marks { watermark: 0, clean: 0 } }
}

fn main() {
}

} // verus!
