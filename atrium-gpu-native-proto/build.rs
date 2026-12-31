//! Build script that derives `SHADER_CACHE_COMPILER_BUILD_HASH` and
//! `SHADER_CACHE_COMPILER_VERSION` automatically from the full shader compiler
//! source tree so any compiler fix invalidates stale cross-boot on-disk ISA
//! without relying on a manually bumped constant.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const SCHEMA_EPOCH: &[u8] = b"atrium-shader-cache-compiler-v2\0";

const COMPILER_CRATES: &[&str] = &[
    "atrium-shader-compile",
    "atrium-rdna4-compiler",
    "atrium-rdna4-isa",
    "atrium-gir",
    "atrium-spv-frontend",
    "atrium-spv-ir",
];

fn main() {
    // Self-check FIPS 180-4 SHA-256 ("abc") so a broken digest can never ship.
    let abc = sha256(b"abc");
    assert_eq!(
        abc,
        [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ],
        "build.rs SHA-256 self-test failed"
    );

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .expect("atrium-gpu-native-proto must live inside the atrium repo root");

    println!("cargo:rerun-if-changed=build.rs");

    let mut inputs: Vec<(String, PathBuf)> = Vec::new();

    // Hash this crate's own manifest & shader ABI/wire definitions.
    for rel in ["Cargo.toml", "src/shader.rs"] {
        let p = manifest_dir.join(rel);
        assert!(
            p.is_file(),
            "missing expected protocol file for compiler build hash: {}",
            p.display()
        );
        println!("cargo:rerun-if-changed={}", p.display());
        inputs.push((format!("atrium-gpu-native-proto/{rel}"), p));
    }

    // Hash every compiler pipeline crate's Cargo.toml and src/**/*.rs.
    for krate in COMPILER_CRATES {
        let crate_dir = repo_root.join(krate);
        let cargo_toml = crate_dir.join("Cargo.toml");
        let src_dir = crate_dir.join("src");
        assert!(
            cargo_toml.is_file() && src_dir.is_dir(),
            "missing compiler crate `{krate}` at {} — update build.rs COMPILER_CRATES if moved",
            crate_dir.display()
        );
        println!("cargo:rerun-if-changed={}", cargo_toml.display());
        inputs.push((format!("{krate}/Cargo.toml"), cargo_toml));

        collect_rs_files(&src_dir, &crate_dir, krate, &mut inputs);
    }

    inputs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(SCHEMA_EPOCH);
    for (rel_key, path) in &inputs {
        let data = fs::read(path).unwrap_or_else(|e| {
            panic!(
                "failed reading {} for compiler build hash: {e}",
                path.display()
            )
        });
        hasher.update(&(rel_key.len() as u64).to_le_bytes());
        hasher.update(rel_key.as_bytes());
        hasher.update(&(data.len() as u64).to_le_bytes());
        hasher.update(&data);
    }
    let digest = hasher.finalize();

    let raw_ver = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let compiler_version = if raw_ver == 0 { 1 } else { raw_ver };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let generated = format!(
        "/// Build-time 256-bit SHA-256 digest of the Atrium shader compiler pipeline\n\
         /// (`atrium-shader-compile`, `atrium-rdna4-compiler`, `atrium-rdna4-isa`,\n\
         /// `atrium-gir`, `atrium-spv-frontend`, `atrium-spv-ir`, and\n\
         /// `atrium-gpu-native-proto/src/shader.rs`). Changes automatically on any\n\
         /// compiler source edit so stale cross-boot ISA entries are never reused\n\
         /// after a compiler fix.\n\
         pub const SHADER_CACHE_COMPILER_BUILD_HASH: [u8; 32] = {digest:?};\n\n\
         /// Non-zero 32-bit compiler build identifier derived automatically from\n\
         /// [`SHADER_CACHE_COMPILER_BUILD_HASH`] (first 4 little-endian bytes, clamped\n\
         /// non-zero). Mixed into source-hash shader cache keys alongside the full\n\
         /// 256-bit build hash.\n\
         pub const SHADER_CACHE_COMPILER_VERSION: u32 = {compiler_version:#010x}u32;\n"
    );
    fs::write(out_dir.join("compiler_build_hash.rs"), generated)
        .expect("write compiler_build_hash.rs");
}

fn collect_rs_files(
    dir: &Path,
    crate_dir: &Path,
    krate: &str,
    out: &mut Vec<(String, PathBuf)>,
) {
    // Watching the directory itself ensures newly added/removed files trigger a rerun.
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            collect_rs_files(&path, crate_dir, krate, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            println!("cargo:rerun-if-changed={}", path.display());
            let rel = path
                .strip_prefix(crate_dir)
                .expect("strip_prefix")
                .to_string_lossy()
                .replace('\\', "/");
            out.push((format!("{krate}/{rel}"), path));
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal self-contained FIPS 180-4 SHA-256 (zero build-dependencies).
// ---------------------------------------------------------------------------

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

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bytes * 8;
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let zeros = [0u8; 64];
            self.update(&zeros[..64 - self.buf_len]);
        }
        let pad_len = 56 - self.buf_len;
        let zeros = [0u8; 56];
        self.update(&zeros[..pad_len]);
        self.update(&total_bits.to_be_bytes());
        debug_assert_eq!(self.buf_len, 0);

        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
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
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}
