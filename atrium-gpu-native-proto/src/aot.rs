//! Checksummed Ahead-Of-Time (`AOTA`) system shader archive format.
//!
//! Pre-compiled system shaders are loaded read-only by `atrium-gpu-native-executor`
//! before entering Capsicum. Whole-archive SHA-256 is verified BEFORE decoding
//! any entries, and every entry's `CompiledShader` is validated against the
//! archive's ISA target.

use std::collections::HashSet;

use sha2::{Digest, Sha256};

use crate::error::{ProtoError, Result};
use crate::framing::{Reader, Writer};
use crate::shader::{
    validate_mrt_remap, vertex_layout_hash, CompiledShader, ShaderStage, ShaderTarget,
};
use crate::{
    AOT_MAGIC, AOT_VERSION, MAX_AOT_ARCHIVE_BYTES, MAX_AOT_ENTRIES, MAX_AOT_NAME_BYTES,
};

/// Strictly 1-based identifier for a pre-compiled system shader (`id.0 != 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SystemShaderId(pub u16);

/// Compact catalog descriptor returned inside `Response::Handshake` so clients
/// can map system shaders to `ShaderRef::SystemAot(id)` with zero extra round-trips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AotCatalogEntry {
    pub id: SystemShaderId,
    pub stage: ShaderStage,
    pub source_spirv_sha256: [u8; 32],
    pub vertex_layout_hash: [u8; 32],
    pub mrt_remap: [u8; 4],
}

impl AotCatalogEntry {
    pub(crate) fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u16(self.id.0)?;
        w.write_u8(self.stage as u8)?;
        w.write_raw(&self.source_spirv_sha256)?;
        w.write_raw(&self.vertex_layout_hash)?;
        w.write_raw(&self.mrt_remap)
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let id = SystemShaderId(r.read_u16()?);
        if id.0 == 0 {
            return Err(ProtoError::InvalidAot("SystemShaderId must be non-zero"));
        }
        let stage = ShaderStage::from_u8(r.read_u8()?)?;
        let source_spirv_sha256 = r.read_fixed::<32>()?;
        let vertex_layout_hash = r.read_fixed::<32>()?;
        let mrt_remap = r.read_fixed::<4>()?;
        validate_mrt_remap(mrt_remap, stage)?;
        Ok(Self {
            id,
            stage,
            source_spirv_sha256,
            vertex_layout_hash,
            mrt_remap,
        })
    }
}

/// One pre-compiled entry in an `AotArchive`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AotEntry {
    pub id: SystemShaderId,
    pub name: String,
    pub source_spirv_sha256: [u8; 32],
    pub vertex_layout_hash: [u8; 32],
    pub mrt_remap: [u8; 4],
    pub shader: CompiledShader,
}

impl AotEntry {
    pub(crate) fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u16(self.id.0)?;
        w.write_string_capped(&self.name, MAX_AOT_NAME_BYTES, "aot.name")?;
        w.write_raw(&self.source_spirv_sha256)?;
        w.write_raw(&self.vertex_layout_hash)?;
        w.write_raw(&self.mrt_remap)?;
        self.shader.encode(w)
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let id = SystemShaderId(r.read_u16()?);
        let name = r.read_string_capped(MAX_AOT_NAME_BYTES, "aot.name")?;
        let source_spirv_sha256 = r.read_fixed::<32>()?;
        let vertex_layout_hash = r.read_fixed::<32>()?;
        let mrt_remap = r.read_fixed::<4>()?;
        let shader = CompiledShader::decode(r)?;
        Ok(Self {
            id,
            name,
            source_spirv_sha256,
            vertex_layout_hash,
            mrt_remap,
            shader,
        })
    }
}

/// Checksummed AOT shader archive (`magic = *b"AOTA"`, version 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AotArchive {
    pub target: ShaderTarget,
    pub entries: Vec<AotEntry>,
}

const AOT_HEADER_BYTES: usize = 12;
const AOT_TRAILER_BYTES: usize = 32;

fn is_valid_aot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_AOT_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !name.contains("..")
}

impl AotArchive {
    /// Validate every entry, digest, name, target match, and uniqueness invariant.
    pub fn validate(&self) -> Result<()> {
        if self.entries.len() > MAX_AOT_ENTRIES {
            return Err(ProtoError::CapExceeded {
                what: "aot entries",
                got: self.entries.len() as u64,
                max: MAX_AOT_ENTRIES as u64,
            });
        }
        let mut seen_ids: HashSet<SystemShaderId> = HashSet::with_capacity(self.entries.len());
        let mut seen_keys: HashSet<([u8; 32], [u8; 32], [u8; 4])> =
            HashSet::with_capacity(self.entries.len());
        for entry in &self.entries {
            if entry.id.0 == 0 {
                return Err(ProtoError::InvalidAot("SystemShaderId must be 1-based (!= 0)"));
            }
            if !seen_ids.insert(entry.id) {
                return Err(ProtoError::InvalidAot("duplicate SystemShaderId in archive"));
            }
            if !is_valid_aot_name(&entry.name) {
                return Err(ProtoError::InvalidAot(
                    "invalid AOT entry name (must be 1..=64 ASCII [a-zA-Z0-9._-] without '..')",
                ));
            }
            entry.shader.validate(Some(self.target))?;
            if entry.shader.manifest.source_spirv_sha256 != entry.source_spirv_sha256 {
                return Err(ProtoError::InvalidAot(
                    "entry source_spirv_sha256 != shader.manifest.source_spirv_sha256",
                ));
            }
            let computed_layout = vertex_layout_hash(&entry.shader.manifest.abi.vertex_attributes);
            if computed_layout != entry.vertex_layout_hash {
                return Err(ProtoError::InvalidAot(
                    "entry vertex_layout_hash != hash(shader.manifest.abi.vertex_attributes)",
                ));
            }
            if entry.shader.manifest.mrt_remap != entry.mrt_remap {
                return Err(ProtoError::InvalidAot(
                    "entry mrt_remap != shader.manifest.mrt_remap",
                ));
            }
            if !seen_keys.insert((
                entry.source_spirv_sha256,
                entry.vertex_layout_hash,
                entry.mrt_remap,
            )) {
                return Err(ProtoError::InvalidAot(
                    "duplicate (source_spirv_sha256, vertex_layout_hash, mrt_remap) in archive",
                ));
            }
        }
        Ok(())
    }

    /// Encode this validated archive with its trailing whole-archive SHA-256.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let body_cap = MAX_AOT_ARCHIVE_BYTES
            .checked_sub(AOT_TRAILER_BYTES)
            .ok_or(ProtoError::ArithmeticOverflow("aot archive cap"))?;
        let mut w = Writer::with_max_bytes(body_cap);
        w.write_raw(&AOT_MAGIC)?;
        w.write_u16(AOT_VERSION)?;
        w.write_u8(self.target as u8)?;
        w.write_u8(0)?;
        let count = u32::try_from(self.entries.len()).map_err(|_| ProtoError::CapExceeded {
            what: "aot entries",
            got: self.entries.len() as u64,
            max: MAX_AOT_ENTRIES as u64,
        })?;
        w.write_u32(count)?;
        for entry in &self.entries {
            entry.encode(&mut w)?;
        }
        let mut out = w.into_bytes();
        let digest: [u8; 32] = Sha256::digest(&out).into();
        out.extend_from_slice(&digest);
        Ok(out)
    }

    /// Decode and validate a checksummed `.atrium-aot` archive.
    ///
    /// Whole-archive SHA-256 is verified BEFORE decoding any entries.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_AOT_ARCHIVE_BYTES {
            return Err(ProtoError::CapExceeded {
                what: "aot archive bytes",
                got: bytes.len() as u64,
                max: MAX_AOT_ARCHIVE_BYTES as u64,
            });
        }
        let min_len = AOT_HEADER_BYTES + AOT_TRAILER_BYTES;
        if bytes.len() < min_len {
            return Err(ProtoError::Truncated {
                needed: min_len,
                remaining: bytes.len(),
            });
        }
        let body_len = bytes.len() - AOT_TRAILER_BYTES;
        let body = bytes.get(..body_len).ok_or(ProtoError::Truncated {
            needed: body_len,
            remaining: bytes.len(),
        })?;
        let trailer = bytes.get(body_len..).ok_or(ProtoError::Truncated {
            needed: AOT_TRAILER_BYTES,
            remaining: 0,
        })?;
        let actual: [u8; 32] = Sha256::digest(body).into();
        if actual.as_slice() != trailer {
            return Err(ProtoError::ChecksumMismatch("aot archive sha256"));
        }

        let mut r = Reader::new(body);
        let magic = r.read_fixed::<4>()?;
        if magic != AOT_MAGIC {
            return Err(ProtoError::BadMagic(magic));
        }
        let version = r.read_u16()?;
        if version != AOT_VERSION {
            return Err(ProtoError::UnsupportedVersion(version));
        }
        let target = ShaderTarget::from_u8(r.read_u8()?)?;
        let reserved = r.read_u8()?;
        if reserved != 0 {
            return Err(ProtoError::InvalidTag {
                what: "aot reserved",
                value: u32::from(reserved),
            });
        }
        let count = r.read_u32()? as usize;
        if count > MAX_AOT_ENTRIES {
            return Err(ProtoError::CapExceeded {
                what: "aot entries",
                got: count as u64,
                max: MAX_AOT_ENTRIES as u64,
            });
        }
        // Minimum encoded AotEntry size is well over 100 bytes; guard pre-allocation.
        let min_bytes = count
            .checked_mul(64)
            .ok_or(ProtoError::ArithmeticOverflow("aot entry count"))?;
        if min_bytes > r.remaining() {
            return Err(ProtoError::Truncated {
                needed: min_bytes,
                remaining: r.remaining(),
            });
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(AotEntry::decode(&mut r)?);
        }
        r.ensure_eof()?;

        let archive = Self { target, entries };
        archive.validate()?;
        Ok(archive)
    }

    /// Produce the compact catalog suitable for `Response::Handshake`.
    pub fn catalog(&self) -> Vec<AotCatalogEntry> {
        self.entries
            .iter()
            .map(|e| AotCatalogEntry {
                id: e.id,
                stage: e.shader.manifest.stage,
                source_spirv_sha256: e.source_spirv_sha256,
                vertex_layout_hash: e.vertex_layout_hash,
                mrt_remap: e.mrt_remap,
            })
            .collect()
    }

    /// Look up an archive entry by its 1-based `SystemShaderId`.
    pub fn get_by_id(&self, id: SystemShaderId) -> Option<&AotEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Look up an archive entry by `(source_spirv_sha256, vertex_layout_hash, mrt_remap)`.
    pub fn find_by_source(
        &self,
        spirv_sha256: &[u8; 32],
        layout_hash: &[u8; 32],
        mrt_remap: [u8; 4],
    ) -> Option<&AotEntry> {
        self.entries.iter().find(|e| {
            &e.source_spirv_sha256 == spirv_sha256
                && &e.vertex_layout_hash == layout_hash
                && e.mrt_remap == mrt_remap
        })
    }
}
