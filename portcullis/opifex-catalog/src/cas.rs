//! Content-Addressed Storage (CAS) FastCDC chunking and verified delta reassembly
//! (`docs/spec/cas-delta-updates.md`).
//!
//! Used by both:
//! - `atrium-liveupd` + `opifex stage-os` for lockstep OS A/B rootfs deltas, and
//! - `opifex` for catalog package (`.insula`) differential downloads.
//!
//! Security model: neither the remote chunk mirror nor any local seed is trusted.
//! Every decoded or reused chunk is verified against its expected size and SHA-256
//! from the signed `CasIndex`, decompression is strictly bounded to avoid zip-bombs,
//! and whole-target length + SHA-256 are re-verified after reassembly.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::path::{Component, Path, PathBuf};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{hex, unhex32_lower, Hash};

pub const CAS_INDEX_MAGIC: &str = "atrium-cas-index/1";
pub const MAX_CAS_INDEX_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CAS_CHUNKS: usize = 200_000;
pub const MIN_CDC_CHUNK: u32 = 4 * 1024;
pub const MAX_CDC_CHUNK: u32 = 4 * 1024 * 1024;
pub const DEFAULT_MIN_CHUNK: u32 = 16 * 1024;
pub const DEFAULT_AVG_CHUNK: u32 = 64 * 1024;
pub const DEFAULT_MAX_CHUNK: u32 = 256 * 1024;
pub const MAX_TARGET_SIZE: u64 = 8 * 1024 * 1024 * 1024; // 8 GiB
pub const DEFLATE_WIRE_OVERHEAD: u64 = 1024;
pub const GEAR_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

const fn build_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut s = GEAR_SEED;
    let mut i = 0;
    while i < 256 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        table[i] = s;
        i += 1;
    }
    table
}

/// Deterministic 256-entry gear hash table matching `atrium-tessera/core/src/cdc.c`.
pub const GEAR_TABLE: [u64; 256] = build_gear_table();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FastCdcParams {
    pub min_chunk: u32,
    pub avg_chunk: u32,
    pub max_chunk: u32,
}

impl Default for FastCdcParams {
    fn default() -> Self {
        Self {
            min_chunk: DEFAULT_MIN_CHUNK,
            avg_chunk: DEFAULT_AVG_CHUNK,
            max_chunk: DEFAULT_MAX_CHUNK,
        }
    }
}

impl FastCdcParams {
    /// Zero-allocation parameter validator used by [`Self::validate`].
    pub(crate) fn check_valid(&self) -> Result<(), &'static str> {
        if self.min_chunk < MIN_CDC_CHUNK || self.max_chunk > MAX_CDC_CHUNK {
            return Err("cdc chunk sizes out of range");
        }
        if self.min_chunk > self.avg_chunk || self.avg_chunk > self.max_chunk {
            return Err("invalid cdc ordering: need min <= avg <= max");
        }
        if !self.avg_chunk.is_power_of_two() {
            return Err("cdc_avg must be a power of two");
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.check_valid().map_err(|msg| {
            if msg == "cdc chunk sizes out of range" {
                format!("cdc chunk sizes out of range ({MIN_CDC_CHUNK}..={MAX_CDC_CHUNK})")
            } else {
                msg.into()
            }
        })
    }

    pub(crate) fn masks(&self) -> (u64, u64) {
        let avg_log2 = self.avg_chunk.trailing_zeros();
        let mask_s = ((1u64 << (avg_log2 + 1)) - 1) << 32;
        let mask_l = if avg_log2 >= 1 {
            ((1u64 << (avg_log2 - 1)) - 1) << 32
        } else {
            u64::MAX
        };
        (mask_s, mask_l)
    }
}

/// Compute the next chunk length in `buf`, assuming either `is_eof == true` or
/// `buf.len() >= params.max_chunk as usize`.
fn next_cut(buf: &[u8], is_eof: bool, params: FastCdcParams) -> usize {
    let avail = buf.len();
    if avail == 0 {
        return 0;
    }
    let min_c = params.min_chunk as usize;
    let avg_c = params.avg_chunk as usize;
    let max_c = params.max_chunk as usize;

    if avail <= min_c {
        debug_assert!(is_eof);
        return avail;
    }

    let window_end = avail.min(max_c);
    let stage1_end = avail.min(avg_c);
    let (mask_s, mask_l) = params.masks();

    let mut i = min_c;
    let mut fp = 0u64;

    while i < stage1_end {
        fp = (fp << 1).wrapping_add(GEAR_TABLE[buf[i] as usize]);
        if (fp & mask_s) == 0 {
            return i;
        }
        i += 1;
    }
    while i < window_end {
        fp = (fp << 1).wrapping_add(GEAR_TABLE[buf[i] as usize]);
        if (fp & mask_l) == 0 {
            return i;
        }
        i += 1;
    }
    window_end
}

/// Split an in-memory buffer into FastCDC byte ranges (exact parity with `cdc.c`).
pub fn fastcdc_split(data: &[u8], params: FastCdcParams) -> Result<Vec<(usize, usize)>, String> {
    params.validate()?;
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let len = next_cut(&data[pos..], true, params);
        out.push((pos, pos + len));
        pos += len;
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkEncoding {
    Raw,
    Deflate,
}

impl ChunkEncoding {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "raw" => Ok(Self::Raw),
            "deflate" => Ok(Self::Deflate),
            other => Err(format!("unsupported CAS chunk encoding {other:?}")),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Deflate => "deflate",
        }
    }

    pub const fn ext(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Deflate => "zlib",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasChunkRef {
    pub size: u32,
    pub sha256: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasIndex {
    pub target_sha256: Hash,
    pub target_size: u64,
    pub cdc: FastCdcParams,
    pub encoding: ChunkEncoding,
    pub chunks: Vec<CasChunkRef>,
}

impl CasIndex {
    pub fn to_canonical_string(&self) -> String {
        let mut out = String::with_capacity(256 + self.chunks.len() * 76);
        out.push_str(CAS_INDEX_MAGIC);
        out.push('\n');
        out.push_str(&format!("target_sha256 {}\n", hex(&self.target_sha256)));
        out.push_str(&format!("target_size {}\n", self.target_size));
        out.push_str(&format!("cdc_min {}\n", self.cdc.min_chunk));
        out.push_str(&format!("cdc_avg {}\n", self.cdc.avg_chunk));
        out.push_str(&format!("cdc_max {}\n", self.cdc.max_chunk));
        out.push_str(&format!("encoding {}\n", self.encoding.as_str()));
        out.push_str(&format!("chunks {}\n", self.chunks.len()));
        for ch in &self.chunks {
            out.push_str(&format!("{} {}\n", ch.size, hex(&ch.sha256)));
        }
        out
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_CAS_INDEX_BYTES {
            return Err(format!(
                "CAS index exceeds {MAX_CAS_INDEX_BYTES} byte bound"
            ));
        }
        let mut lines = raw.split_terminator('\n');
        if lines.next() != Some(CAS_INDEX_MAGIC) {
            return Err(format!("CAS index missing {CAS_INDEX_MAGIC} header"));
        }
        let mut next_kv = |key: &str| -> Result<String, String> {
            let line = lines
                .next()
                .ok_or_else(|| format!("CAS index missing field {key}"))?;
            line.strip_prefix(&format!("{key} "))
                .map(str::to_string)
                .ok_or_else(|| format!("CAS index expected field {key}"))
        };

        let target_sha256 =
            unhex32_lower(&next_kv("target_sha256")?).ok_or("CAS index: invalid target_sha256")?;
        let target_size = next_kv("target_size")?
            .parse::<u64>()
            .map_err(|_| "CAS index: invalid target_size".to_string())?;
        if target_size > MAX_TARGET_SIZE {
            return Err(format!(
                "CAS index target_size {target_size} exceeds {MAX_TARGET_SIZE}"
            ));
        }

        let cdc = FastCdcParams {
            min_chunk: next_kv("cdc_min")?
                .parse::<u32>()
                .map_err(|_| "CAS index: invalid cdc_min".to_string())?,
            avg_chunk: next_kv("cdc_avg")?
                .parse::<u32>()
                .map_err(|_| "CAS index: invalid cdc_avg".to_string())?,
            max_chunk: next_kv("cdc_max")?
                .parse::<u32>()
                .map_err(|_| "CAS index: invalid cdc_max".to_string())?,
        };
        cdc.validate()?;

        let encoding = ChunkEncoding::parse(&next_kv("encoding")?)?;
        let chunk_count = next_kv("chunks")?
            .parse::<usize>()
            .map_err(|_| "CAS index: invalid chunk count".to_string())?;
        if chunk_count > MAX_CAS_CHUNKS {
            return Err(format!(
                "CAS index chunk count {chunk_count} exceeds {MAX_CAS_CHUNKS}"
            ));
        }

        let mut chunks = Vec::with_capacity(chunk_count.min(4096));
        let mut sum = 0u64;
        for line in lines {
            if chunks.len() >= MAX_CAS_CHUNKS {
                return Err("CAS index chunk list exceeds bound".into());
            }
            let (sz_str, hash_str) = line
                .split_once(' ')
                .ok_or("CAS index: malformed chunk line")?;
            let size = sz_str
                .parse::<u32>()
                .map_err(|_| "CAS index: invalid chunk size".to_string())?;
            if size == 0 || size > cdc.max_chunk {
                return Err(format!(
                    "CAS index: chunk size {size} out of 1..={} bounds",
                    cdc.max_chunk
                ));
            }
            let sha256 = unhex32_lower(hash_str).ok_or("CAS index: invalid chunk sha256")?;
            sum = sum
                .checked_add(u64::from(size))
                .ok_or("CAS index: chunk size overflow")?;
            chunks.push(CasChunkRef { size, sha256 });
        }

        if chunks.len() != chunk_count {
            return Err(format!(
                "CAS index header chunks={} does not match actual entries={}",
                chunk_count,
                chunks.len()
            ));
        }
        if sum != target_size {
            return Err(format!(
                "CAS index chunk size sum ({sum}) != target_size ({target_size})"
            ));
        }

        let parsed = Self {
            target_sha256,
            target_size,
            cdc,
            encoding,
            chunks,
        };
        if parsed.to_canonical_string() != raw {
            return Err("CAS index is not in canonical form".into());
        }
        Ok(parsed)
    }

    pub fn unique_hashes(&self) -> HashSet<Hash> {
        self.chunks.iter().map(|c| c.sha256).collect()
    }

    pub fn index_rel_path(index_sha256_hex: &str) -> Result<String, String> {
        let parsed = unhex32_lower(index_sha256_hex).ok_or("invalid CAS index sha256")?;
        Ok(format!("indexes/{}.casidx", hex(&parsed)))
    }

    pub fn chunk_rel_path(sha256: &Hash, encoding: ChunkEncoding) -> String {
        let h = hex(sha256);
        format!("chunks/{}/{}/{h}.{}", &h[0..2], &h[2..4], encoding.ext())
    }

    pub const fn max_wire_bytes(expected_size: u32, encoding: ChunkEncoding) -> u64 {
        let sz = expected_size as u64;
        match encoding {
            ChunkEncoding::Raw => sz,
            ChunkEncoding::Deflate => sz + DEFLATE_WIRE_OVERHEAD,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasBuildStats {
    pub total_chunks: u64,
    pub unique_chunks: u64,
    pub raw_bytes: u64,
    pub encoded_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasDeltaStats {
    pub total_chunks: u64,
    pub target_bytes: u64,
    pub reused_from_seed: u64,
    pub reused_seed_bytes: u64,
    pub reused_from_cache: u64,
    pub reused_cache_bytes: u64,
    pub fetched_from_remote: u64,
    pub remote_wire_bytes: u64,
    pub seed_corrupt_fallbacks: u64,
}

pub fn encode_chunk(raw: &[u8], encoding: ChunkEncoding) -> Result<Vec<u8>, String> {
    match encoding {
        ChunkEncoding::Raw => Ok(raw.to_vec()),
        ChunkEncoding::Deflate => {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(raw)
                .map_err(|e| format!("zlib encode write failed: {e}"))?;
            enc.finish()
                .map_err(|e| format!("zlib encode finish failed: {e}"))
        }
    }
}

pub fn decode_and_verify_chunk(
    wire: &[u8],
    expected_size: u32,
    expected_sha256: &Hash,
    encoding: ChunkEncoding,
) -> Result<Vec<u8>, String> {
    let max_wire = CasIndex::max_wire_bytes(expected_size, encoding);
    if (wire.len() as u64) > max_wire {
        return Err(format!(
            "CAS wire chunk ({} B) exceeds bound ({max_wire} B)",
            wire.len()
        ));
    }
    let plain = match encoding {
        ChunkEncoding::Raw => wire.to_vec(),
        ChunkEncoding::Deflate => {
            let dec = ZlibDecoder::new(wire);
            let cap = u64::from(expected_size) + 1;
            let mut out = Vec::with_capacity(expected_size as usize);
            dec.take(cap)
                .read_to_end(&mut out)
                .map_err(|e| format!("CAS zlib decode failed: {e}"))?;
            out
        }
    };
    if plain.len() != expected_size as usize {
        return Err(format!(
            "CAS chunk size mismatch: got {} B, expected {expected_size} B",
            plain.len()
        ));
    }
    let got: Hash = Sha256::digest(&plain).into();
    if &got != expected_sha256 {
        return Err(format!(
            "CAS chunk sha256 mismatch: got {}, expected {}",
            hex(&got),
            hex(expected_sha256)
        ));
    }
    Ok(plain)
}

fn clear_nonblock(file: &File, path: &Path) -> Result<(), String> {
    let fd = file.as_raw_fd();
    // SAFETY: fd is a valid open file descriptor borrowed from `file`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(format!("{}: fcntl(F_GETFL): {}", path.display(), std::io::Error::last_os_error()));
    }
    if (flags & libc::O_NONBLOCK) != 0 {
        // SAFETY: fd is valid and flags came from F_GETFL on the same fd.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
            return Err(format!("{}: fcntl(F_SETFL): {}", path.display(), std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Open a regular file or block/char device with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`,
/// refusing symlinks/FIFOs/sockets without blocking, then clear `O_NONBLOCK`
/// (reopening device nodes without `O_NONBLOCK` after `rdev` pinning since FreeBSD GEOM
/// char devices return `ENOTTY` on `fcntl(F_SETFL)`).
pub fn open_readonly_nofollow(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::MetadataExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: metadata failed: {e}", path.display()))?;
    let ft = meta.file_type();
    if ft.is_file() {
        clear_nonblock(&file, path)?;
        return Ok(file);
    }
    if ft.is_block_device() || ft.is_char_device() {
        let reopened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let rmeta = reopened
            .metadata()
            .map_err(|e| format!("{}: metadata failed: {e}", path.display()))?;
        let rft = rmeta.file_type();
        if (rft.is_block_device() != ft.is_block_device())
            || (rft.is_char_device() != ft.is_char_device())
            || rmeta.rdev() != meta.rdev()
        {
            return Err(format!("{}: device changed across open", path.display()));
        }
        return Ok(reopened);
    }
    Err(format!(
        "{}: must be a regular file or device node",
        path.display()
    ))
}

/// Walk `rel` under `base` step-by-step using `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
/// and open the leaf with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, refusing symlinks at EVERY segment.
pub fn open_rel_regular_file_nofollow(base: &Path, rel: &str) -> Result<File, String> {
    let rel_path = Path::new(rel);
    let mut segs: Vec<&str> = Vec::new();
    for c in rel_path.components() {
        match c {
            Component::Normal(s) => {
                let st = s.to_str().ok_or("non-UTF-8 path segment")?;
                if st.is_empty() || st.contains('\0') {
                    return Err("invalid path segment".into());
                }
                segs.push(st);
            }
            _ => return Err(format!("unsafe relative path '{rel}'")),
        }
    }
    let (leaf, dirs) = segs
        .split_last()
        .ok_or_else(|| format!("empty relative path '{rel}'"))?;

    let c_base = CString::new(base.as_os_str().as_encoded_bytes())
        .map_err(|_| "base path contains NUL byte".to_string())?;
    // SAFETY: `c_base` is NUL-terminated; O_DIRECTORY | O_NOFOLLOW rejects non-dirs and trailing symlinks.
    let base_fd = unsafe {
        libc::open(
            c_base.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if base_fd < 0 {
        return Err(format!(
            "{}: {}",
            base.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `base_fd` was just returned as a new valid fd by `libc::open`.
    let mut cur_dir = unsafe { OwnedFd::from_raw_fd(base_fd) };

    for seg in dirs {
        let c_seg = CString::new(*seg).map_err(|_| "NUL byte in directory segment".to_string())?;
        // SAFETY: `cur_dir` is a valid directory fd and `c_seg` is NUL-terminated.
        let next_fd = unsafe {
            libc::openat(
                cur_dir.as_raw_fd(),
                c_seg.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            return Err(format!(
                "{}/{rel}: dir segment '{}': {}",
                base.display(),
                seg,
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `next_fd` was just returned as a new valid fd by `libc::openat`.
        cur_dir = unsafe { OwnedFd::from_raw_fd(next_fd) };
    }

    let c_leaf = CString::new(*leaf).map_err(|_| "NUL byte in file segment".to_string())?;
    // SAFETY: `cur_dir` is a valid directory fd and `c_leaf` is NUL-terminated; O_NOFOLLOW | O_NONBLOCK prevents symlink follow or FIFO hang.
    let leaf_fd = unsafe {
        libc::openat(
            cur_dir.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if leaf_fd < 0 {
        return Err(format!(
            "{}/{rel}: {}",
            base.display(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `leaf_fd` was just returned as a new valid fd by `libc::openat`.
    let file = unsafe { File::from_raw_fd(leaf_fd) };
    let meta = file
        .metadata()
        .map_err(|e| format!("{}/{rel} metadata: {e}", base.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{}/{rel}: is not a regular file", base.display()));
    }
    clear_nonblock(&file, &base.join(rel))?;
    Ok(file)
}

fn current_euid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() as u32 }
}

fn is_allowed_os_root_dir_symlink(cur: &Path, dir: &Path, meta: &fs::Metadata) -> bool {
    cur != dir
        && cur.is_absolute()
        && cur.components().count() == 2
        && meta.file_type().is_symlink()
        && meta.uid() == 0
        && fs::metadata(cur).map(|m| m.is_dir()).unwrap_or(false)
}

fn ensure_dir_mode(dir: &Path, mode: u32) -> Result<(), String> {
    let euid = current_euid();
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        cur.push(comp);
        if matches!(comp, Component::RootDir | Component::CurDir) {
            continue;
        }
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let allowed_os_link = is_allowed_os_root_dir_symlink(&cur, dir, &meta);
                if (!allowed_os_link && meta.file_type().is_symlink())
                    || (!allowed_os_link && !meta.file_type().is_dir())
                {
                    return Err(format!("{} is not a non-symlink directory", cur.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let target_mode = if cur == dir { mode } else { 0o755 };
                match DirBuilder::new().mode(target_mode).create(&cur) {
                    Ok(()) => {
                        let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(target_mode));
                    }
                    Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = fs::symlink_metadata(&cur).map_err(|me| format!("{}: {me}", cur.display()))?;
                        let allowed_os_link = is_allowed_os_root_dir_symlink(&cur, dir, &meta);
                        if (!allowed_os_link && meta.file_type().is_symlink())
                            || (!allowed_os_link && !meta.file_type().is_dir())
                        {
                            return Err(format!("{} is not a non-symlink directory", cur.display()));
                        }
                    }
                    Err(ce) => return Err(format!("mkdir {}: {ce}", cur.display())),
                }
            }
            Err(e) => return Err(format!("stat {}: {e}", cur.display())),
        }
    }
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!("{} is not a non-symlink directory", dir.display()));
    }
    if (mode & 0o077) == 0 {
        if meta.uid() != euid && meta.uid() != 0 {
            return Err(format!(
                "{}: owned by uid {}, expected {euid}",
                dir.display(),
                meta.uid()
            ));
        }
        if (meta.mode() & 0o777) != mode {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode))
                .map_err(|e| format!("chmod {}: {e}", dir.display()))?;
        }
    }
    Ok(())
}

fn ensure_dir_0700(dir: &Path) -> Result<(), String> {
    ensure_dir_mode(dir, 0o700)
}

pub fn write_blob_atomic(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    write_blob_atomic_mode(path, data, mode, false)
}

pub fn write_blob_atomic_replace(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    write_blob_atomic_mode(path, data, mode, true)
}

fn write_blob_atomic_mode(
    path: &Path,
    data: &[u8],
    mode: u32,
    replace_existing: bool,
) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(format!("{}: non-regular file or symlink exists", path.display()));
            }
            if !replace_existing {
                return Ok(());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_dir_mode(parent, if (mode & 0o077) != 0 { 0o755 } else { 0o700 })?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".cas-tmp-{}-{nanos}-{seq}", std::process::id()));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(mode)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = f
        .write_all(data)
        .and_then(|_| f.sync_all())
        .and_then(|_| f.set_permissions(fs::Permissions::from_mode(mode)))
    {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    drop(f);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CasPackSummary {
    pub target_sha256: String,
    pub target_size: u64,
    pub cas_index_sha256: String,
    pub cas_index_size: u64,
    pub encoding: ChunkEncoding,
    pub total_chunks: u64,
    pub unique_chunks: u64,
    pub encoded_bytes: u64,
}

/// Shared CLI helper for `cas-pack` (`atrium-liveupd` + `opifex`): splits `input`
/// into `store_dir/chunks/...` and atomically writes canonical `.casidx` to `index_out`.
pub fn pack_file_to_store(
    input: &Path,
    index_out: &Path,
    store_dir: &Path,
    encoding: ChunkEncoding,
    max_bytes: u64,
) -> Result<CasPackSummary, String> {
    let f = open_readonly_nofollow(input)?;
    let (index, stats) =
        chunk_stream_to_store(f, store_dir, FastCdcParams::default(), encoding, max_bytes)?;
    let canonical = index.to_canonical_string();
    let idx_sha = hex(&Sha256::digest(canonical.as_bytes()));
    write_blob_atomic_replace(index_out, canonical.as_bytes(), 0o644)?;
    Ok(CasPackSummary {
        target_sha256: hex(&index.target_sha256),
        target_size: index.target_size,
        cas_index_sha256: idx_sha,
        cas_index_size: canonical.len() as u64,
        encoding,
        total_chunks: stats.total_chunks,
        unique_chunks: stats.unique_chunks,
        encoded_bytes: stats.encoded_bytes,
    })
}

/// Stream any byte source into a static CAS chunk store directory and build its [`CasIndex`].
pub fn chunk_stream_to_store<R: Read>(
    mut reader: R,
    store_dir: &Path,
    params: FastCdcParams,
    encoding: ChunkEncoding,
    max_bytes: u64,
) -> Result<(CasIndex, CasBuildStats), String> {
    params.validate()?;
    ensure_dir_mode(store_dir, 0o755)?;
    let max_c = params.max_chunk as usize;
    let mut buf = Vec::with_capacity(max_c * 2);
    let mut tmp_read = vec![0u8; 64 * 1024];
    let mut hit_eof = false;
    let mut total_size = 0u64;
    let mut whole_hasher = Sha256::new();
    let mut chunks = Vec::new();
    let mut seen = HashSet::new();
    let mut stats = CasBuildStats::default();

    loop {
        while !hit_eof && buf.len() < max_c {
            let n = reader
                .read(&mut tmp_read)
                .map_err(|e| format!("CAS chunk read error: {e}"))?;
            if n == 0 {
                hit_eof = true;
                break;
            }
            let next_total = total_size
                .checked_add(n as u64)
                .ok_or("CAS input byte count overflow")?;
            if next_total > max_bytes || next_total > MAX_TARGET_SIZE {
                return Err(format!("CAS input exceeds {max_bytes} B bound"));
            }
            total_size = next_total;
            whole_hasher.update(&tmp_read[..n]);
            buf.extend_from_slice(&tmp_read[..n]);
        }

        if buf.is_empty() {
            break;
        }
        if !hit_eof && buf.len() < max_c {
            continue;
        }

        let cut = next_cut(&buf, hit_eof, params);
        let chunk_slice = &buf[..cut];
        let digest: Hash = Sha256::digest(chunk_slice).into();
        let size = u32::try_from(cut).map_err(|_| "chunk cut exceeds u32")?;
        if chunks.len() >= MAX_CAS_CHUNKS {
            return Err(format!("CAS chunk count exceeds {MAX_CAS_CHUNKS}"));
        }
        chunks.push(CasChunkRef {
            size,
            sha256: digest,
        });
        stats.total_chunks += 1;
        stats.raw_bytes += u64::from(size);

        if seen.insert(digest) {
            let wire = encode_chunk(chunk_slice, encoding)?;
            let rel = CasIndex::chunk_rel_path(&digest, encoding);
            let dst = store_dir.join(rel);
            write_blob_atomic(&dst, &wire, 0o644)?;
            stats.unique_chunks += 1;
            stats.encoded_bytes += wire.len() as u64;
        }
        buf.drain(..cut);
    }

    let index = CasIndex {
        target_sha256: whole_hasher.finalize().into(),
        target_size: total_size,
        cdc: params,
        encoding,
        chunks,
    };
    Ok((index, stats))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedLocation {
    pub source_idx: usize,
    pub offset: u64,
    pub size: u32,
}

#[derive(Debug, Clone, Default)]
pub struct SeedIndex {
    entries: HashMap<Hash, SeedLocation>,
}

impl SeedIndex {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, sha256: &Hash) -> bool {
        self.entries.contains_key(sha256)
    }

    pub fn get(&self, sha256: &Hash) -> Option<&SeedLocation> {
        self.entries.get(sha256)
    }

    /// Scan `reader` with FastCDC (`params`), storing offsets ONLY for chunk hashes
    /// present in `wanted` (bounded memory even across large rootfs devices).
    pub fn index_reader<R: Read>(
        &mut self,
        source_idx: usize,
        reader: R,
        params: FastCdcParams,
        wanted: &HashSet<Hash>,
        max_bytes: u64,
    ) -> Result<u64, String> {
        let (matched, _) = self.index_reader_with_bytes(source_idx, reader, params, wanted, max_bytes)?;
        Ok(matched)
    }

    /// Same as [`Self::index_reader`], also returning total bytes scanned.
    pub fn index_reader_with_bytes<R: Read>(
        &mut self,
        source_idx: usize,
        mut reader: R,
        params: FastCdcParams,
        wanted: &HashSet<Hash>,
        max_bytes: u64,
    ) -> Result<(u64, u64), String> {
        params.validate()?;
        if wanted.is_empty() {
            return Ok((0, 0));
        }
        let max_c = params.max_chunk as usize;
        let mut buf = Vec::with_capacity(max_c * 2);
        let mut tmp_read = vec![0u8; 64 * 1024];
        let mut hit_eof = false;
        let mut read_total = 0u64;
        let mut offset = 0u64;
        let mut matched = 0u64;

        loop {
            while !hit_eof && buf.len() < max_c {
                let remaining = max_bytes.saturating_sub(read_total);
                if remaining == 0 {
                    hit_eof = true;
                    break;
                }
                let want = usize::try_from(remaining.min(tmp_read.len() as u64)).unwrap_or(tmp_read.len());
                // Read full 64 KiB aligned buffer so raw FreeBSD GEOM char devices never get unaligned lengths.
                let n = reader
                    .read(&mut tmp_read)
                    .map_err(|e| format!("CAS seed read failed: {e}"))?;
                if n == 0 {
                    hit_eof = true;
                    break;
                }
                let take_n = n.min(want);
                read_total = read_total.saturating_add(take_n as u64);
                buf.extend_from_slice(&tmp_read[..take_n]);
            }

            if buf.is_empty() {
                break;
            }
            if !hit_eof && buf.len() < max_c {
                continue;
            }

            let cut = next_cut(&buf, hit_eof, params);
            let digest: Hash = Sha256::digest(&buf[..cut]).into();
            if wanted.contains(&digest) && !self.entries.contains_key(&digest) {
                let size = u32::try_from(cut).map_err(|_| "seed chunk exceeds u32")?;
                self.entries.insert(
                    digest,
                    SeedLocation {
                        source_idx,
                        offset,
                        size,
                    },
                );
                matched += 1;
            }
            offset = offset.saturating_add(cut as u64);
            buf.drain(..cut);
        }
        Ok((matched, read_total))
    }
}

pub trait SeedSource {
    fn read_seed_chunk(&mut self, loc: &SeedLocation) -> Result<Vec<u8>, String>;
}

pub struct FileSeedSource {
    paths: Vec<PathBuf>,
    handles: Vec<Option<File>>,
}

impl FileSeedSource {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let n = paths.len();
        Self {
            paths,
            handles: (0..n).map(|_| None).collect(),
        }
    }
}

impl SeedSource for FileSeedSource {
    fn read_seed_chunk(&mut self, loc: &SeedLocation) -> Result<Vec<u8>, String> {
        const ALIGN: u64 = 4096;
        let path = self
            .paths
            .get(loc.source_idx)
            .ok_or_else(|| "invalid seed source index".to_string())?;
        if self.handles[loc.source_idx].is_none() {
            self.handles[loc.source_idx] = Some(open_readonly_nofollow(path)?);
        }
        let f = self.handles[loc.source_idx]
            .as_mut()
            .ok_or("seed handle missing")?;
        // Align seek offset and read length to 4 KiB blocks for raw FreeBSD GEOM devices.
        let aligned_off = loc.offset & !(ALIGN - 1);
        let head = (loc.offset - aligned_off) as usize;
        let need = head
            .checked_add(loc.size as usize)
            .ok_or("seed chunk size overflow")?;
        let align_mask = (ALIGN as usize) - 1;
        let aligned_len = need
            .checked_add(align_mask)
            .ok_or("seed chunk alignment overflow")?
            & !align_mask;
        f.seek(SeekFrom::Start(aligned_off))
            .map_err(|e| format!("seed seek {}: {e}", path.display()))?;
        let mut buf = vec![0u8; aligned_len];
        let mut got = 0usize;
        while got < need {
            match f.read(&mut buf[got..]) {
                Ok(0) => {
                    return Err(format!(
                        "seed read {}: unexpected EOF at {got}/{need}",
                        path.display()
                    ));
                }
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("seed read {}: {e}", path.display())),
            }
        }
        Ok(buf[head..need].to_vec())
    }
}

pub trait ChunkFetcher {
    fn fetch_chunk(
        &mut self,
        sha256: &Hash,
        expected_size: u32,
        encoding: ChunkEncoding,
    ) -> Result<Vec<u8>, String>;
}

/// Static local directory chunk store (`chunks/<aa>/<bb>/<sha>.<ext>`),
/// enforcing `O_NOFOLLOW` regular-file reads and strict wire size bounds.
pub struct LocalDirChunkStore {
    root: PathBuf,
}

impl LocalDirChunkStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl ChunkFetcher for LocalDirChunkStore {
    fn fetch_chunk(
        &mut self,
        sha256: &Hash,
        expected_size: u32,
        encoding: ChunkEncoding,
    ) -> Result<Vec<u8>, String> {
        let rel = CasIndex::chunk_rel_path(sha256, encoding);
        let f = open_rel_regular_file_nofollow(&self.root, &rel)?;
        let meta = f
            .metadata()
            .map_err(|e| format!("CAS chunk {}/{rel} metadata: {e}", self.root.display()))?;
        let max_wire = CasIndex::max_wire_bytes(expected_size, encoding);
        let cap = usize::try_from(meta.len().min(max_wire))
            .map_err(|_| "CAS chunk capacity exceeds addressable size")?;
        let mut buf = Vec::with_capacity(cap);
        f.take(max_wire + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("CAS chunk {}/{rel} read: {e}", self.root.display()))?;
        if (buf.len() as u64) > max_wire {
            return Err(format!(
                "CAS chunk {}/{rel} exceeds max wire size ({max_wire} B)",
                self.root.display()
            ));
        }
        Ok(buf)
    }
}

fn cache_chunk_rel(sha256: &Hash) -> String {
    let h = hex(sha256);
    format!("{}/{h}.raw", &h[0..2])
}

/// Fast non-symlink presence check for a cached plaintext chunk of the expected size.
pub fn has_cached_chunk(cache_dir: &Path, sha256: &Hash, expected_size: u32) -> bool {
    let rel = cache_chunk_rel(sha256);
    open_rel_regular_file_nofollow(cache_dir, &rel)
        .and_then(|f| f.metadata().map_err(|e| e.to_string()))
        .is_ok_and(|m| m.len() == u64::from(expected_size))
}

fn try_read_cached_chunk(cache_dir: &Path, sha256: &Hash, expected_size: u32) -> Option<Vec<u8>> {
    let rel = cache_chunk_rel(sha256);
    let p = cache_dir.join(&rel);
    let Ok(f) = open_rel_regular_file_nofollow(cache_dir, &rel) else {
        let _ = fs::remove_file(&p);
        return None;
    };
    let meta = f.metadata().ok()?;
    if meta.len() != u64::from(expected_size) {
        let _ = fs::remove_file(&p);
        return None;
    }
    let exp_usize = usize::try_from(expected_size).ok()?;
    let mut buf = Vec::with_capacity(exp_usize);
    if f.take(u64::from(expected_size) + 1)
        .read_to_end(&mut buf)
        .is_err()
        || buf.len() != exp_usize
    {
        let _ = fs::remove_file(&p);
        return None;
    }
    let got: Hash = Sha256::digest(&buf).into();
    if &got != sha256 {
        let _ = fs::remove_file(&p);
        return None;
    }
    Some(buf)
}

pub const DEFAULT_CAS_CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;
const CACHE_PRUNE_INTERVAL_BYTES: u64 = 16 * 1024 * 1024;
pub const CAS_SEED_CHUNK_MISSING_PREFIX: &str = "CAS_SEED_CHUNK_MISSING ";

/// Parse a canonical `CAS_SEED_CHUNK_MISSING <64-lowercase-hex>` marker from an error string.
pub fn extract_missing_seed_chunk_hash(err: &str) -> Option<Hash> {
    let idx = err.find(CAS_SEED_CHUNK_MISSING_PREFIX)?;
    let rest = &err[idx + CAS_SEED_CHUNK_MISSING_PREFIX.len()..];
    let hex_str = rest.get(..64)?;
    unhex32_lower(hex_str)
}

#[derive(Debug, Clone, Copy)]
pub struct CasReassembleOptions<'a> {
    pub cache_dir: Option<&'a Path>,
    pub cache_max_bytes: u64,
    /// When true, cache only chunks that appear >1 time in `index.chunks` (keeps per-transfer
    /// rootfs temp caches bounded to duplicated blocks like zero runs rather than 8 GiB).
    pub cache_duplicates_only: bool,
}

impl Default for CasReassembleOptions<'_> {
    fn default() -> Self {
        Self {
            cache_dir: None,
            cache_max_bytes: DEFAULT_CAS_CACHE_MAX_BYTES,
            cache_duplicates_only: false,
        }
    }
}

pub fn prune_cas_cache_if_needed(cache_dir: &Path, max_bytes: u64) {
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    let Ok(top) = fs::read_dir(cache_dir) else {
        return;
    };
    for shard in top.flatten() {
        let Ok(sm) = fs::symlink_metadata(shard.path()) else { continue };
        if !sm.file_type().is_dir() {
            continue;
        }
        let Ok(sub) = fs::read_dir(shard.path()) else {
            continue;
        };
        for ent in sub.flatten() {
            let Ok(m) = fs::symlink_metadata(ent.path()) else {
                continue;
            };
            if m.file_type().is_file() {
                let sz = m.len();
                let mtime = m.modified().unwrap_or(std::time::UNIX_EPOCH);
                total = total.saturating_add(sz);
                files.push((mtime, sz, ent.path()));
            }
        }
    }
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(t, _, _)| *t);
    for (_, sz, path) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(sz);
        }
    }
}

/// Reassemble `index` into `out`, reusing verified local `cache_dir` / `seed_index` chunks
/// and fetching only missing chunks via `fetcher`.
///
/// Any local seed chunk that fails read or SHA-256 verification automatically falls back
/// to remote fetch (incrementing `seed_corrupt_fallbacks`).
pub fn reassemble_to_writer(
    index: &CasIndex,
    seed_index: &SeedIndex,
    seed_source: &mut dyn SeedSource,
    fetcher: &mut dyn ChunkFetcher,
    cache_dir: Option<&Path>,
    out: &mut dyn Write,
) -> Result<CasDeltaStats, String> {
    reassemble_to_writer_opts(
        index,
        seed_index,
        seed_source,
        fetcher,
        CasReassembleOptions {
            cache_dir,
            ..Default::default()
        },
        out,
    )
}

pub fn reassemble_to_writer_opts(
    index: &CasIndex,
    seed_index: &SeedIndex,
    seed_source: &mut dyn SeedSource,
    fetcher: &mut dyn ChunkFetcher,
    opts: CasReassembleOptions<'_>,
    out: &mut dyn Write,
) -> Result<CasDeltaStats, String> {
    index.cdc.validate()?;
    struct CachePruneGuard<'a>(Option<&'a Path>, u64);
    impl Drop for CachePruneGuard<'_> {
        fn drop(&mut self) {
            if let Some(cd) = self.0 {
                prune_cas_cache_if_needed(cd, self.1);
            }
        }
    }

    if let Some(cd) = opts.cache_dir {
        ensure_dir_0700(cd)?;
    }
    let _prune_guard = CachePruneGuard(opts.cache_dir, opts.cache_max_bytes);

    let counts: HashMap<Hash, u32> = if opts.cache_dir.is_some() && opts.cache_duplicates_only {
        let mut m = HashMap::new();
        for ch in &index.chunks {
            *m.entry(ch.sha256).or_insert(0) += 1;
        }
        m
    } else {
        HashMap::new()
    };

    let should_cache = |sha: &Hash, sz: u32| -> bool {
        if opts.cache_max_bytes < u64::from(sz) {
            return false;
        }
        if opts.cache_duplicates_only {
            counts.get(sha).copied().unwrap_or(0) > 1
        } else {
            true
        }
    };

    let mut stats = CasDeltaStats {
        total_chunks: index.chunks.len() as u64,
        target_bytes: index.target_size,
        ..Default::default()
    };
    let mut whole_hasher = Sha256::new();
    let mut written = 0u64;
    let mut cached_since_prune = 0u64;

    for ch in &index.chunks {
        let mut plaintext: Option<Vec<u8>> = None;
        let mut from_cache = false;
        let mut from_seed = false;
        let mut seed_err: Option<String> = None;

        if let Some(cd) = opts.cache_dir {
            if let Some(cached) = try_read_cached_chunk(cd, &ch.sha256, ch.size) {
                plaintext = Some(cached);
                from_cache = true;
            }
        }

        if plaintext.is_none() {
            if let Some(loc) = seed_index.get(&ch.sha256) {
                match seed_source.read_seed_chunk(loc) {
                    Ok(bytes) => {
                        let got: Hash = Sha256::digest(&bytes).into();
                        if bytes.len() == ch.size as usize && got == ch.sha256 {
                            if let Some(cd) = opts.cache_dir {
                                if should_cache(&ch.sha256, ch.size) {
                                    let cp = cd.join(cache_chunk_rel(&ch.sha256));
                                    if write_blob_atomic(&cp, &bytes, 0o600).is_ok() {
                                        cached_since_prune =
                                            cached_since_prune.saturating_add(u64::from(ch.size));
                                    }
                                }
                            }
                            plaintext = Some(bytes);
                            from_seed = true;
                        } else {
                            stats.seed_corrupt_fallbacks += 1;
                            seed_err = Some(format!(
                                "seed sha256/size mismatch at offset {} (len {} != {})",
                                loc.offset,
                                bytes.len(),
                                ch.size
                            ));
                        }
                    }
                    Err(e) => {
                        stats.seed_corrupt_fallbacks += 1;
                        seed_err = Some(e);
                    }
                }
            }
        }

        let chunk_bytes = if let Some(b) = plaintext {
            if from_cache {
                stats.reused_from_cache += 1;
                stats.reused_cache_bytes += u64::from(ch.size);
            } else if from_seed {
                stats.reused_from_seed += 1;
                stats.reused_seed_bytes += u64::from(ch.size);
            }
            b
        } else {
            let wire = match fetcher.fetch_chunk(&ch.sha256, ch.size, index.encoding) {
                Ok(w) => w,
                Err(fe) => {
                    if let Some(se) = seed_err {
                        return Err(format!(
                            "{CAS_SEED_CHUNK_MISSING_PREFIX}{} (seed: {se}; fallback: {fe})",
                            hex(&ch.sha256)
                        ));
                    }
                    return Err(fe);
                }
            };
            let wire_len = wire.len() as u64;
            let decoded =
                decode_and_verify_chunk(&wire, ch.size, &ch.sha256, index.encoding)?;
            if let Some(cd) = opts.cache_dir {
                if should_cache(&ch.sha256, ch.size) {
                    let cp = cd.join(cache_chunk_rel(&ch.sha256));
                    if write_blob_atomic(&cp, &decoded, 0o600).is_ok() {
                        cached_since_prune =
                            cached_since_prune.saturating_add(u64::from(ch.size));
                    }
                }
            }
            stats.fetched_from_remote += 1;
            stats.remote_wire_bytes = stats.remote_wire_bytes.saturating_add(wire_len);
            decoded
        };

        if let Some(cd) = opts.cache_dir {
            if cached_since_prune >= CACHE_PRUNE_INTERVAL_BYTES.min(opts.cache_max_bytes) {
                prune_cas_cache_if_needed(cd, opts.cache_max_bytes);
                cached_since_prune = 0;
            }
        }

        out.write_all(&chunk_bytes)
            .map_err(|e| format!("CAS reassembly write failed: {e}"))?;
        whole_hasher.update(&chunk_bytes);
        written = written
            .checked_add(chunk_bytes.len() as u64)
            .ok_or("CAS written byte overflow")?;
    }

    if written != index.target_size {
        return Err(format!(
            "CAS reassembled size mismatch: got {written} B, expected {} B",
            index.target_size
        ));
    }
    let final_hash: Hash = whole_hasher.finalize().into();
    if final_hash != index.target_sha256 {
        return Err(format!(
            "CAS reassembled sha256 mismatch: got {}, expected {}",
            hex(&final_hash),
            hex(&index.target_sha256)
        ));
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct CountingFetcher {
        inner: LocalDirChunkStore,
        calls: RefCell<Vec<Hash>>,
    }

    impl ChunkFetcher for CountingFetcher {
        fn fetch_chunk(
            &mut self,
            sha256: &Hash,
            expected_size: u32,
            encoding: ChunkEncoding,
        ) -> Result<Vec<u8>, String> {
            self.calls.borrow_mut().push(*sha256);
            self.inner.fetch_chunk(sha256, expected_size, encoding)
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "opifex-cas-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        let mut out = vec![0u8; len];
        for b in &mut out {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *b = (s >> 24) as u8;
        }
        out
    }

    #[test]
    fn fastcdc_gear_table_matches_cdc_c_and_streaming_parity() {
        // First, second, and last gear entries generated from xorshift64(0x9e3779b97f4a7c15).
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..256 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            assert_eq!(GEAR_TABLE[i], s);
        }

        let data = pseudo_random(700 * 1024 + 123, 0x1234_5678_9abc_def0);
        let params = FastCdcParams::default();
        let mem_cuts = fastcdc_split(&data, params).unwrap();

        let dir = temp_dir("stream-parity");
        let (idx, _) = chunk_stream_to_store(
            std::io::Cursor::new(&data),
            &dir,
            params,
            ChunkEncoding::Raw,
            10 * 1024 * 1024,
        )
        .unwrap();

        let mem_sizes: Vec<u32> = mem_cuts
            .iter()
            .map(|(a, b)| u32::try_from(b - a).unwrap())
            .collect();
        let stream_sizes: Vec<u32> = idx.chunks.iter().map(|c| c.size).collect();
        assert_eq!(mem_sizes, stream_sizes);
        assert_eq!(idx.target_size, data.len() as u64);
        assert_eq!(idx.target_sha256, <[u8; 32]>::from(Sha256::digest(&data)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cas_index_canonical_parse_and_hostile_rejections() {
        let idx = CasIndex {
            target_sha256: [0x11; 32],
            target_size: 4096,
            cdc: FastCdcParams::default(),
            encoding: ChunkEncoding::Deflate,
            chunks: vec![CasChunkRef {
                size: 4096,
                sha256: [0x22; 32],
            }],
        };
        let text = idx.to_canonical_string();
        assert_eq!(CasIndex::parse(&text).unwrap(), idx);

        // Non-canonical whitespace rejected.
        assert!(CasIndex::parse(&format!("{text}\n")).is_err());
        assert!(CasIndex::parse(&text.replace("chunks 1", "chunks 2")).is_err());
        assert!(CasIndex::parse(&text.replace("4096 ", "4095 ")).is_err());
        assert!(CasIndex::parse(&text.replace("1111", "111Z")).is_err());
        assert!(CasIndex::parse(&text.replace("cdc_avg 65536", "cdc_avg 65535")).is_err());
        assert!(CasIndex::parse(&text.replace("atrium-cas-index/1", "bad/1")).is_err());
    }

    #[test]
    fn decompression_bomb_and_tamper_rejected() {
        // 16 KiB raw chunk claimed to be 1024 bytes after inflate -> bomb!
        let big = vec![b'A'; 16 * 1024];
        let wire = encode_chunk(&big, ChunkEncoding::Deflate).unwrap();
        assert!(wire.len() < 100); // tiny compressed wire frame!
        let fake_hash: Hash = Sha256::digest(&big[..1024]).into();
        let err = decode_and_verify_chunk(&wire, 1024, &fake_hash, ChunkEncoding::Deflate)
            .unwrap_err();
        assert!(err.contains("mismatch") || err.contains("exceeds"), "err={err}");

        // Valid 8 KiB chunk with 1 flipped byte in plaintext -> hash mismatch.
        let good = pseudo_random(8192, 99);
        let good_hash: Hash = Sha256::digest(&good).into();
        let mut tampered = good.clone();
        tampered[123] ^= 0xff;
        let wire2 = encode_chunk(&tampered, ChunkEncoding::Raw).unwrap();
        assert!(decode_and_verify_chunk(&wire2, 8192, &good_hash, ChunkEncoding::Raw).is_err());
    }

    #[test]
    fn delta_reassembly_reuses_seed_handles_bitrot_and_dedups_repeated_chunks() {
        let dir = temp_dir("delta");
        let store = dir.join("store");
        let cache = dir.join("cache");

        // Build v1 (~1.8 MiB) and v2 where only a 20 KiB splice near the middle changes,
        // plus two repeated 512 KiB blocks (> max_chunk so FastCDC resynchronizes) to exercise dedup.
        let mut v1 = pseudo_random(1800 * 1024, 0xfeed_face);
        let repeated_block = pseudo_random(512 * 1024, 0xbeef_1234);
        v1.extend_from_slice(&repeated_block);

        let mut v2 = v1.clone();
        let splice = pseudo_random(20 * 1024, 0xaaaa_5555);
        v2[900 * 1024..900 * 1024 + splice.len()].copy_from_slice(&splice);
        v2.extend_from_slice(&repeated_block);

        let seed_path = dir.join("v1.bin");
        fs::write(&seed_path, &v1).unwrap();

        let (idx_v2, build_stats) = chunk_stream_to_store(
            std::io::Cursor::new(&v2),
            &store,
            FastCdcParams::default(),
            ChunkEncoding::Deflate,
            16 * 1024 * 1024,
        )
        .unwrap();
        assert!(build_stats.unique_chunks < build_stats.total_chunks);

        let mut seed_idx = SeedIndex::default();
        let wanted = idx_v2.unique_hashes();
        seed_idx
            .index_reader(
                0,
                open_readonly_nofollow(&seed_path).unwrap(),
                idx_v2.cdc,
                &wanted,
                16 * 1024 * 1024,
            )
            .unwrap();
        assert!(seed_idx.len() > 10);

        // Normal delta reassembly: majority chunks come from seed; minimal remote fetches.
        let mut out = Vec::new();
        let mut src = FileSeedSource::new(vec![seed_path.clone()]);
        let mut fetcher = CountingFetcher {
            inner: LocalDirChunkStore::new(store.clone()),
            calls: RefCell::new(Vec::new()),
        };
        let stats = reassemble_to_writer(
            &idx_v2,
            &seed_idx,
            &mut src,
            &mut fetcher,
            Some(&cache),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, v2);
        assert!(
            stats.reused_seed_bytes > (v2.len() as u64) * 75 / 100,
            "stats={stats:?}"
        );
        assert!(
            stats.remote_wire_bytes < (v2.len() as u64) / 4,
            "stats={stats:?}"
        );

        // Bitrot test: corrupt byte 0 of seed AFTER indexing, clear cache, reassemble again!
        let _ = fs::remove_dir_all(&cache);
        let mut corrupted_v1 = v1.clone();
        corrupted_v1[100] ^= 0xff;
        fs::write(&seed_path, &corrupted_v1).unwrap();

        let mut out2 = Vec::new();
        let mut src2 = FileSeedSource::new(vec![seed_path.clone()]);
        let mut fetcher2 = CountingFetcher {
            inner: LocalDirChunkStore::new(store.clone()),
            calls: RefCell::new(Vec::new()),
        };
        let stats2 = reassemble_to_writer(
            &idx_v2,
            &seed_idx,
            &mut src2,
            &mut fetcher2,
            Some(&cache),
            &mut out2,
        )
        .unwrap();
        assert_eq!(out2, v2);
        assert!(stats2.seed_corrupt_fallbacks >= 1, "stats2={stats2:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_rel_regular_file_nofollow_refuses_intermediate_dir_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "cas-rel-sym-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outside = dir.join("outside");
        let base = dir.join("base");
        let chunks = base.join("chunks");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&chunks).unwrap();
        let target_file = outside.join("deadbeef");
        fs::write(&target_file, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, chunks.join("de")).unwrap();

        let err = open_rel_regular_file_nofollow(&base, "chunks/de/deadbeef").unwrap_err();
        assert!(!err.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_unhex32_rejects_uppercase_and_signed_digits() {
        assert!(crate::unhex32_lower(&"a".repeat(64)).is_some());
        assert!(crate::unhex32_lower(&"A".repeat(64)).is_none());
        assert!(crate::unhex32_lower(&format!("+{}", "0".repeat(63))).is_none());
        assert!(crate::unhex32_lower(&"0".repeat(63)).is_none());
        assert!(crate::unhex32(&"A".repeat(64)).is_some());
        assert!(crate::unhex32(&format!("+{}", "0".repeat(63))).is_none());
    }
}
