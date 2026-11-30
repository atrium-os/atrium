//! Document properties, editing restrictions, Mark as Final, and metadata helpers.

use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum byte length of a single document property value.
pub const MAX_PROP: usize = 4096;
/// Maximum byte length of alt text on a picture or shape.
pub const MAX_ALT_TEXT: usize = 1024;
/// Maximum byte length of a mail merge field name.
pub const MAX_MERGE_FIELD: usize = 128;

/// Document-level metadata and protection state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct DocProps {
    pub title: String,
    pub subject: String,
    pub author: String,
    pub keywords: String,
    pub category: String,
    pub comments: String,
    /// When true, the document is marked as final (read-only notice; user can still unmark).
    pub marked_final: bool,
    /// Active editing restriction (none when `None`).
    pub protection: Option<EditRestriction>,
}

/// Property field descriptors `(key, label)`.
pub const PROP_FIELDS: &[(&str, &str)] = &[
    ("title", "Title"),
    ("subject", "Subject"),
    ("author", "Author"),
    ("keywords", "Keywords"),
    ("category", "Category"),
    ("comments", "Comments"),
];

impl DocProps {
    pub fn is_empty(&self) -> bool {
        self.title.is_empty()
            && self.subject.is_empty()
            && self.author.is_empty()
            && self.keywords.is_empty()
            && self.category.is_empty()
            && self.comments.is_empty()
            && !self.marked_final
            && self.protection.is_none()
    }

    /// True if direct text editing is blocked by Mark as Final or a protection mode.
    pub fn blocks_text_edits(&self) -> bool {
        self.marked_final
            || matches!(
                self.protection.as_ref().map(|p| p.mode),
                Some(RestrictionMode::ReadOnly | RestrictionMode::CommentsOnly)
            )
    }

    /// True if all edits must be tracked changes.
    pub fn forces_tracked_changes(&self) -> bool {
        !self.blocks_text_edits()
            && self.protection.as_ref().is_some_and(|p| p.mode == RestrictionMode::TrackedChangesOnly)
    }

    /// True if adding/editing comments is permitted.
    pub fn allows_comments(&self) -> bool {
        !self.marked_final && !self.protection.as_ref().is_some_and(|p| p.mode == RestrictionMode::ReadOnly)
    }

    pub fn field(&self, key: &str) -> &str {
        match key {
            "title" => &self.title,
            "subject" => &self.subject,
            "author" => &self.author,
            "keywords" => &self.keywords,
            "category" => &self.category,
            "comments" => &self.comments,
            _ => "",
        }
    }

    pub fn set_field(&mut self, key: &str, value: &str) -> bool {
        let cleaned = clean_prop(value, key == "comments");
        match key {
            "title" => self.title = cleaned,
            "subject" => self.subject = cleaned,
            "author" => self.author = cleaned,
            "keywords" => self.keywords = cleaned,
            "category" => self.category = cleaned,
            "comments" => self.comments = cleaned,
            _ => return false,
        }
        true
    }

    /// Returns a sanitized, bounded copy safe for persistence and wire codecs.
    pub fn bounded(&self) -> Self {
        Self {
            title: clean_prop(&self.title, false),
            subject: clean_prop(&self.subject, false),
            author: clean_prop(&self.author, false),
            keywords: clean_prop(&self.keywords, false),
            category: clean_prop(&self.category, false),
            comments: clean_prop(&self.comments, true),
            marked_final: self.marked_final,
            protection: self.protection.clone().map(|p| p.normalized()),
        }
    }
}

/// How an active Restrict Editing lock constrains document operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum RestrictionMode {
    #[default]
    ReadOnly = 0,
    TrackedChangesOnly = 1,
    CommentsOnly = 2,
}

impl RestrictionMode {
    pub const ALL: [Self; 3] = [Self::ReadOnly, Self::TrackedChangesOnly, Self::CommentsOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "No changes (Read only)",
            Self::TrackedChangesOnly => "Tracked changes only",
            Self::CommentsOnly => "Comments only",
        }
    }

    pub fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::ReadOnly),
            1 => Some(Self::TrackedChangesOnly),
            2 => Some(Self::CommentsOnly),
            _ => None,
        }
    }
}

/// Document editing restriction with optional salted SHA-256 password verifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EditRestriction {
    pub mode: RestrictionMode,
    pub verifier: Option<PasswordVerifier>,
}

/// Salted SHA-256 verifier for editing restriction unlock.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PasswordVerifier {
    pub salt: [u8; 16],
    pub hash: [u8; 32],
}

impl EditRestriction {
    pub fn new(mode: RestrictionMode, password: Option<&str>) -> Self {
        let verifier = password.filter(|p| !p.is_empty()).map(PasswordVerifier::from_password);
        Self { mode, verifier }
    }

    pub fn with_salt(mode: RestrictionMode, password: &str, salt: [u8; 16]) -> Self {
        Self { mode, verifier: Some(PasswordVerifier::with_salt(password, salt)) }
    }

    pub fn has_password(&self) -> bool {
        self.verifier.is_some()
    }

    pub fn verify(&self, password: &str) -> bool {
        match &self.verifier {
            None => true,
            Some(v) => v.verify(password),
        }
    }

    pub fn normalized(self) -> Self {
        self
    }
}

impl PasswordVerifier {
    pub fn from_password(password: &str) -> Self {
        Self::with_salt(password, make_salt())
    }

    pub fn with_salt(password: &str, salt: [u8; 16]) -> Self {
        Self { salt, hash: hash_password(&salt, password) }
    }

    pub fn verify(&self, password: &str) -> bool {
        let candidate = hash_password(&self.salt, password);
        let mut diff = 0u8;
        for (a, b) in candidate.iter().zip(self.hash.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }
}

fn make_salt() -> [u8; 16] {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut seed = [0u8; 32];
    seed[..16].copy_from_slice(&nanos.to_le_bytes());
    seed[16..24].copy_from_slice(&c.to_le_bytes());
    seed[24..32].copy_from_slice(&(std::process::id() as u64).to_le_bytes());
    let digest = sha256(&seed);
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&digest[..16]);
    salt
}

fn hash_password(salt: &[u8; 16], password: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(salt.len() + password.len());
    input.extend_from_slice(salt);
    input.extend_from_slice(password.as_bytes());
    let mut h = sha256(&input);
    // Iterative stretching for offline brute-force resistance while staying snappy.
    for i in 0u32..1000 {
        let mut buf = [0u8; 52];
        buf[..32].copy_from_slice(&h);
        buf[32..48].copy_from_slice(salt);
        buf[48..52].copy_from_slice(&i.to_le_bytes());
        h = sha256(&buf);
    }
    h
}

pub fn clean_prop(s: &str, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_PROP));
    for ch in s.chars() {
        if ch.is_control() && !(allow_newlines && (ch == '\n' || ch == '\t')) {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_PROP {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

pub fn clean_alt(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_ALT_TEXT));
    for ch in s.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_ALT_TEXT {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

pub fn merge_field_name_ok(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.len() <= MAX_MERGE_FIELD && !t.chars().any(|c| c.is_control() || c == '«' || c == '»')
}

/// Pure-Rust SHA-256 (FIPS 180-4) with zero external crate dependencies.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        let d = sha256(b"abc");
        let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn restriction_password_verifies_only_exact_match() {
        let r = EditRestriction::new(RestrictionMode::ReadOnly, Some("s3cr3t"));
        assert!(r.has_password());
        assert!(r.verify("s3cr3t"));
        assert!(!r.verify("wrong"));
        assert!(!r.verify(""));
    }

    #[test]
    fn docprops_bounds_and_modes() {
        let mut p = DocProps::default();
        assert!(p.is_empty());
        p.set_field("title", &"x".repeat(5000));
        assert_eq!(p.title.len(), MAX_PROP);
        p.marked_final = true;
        assert!(p.blocks_text_edits());
        assert!(!p.allows_comments());
        p.marked_final = false;
        p.protection = Some(EditRestriction::new(RestrictionMode::TrackedChangesOnly, None));
        assert!(p.forces_tracked_changes());
        assert!(!p.blocks_text_edits());
        assert!(p.allows_comments());
    }
}
