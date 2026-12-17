//! atrium-rdna4-oracle — oracle cases for the native RDNA4 backend.
//!
//! A [`Case`] is a set of buffers placed at fixed GPU addresses, an indirect
//! buffer to run, and the expected contents of the readback buffers. The same
//! case runs on the R9700 (through `runner/amdgpu_runner.c`), on gpusim (once it
//! executes RDNA4 code), and is checked against Tier-2 where a SPIR-V source
//! exists. Results captured on the R9700 become goldens.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::fs;
use std::io;
use std::path::Path;

/// Base64 with line breaks, for embedding files in the R9700 scripts.
pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() { s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char) } else { s.push('=') }
        }
        if s.len() % 77 == 76 { s.push('\n') }
    }
    s
}

pub mod bench;
pub mod cases;
pub mod fresco;

/// One buffer of a case.
#[derive(Debug, Clone)]
pub struct Buffer {
    /// Name, also the output file stem.
    pub name: String,
    /// GPU virtual address (page aligned).
    pub va: u64,
    /// Size in bytes.
    pub size: u64,
    /// Initial contents (zero-extended to `size`).
    pub init: Vec<u8>,
    /// Expected contents after the run, if this buffer is checked.
    pub expect: Option<Vec<u8>>,
    /// Compare as a multiset of records of this many bytes (for buffers
    /// filled in atomic-counter order, which differs between GPU runs).
    pub unordered: Option<u32>,
}

/// One oracle case.
#[derive(Debug, Clone)]
pub struct Case {
    /// Case name.
    pub name: String,
    /// Buffers.
    pub buffers: Vec<Buffer>,
    /// Buffer holding the indirect buffer, byte offset and length in dwords.
    pub ib: (String, u64, u64),
    /// Engine: `compute` or `gfx`.
    pub ip: &'static str,
}

impl Case {
    /// Write the job directory the runner consumes.
    pub fn write_job(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut job = format!("# atrium-rdna4-oracle case {}\nip {}\ntimeout_ms 5000\n", self.name, self.ip);
        for b in &self.buffers {
            let init = if b.init.is_empty() {
                "-".to_string()
            } else {
                let f = format!("{}.in", b.name);
                fs::write(dir.join(&f), &b.init)?;
                f
            };
            job += &format!("bo {} {:x} {} {} {}\n", b.name, b.va, b.size, init, b.expect.is_some() as u8);
            if let Some(e) = &b.expect {
                fs::write(dir.join(format!("{}.expect", b.name)), e)?;
            }
            if let Some(r) = b.unordered {
                fs::write(dir.join(format!("{}.unordered", b.name)), format!("{r}\n"))?;
            }
        }
        job += &format!("ib {} {} {}\n", self.ib.0, self.ib.1, self.ib.2);
        fs::write(dir.join("job.txt"), job)
    }

    /// Compare a finished job directory against the expectations.
    pub fn check(&self, dir: &Path) -> Result<(), String> {
        let result = fs::read_to_string(dir.join("result.txt")).map_err(|e| format!("result.txt: {e}"))?;
        if !result.lines().any(|l| l == "status=ok") {
            return Err(format!("run failed:\n{result}"));
        }
        for b in &self.buffers {
            let Some(e) = &b.expect else { continue };
            let got = fs::read(dir.join(format!("{}.out", b.name))).map_err(|x| format!("{}.out: {x}", b.name))?;
            if let Some(r) = b.unordered {
                let n = e.len().min(got.len());
                if sorted_record_chunks(&got[..n], r)? != sorted_record_chunks(&e[..n], r)? {
                    return Err(format!("{}: records differ (unordered compare)", b.name));
                }
                continue;
            }
            if let Some(i) = (0..e.len()).find(|&i| got.get(i) != e.get(i)) {
                return Err(format!("{}: first difference at byte {i}", b.name));
            }
        }
        Ok(())
    }
}

fn checked_record_chunk_count(byte_len: usize, rec_size: u32) -> Option<usize> {
    let r = usize::try_from(rec_size).ok()?;
    if r == 0 {
        return None;
    }
    Some(byte_len.div_ceil(r))
}

fn sorted_record_chunks(v: &[u8], rec_size: u32) -> Result<Vec<&[u8]>, &'static str> {
    let r = usize::try_from(rec_size).map_err(|_| "record size overflows usize")?;
    if r == 0 {
        return Err("unordered record size must be non-zero");
    }
    let mut c: Vec<&[u8]> = v.chunks(r).collect();
    c.sort();
    Ok(c)
}

#[cfg(test)]
mod w24_tests {
    use super::*;

    #[test]
    fn sorted_record_chunks_rejects_zero_and_sorts_records() {
        assert!(sorted_record_chunks(&[1, 2, 3, 4], 0).is_err());
        let sorted = sorted_record_chunks(&[3, 4, 1, 2], 2).unwrap();
        assert_eq!(sorted, vec![&[1u8, 2][..], &[3u8, 4][..]]);
        assert_eq!(checked_record_chunk_count(0, 0), None);
        assert_eq!(checked_record_chunk_count(5, 2), Some(3));
    }

    #[test]
    fn sorted_record_chunks_is_order_independent_for_permutations() {
        let a = sorted_record_chunks(&[9, 8, 1, 2, 5, 6], 2).unwrap();
        let b = sorted_record_chunks(&[5, 6, 9, 8, 1, 2], 2).unwrap();
        assert_eq!(a, b);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn oracle_sorted_chunks_rejects_zero_record_size() {
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        assert!(sorted_record_chunks(&buf[..len], 0).is_err());
        assert!(checked_record_chunk_count(len, 0).is_none());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn oracle_sorted_chunks_two_records_bounded() {
        let buf: [u8; 4] = kani::any();
        let chunks = sorted_record_chunks(&buf, 2).unwrap();
        assert!(chunks.len() == 2);
        assert!(chunks[0].len() == 2 && chunks[1].len() == 2);
    }

    #[kani::proof]
    fn oracle_checked_chunk_count_covers_input() {
        let len: u16 = kani::any();
        let rec: u8 = kani::any();
        kani::assume(len <= 2048 && rec <= 32);
        let len_usize = len as usize;
        let rec_u32 = rec as u32;
        if let Some(cnt) = checked_record_chunk_count(len_usize, rec_u32) {
            assert!(rec > 0);
            assert!(cnt * (rec as usize) >= len_usize);
        } else {
            assert!(rec == 0);
        }
    }
}
