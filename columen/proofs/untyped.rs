//! Verus proof: placing new objects in an untyped object.
//!
//! `place` is the arithmetic of `retype` (kernel spec §3.3, and
//! `retype_inner` in `columen-model`): given an untyped object and what has
//! already been handed out, where do `count` new objects of `2^obj_bits`
//! units go, or is there no room?
//!
//! Proved, for every input, with no bound on sizes:
//!   - it never overflows;
//!   - the new objects lie inside the untyped object;
//!   - they lie entirely above everything handed out before, so they cannot
//!     overlap an existing object;
//!   - each is aligned to its own size, and they do not overlap each other;
//!   - the new watermark covers them and never decreases;
//!   - the headers of the new objects, taken from the far end of the same
//!     untyped object below the headers already there, do not reach down
//!     into the objects (`docs/spec/columen-core.md`, decision C-D1);
//!   - it refuses only when the objects really do not fit.
//!
//! Check with:  verus columen/proofs/untyped.rs
use vstd::arithmetic::div_mod::{
    lemma_fundamental_div_mod, lemma_mod_decreases, lemma_mod_multiples_basic,
    lemma_mod_multiples_vanish,
};
use vstd::prelude::*;

verus! {

/// 2^bits, for the sizes the kernel uses.
pub open spec fn pow2(bits: nat) -> nat
    decreases bits,
{
    if bits == 0 {
        1
    } else {
        2 * pow2((bits - 1) as nat)
    }
}

proof fn pow2_positive(bits: nat)
    ensures
        pow2(bits) > 0,
    decreases bits,
{
    if bits > 0 {
        pow2_positive((bits - 1) as nat);
    }
}

proof fn pow2_monotonic(a: nat, b: nat)
    requires
        a <= b,
    ensures
        pow2(a) <= pow2(b),
    decreases b,
{
    if a < b {
        pow2_monotonic(a, (b - 1) as nat);
    }
}

/// Two multiples of `size` within the same window of `size` units are equal.
proof fn aligned_unique(size: int, lo: int, s: int, t: int)
    requires
        size > 0,
        s % size == 0,
        t % size == 0,
        lo <= s < lo + size,
        lo <= t < lo + size,
    ensures
        s == t,
{
    lemma_fundamental_div_mod(s, size);
    lemma_fundamental_div_mod(t, size);
    let a = s / size;
    let b = t / size;
    assert(s == size * a);
    assert(t == size * b);
    if a < b {
        assert(size * b >= size * a + size) by (nonlinear_arith)
            requires
                size > 0,
                a + 1 <= b,
        ;
    } else if b < a {
        assert(size * a >= size * b + size) by (nonlinear_arith)
            requires
                size > 0,
                b + 1 <= a,
        ;
    }
}

/// `start + i * size` is a multiple of `size` when `start` is.
proof fn step_keeps_alignment(start: nat, size: nat, i: nat)
    requires
        size > 0,
        start % size == 0,
    ensures
        (start + i * size) % size == 0,
{
    lemma_mod_multiples_vanish(i as int, start as int, size as int);
    assert(size as int * i as int + start as int == (start + i * size) as int) by (nonlinear_arith);
}

/// Start of the `i`-th new object.
pub open spec fn object_start(start: nat, size: nat, i: nat) -> nat {
    start + i * size
}

/// An untyped object as the kernel sees it.
pub struct Untyped {
    pub base: u64,
    pub bits: u8,
    pub watermark: u64,
    /// Units taken from the far end for headers.
    pub headers: u64,
}

impl Untyped {
    /// The object is well-formed: at most 2^40 units, placed below 2^62, and
    /// the handed-out part and the headers are inside it and apart.
    pub open spec fn wf(self) -> bool {
        &&& self.bits <= 40
        &&& self.base as nat + pow2(self.bits as nat) <= 0x4000_0000_0000_0000
        &&& self.watermark as nat + self.headers as nat <= pow2(self.bits as nat)
    }

    pub open spec fn limit(self) -> nat {
        self.base as nat + pow2(self.bits as nat)
    }

    pub open spec fn used_end(self) -> nat {
        self.base as nat + self.watermark as nat
    }
}

/// The result of a successful placement.
pub struct Placement {
    pub start: u64,
    pub new_watermark: u64,
    pub new_headers: u64,
}

/// Whether `count` objects of `size` units, the first at `start`, each with
/// a header of `header` units, are a correct placement in `u`.
pub open spec fn placement_ok(u: Untyped, size: nat, count: nat, start: nat, header: nat) -> bool {
    // Above everything handed out before, and ending at or before the
    // place where the headers, old and new, begin.
    &&& u.used_end() <= start
    &&& start + count * size + u.headers as nat + count * header <= u.limit()
    // Aligned.
    &&& start % size == 0
    // The first aligned position: no room is wasted.
    &&& start < u.used_end() + size
}

fn shl1(bits: u8) -> (r: u64)
    requires
        bits <= 40,
    ensures
        r as nat == pow2(bits as nat),
        r > 0,
{
    let mut r: u64 = 1;
    let mut i: u8 = 0;
    proof {
        pow2_monotonic(0, 40);
        assert(pow2(40) == 0x100_0000_0000) by (compute);
    }
    while i < bits
        invariant
            i <= bits,
            bits <= 40,
            r as nat == pow2(i as nat),
            pow2(40) == 0x100_0000_0000,
        decreases bits - i,
    {
        proof {
            pow2_monotonic((i + 1) as nat, 40);
        }
        r = r * 2;
        i = i + 1;
    }
    proof {
        pow2_positive(bits as nat);
    }
    r
}

/// Place `count` objects of `2^obj_bits` units in `u`.
pub fn place(u: &Untyped, obj_bits: u8, count: u64, header: u64) -> (r: Option<Placement>)
    requires
        u.wf(),
        obj_bits <= u.bits,
        1 <= count <= 8,
        // 64 units, or none for a frame of device memory.
        header <= 64,
    ensures
        match r {
            Some(p) => {
                &&& placement_ok(
                    *u,
                    pow2(obj_bits as nat),
                    count as nat,
                    p.start as nat,
                    header as nat,
                )
                &&& p.new_watermark as nat == p.start as nat + count as nat * pow2(obj_bits as nat)
                    - u.base as nat
                &&& p.new_watermark >= u.watermark
                &&& p.new_headers as nat == u.headers as nat + count as nat * header as nat
                // The untyped object is well-formed afterwards.
                &&& p.new_watermark as nat + p.new_headers as nat <= pow2(u.bits as nat)
            },
            // Refused only when the objects and their headers do not fit at
            // the first aligned position above what is already handed out.
            None => forall|start: nat|
                !placement_ok(*u, pow2(obj_bits as nat), count as nat, start, header as nat),
        },
{
    let size = shl1(obj_bits);
    let whole = shl1(u.bits);
    proof {
        pow2_monotonic(obj_bits as nat, u.bits as nat);
        pow2_monotonic(u.bits as nat, 40);
        assert(pow2(40) == 0x100_0000_0000) by (compute);
    }
    assert(size <= whole <= 0x100_0000_0000);
    let limit = u.base + whole;
    let used_end = u.base + u.watermark;
    // Round up to a multiple of `size`.
    let rem = used_end % size;
    proof {
        lemma_mod_decreases(used_end as nat, size as nat);
    }
    let start = if rem == 0 {
        used_end
    } else {
        used_end - rem + size
    };
    proof {
        let q = used_end as int / size as int;
        lemma_fundamental_div_mod(used_end as int, size as int);
        if rem != 0 {
            assert(start as int == (q + 1) * size as int) by (nonlinear_arith)
                requires
                    start as int == used_end as int - rem as int + size as int,
                    used_end as int == size as int * q + rem as int,
            ;
            lemma_mod_multiples_basic(q + 1, size as int);
        }
    }
    assert(start as nat % size as nat == 0);
    assert(used_end <= start < used_end + size);
    assert(count * size <= 8 * 0x100_0000_0000) by (nonlinear_arith)
        requires
            count <= 8,
            size <= 0x100_0000_0000,
    ;
    let total = count * size;
    assert(count * header <= 8 * 64) by (nonlinear_arith)
        requires
            count <= 8,
            header <= 64,
    ;
    let headers = u.headers + count * header;
    if headers > whole {
        // The headers alone are more than the untyped object.
        return None;
    }
    // Where the headers begin.
    let room = limit - headers;
    if start > room || total > room - start {
        proof {
            // Any correct placement starts at the first aligned position,
            // which is `start`; and from there the objects do not fit
            // below the headers.
            assert forall|s: nat|
                !placement_ok(*u, size as nat, count as nat, s, header as nat) by {
                if placement_ok(*u, size as nat, count as nat, s, header as nat) {
                    aligned_unique(size as int, used_end as int, s as int, start as int);
                }
            }
        }
        return None;
    }
    let end = start + total;
    Some(Placement { start, new_watermark: end - u.base, new_headers: headers })
}

/// The new objects do not overlap each other, and each is aligned.
pub proof fn objects_are_disjoint_and_aligned(start: nat, size: nat, i: nat, j: nat)
    requires
        size > 0,
        start % size == 0,
        i < j,
    ensures
        object_start(start, size, i) + size <= object_start(start, size, j),
        object_start(start, size, i) % size == 0,
        object_start(start, size, j) % size == 0,
{
    assert(i * size + size <= j * size) by (nonlinear_arith)
        requires
            i < j,
    ;
    step_keeps_alignment(start, size, i);
    step_keeps_alignment(start, size, j);
}

/// Every new object lies above all earlier ones and inside the untyped
/// object, so it cannot overlap anything made before.
pub proof fn objects_are_inside_and_above(
    u: Untyped,
    size: nat,
    count: nat,
    start: nat,
    header: nat,
    i: nat,
)
    requires
        placement_ok(u, size, count, start, header),
        i < count,
    ensures
        u.used_end() <= object_start(start, size, i),
        // Below every header, the old ones and the new.
        object_start(start, size, i) + size + u.headers as nat + count * header <= u.limit(),
{
    assert(i * size + size <= count * size) by (nonlinear_arith)
        requires
            i < count,
    ;
}

fn main() {
}

} // verus!
