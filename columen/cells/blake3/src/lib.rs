//! BLAKE3's hash (the BLAKE3 paper, §2), of bytes that are all there. No
//! keys and no longer outputs: nothing here needs them.
#![cfg_attr(not(test), no_std)]

/// How many bytes a hash has.
pub const LENGTH: usize = 32;

const BLOCK: usize = 64;
const CHUNK: usize = 1024;

/// Flags (Table 3).
const CHUNK_START: u32 = 1;
const CHUNK_END: u32 = 2;
const PARENT: u32 = 4;
const ROOT: u32 = 8;

/// Table 1, which is the first half of SHA-256's.
const IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// A length of 2^64 bytes has a tree of 54 levels.
const LEVELS: usize = 54;

type Value = [u32; 8];

/// The hash of these bytes.
#[must_use]
pub fn hash(bytes: &[u8]) -> [u8; LENGTH] {
    // The values of the full trees to the left of the chunk at hand, the
    // largest first. There is one for each bit of the chunk's number.
    let mut left = [[0u32; 8]; LEVELS];
    let mut held = 0usize;
    let mut number = 0u64;
    let mut rest = bytes;
    while let Some((chunk, more)) = rest.split_at_checked(CHUNK).filter(|(_, m)| !m.is_empty()) {
        let mut value = last_of_chunk(chunk, number).value();
        number = number.wrapping_add(1);
        // Each tree that is full with this one becomes one of twice the
        // size.
        for _ in 0..number.trailing_zeros() {
            held = held.saturating_sub(1);
            let before = left.get(held).copied().unwrap_or_default();
            value = parent(&before, &value).value();
        }
        if let Some(place) = left.get_mut(held) {
            *place = value;
        }
        held = held.saturating_add(1);
        rest = more;
    }
    // The last chunk is not full or has nothing behind it.
    let mut last = last_of_chunk(rest, number);
    for before in left.iter().take(held).rev() {
        last = parent(before, &last.value());
    }
    last.flags |= ROOT;
    let mut hash = [0u8; LENGTH];
    for (to, word) in hash.as_chunks_mut::<4>().0.iter_mut().zip(last.value()) {
        *to = word.to_le_bytes();
    }
    hash
}

/// What goes into the last compression of a chunk or a parent. Only the
/// root's is told that it is the root.
struct Last {
    value: Value,
    block: [u32; 16],
    number: u64,
    length: u32,
    flags: u32,
}

impl Last {
    fn value(&self) -> Value {
        compress(
            &self.value,
            &self.block,
            self.number,
            self.length,
            self.flags,
        )
    }
}

/// §2.4, up to its last block. An empty chunk has one block, of no bytes.
fn last_of_chunk(bytes: &[u8], number: u64) -> Last {
    let mut value = IV;
    let mut start = CHUNK_START;
    let mut rest = bytes;
    while let Some((block, more)) = rest.split_at_checked(BLOCK).filter(|(_, m)| !m.is_empty()) {
        value = compress(&value, &words(block), number, 64, start);
        start = 0;
        rest = more;
    }
    Last {
        value,
        block: words(rest),
        number,
        length: u32::try_from(rest.len()).unwrap_or(0),
        flags: start | CHUNK_END,
    }
}

/// §2.5.
fn parent(left: &Value, right: &Value) -> Last {
    let mut block = [0u32; 16];
    for (to, from) in block.iter_mut().zip(left.iter().chain(right)) {
        *to = *from;
    }
    Last {
        value: IV,
        block,
        number: 0,
        length: 64,
        flags: PARENT,
    }
}

/// A block's words. What is missing of it is noughts.
fn words(bytes: &[u8]) -> [u32; 16] {
    let mut words = [0u32; 16];
    let (whole, end) = bytes.as_chunks::<4>();
    for (to, from) in words.iter_mut().zip(whole) {
        *to = u32::from_le_bytes(*from);
    }
    let mut last = [0u8; 4];
    for (to, from) in last.iter_mut().zip(end) {
        *to = *from;
    }
    if let Some(word) = words.get_mut(whole.len()) {
        *word = u32::from_le_bytes(last);
    }
    words
}

/// §2.2, cut to the first half of what it gives.
#[inline]
fn compress(value: &Value, block: &[u32; 16], number: u64, length: u32, flags: u32) -> Value {
    let [h0, h1, h2, h3, h4, h5, h6, h7] = *value;
    let [i0, i1, i2, i3, ..] = IV;
    let low = u32::try_from(number & 0xffff_ffff).unwrap_or(0);
    let high = u32::try_from(number >> 32).unwrap_or(0);
    let mut a = [h0, h1, h2, h3];
    let mut b = [h4, h5, h6, h7];
    let mut c = [i0, i1, i2, i3];
    let mut d = [low, high, length, flags];
    let mut m = *block;
    for round in 0..7 {
        if round != 0 {
            // Table 2.
            let [m0, m1, m2, m3, m4, m5, m6, m7, m8, m9, m10, m11, m12, m13, m14, m15] = m;
            m = [
                m2, m6, m3, m10, m7, m0, m4, m13, m1, m11, m12, m5, m9, m14, m15, m8,
            ];
        }
        let [m0, m1, m2, m3, m4, m5, m6, m7, m8, m9, m10, m11, m12, m13, m14, m15] = m;
        // The columns, then the diagonals, as columns of rows that were
        // turned.
        quarters(
            &mut a,
            &mut b,
            &mut c,
            &mut d,
            [m0, m2, m4, m6],
            [m1, m3, m5, m7],
        );
        b.rotate_left(1);
        c.rotate_left(2);
        d.rotate_left(3);
        quarters(
            &mut a,
            &mut b,
            &mut c,
            &mut d,
            [m8, m10, m12, m14],
            [m9, m11, m13, m15],
        );
        b.rotate_right(1);
        c.rotate_right(2);
        d.rotate_right(3);
    }
    let mut out = [0u32; 8];
    let tops = a.into_iter().chain(b);
    for ((to, top), bottom) in out.iter_mut().zip(tops).zip(c.into_iter().chain(d)) {
        *to = top ^ bottom;
    }
    out
}

/// The function G on four columns.
#[inline]
fn quarters(
    a: &mut [u32; 4],
    b: &mut [u32; 4],
    c: &mut [u32; 4],
    d: &mut [u32; 4],
    first: [u32; 4],
    second: [u32; 4],
) {
    let columns = a.iter_mut().zip(b).zip(c).zip(d);
    for ((((a, b), c), d), (x, y)) in columns.zip(first.into_iter().zip(second)) {
        *a = a.wrapping_add(*b).wrapping_add(x);
        *d = (*d ^ *a).rotate_right(16);
        *c = c.wrapping_add(*d);
        *b = (*b ^ *c).rotate_right(12);
        *a = a.wrapping_add(*b).wrapping_add(y);
        *d = (*d ^ *a).rotate_right(8);
        *c = c.wrapping_add(*d);
        *b = (*b ^ *c).rotate_right(7);
    }
}

#[cfg(test)]
mod tests;
