//! Bytes in words, eight in each, the first one lowest.

/// Put bytes into words, the first of them as byte `at`. Whether there was
/// room for all.
#[must_use]
pub fn put(words: &mut [u64], at: usize, bytes: &[u8]) -> bool {
    let end = at.checked_add(bytes.len());
    if end.is_none_or(|end| end.div_ceil(8) > words.len()) {
        return false;
    }
    let (first, inside) = (at / 8, at % 8);
    let mut words = words.iter_mut().skip(first);
    let (head, rest) = bytes.split_at(bytes.len().min((8usize).saturating_sub(inside) % 8));
    if !head.is_empty() {
        if let Some(word) = words.next() {
            *word = with(*word, inside, head);
        }
    }
    let (whole, tail) = rest.as_chunks::<8>();
    for (from, word) in whole.iter().zip(&mut words) {
        *word = u64::from_le_bytes(*from);
    }
    if !tail.is_empty() {
        if let Some(word) = words.next() {
            *word = with(*word, 0, tail);
        }
    }
    true
}

/// This word, with these bytes in it from byte `at` on.
fn with(word: u64, at: usize, bytes: &[u8]) -> u64 {
    let mut all = word.to_le_bytes();
    for (to, from) in all.iter_mut().skip(at).zip(bytes) {
        *to = *from;
    }
    u64::from_le_bytes(all)
}

/// The bytes of these words, into `bytes`. Whether there were enough.
#[must_use]
pub fn take(words: &[u64], bytes: &mut [u8]) -> bool {
    if bytes.len().div_ceil(8) > words.len() {
        return false;
    }
    for (to, from) in bytes.chunks_mut(8).zip(words) {
        for (to, from) in to.iter_mut().zip(from.to_le_bytes()) {
            *to = from;
        }
    }
    true
}
