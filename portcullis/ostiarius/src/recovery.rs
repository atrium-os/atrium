//! First-boot recovery key generation, 6x5 Crockford base-32 encoding/parsing,
//! and deterministic 16 B -> 32 B HKDF-SHA256 expansion (`docs/spec/conditor.md`
//! §6.2, `docs/spec/tessera-encryption.md` §7.4).
//!
//! Layout of a formatted recovery code (`XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`):
//! - 128 bits of CSPRNG secret (`secret_16B`)
//! - 22-bit SHA-256 checksum: top 22 bits of `SHA256(b"tessera recovery code" || secret_16B)`
//! - 150 bits total = 30 symbols in Crockford base-32 (`0123456789ABCDEFGHJKMNPQRSTVWXYZ`),
//!   grouped as 6 groups of 5 characters separated by `-`.
//!
//! Because `arcad`'s `V_CREATE` (`create_with_recovery`) and `V_RECOVER` take a
//! 32-byte recovery key directly (`arca/arcad/src/client.rs`), `secret_16B` is
//! deterministically expanded via RFC 5869 HKDF-SHA256:
//!   `HKDF-SHA256(salt = b"", ikm = secret_16B, info = b"atrium/vestibulum/recovery-key/v1")`
//!
//! All secret buffers are explicitly zeroized on drop using volatile writes plus
//! a full compiler fence so the optimizer cannot elide scrubbing.

use core::fmt;
use core::ptr;
use core::sync::atomic::{compiler_fence, Ordering};

/// Length of the raw random recovery secret in bytes (128 bits).
pub const RECOVERY_SECRET_LEN: usize = 16;
/// Length of the expanded 256-bit recovery key passed to `arcad`.
pub const RECOVERY_KEY_LEN: usize = 32;
/// Canonical formatted code length: 6 groups of 5 chars + 5 dashes.
pub const RECOVERY_CODE_LEN: usize = 35;
/// Hard upper bound on untrusted input string length accepted by the parser.
pub const MAX_CODE_INPUT_BYTES: usize = 128;
/// Domain-separation info string for 16 B -> 32 B HKDF-SHA256 expansion
/// (`docs/spec/conditor.md` §6.2).
pub const RECOVERY_KEY_HKDF_INFO: &[u8] = b"atrium/vestibulum/recovery-key/v1";

const CHECKSUM_DOMAIN: &[u8] = b"tessera recovery code";
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const SYMBOL_COUNT: usize = 30;
const SHA256_BLOCK_LEN: usize = 64;
const SHA256_DIGEST_LEN: usize = 32;
const HKDF_MAX_OKM_LEN: usize = 255 * SHA256_DIGEST_LEN;

/// Errors returned while generating, parsing, or expanding recovery keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryError {
    /// OS CSPRNG failed to produce random bytes.
    Rng(String),
    /// Input code exceeded [`MAX_CODE_INPUT_BYTES`].
    InputTooLong,
    /// Input contained a character outside Crockford base-32 (plus `-` and space).
    InvalidCharacter,
    /// Input did not contain exactly 30 Crockford base-32 symbols.
    InvalidLength,
    /// The 22-bit SHA-256 checksum did not match the decoded 128-bit secret.
    InvalidChecksum,
    /// Requested HKDF output length exceeded RFC 5869 maximum (`255 * 32` bytes).
    OutputTooLong,
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecoveryError::Rng(msg) => write!(f, "CSPRNG failure: {msg}"),
            RecoveryError::InputTooLong => write!(f, "recovery code input exceeds maximum length"),
            RecoveryError::InvalidCharacter => write!(f, "recovery code contains an invalid character"),
            RecoveryError::InvalidLength => write!(f, "recovery code must contain exactly 30 base-32 symbols"),
            RecoveryError::InvalidChecksum => write!(f, "recovery code checksum mismatch"),
            RecoveryError::OutputTooLong => write!(f, "HKDF output length exceeds maximum"),
        }
    }
}

impl std::error::Error for RecoveryError {}

/// Scrub `buf` with volatile byte stores and a `SeqCst` compiler fence so
/// dead-store elimination cannot remove secret clearing.
pub fn zeroize_bytes(buf: &mut [u8]) {
    let ptr = buf.as_mut_ptr();
    for i in 0..buf.len() {
        // SAFETY: `ptr` comes from `&mut [u8]`, so `ptr.add(i)` is in bounds,
        // valid for writes, properly aligned for `u8`, and exclusively borrowed
        // for the duration of this loop.
        unsafe {
            ptr::write_volatile(ptr.add(i), 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Fill `buf` from the OS CSPRNG.
pub fn fill_random(buf: &mut [u8]) -> Result<(), RecoveryError> {
    if buf.is_empty() {
        return Ok(());
    }
    #[cfg(any(
        target_os = "freebsd",
        target_os = "macos",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // SAFETY: `buf.as_mut_ptr()` points to `buf.len()` valid, writable bytes
        // exclusively owned by `&mut [u8]`; `arc4random_buf` fills them in place
        // and cannot fail.
        unsafe {
            libc::arc4random_buf(buf.as_mut_ptr().cast::<libc::c_void>(), buf.len());
        }
        Ok(())
    }
    #[cfg(not(any(
        target_os = "freebsd",
        target_os = "macos",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|e| RecoveryError::Rng(format!("open /dev/urandom: {e}")))?;
        f.read_exact(buf)
            .map_err(|e| RecoveryError::Rng(format!("read /dev/urandom: {e}")))?;
        Ok(())
    }
}

/// 16-byte raw recovery secret (`secret_16B`), automatically zeroized on drop.
pub struct RecoverySecret([u8; RECOVERY_SECRET_LEN]);

impl RecoverySecret {
    /// Generate a fresh 128-bit secret from the OS CSPRNG.
    pub fn generate() -> Result<Self, RecoveryError> {
        let mut bytes = [0u8; RECOVERY_SECRET_LEN];
        if let Err(e) = fill_random(&mut bytes) {
            zeroize_bytes(&mut bytes);
            return Err(e);
        }
        Ok(Self(bytes))
    }

    /// Wrap an existing 16-byte secret (zeroized when dropped).
    pub fn from_bytes(bytes: [u8; RECOVERY_SECRET_LEN]) -> Self {
        Self(bytes)
    }

    /// Borrow the 16 secret bytes.
    pub fn as_bytes(&self) -> &[u8; RECOVERY_SECRET_LEN] {
        &self.0
    }

    /// Format as `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX` (zeroized on drop).
    pub fn encode_code(&self) -> RecoveryCode {
        RecoveryCode(encode_recovery_code(&self.0))
    }

    /// Deterministically expand into the 32-byte `arcad` recovery key.
    pub fn derive_key(&self) -> RecoveryKey {
        derive_recovery_key(&self.0)
    }
}

impl Drop for RecoverySecret {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl fmt::Debug for RecoverySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoverySecret(<redacted>)")
    }
}

/// 32-byte derived Vestibulum/Arca recovery key, automatically zeroized on drop.
pub struct RecoveryKey([u8; RECOVERY_KEY_LEN]);

impl RecoveryKey {
    /// Wrap an existing 32-byte key (zeroized when dropped).
    pub fn from_bytes(bytes: [u8; RECOVERY_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Borrow the 32 derived key bytes.
    pub fn as_bytes(&self) -> &[u8; RECOVERY_KEY_LEN] {
        &self.0
    }
}

impl Drop for RecoveryKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl fmt::Debug for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryKey(<redacted>)")
    }
}

/// Formatted 6x5 Crockford base-32 recovery code, automatically zeroized on drop.
pub struct RecoveryCode(String);

impl RecoveryCode {
    /// Borrow the formatted `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for RecoveryCode {
    fn drop(&mut self) {
        // SAFETY: Overwriting a `String`'s backing buffer with ASCII NUL (`0x00`)
        // preserves valid UTF-8 invariant, and `self` is being dropped immediately.
        let bytes = unsafe { self.0.as_bytes_mut() };
        zeroize_bytes(bytes);
    }
}

impl fmt::Debug for RecoveryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryCode(<redacted>)")
    }
}

/// Output of first-boot recovery key generation: the formatted 6x5 code for the
/// `RecoveryKeyCard` and the derived 32-byte key for `arcad`'s `V_CREATE`.
pub struct GeneratedRecovery {
    pub code: RecoveryCode,
    pub key: RecoveryKey,
}

impl GeneratedRecovery {
    /// Generate a fresh 16-byte CSPRNG secret, format its 6x5 Crockford code,
    /// derive its 32-byte HKDF-SHA256 recovery key, and drop/zeroize the raw
    /// 16-byte secret.
    pub fn generate() -> Result<Self, RecoveryError> {
        let secret = RecoverySecret::generate()?;
        let code = secret.encode_code();
        let key = secret.derive_key();
        drop(secret);
        Ok(Self { code, key })
    }
}

impl fmt::Debug for GeneratedRecovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GeneratedRecovery(<redacted>)")
    }
}

fn recovery_checksum(secret: &[u8; RECOVERY_SECRET_LEN]) -> u32 {
    let mut hasher = Sha256::new();
    hasher.update(CHECKSUM_DOMAIN);
    hasher.update(secret);
    let mut digest = hasher.finalize();
    let ck = u32::from_be_bytes([0, digest[0], digest[1], digest[2]]) >> 2;
    zeroize_bytes(&mut digest);
    ck
}

/// Format a 16-byte recovery secret as `XXXXX-XXXXX-XXXXX-XXXXX-XXXXX-XXXXX`
/// (6 groups of 5 Crockford base-32 characters covering 128 secret bits + 22
/// checksum bits), matching `arca/arcad/src/recovery.rs`.
pub fn encode_recovery_code(secret: &[u8; RECOVERY_SECRET_LEN]) -> String {
    let mut bits = u128::from_be_bytes(*secret);
    let ck = recovery_checksum(secret);
    let mut symbols = [0u8; SYMBOL_COUNT];
    let mut sym_idx = 0usize;
    let mut acc: u32 = 0;
    let mut n_bits: u32 = 0;

    for _ in 0..128 {
        acc = (acc << 1) | ((bits >> 127) as u32);
        bits <<= 1;
        n_bits += 1;
        if n_bits == 5 {
            symbols[sym_idx] = ALPHABET[(acc & 0x1f) as usize];
            sym_idx += 1;
            acc = 0;
            n_bits = 0;
        }
    }
    for i in (0..22).rev() {
        acc = (acc << 1) | ((ck >> i) & 1);
        n_bits += 1;
        if n_bits == 5 {
            symbols[sym_idx] = ALPHABET[(acc & 0x1f) as usize];
            sym_idx += 1;
            acc = 0;
            n_bits = 0;
        }
    }
    debug_assert_eq!(n_bits, 0);
    debug_assert_eq!(sym_idx, SYMBOL_COUNT);

    let mut out = String::with_capacity(RECOVERY_CODE_LEN);
    for (i, &ch) in symbols.iter().enumerate() {
        if i > 0 && i % 5 == 0 {
            out.push('-');
        }
        out.push(ch as char);
    }
    zeroize_bytes(&mut symbols);
    out
}

pub(crate) fn decode_crockford_byte(byte: u8) -> Option<u8> {
    let upper = byte.to_ascii_uppercase();
    let canonical = match upper {
        b'O' => b'0',
        b'I' | b'L' => b'1',
        c => c,
    };
    ALPHABET.iter().position(|&a| a == canonical).map(|p| p as u8)
}

/// Parse a user-entered 6x5 Crockford base-32 recovery code (case-insensitive,
/// ignoring `-` and ASCII spaces, mapping `O -> 0` and `I`/`L` -> `1`) and
/// verify its 22-bit SHA-256 checksum. Bounded and panic-free on hostile input.
pub fn decode_recovery_code(input: &str) -> Result<RecoverySecret, RecoveryError> {
    if input.len() > MAX_CODE_INPUT_BYTES {
        return Err(RecoveryError::InputTooLong);
    }

    let mut vals = [0u8; SYMBOL_COUNT];
    let mut count = 0usize;

    for &b in input.as_bytes() {
        if !b.is_ascii() {
            zeroize_bytes(&mut vals);
            return Err(RecoveryError::InvalidCharacter);
        }
        if b == b'-' || b == b' ' {
            continue;
        }
        let Some(v) = decode_crockford_byte(b) else {
            zeroize_bytes(&mut vals);
            return Err(RecoveryError::InvalidCharacter);
        };
        if count >= SYMBOL_COUNT {
            zeroize_bytes(&mut vals);
            return Err(RecoveryError::InvalidLength);
        }
        vals[count] = v;
        count += 1;
    }

    if count != SYMBOL_COUNT {
        zeroize_bytes(&mut vals);
        return Err(RecoveryError::InvalidLength);
    }

    let mut bits: u128 = 0;
    let mut ck: u32 = 0;
    let mut bit_idx = 0usize;
    for &v in &vals {
        for shift in (0..5).rev() {
            let bit = ((v >> shift) & 1) as u32;
            if bit_idx < 128 {
                bits = (bits << 1) | u128::from(bit);
            } else {
                ck = (ck << 1) | bit;
            }
            bit_idx += 1;
        }
    }
    zeroize_bytes(&mut vals);

    let mut secret = bits.to_be_bytes();
    let expected = recovery_checksum(&secret);
    // Constant-time equality on the 22-bit checksum.
    let diff = expected ^ ck;
    if diff != 0 {
        zeroize_bytes(&mut secret);
        return Err(RecoveryError::InvalidChecksum);
    }
    Ok(RecoverySecret(secret))
}

/// Deterministically expand `secret_16B` into the 32-byte Vestibulum/Arca
/// recovery key per `docs/spec/conditor.md` §6.2:
/// `HKDF-SHA256(salt = b"", ikm = secret_16B, info = b"atrium/vestibulum/recovery-key/v1")`.
pub fn derive_recovery_key(secret: &[u8; RECOVERY_SECRET_LEN]) -> RecoveryKey {
    let mut out = [0u8; RECOVERY_KEY_LEN];
    // Output is 32 bytes (<= 255 * 32), so hkdf_sha256 is infallible here.
    let _ = hkdf_sha256(b"", secret, RECOVERY_KEY_HKDF_INFO, &mut out);
    RecoveryKey(out)
}

/// Parse a formatted 6x5 Crockford recovery code, verify its checksum, and
/// derive the 32-byte `arcad` recovery key. Intermediate secret bytes are
/// zeroized before returning.
pub fn derive_recovery_key_from_code(code: &str) -> Result<RecoveryKey, RecoveryError> {
    let secret = decode_recovery_code(code)?;
    let key = secret.derive_key();
    drop(secret);
    Ok(key)
}

/// RFC 5869 HKDF-SHA256 (`Extract` + `Expand`).
pub fn hkdf_sha256(
    salt: &[u8],
    ikm: &[u8],
    info: &[u8],
    okm: &mut [u8],
) -> Result<(), RecoveryError> {
    if okm.len() > HKDF_MAX_OKM_LEN {
        return Err(RecoveryError::OutputTooLong);
    }
    let mut prk = hkdf_sha256_extract(salt, ikm);
    let res = hkdf_sha256_expand(&prk, info, okm);
    zeroize_bytes(&mut prk);
    res
}

/// RFC 5869 §2.2 `HKDF-Extract(salt, IKM) -> PRK`.
pub fn hkdf_sha256_extract(salt: &[u8], ikm: &[u8]) -> [u8; SHA256_DIGEST_LEN] {
    let zero_salt = [0u8; SHA256_DIGEST_LEN];
    let effective_salt = if salt.is_empty() { &zero_salt[..] } else { salt };
    hmac_sha256(effective_salt, ikm)
}

/// RFC 5869 §2.3 `HKDF-Expand(PRK, info, L) -> OKM`.
pub fn hkdf_sha256_expand(
    prk: &[u8; SHA256_DIGEST_LEN],
    info: &[u8],
    okm: &mut [u8],
) -> Result<(), RecoveryError> {
    if okm.len() > HKDF_MAX_OKM_LEN {
        return Err(RecoveryError::OutputTooLong);
    }
    if okm.is_empty() {
        return Ok(());
    }

    let mut t_prev = [0u8; SHA256_DIGEST_LEN];
    let mut has_prev = false;
    let mut written = 0usize;
    let mut counter: u8 = 1;

    while written < okm.len() {
        let mut mac = HmacSha256::new(prk);
        if has_prev {
            mac.update(&t_prev);
        }
        mac.update(info);
        mac.update(&[counter]);
        t_prev = mac.finalize();
        has_prev = true;

        let take = (okm.len() - written).min(SHA256_DIGEST_LEN);
        okm[written..written + take].copy_from_slice(&t_prev[..take]);
        written += take;

        if written < okm.len() {
            counter = counter.checked_add(1).ok_or(RecoveryError::OutputTooLong)?;
        }
    }

    zeroize_bytes(&mut t_prev);
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency FIPS 180-4 SHA-256 and RFC 2104 HMAC-SHA256
// ---------------------------------------------------------------------------

struct Sha256 {
    state: [u32; 8],
    block: [u8; SHA256_BLOCK_LEN],
    block_len: usize,
    total_len: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
        0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
        0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
        0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
        0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
        0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
        0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
        0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
        0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
        0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];

    fn new() -> Self {
        Self {
            state: Self::H0,
            block: [0u8; SHA256_BLOCK_LEN],
            block_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.block_len > 0 {
            let need = SHA256_BLOCK_LEN - self.block_len;
            let take = need.min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == SHA256_BLOCK_LEN {
                let mut blk = self.block;
                self.compress(&blk);
                zeroize_bytes(&mut blk);
                self.block_len = 0;
            }
        }

        while data.len() >= SHA256_BLOCK_LEN {
            let mut blk = [0u8; SHA256_BLOCK_LEN];
            blk.copy_from_slice(&data[..SHA256_BLOCK_LEN]);
            self.compress(&blk);
            zeroize_bytes(&mut blk);
            data = &data[SHA256_BLOCK_LEN..];
        }

        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; SHA256_BLOCK_LEN]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            let off = i * 4;
            w[i] = u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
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

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);

        // Scrub expanded message schedule words.
        for slot in &mut w {
            // SAFETY: `slot` is an exclusively borrowed local `u32`.
            unsafe {
                ptr::write_volatile(slot, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }

    fn finalize(mut self) -> [u8; SHA256_DIGEST_LEN] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            self.block[self.block_len..SHA256_BLOCK_LEN].fill(0);
            let mut blk = self.block;
            self.compress(&blk);
            zeroize_bytes(&mut blk);
            self.block_len = 0;
        }

        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let mut blk = self.block;
        self.compress(&blk);
        zeroize_bytes(&mut blk);

        let mut out = [0u8; SHA256_DIGEST_LEN];
        for (i, &word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.block);
        for slot in &mut self.state {
            // SAFETY: `slot` is an exclusively borrowed field of `self` during drop.
            unsafe {
                ptr::write_volatile(slot, 0);
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

struct HmacSha256 {
    inner: Sha256,
    o_key_pad: [u8; SHA256_BLOCK_LEN],
}

impl HmacSha256 {
    fn new(key: &[u8]) -> Self {
        let mut key_block = [0u8; SHA256_BLOCK_LEN];
        if key.len() > SHA256_BLOCK_LEN {
            let mut h = Sha256::new();
            h.update(key);
            let mut digest = h.finalize();
            key_block[..SHA256_DIGEST_LEN].copy_from_slice(&digest);
            zeroize_bytes(&mut digest);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }

        let mut i_key_pad = [0x36u8; SHA256_BLOCK_LEN];
        let mut o_key_pad = [0x5cu8; SHA256_BLOCK_LEN];
        for i in 0..SHA256_BLOCK_LEN {
            i_key_pad[i] ^= key_block[i];
            o_key_pad[i] ^= key_block[i];
        }
        zeroize_bytes(&mut key_block);

        let mut inner = Sha256::new();
        inner.update(&i_key_pad);
        zeroize_bytes(&mut i_key_pad);

        Self { inner, o_key_pad }
    }

    fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    fn finalize(mut self) -> [u8; SHA256_DIGEST_LEN] {
        // Take inner hash while leaving a clean state for Drop.
        let inner = std::mem::replace(&mut self.inner, Sha256::new());
        let mut inner_hash = inner.finalize();
        let mut outer = Sha256::new();
        outer.update(&self.o_key_pad);
        outer.update(&inner_hash);
        zeroize_bytes(&mut inner_hash);
        outer.finalize()
    }
}

impl Drop for HmacSha256 {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.o_key_pad);
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; SHA256_DIGEST_LEN] {
    let mut mac = HmacSha256::new(key);
    mac.update(data);
    mac.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn unhex(s: &str) -> Vec<u8> {
        assert_eq!(s.len() % 2, 0);
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.chunks_exact(2) {
            let hi = (pair[0] as char).to_digit(16).unwrap() as u8;
            let lo = (pair[1] as char).to_digit(16).unwrap() as u8;
            out.push((hi << 4) | lo);
        }
        out
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        let mut h = Sha256::new();
        h.update(b"");
        assert_eq!(
            hex(&h.finalize()),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(
            hex(&h.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let mut h = Sha256::new();
        h.update(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        assert_eq!(
            hex(&h.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn hkdf_sha256_matches_rfc5869_test_vectors() {
        // RFC 5869 Appendix A.1 — Test Case 1 (basic)
        let ikm1 = unhex("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        let salt1 = unhex("000102030405060708090a0b0c");
        let info1 = unhex("f0f1f2f3f4f5f6f7f8f9");
        let prk1 = hkdf_sha256_extract(&salt1, &ikm1);
        assert_eq!(
            hex(&prk1),
            "077709362c2e32df0ddc3f0dc47bba6390b6c73bb50f9c3122ec844ad7c2b3e5"
        );
        let mut okm1 = [0u8; 42];
        hkdf_sha256(&salt1, &ikm1, &info1, &mut okm1).unwrap();
        assert_eq!(
            hex(&okm1),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );

        // RFC 5869 Appendix A.2 — Test Case 2 (longer inputs/outputs, > 64 B key)
        let ikm2 = unhex(
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\
             202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f\
             404142434445464748494a4b4c4d4e4f",
        );
        let salt2 = unhex(
            "606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f\
             808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f\
             a0a1a2a3a4a5a6a7a8a9aaabacadaeaf",
        );
        let info2 = unhex(
            "b0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecf\
             d0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7e8e9eaebecedeeef\
             f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff",
        );
        let mut okm2 = [0u8; 82];
        hkdf_sha256(&salt2, &ikm2, &info2, &mut okm2).unwrap();
        assert_eq!(
            hex(&okm2),
            "b11e398dc80327a1c8e7f78c596a49344f012eda2d4efad8a050cc4c19afa97c\
             59045a99cac7827271cb41c65e590e09da3275600c2f09b8367793a9aca3db71\
             cc30c58179ec3e87c14c01d5c1f3434f1d87"
        );

        // RFC 5869 Appendix A.3 — Test Case 3 (zero-length salt & zero-length info)
        let prk3 = hkdf_sha256_extract(b"", &ikm1);
        assert_eq!(
            hex(&prk3),
            "19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04"
        );
        let mut okm3 = [0u8; 42];
        hkdf_sha256(b"", &ikm1, b"", &mut okm3).unwrap();
        assert_eq!(
            hex(&okm3),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8"
        );

        // Output length overflow rejected cleanly.
        let mut huge = vec![0u8; HKDF_MAX_OKM_LEN + 1];
        assert_eq!(
            hkdf_sha256(b"", &ikm1, b"", &mut huge),
            Err(RecoveryError::OutputTooLong)
        );
    }

    #[test]
    fn crockford_encode_decode_matches_arcad_and_tolerates_formatting() {
        let fixed = [0x5au8; 16];
        let code = encode_recovery_code(&fixed);
        assert_eq!(code.len(), RECOVERY_CODE_LEN);
        assert_eq!(code.split('-').count(), 6);
        assert!(code.split('-').all(|g| g.len() == 5));
        // Exact compatibility with arca/arcad/src/recovery.rs.
        assert_eq!(code, arcad::recovery::encode(&fixed));
        assert_eq!(decode_recovery_code(&code).unwrap().as_bytes(), &fixed);
        assert_eq!(arcad::recovery::decode(&code), Some(fixed));

        // Case-insensitivity, spaces, dashes, and Crockford ambiguity mapping (O->0, I/L->1).
        let spaced_lower = code.to_lowercase().replace('-', "  ");
        assert_eq!(decode_recovery_code(&spaced_lower).unwrap().as_bytes(), &fixed);
        let compact = code.replace('-', "");
        assert_eq!(decode_recovery_code(&compact).unwrap().as_bytes(), &fixed);
        let confused = code
            .replace('0', "o")
            .replace('1', "l");
        assert_eq!(decode_recovery_code(&confused).unwrap().as_bytes(), &fixed);
        let confused_i = code.replace('0', "O").replace('1', "I");
        assert_eq!(decode_recovery_code(&confused_i).unwrap().as_bytes(), &fixed);

        // 100 random secrets match arcad::recovery byte-for-byte.
        for _ in 0..100 {
            let secret = RecoverySecret::generate().unwrap();
            let c = secret.encode_code();
            assert_eq!(c.as_str(), arcad::recovery::encode(secret.as_bytes()));
            let decoded = decode_recovery_code(c.as_str()).unwrap();
            assert_eq!(decoded.as_bytes(), secret.as_bytes());
        }
    }

    #[test]
    fn crockford_rejects_typos_bad_chars_lengths_and_hostile_fuzz_inputs() {
        let secret = [0x42u8; 16];
        let valid = encode_recovery_code(&secret);

        // Every single symbol flip must fail checksum.
        let bytes = valid.as_bytes();
        for idx in 0..bytes.len() {
            if bytes[idx] == b'-' {
                continue;
            }
            let mut mutated = bytes.to_vec();
            mutated[idx] = if mutated[idx] == b'7' { b'8' } else { b'7' };
            let s = String::from_utf8(mutated).unwrap();
            assert_eq!(
                decode_recovery_code(&s).unwrap_err(),
                RecoveryError::InvalidChecksum,
                "position {idx} mutation must fail checksum"
            );
        }

        // Invalid lengths.
        assert_eq!(decode_recovery_code("").unwrap_err(), RecoveryError::InvalidLength);
        assert_eq!(decode_recovery_code("ABCDE").unwrap_err(), RecoveryError::InvalidLength);
        assert_eq!(
            decode_recovery_code(&format!("{valid}A")).unwrap_err(),
            RecoveryError::InvalidLength
        );
        assert_eq!(
            decode_recovery_code(&valid[..valid.len() - 1]).unwrap_err(),
            RecoveryError::InvalidLength
        );

        // Invalid characters ('U' is excluded from Crockford base-32, plus symbols/Unicode/NUL).
        let with_u = format!("U{}", &valid[1..]);
        assert_eq!(decode_recovery_code(&with_u).unwrap_err(), RecoveryError::InvalidCharacter);
        assert_eq!(
            decode_recovery_code("AAAAA-AAAAA-AAAAA-AAAAA-AAAAA-AAAA!").unwrap_err(),
            RecoveryError::InvalidCharacter
        );
        assert_eq!(
            decode_recovery_code("AAAAA-AAAAA-AAAAA-AAAAA-AAAAA-AAAA\0").unwrap_err(),
            RecoveryError::InvalidCharacter
        );
        assert_eq!(
            decode_recovery_code("ééééé-AAAAA-AAAAA-AAAAA-AAAAA-AAAAA").unwrap_err(),
            RecoveryError::InvalidCharacter
        );

        // Oversized hostile input rejected up front.
        let giant = "-".repeat(MAX_CODE_INPUT_BYTES + 1);
        assert_eq!(decode_recovery_code(&giant).unwrap_err(), RecoveryError::InputTooLong);

        // Deterministic pseudo-fuzz across malformed ASCII & UTF-8 strings: zero panics.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..500 {
            let len = (next() % 160) as usize;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                let c = (next() % 128) as u8 as char;
                s.push(c);
            }
            // Random noise must never panic and practically never pass checksum.
            let _ = decode_recovery_code(&s);
        }
    }

    #[test]
    fn derivation_is_deterministic_domain_separated_and_redacted() {
        let s1 = RecoverySecret::from_bytes([0x11u8; 16]);
        let s2 = RecoverySecret::from_bytes([0x12u8; 16]);
        let code1 = s1.encode_code();

        let k_from_secret = s1.derive_key();
        let k_from_code = derive_recovery_key_from_code(code1.as_str()).unwrap();
        let k_from_messy = derive_recovery_key_from_code(&code1.as_str().to_lowercase().replace('-', " ")).unwrap();
        assert_eq!(k_from_secret.as_bytes(), k_from_code.as_bytes());
        assert_eq!(k_from_secret.as_bytes(), k_from_messy.as_bytes());

        // Different secret yields different key.
        assert_ne!(k_from_secret.as_bytes(), s2.derive_key().as_bytes());

        // Verify exact HKDF-SHA256 formula with empty salt and spec info string.
        let mut expected = [0u8; 32];
        hkdf_sha256(b"", s1.as_bytes(), b"atrium/vestibulum/recovery-key/v1", &mut expected).unwrap();
        assert_eq!(k_from_secret.as_bytes(), &expected);

        // Debug output never leaks secret material.
        assert_eq!(format!("{s1:?}"), "RecoverySecret(<redacted>)");
        assert_eq!(format!("{k_from_secret:?}"), "RecoveryKey(<redacted>)");
        assert_eq!(format!("{code1:?}"), "RecoveryCode(<redacted>)");
    }

    #[test]
    fn zeroize_clears_buffers() {
        let mut buf = [0xAAu8; 32];
        zeroize_bytes(&mut buf);
        assert_eq!(buf, [0u8; 32]);
    }
}
